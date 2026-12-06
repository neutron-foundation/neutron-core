// Neutron's macOS system webview core host, over WKWebView. See
// docs/protocol.md for the contract it serves; it behaves like the Chromium
// host in cores/cef-host. Built by build.sh together with BridgeScript.swift,
// which build.sh generates from src/bridge.js.

import AppKit
import CryptoKit
import Foundation
import UniformTypeIdentifiers
import WebKit

let protocolVersion = 1
let particleOrigin = "particle://app"

// MARK: - Settings, read from --neutron-* switches.

struct Settings {
  var particle = ""
  var profile = ""
  var name = ""  // display name, for the application menu
  var content: String?  // canonical path
  var allowedOrigins = [particleOrigin]
  var testHooks = false

  static func fromArguments(_ args: [String]) -> Settings {
    var s = Settings()
    func value(_ arg: String, _ name: String) -> String? {
      let prefix = "--\(name)="
      return arg.hasPrefix(prefix) ? String(arg.dropFirst(prefix.count)) : nil
    }
    for arg in args.dropFirst() {
      if let v = value(arg, "neutron-particle") {
        s.particle = v
      } else if let v = value(arg, "neutron-profile") {
        s.profile = v
      } else if let v = value(arg, "neutron-name") {
        s.name = v
      } else if let v = value(arg, "neutron-content") {
        s.content = realPath(v)
      } else if let v = value(arg, "neutron-allow-origin") {
        // Store the normalized origin so "https://a.com/" matches "https://a.com".
        if let origin = originOf(URL(string: v)) { s.allowedOrigins.append(origin) }
      } else if arg == "--neutron-test-hooks" {
        s.testHooks = true
      }
    }
    return s
  }

  func allows(origin: String?) -> Bool {
    guard let origin else { return false }
    return allowedOrigins.contains(origin)
  }
}

func realPath(_ path: String) -> String? {
  guard let resolved = realpath(path, nil) else { return nil }
  defer { free(resolved) }
  return String(cString: resolved)
}

func formatOrigin(scheme: String, host: String, port: Int?) -> String? {
  let scheme = scheme.lowercased()
  var host = host.lowercased()
  if scheme.isEmpty || host.isEmpty { return nil }
  if host.contains(":") && !host.hasPrefix("[") { host = "[\(host)]" }
  var port = port
  if port == 0 || (port == 80 && (scheme == "http" || scheme == "ws"))
    || (port == 443 && (scheme == "https" || scheme == "wss"))
  {
    port = nil
  }
  return port.map { "\(scheme)://\(host):\($0)" } ?? "\(scheme)://\(host)"
}

// Nesting depth of JSON text, counting brackets outside strings and
// stopping past limit.
func textDepth(_ text: String, limit: Int) -> Int {
  var depth = 0, deepest = 0, inString = false, escaped = false
  for b in text.utf8 {
    if deepest > limit { break }
    if inString {
      if escaped { escaped = false } else if b == 92 { escaped = true } else if b == 34 { inString = false }
    } else if b == 34 {
      inString = true
    } else if b == 91 || b == 123 {
      depth += 1
      deepest = max(deepest, depth)
    } else if b == 93 || b == 125 {
      depth -= 1
    }
  }
  return deepest
}

// Nesting depth of a parsed JSON value, counting up to limit + 1.
func jsonDepth(_ value: Any, limit: Int) -> Int {
  if limit < 0 { return 1 }
  if let d = value as? [String: Any] { return 1 + (d.values.map { jsonDepth($0, limit: limit - 1) }.max() ?? 0) }
  if let a = value as? [Any] { return 1 + (a.map { jsonDepth($0, limit: limit - 1) }.max() ?? 0) }
  return 0
}

// Origin of a URL as "scheme://host[:port]", or nil when it has none.
func originOf(_ url: URL?) -> String? {
  guard let url, let c = URLComponents(url: url, resolvingAgainstBaseURL: false),
    let scheme = c.scheme, let host = c.host
  else { return nil }
  return formatOrigin(scheme: scheme, host: host, port: c.port)
}

@MainActor
func originOf(_ origin: WKSecurityOrigin) -> String? {
  formatOrigin(scheme: origin.protocol, host: origin.host, port: origin.port)
}

func jsonText(_ value: Any?) -> String {
  let value = value ?? NSNull()
  guard JSONSerialization.isValidJSONObject([value]),
    let data = try? JSONSerialization.data(withJSONObject: value, options: [.fragmentsAllowed])
  else { return "null" }
  return String(decoding: data, as: UTF8.self)
}

func parseJSON(_ text: String) -> Any? {
  try? JSONSerialization.jsonObject(with: Data(text.utf8), options: [.fragmentsAllowed])
}

// An integer JSON value, excluding booleans (which JSONSerialization also
// returns as NSNumber).
func intValue(_ value: Any?) -> Int? {
  guard let n = value as? NSNumber, CFGetTypeID(n) != CFBooleanGetTypeID() else { return nil }
  let i = n.intValue
  return NSNumber(value: i) == n ? i : nil
}

func boolValue(_ value: Any?, _ fallback: Bool) -> Bool {
  guard let n = value as? NSNumber, CFGetTypeID(n) == CFBooleanGetTypeID() else { return fallback }
  return n.boolValue
}

// MARK: - The controller channel: framed JSON over the pipes the controller
// gave this process as stdin and stdout.

final class Channel: @unchecked Sendable {
  private let input: Int32
  private let output: Int32
  private let writeLock = NSLock()
  // Messages read but not yet handled, and whether the input has closed.
  // drain() hands them to the main thread's handlers, in order.
  private let inboxLock = NSLock()
  private var inbox: [[String: Any]] = []
  private var inputClosed = false
  private var closeDelivered = false
  private var onMessage: (([String: Any]) -> Void)?
  private var onClose: (() -> Void)?

  // Moves the protocol pipes off stdin and stdout so that engine child
  // processes, which inherit the standard streams, cannot write to them.
  init() {
    input = fcntl(0, F_DUPFD_CLOEXEC, 3)
    output = fcntl(1, F_DUPFD_CLOEXEC, 3)
    let null = open("/dev/null", O_RDONLY)
    dup2(null, 0)
    close(null)
    dup2(2, 1)
  }

  private func readAll(_ count: Int) -> Data? {
    var data = Data(count: count)
    var got = 0
    while got < count {
      let n = data.withUnsafeMutableBytes { buf in
        read(input, buf.baseAddress! + got, count - got)
      }
      if n < 0 && errno == EINTR { continue }
      if n <= 0 { return nil }
      got += n
    }
    return data
  }

  // Reads frames on a background thread; each message and the final close
  // arrive on the main thread, in order, through drain(). The main queue
  // drains the inbox; an open popup menu also does (see PopupMenu), as the
  // main queue may not run while AppKit tracks a menu.
  func start(onMessage: @escaping ([String: Any]) -> Void, onClose: @escaping () -> Void) {
    self.onMessage = onMessage
    self.onClose = onClose
    Thread.detachNewThread { [self] in
      while let header = readAll(4) {
        let size = header.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self)) }
        if size > 16 * 1024 * 1024 { break }
        guard let body = size == 0 ? Data() : readAll(Int(size)),
          let object = try? JSONSerialization.jsonObject(with: body) as? [String: Any]
        else { break }
        inboxLock.lock()
        inbox.append(object)
        inboxLock.unlock()
        DispatchQueue.main.async { self.drain() }
      }
      inboxLock.lock()
      inputClosed = true
      inboxLock.unlock()
      DispatchQueue.main.async { self.drain() }
    }
  }

  // Main thread only: handles every message read so far, then the close.
  func drain() {
    while true {
      inboxLock.lock()
      if inbox.isEmpty {
        let close = inputClosed && !closeDelivered
        if close { closeDelivered = true }
        inboxLock.unlock()
        if close { onClose?() }
        return
      }
      let message = inbox.removeFirst()
      inboxLock.unlock()
      onMessage?(message)
    }
  }

  func send(_ message: [String: Any]) {
    guard let body = try? JSONSerialization.data(withJSONObject: message) else { return }
    // A frame over the limit would end the controller's channel; drop it.
    if body.count > 16 * 1024 * 1024 {
      FileHandle.standardError.write(Data("neutron: dropped a \(body.count)-byte message over the frame limit\n".utf8))
      return
    }
    var size = UInt32(body.count).littleEndian
    var frame = Data(bytes: &size, count: 4)
    frame.append(body)
    writeLock.lock()
    defer { writeLock.unlock() }
    frame.withUnsafeBytes { buf in
      var sent = 0
      while sent < buf.count {
        let n = write(output, buf.baseAddress! + sent, buf.count - sent)
        if n < 0 && errno == EINTR { continue }
        if n <= 0 { return }
        sent += n
      }
    }
  }

  func event(_ name: String, _ params: [String: Any] = [:]) {
    send(["event": name, "params": params])
  }
  func respond(_ id: Int, _ result: [String: Any] = [:]) {
    send(["id": id, "result": result])
  }
  func fail(_ id: Int, _ code: String, _ message: String) {
    send(["id": id, "error": ["code": code, "message": message]])
  }
}

// MARK: - particle://app serves the particle's content directory.

// Percent-decodes a URL path, leaving %2F and %5C encoded like Chromium does,
// so an encoded separator never becomes a path separator. nil on %00.
func decodePath(_ path: String) -> String? {
  var out = [UInt8]()
  let bytes = Array(path.utf8)
  var i = 0
  func hex(_ b: UInt8) -> UInt8? {
    switch b {
    case 48...57: return b - 48
    case 65...70: return b - 55
    case 97...102: return b - 87
    default: return nil
    }
  }
  while i < bytes.count {
    if bytes[i] == 37, i + 2 < bytes.count, let h = hex(bytes[i + 1]), let l = hex(bytes[i + 2]) {
      let c = h * 16 + l
      if c == 0 { return nil }
      if c != 47 && c != 92 {
        out.append(c)
        i += 3
        continue
      }
    }
    out.append(bytes[i])
    i += 1
  }
  return String(decoding: out, as: UTF8.self)
}

@MainActor
final class ContentSchemeHandler: NSObject, WKURLSchemeHandler {
  let root: String?
  init(root: String?) { self.root = root }

  func webView(_ webView: WKWebView, start task: any WKURLSchemeTask) {
    guard let url = task.request.url else { return }
    // Serve only the particle's own pages, not the scripts, frames, and
    // fetches of another page in the view.
    let own = originOf(task.request.mainDocumentURL ?? webView.url) == particleOrigin
    let (status, data, mime) = own ? load(url) : (404, Data("Not found".utf8), "text/plain")
    let response = HTTPURLResponse(
      url: url, statusCode: status, httpVersion: "HTTP/1.1",
      headerFields: ["Content-Type": mime, "Content-Length": String(data.count)])!
    task.didReceive(response)
    task.didReceive(data)
    task.didFinish()
  }

  func webView(_ webView: WKWebView, stop task: any WKURLSchemeTask) {}

  private func load(_ url: URL) -> (Int, Data, String) {
    let notFound = (404, Data("Not found".utf8), "text/plain")
    guard let root, let c = URLComponents(url: url, resolvingAgainstBaseURL: false), c.host == "app",
      var path = decodePath(c.percentEncodedPath)
    else { return notFound }
    if path.isEmpty || path == "/" { path = "/index.html" }
    // Resolve symlinks, then require the result to stay inside the root.
    guard let file = realPath(root + path), file.hasPrefix(root + "/") else { return notFound }
    var isDirectory: ObjCBool = false
    guard FileManager.default.fileExists(atPath: file, isDirectory: &isDirectory), !isDirectory.boolValue,
      let data = FileManager.default.contents(atPath: file)
    else { return notFound }
    let ext = (file as NSString).pathExtension
    let mime = UTType(filenameExtension: ext)?.preferredMIMEType ?? "application/octet-stream"
    return (200, data, mime)
  }
}

// MARK: - Windows and the page bridge.

@MainActor
final class Host {
  let settings: Settings
  let channel: Channel
  let dataStore: WKWebsiteDataStore
  let schemeHandler: ContentSchemeHandler
  let bridgeToken: String
  let bridgeScript: WKUserScript
  let frameGuardScript: WKUserScript
  var windows: [Int: WindowEntry] = [:]
  var nextWindow = 1
  var nextRequest = 1
  var pending: [Int: ([String: Any]) -> Void] = [:]
  var quitting = false
  lazy var appMenu = AppMenu(host: self)
  var popup: PopupMenu?  // the newest menu.popup, open or about to open
  var popupShowing = false

  init(settings: Settings, channel: Channel) {
    self.settings = settings
    self.channel = channel
    // The particle's own storage: cookies, localStorage, IndexedDB, caches.
    // WebKit keeps identified stores under ~/Library/WebKit; there is no
    // public API to put them in the profile directory.
    dataStore = WKWebsiteDataStore(forIdentifier: Host.storeIdentifier(for: settings.particle))
    schemeHandler = ContentSchemeHandler(root: settings.content)
    let token = UUID().uuidString
    bridgeToken = token
    let source = kBridgeScript
      .replacingOccurrences(of: "__ID__", with: jsonText(settings.particle))
      .replacingOccurrences(of: "__TOKEN__", with: jsonText(token))
      .replacingOccurrences(of: "__ALLOWED__", with: jsonText(settings.allowedOrigins))
    bridgeScript = WKUserScript(
      source: source, injectionTime: .atDocumentStart, forMainFrameOnly: true, in: .page)
    // A particle document is same-origin with a particle page above it, so
    // it could use that page's window.neutron; one framed below a frame that
    // is not allowed stops before its scripts run.
    frameGuardScript = WKUserScript(
      source: """
        (function (allowed) {
          if (window === window.top || location.origin !== 'particle://app') return;
          if (Array.from(location.ancestorOrigins || []).some((o) => !allowed.includes(o))) {
            window.stop(); document.open(); document.close();
          }
        })(\(jsonText(settings.allowedOrigins)));
        """, injectionTime: .atDocumentStart, forMainFrameOnly: false, in: .page)
  }

  // A stable UUID per particle ID: the first 16 bytes of its SHA-256, marked
  // as a version 8 (custom) UUID.
  static func storeIdentifier(for particle: String) -> UUID {
    var b = Array(SHA256.hash(data: Data(particle.utf8)).prefix(16))
    b[6] = (b[6] & 0x0f) | 0x80
    b[8] = (b[8] & 0x3f) | 0x80
    return UUID(uuid: (b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                       b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]))
  }

  func start() {
    channel.start(
      onMessage: { message in MainActor.assumeIsolated { self.dispatch(message) } },
      onClose: { MainActor.assumeIsolated { self.quit() } })
    var caps = ["window", "webview", "ipc", "dialog", "menu", "app-menu"]
    if settings.testHooks { caps.append("test-hooks") }
    let version =
      Bundle(for: WKWebView.self).object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "0"
    channel.event(
      "core.hello",
      ["protocol": protocolVersion, "engine": "webkit", "engineVersion": version, "capabilities": caps])
  }

  func request(_ method: String, _ params: [String: Any], done: @escaping ([String: Any]) -> Void) {
    let id = nextRequest
    nextRequest += 1
    pending[id] = done
    channel.send(["id": id, "method": method, "params": params])
  }

  func dispatch(_ message: [String: Any]) {
    if let method = message["method"] as? String {
      handleRequest(intValue(message["id"]) ?? 0, method, message["params"] as? [String: Any] ?? [:])
    } else if let id = intValue(message["id"]), let done = pending.removeValue(forKey: id) {
      done(message)
    }
    // The controller sends no events in protocol version 1.
  }

  // WebKit saves storage (localStorage, IndexedDB, cookies) in its own
  // processes, after the page has written it, and they end with this one, so
  // exiting at once can lose the last writes. WebKit has no call to wait for
  // them: closing the pages sends their pending writes, a round trip to the
  // data store lets those land, and a short wait lets the store commit them.
  // The deadline caps the whole wait.
  func quit() {
    if quitting { return }
    quitting = true
    for entry in Array(windows.values) { entry.window.close() }
    dataStore.fetchDataRecords(ofTypes: WKWebsiteDataStore.allWebsiteDataTypes()) { _ in
      DispatchQueue.main.asyncAfter(deadline: .now() + 1) { exit(0) }
    }
    DispatchQueue.main.asyncAfter(deadline: .now() + 4) { exit(0) }
  }

  // NSMenu.popUp runs the menu's own loop until it closes. It starts on the
  // next turn, so the request handler returns first. It runs inside a main
  // queue block, so no other main queue block runs until it returns; the
  // menu's drain timer (PopupMenu.menuWillOpen) handles channel messages
  // meanwhile.
  func showPopup(_ menu: PopupMenu) {
    popupShowing = true
    DispatchQueue.main.async {
      if !menu.answered, let entry = self.windows[menu.windowId] {
        menu.menu.popUp(positioning: nil, at: menu.point, in: entry.view)
        menu.closed()
      }
      self.popupShowing = false
      if let next = self.popup, next !== menu, !next.answered { self.showPopup(next) }
    }
  }

  func windowClosed(_ id: Int) {
    // Closing a window dismisses its popup.
    if let p = popup, p.windowId == id { p.dismiss() }
    guard windows.removeValue(forKey: id) != nil else { return }
    channel.event("window.closed", ["windowId": id])
  }

  // MARK: Controller requests.

  func handleRequest(_ id: Int, _ method: String, _ p: [String: Any]) {
    switch method {
    case "window.create":
      guard let url = p["url"] as? String else { return channel.fail(id, "bad_params", "url is required") }
      if quitting { return channel.fail(id, "denied", "the host is quitting") }
      let windowId = nextWindow
      nextWindow += 1
      let entry = WindowEntry(
        host: self, id: windowId, title: p["title"] as? String ?? settings.particle,
        width: intValue(p["width"]) ?? 800, height: intValue(p["height"]) ?? 600)
      windows[windowId] = entry
      entry.navigate(url)
      if boolValue(p["show"], true) {
        entry.window.center()
        entry.window.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
      }
      channel.respond(id, ["windowId": windowId])
      return
    case "app.quit":
      channel.respond(id)
      quit()
      return
    case "test.choosePopup" where settings.testHooks:
      let path = (p["path"] as? [Any] ?? []).compactMap(intValue).map(String.init).joined(separator: ",")
      guard let open = popup, !open.answered, let item = open.items[path] else {
        return channel.fail(id, "bad_params", "no open popup item at that path")
      }
      if let choice = item.representedObject as? PopupChoice, choice.enabled { open.chosen(item) }
      open.dismiss()
      channel.respond(id)
      return
    case "menu.setApplicationMenu", "test.appMenu", "test.clickAppMenu":
      if method != "menu.setApplicationMenu" && !settings.testHooks { return channel.fail(id, "unknown_method", method) }
      do {
        switch method {
        case "menu.setApplicationMenu":
          try appMenu.set(p["menu"])
          channel.respond(id)
        case "test.appMenu":
          let menu = NSApp.mainMenu.map { appMenu.describe($0) } ?? []
          channel.respond(id, ["menu": menu])
        default:
          guard let path = p["path"] as? [Any] else { throw MenuError(message: "path must be an array") }
          let indexes = path.compactMap(intValue)
          guard indexes.count == path.count else { throw MenuError(message: "path must be integers") }
          try appMenu.click(indexes)
          channel.respond(id)
        }
      } catch let e as MenuError {
        channel.fail(id, "bad_params", e.message)
      } catch {
        channel.fail(id, "internal", "\(error)")
      }
      return
    case "window.close", "window.setTitle", "window.focus", "webview.navigate", "webview.executeScript",
      "ipc.send", "dialog.openFile", "menu.popup":
      break
    case "test.evaluate" where settings.testHooks:
      break
    default:
      return channel.fail(id, "unknown_method", method)
    }
    guard let windowId = intValue(p["windowId"]) else {
      return channel.fail(id, "bad_params", "windowId is required")
    }
    guard let entry = windows[windowId] else { return channel.fail(id, "no_window", "no such window") }
    let view = entry.view

    switch method {
    case "window.close":
      entry.window.close()
      channel.respond(id)
    case "window.setTitle":
      entry.window.title = p["title"] as? String ?? ""
      channel.respond(id)
    case "window.focus":
      entry.window.makeKeyAndOrderFront(nil)
      NSApp.activate(ignoringOtherApps: true)
      channel.respond(id)
    case "webview.navigate":
      entry.navigate(p["url"] as? String ?? "")
      channel.respond(id)
    case "webview.executeScript":
      view.evaluateJavaScript(p["script"] as? String ?? "", completionHandler: nil)
      channel.respond(id)
    case "ipc.send":
      // Listeners exist only in pages that passed the origin check, but the
      // main frame may have navigated since; check again before delivery.
      if settings.allows(origin: originOf(view.url)) {
        let message: [String: Any] = ["channel": p["channel"] as? String ?? "", "payload": p["payload"] ?? NSNull()]
        view.evaluateJavaScript(
          "window['__neutronDeliver_' + \(jsonText(bridgeToken))] && window['__neutronDeliver_' + \(jsonText(bridgeToken))](\(jsonText(message)))", completionHandler: nil)
      }
      channel.respond(id)
    case "dialog.openFile":
      let panel = NSOpenPanel()
      let directory = boolValue(p["directory"], false)
      panel.canChooseDirectories = directory
      panel.canChooseFiles = !directory
      panel.allowsMultipleSelection = boolValue(p["multiple"], false)
      if let title = p["title"] as? String { panel.message = title }
      panel.beginSheetModal(for: entry.window) { response in
        let paths = response == .OK ? panel.urls.map(\.path) : []
        self.channel.respond(id, ["paths": paths])
      }
    case "menu.popup":
      let menu: PopupMenu
      do {
        menu = try PopupMenu(request: id, windowId: windowId, list: p["menu"], host: self)
      } catch let e as MenuError {
        return channel.fail(id, "bad_params", e.message)
      } catch {
        return channel.fail(id, "internal", "\(error)")
      }
      // x and y are in the page, in CSS pixels; WKWebView is flipped.
      let zoom = view.pageZoom * view.magnification
      menu.point = NSPoint(x: CGFloat(intValue(p["x"]) ?? 0) * zoom, y: CGFloat(intValue(p["y"]) ?? 0) * zoom)
      // A newer popup dismisses the open one; it opens once that one has closed.
      popup?.dismiss()
      popup = menu
      if !popupShowing { showPopup(menu) }
    case "test.evaluate":
      // Test-only (--neutron-test-hooks): the JSON result of awaiting the
      // script in the main frame's page world.
      view.callAsyncJavaScript(
        "const v = await (0, eval)(script); return JSON.stringify(v === undefined ? null : v);",
        arguments: ["script": p["script"] as? String ?? ""], in: nil, in: .page
      ) { result in
        switch result {
        case .success(let value):
          self.channel.respond(id, ["value": parseJSON(value as? String ?? "null") ?? NSNull()])
        case .failure(let error):
          let info = (error as NSError).userInfo
          self.channel.fail(
            id, "internal", info["WKJavaScriptExceptionMessage"] as? String ?? error.localizedDescription)
        }
      }
    default:
      break
    }
  }
}

@MainActor
final class WindowEntry: NSObject, NSWindowDelegate, WKNavigationDelegate, WKUIDelegate,
  WKScriptMessageHandlerWithReply
{
  unowned let host: Host
  let id: Int
  let window: NSWindow
  let view: WKWebView

  init(host: Host, id: Int, title: String, width: Int, height: Int) {
    self.host = host
    self.id = id
    let config = WKWebViewConfiguration()
    config.websiteDataStore = host.dataStore
    config.setURLSchemeHandler(host.schemeHandler, forURLScheme: "particle")
    config.preferences.javaScriptCanOpenWindowsAutomatically = false
    config.userContentController.addUserScript(host.bridgeScript)
    config.userContentController.addUserScript(host.frameGuardScript)
    view = WKWebView(frame: NSRect(x: 0, y: 0, width: width, height: height), configuration: config)
    window = NSWindow(
      contentRect: NSRect(x: 0, y: 0, width: width, height: height),
      styleMask: [.titled, .closable, .miniaturizable, .resizable], backing: .buffered, defer: false)
    super.init()
    // The handler is retained by the content controller until close.
    config.userContentController.addScriptMessageHandler(self, contentWorld: .page, name: "neutron")
    window.isReleasedWhenClosed = false
    window.title = title
    window.contentView = view
    window.delegate = self
    view.navigationDelegate = self
    view.uiDelegate = self
  }

  func navigate(_ url: String) {
    guard let u = URL(string: url) else { return }
    view.load(URLRequest(url: u))
  }

  // NSWindowDelegate
  func windowWillClose(_ notification: Notification) {
    view.configuration.userContentController.removeAllScriptMessageHandlers()
    host.windowClosed(id)
  }

  // WKNavigationDelegate: the main frame finished loading.
  func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
    host.channel.event("webview.loaded", ["windowId": id, "url": webView.url?.absoluteString ?? ""])
  }

  // WKUIDelegate: particles open windows through window.create; page popups
  // are blocked.
  func webView(
    _ webView: WKWebView, createWebViewWith configuration: WKWebViewConfiguration,
    for navigationAction: WKNavigationAction, windowFeatures: WKWindowFeatures
  ) -> WKWebView? {
    nil
  }

  func webViewDidClose(_ webView: WKWebView) {
    window.close()
  }

  // WKScriptMessageHandlerWithReply: the page bridge.
  func userContentController(
    _ userContentController: WKUserContentController, didReceive message: WKScriptMessage,
    replyHandler: @escaping (Any?, String?) -> Void
  ) {
    // The origin check is the security boundary: the message handler is
    // reachable from every frame, so require the main frame, its actual
    // origin, and the bridge's token.
    let origin = originOf(message.frameInfo.securityOrigin)
    guard message.frameInfo.isMainFrame, host.settings.allows(origin: origin),
      let text = message.body as? String
    else { return replyHandler(nil, "denied") }
    // Kept well under the protocol's 16 MB frame limit.
    if text.utf8.count > 8 * 1024 * 1024 { return replyHandler(nil, "request too large") }
    // Before parsing, which may recurse once per level.
    if textDepth(text, limit: 64) > 64 { return replyHandler(nil, "bad request") }
    guard let request = parseJSON(text) as? [String: Any], jsonDepth(request, limit: 64) <= 64
    else { return replyHandler(nil, "bad request") }
    guard
      request["token"] as? String == host.bridgeToken
    else { return replyHandler(nil, "denied") }
    let type = request["type"] as? String
    guard type == "invoke" || type == "send" else { return replyHandler(nil, "bad request") }
    let params: [String: Any] = [
      "windowId": id, "channel": request["channel"] as? String ?? "",
      "payload": request["payload"] ?? NSNull(), "origin": origin ?? "",
    ]
    // Serializing escapes some characters (such as "/"), so a request under
    // the cap can still make a frame over the protocol's limit.
    let serialized = (try? JSONSerialization.data(withJSONObject: params))?.count ?? Int.max
    if serialized > 16 * 1024 * 1024 - 4096 { return replyHandler(nil, "request too large") }
    if type == "send" {
      host.channel.event("ipc.message", params)
      return replyHandler("", nil)
    }
    host.request("ipc.invoke", params) { response in
      if let result = response["result"] as? [String: Any] {
        replyHandler(jsonText(result["value"]), nil)
      } else {
        let text = (response["error"] as? [String: Any])?["message"] as? String ?? ""
        replyHandler(nil, text.isEmpty ? "invoke failed" : text)
      }
    }
  }
}

// MARK: - Popup menus (menu.popup; docs/protocol.md, "Menus").

final class PopupChoice: NSObject {
  let id: String
  let checkbox: Bool
  let checked: Bool
  let enabled: Bool  // the item and every submenu above it
  init(id: String, checkbox: Bool, checked: Bool, enabled: Bool) {
    self.id = id
    self.checkbox = checkbox
    self.checked = checked
    self.enabled = enabled
  }
}

@MainActor
final class PopupMenu: NSObject, NSMenuDelegate {
  let request: Int
  let windowId: Int
  let menu = NSMenu()
  unowned let host: Host
  var point = NSPoint.zero
  var items: [String: NSMenuItem] = [:]  // "i,j,..." in the request's items
  var answered = false
  var count = 0
  var drainTimer: Timer?

  init(request: Int, windowId: Int, list: Any?, host: Host) throws {
    self.request = request
    self.windowId = windowId
    self.host = host
    super.init()
    guard let list = list as? [Any] else { throw MenuError(message: "menu must be an array") }
    try build(list, into: menu, path: "", enabled: true, depth: 1)
    menu.delegate = self
  }

  // AppKit tracks the menu in a run loop mode of its own, where the main
  // queue may not run; a timer in that mode keeps protocol messages (a newer
  // popup, test.choosePopup, window.close) handled while it is open.
  func menuWillOpen(_ menu: NSMenu) {
    guard drainTimer == nil else { return }
    let channel = host.channel
    let timer = Timer(timeInterval: 0.05, repeats: true) { _ in channel.drain() }
    let loop = RunLoop.current
    for mode in Set([loop.currentMode ?? .eventTracking, .eventTracking, .modalPanel]) { loop.add(timer, forMode: mode) }
    drainTimer = timer
  }

  func menuDidClose(_ menu: NSMenu) {
    drainTimer?.invalidate()
    drainTimer = nil
  }

  func build(_ list: [Any], into menu: NSMenu, path: String, enabled: Bool, depth: Int) throws {
    if depth > 4 { throw MenuError(message: "menus nest at most 4 deep") }
    menu.autoenablesItems = false
    for (i, value) in list.enumerated() {
      count += 1
      if count > 256 { throw MenuError(message: "a menu has at most 256 items") }
      guard let item = value as? [String: Any] else { throw MenuError(message: "menu items must be objects") }
      let type = item["type"] as? String ?? "normal"
      if type == "separator" {
        menu.addItem(.separator())
        continue
      }
      guard let label = item["label"] as? String else { throw MenuError(message: "menu item without a label") }
      let itemEnabled = enabled && boolValue(item["enabled"], true)
      let itemPath = path.isEmpty ? "\(i)" : "\(path),\(i)"
      let entry = NSMenuItem(title: label, action: nil, keyEquivalent: "")
      entry.isEnabled = itemEnabled
      if let sub = item["submenu"] {
        guard let children = sub as? [Any] else { throw MenuError(message: "submenu must be an array") }
        let submenu = NSMenu(title: label)
        try build(children, into: submenu, path: itemPath, enabled: itemEnabled, depth: depth + 1)
        entry.submenu = submenu
        menu.addItem(entry)
        continue
      }
      guard let id = item["id"] as? String, !id.isEmpty else { throw MenuError(message: "menu item \(jsonText(label)) needs an id") }
      guard type == "normal" || type == "checkbox" else { throw MenuError(message: "unknown menu item type \(jsonText(type))") }
      let checked = boolValue(item["checked"], false)
      entry.representedObject = PopupChoice(id: id, checkbox: type == "checkbox", checked: checked, enabled: itemEnabled)
      if type == "checkbox" { entry.state = checked ? .on : .off }
      entry.target = self
      entry.action = #selector(chosen(_:))
      items[itemPath] = entry
      menu.addItem(entry)
    }
  }

  // Answers the request once: with the choice, or {} when dismissed.
  func finish(_ result: [String: Any]) {
    if answered { return }
    answered = true
    host.channel.respond(request, result)
    if host.popup === self { host.popup = nil }
  }

  @objc func chosen(_ sender: NSMenuItem) {
    guard let choice = sender.representedObject as? PopupChoice, choice.enabled else { return }
    var result: [String: Any] = ["id": choice.id]
    if choice.checkbox { result["checked"] = !choice.checked }
    finish(result)
  }

  // Closes the menu, answering "dismissed" if nothing was chosen.
  func dismiss() {
    finish([:])
    menu.cancelTrackingWithoutAnimation()
  }

  // The menu's loop ended. AppKit may send the chosen item's action just
  // after; answer "dismissed" only if it has not come by then.
  func closed() {
    menuDidClose(menu)
    DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) { self.finish([:]) }
  }
}

// MARK: - Application menu (menu.setApplicationMenu; docs/protocol.md,
// "Application menu").

struct MenuError: Error {
  let message: String
}

// What a chosen item reports. Disabled submenus carry one with an empty id,
// so that validateMenuItem can disable them.
final class MenuCommand: NSObject {
  let id: String
  let checkbox: Bool
  let enabled: Bool
  init(id: String, checkbox: Bool, enabled: Bool) {
    self.id = id
    self.checkbox = checkbox
    self.enabled = enabled
  }
}

func functionKey(_ code: Int) -> String { String(Character(UnicodeScalar(UInt32(code))!)) }

// Accelerator key names and the key equivalents AppKit takes for them.
let namedKeys: [String: String] = {
  var keys: [String: String] = [
    "enter": "\r", "return": "\r", "tab": "\t", "space": " ", "backspace": "\u{8}",
    "delete": functionKey(NSDeleteFunctionKey), "escape": "\u{1b}", "esc": "\u{1b}",
    "up": functionKey(NSUpArrowFunctionKey), "down": functionKey(NSDownArrowFunctionKey),
    "left": functionKey(NSLeftArrowFunctionKey), "right": functionKey(NSRightArrowFunctionKey),
    "home": functionKey(NSHomeFunctionKey), "end": functionKey(NSEndFunctionKey),
    "pageup": functionKey(NSPageUpFunctionKey), "pagedown": functionKey(NSPageDownFunctionKey), "plus": "+",
  ]
  for n in 1...24 { keys["f\(n)"] = functionKey(NSF1FunctionKey + n - 1) }
  return keys
}()

// The accelerator's key equivalent (lowercase) and modifiers, or nil.
func parseAccelerator(_ text: String) -> (String, NSEvent.ModifierFlags)? {
  var parts = text.split(separator: "+", omittingEmptySubsequences: false).map(String.init)
  // "Ctrl++" and a bare "+" end in the + key.
  if text == "+" { parts = ["+"] } else if text.hasSuffix("++") { parts = Array(parts.dropLast(2)) + ["+"] }
  guard let keyName = parts.popLast(), !keyName.isEmpty else { return nil }
  var modifiers: NSEvent.ModifierFlags = []
  for m in parts {
    switch m.lowercased() {
    case "cmd", "command", "cmdorctrl", "commandorcontrol", "super", "meta": modifiers.insert(.command)
    case "ctrl", "control": modifiers.insert(.control)
    case "alt", "option": modifiers.insert(.option)
    case "shift": modifiers.insert(.shift)
    default: return nil
    }
  }
  if let named = namedKeys[keyName.lowercased()] { return (named, modifiers) }
  guard keyName.count == 1 else { return nil }
  return (keyName.lowercased(), modifiers)
}

// Sets an item's key equivalent. With Shift, a letter is given in upper
// case, as AppKit's own menus do; one without a one-character upper case,
// such as ß, stays as it is.
func setKey(_ item: NSMenuItem, _ key: String, _ modifiers: NSEvent.ModifierFlags) {
  let upper = key.uppercased()
  item.keyEquivalent = modifiers.contains(.shift) && upper.count == 1 ? upper : key
  item.keyEquivalentModifierMask = modifiers
}

struct Role {
  let label: String
  let action: Selector
  let key: String
  let modifiers: NSEvent.ModifierFlags
}

let roles: [String: Role] = [
  "about": Role(label: "About", action: #selector(NSApplication.orderFrontStandardAboutPanel(_:)), key: "", modifiers: []),
  "hide": Role(label: "Hide", action: #selector(NSApplication.hide(_:)), key: "h", modifiers: .command),
  "hideOthers": Role(label: "Hide Others", action: #selector(NSApplication.hideOtherApplications(_:)), key: "h", modifiers: [.command, .option]),
  "unhide": Role(label: "Show All", action: #selector(NSApplication.unhideAllApplications(_:)), key: "", modifiers: []),
  "quit": Role(label: "Quit", action: #selector(NSApplication.terminate(_:)), key: "q", modifiers: .command),
  "undo": Role(label: "Undo", action: Selector(("undo:")), key: "z", modifiers: .command),
  "redo": Role(label: "Redo", action: Selector(("redo:")), key: "z", modifiers: [.command, .shift]),
  "cut": Role(label: "Cut", action: #selector(NSText.cut(_:)), key: "x", modifiers: .command),
  "copy": Role(label: "Copy", action: #selector(NSText.copy(_:)), key: "c", modifiers: .command),
  "paste": Role(label: "Paste", action: #selector(NSText.paste(_:)), key: "v", modifiers: .command),
  "pasteAndMatchStyle": Role(
    label: "Paste and Match Style", action: #selector(NSTextView.pasteAsPlainText(_:)), key: "v", modifiers: [.command, .option, .shift]),
  "delete": Role(label: "Delete", action: #selector(NSText.delete(_:)), key: "", modifiers: []),
  "selectAll": Role(label: "Select All", action: #selector(NSText.selectAll(_:)), key: "a", modifiers: .command),
  "minimize": Role(label: "Minimize", action: #selector(NSWindow.performMiniaturize(_:)), key: "m", modifiers: .command),
  "zoom": Role(label: "Zoom", action: #selector(NSWindow.performZoom(_:)), key: "", modifiers: []),
  "close": Role(label: "Close Window", action: #selector(NSWindow.performClose(_:)), key: "w", modifiers: .command),
  "front": Role(label: "Bring All to Front", action: #selector(NSApplication.arrangeInFront(_:)), key: "", modifiers: []),
  "togglefullscreen": Role(
    label: "Toggle Full Screen", action: #selector(NSWindow.toggleFullScreen(_:)), key: "f", modifiers: [.command, .control]),
]

@MainActor
final class AppMenu: NSObject, NSMenuItemValidation {
  unowned let host: Host
  init(host: Host) { self.host = host }

  // menu.setApplicationMenu. Builds the whole menu before replacing the
  // current one, so a bad menu changes nothing.
  func set(_ value: Any?) throws {
    guard let list = value as? [Any] else { throw MenuError(message: "menu must be an array") }
    var count = 0
    let items = try build(list, depth: 1, count: &count)
    if items.contains(where: { $0.submenu == nil }) {
      throw MenuError(message: "every top-level item of the application menu must be a submenu")
    }
    let main = NSMenu()
    if items.isEmpty {
      // macOS always has an application menu; keep Quit in it.
      let app = NSMenuItem(title: host.settings.name, action: nil, keyEquivalent: "")
      app.submenu = NSMenu()
      let quit = try roleItem("quit", [:])
      app.submenu?.addItem(quit)
      main.addItem(app)
    }
    for item in items { main.addItem(item) }
    NSApp.mainMenu = main
  }

  func roleItem(_ roleName: String, _ item: [String: Any]) throws -> NSMenuItem {
    guard let role = roles[roleName] else { throw MenuError(message: "unknown menu role \"\(roleName)\"") }
    // Role items go up the responder chain (target nil), so AppKit enables
    // them by what the focused page or window can do. An item without an
    // action is disabled.
    let name = host.settings.name
    let named = ["about", "hide", "quit"].contains(roleName) && !name.isEmpty ? "\(role.label) \(name)" : role.label
    let entry = NSMenuItem(title: item["label"] as? String ?? named, action: role.action, keyEquivalent: "")
    setKey(entry, role.key, role.modifiers)
    try applyAccelerator(item["accelerator"], to: entry)
    if !boolValue(item["enabled"], true) { entry.action = nil }
    return entry
  }

  func applyAccelerator(_ value: Any?, to entry: NSMenuItem) throws {
    // An empty accelerator is the same as none.
    guard let value, (value as? String) != "" else { return }
    guard let text = value as? String, let parsed = parseAccelerator(text) else {
      throw MenuError(message: "bad accelerator \(jsonText(value))")
    }
    setKey(entry, parsed.0, parsed.1)
  }

  func build(_ list: [Any], depth: Int, count: inout Int) throws -> [NSMenuItem] {
    if depth > 4 { throw MenuError(message: "menus nest at most 4 deep") }
    var out: [NSMenuItem] = []
    for value in list {
      count += 1
      if count > 256 { throw MenuError(message: "a menu has at most 256 items") }
      guard let item = value as? [String: Any] else { throw MenuError(message: "menu items must be objects") }
      let type = item["type"] as? String ?? "normal"
      if type == "separator" {
        out.append(.separator())
        continue
      }
      let enabled = boolValue(item["enabled"], true)
      if let role = item["role"] {
        guard let name = role as? String else { throw MenuError(message: "role must be a string") }
        out.append(hide(try roleItem(name, item), item))
        continue
      }
      guard let label = item["label"] as? String else { throw MenuError(message: "menu item without a label") }
      if let sub = item["submenu"] {
        guard let children = sub as? [Any] else { throw MenuError(message: "submenu must be an array") }
        let entry = NSMenuItem(title: label, action: nil, keyEquivalent: "")
        let menu = NSMenu(title: label)
        for child in try build(children, depth: depth + 1, count: &count) { menu.addItem(child) }
        entry.submenu = menu
        if !enabled {
          entry.target = self
          entry.action = #selector(chosen(_:))
          entry.representedObject = MenuCommand(id: "", checkbox: false, enabled: false)
        }
        out.append(entry)
        continue
      }
      guard let id = item["id"] as? String, !id.isEmpty, id.utf8.count <= 128 else {
        throw MenuError(message: "menu item \(jsonText(label)) needs an id")
      }
      guard type == "normal" || type == "checkbox" else { throw MenuError(message: "unknown menu item type \(jsonText(type))") }
      let entry = NSMenuItem(title: label, action: #selector(chosen(_:)), keyEquivalent: "")
      entry.target = self
      entry.representedObject = MenuCommand(id: id, checkbox: type == "checkbox", enabled: enabled)
      if type == "checkbox" { entry.state = boolValue(item["checked"], false) ? .on : .off }
      try applyAccelerator(item["accelerator"], to: entry)
      out.append(hide(entry, item))
    }
    hideStraySeparators(out)
    return out
  }

  // Hides separators that would show first, last, or next to each other once
  // hidden items are left out.
  func hideStraySeparators(_ items: [NSMenuItem]) {
    var shownSince = false
    var lastKept: NSMenuItem?
    for entry in items {
      if entry.isSeparatorItem {
        if shownSince {
          shownSince = false
          lastKept = entry
        } else {
          entry.isHidden = true
        }
      } else if !entry.isHidden {
        shownSince = true
      }
    }
    if !shownSince { lastKept?.isHidden = true }
  }

  // A hidden item is not shown, but its key equivalent still works.
  func hide(_ entry: NSMenuItem, _ item: [String: Any]) -> NSMenuItem {
    entry.isHidden = !boolValue(item["visible"], true)
    entry.allowsKeyEquivalentWhenHidden = true
    return entry
  }

  @objc func chosen(_ sender: NSMenuItem) {
    guard let command = sender.representedObject as? MenuCommand, !command.id.isEmpty, command.enabled else { return }
    var params: [String: Any] = ["id": command.id]
    if command.checkbox {
      sender.state = sender.state == .on ? .off : .on
      params["checked"] = sender.state == .on
    }
    // A sheet or panel can be the key window; the main window is then the particle's.
    let focused = [NSApp.keyWindow, NSApp.mainWindow].compactMap { $0 }
    if let entry = focused.lazy.compactMap({ w in self.host.windows.values.first(where: { $0.window === w }) }).first {
      params["windowId"] = entry.id
    }
    host.channel.event("menu.clicked", params)
  }

  func validateMenuItem(_ item: NSMenuItem) -> Bool {
    (item.representedObject as? MenuCommand)?.enabled ?? true
  }

  // MARK: Test hooks (test.appMenu, test.clickAppMenu).

  func describe(_ menu: NSMenu) -> [[String: Any]] {
    menu.update()
    return menu.items.filter { !$0.isHidden }.map { item -> [String: Any] in
      if item.isSeparatorItem { return ["separator": true] }
      var d: [String: Any] = ["label": item.title, "enabled": item.isEnabled, "checked": item.state == .on]
      let key = item.keyEquivalent
      var mask = item.keyEquivalentModifierMask
      if key != key.lowercased() { mask.insert(.shift) }
      let names: [(NSEvent.ModifierFlags, String)] = [(.option, "alt"), (.command, "cmd"), (.control, "ctrl"), (.shift, "shift")]
      d["key"] = namedKeys.filter { $0.value == key && $0.key != "return" && $0.key != "esc" }.first?.key ?? key.lowercased()
      d["modifiers"] = key.isEmpty ? [] : names.filter { mask.contains($0.0) }.map(\.1)
      if let sub = item.submenu { d["submenu"] = describe(sub) }
      return d
    }
  }

  func click(_ path: [Int]) throws {
    var menu = NSApp.mainMenu
    for (i, index) in path.enumerated() {
      guard let current = menu, index >= 0, index < current.numberOfItems else { throw MenuError(message: "no item at \(path)") }
      if i == path.count - 1 {
        current.performActionForItem(at: index)
        return
      }
      menu = current.item(at: index)?.submenu
    }
    throw MenuError(message: "path must not be empty")
  }
}

// MARK: - Startup.

// Standard menus, so the usual key equivalents (copy, paste, quit) work.
@MainActor
func installMenu() {
  let main = NSMenu()
  let appItem = NSMenuItem()
  appItem.submenu = NSMenu()
  appItem.submenu?.addItem(withTitle: "Quit", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
  main.addItem(appItem)
  let editItem = NSMenuItem()
  let edit = NSMenu(title: "Edit")
  edit.addItem(withTitle: "Undo", action: Selector(("undo:")), keyEquivalent: "z")
  edit.addItem(withTitle: "Redo", action: Selector(("redo:")), keyEquivalent: "Z")
  edit.addItem(.separator())
  edit.addItem(withTitle: "Cut", action: #selector(NSText.cut(_:)), keyEquivalent: "x")
  edit.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "c")
  edit.addItem(withTitle: "Paste", action: #selector(NSText.paste(_:)), keyEquivalent: "v")
  edit.addItem(withTitle: "Select All", action: #selector(NSText.selectAll(_:)), keyEquivalent: "a")
  editItem.submenu = edit
  main.addItem(editItem)
  NSApp.mainMenu = main
}

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
  let host: Host
  init(host: Host) { self.host = host }
  // Quitting from the menu closes every window first, as app.quit does.
  // quit() exits once WebKit has saved storage.
  func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
    host.quit()
    return .terminateCancel
  }
}

MainActor.assumeIsolated {
  let settings = Settings.fromArguments(CommandLine.arguments)
  if settings.profile.isEmpty { exit(2) }
  let channel = Channel()
  try? FileManager.default.createDirectory(atPath: settings.profile, withIntermediateDirectories: true)

  let app = NSApplication.shared
  app.setActivationPolicy(.regular)
  let host = Host(settings: settings, channel: channel)
  let delegate = AppDelegate(host: host)
  app.delegate = delegate
  installMenu()
  host.start()
  app.run()
  withExtendedLifetime(delegate) {}
}
