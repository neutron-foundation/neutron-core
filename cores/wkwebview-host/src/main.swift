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
  // arrive on the main thread, in order.
  func start(onMessage: @escaping @Sendable ([String: Any]) -> Void, onClose: @escaping @Sendable () -> Void) {
    Thread.detachNewThread { [self] in
      while let header = readAll(4) {
        let size = header.withUnsafeBytes { UInt32(littleEndian: $0.loadUnaligned(as: UInt32.self)) }
        if size > 16 * 1024 * 1024 { break }
        guard let body = size == 0 ? Data() : readAll(Int(size)),
          let object = try? JSONSerialization.jsonObject(with: body) as? [String: Any]
        else { break }
        let message = UncheckedBox(object)
        DispatchQueue.main.async { onMessage(message.value) }
      }
      DispatchQueue.main.async { onClose() }
    }
  }

  func send(_ message: [String: Any]) {
    guard let body = try? JSONSerialization.data(withJSONObject: message) else { return }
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

struct UncheckedBox<T>: @unchecked Sendable {
  let value: T
  init(_ value: T) { self.value = value }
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
    let (status, data, mime) = load(url)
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
  var windows: [Int: WindowEntry] = [:]
  var nextWindow = 1
  var nextRequest = 1
  var pending: [Int: ([String: Any]) -> Void] = [:]
  var quitting = false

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
    var caps = ["window", "webview", "ipc", "dialog"]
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

  func quit() {
    quitting = true
    for entry in Array(windows.values) { entry.window.close() }
    exit(0)
  }

  func windowClosed(_ id: Int) {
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
    case "window.close", "window.setTitle", "window.focus", "webview.navigate", "webview.executeScript",
      "ipc.send", "dialog.openFile":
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
          "window.__neutronDeliver && window.__neutronDeliver(\(jsonText(message)))", completionHandler: nil)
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
      let text = message.body as? String,
      let request = parseJSON(text) as? [String: Any],
      request["token"] as? String == host.bridgeToken
    else { return replyHandler(nil, "denied") }
    let type = request["type"] as? String
    guard type == "invoke" || type == "send" else { return replyHandler(nil, "bad request") }
    let params: [String: Any] = [
      "windowId": id, "channel": request["channel"] as? String ?? "",
      "payload": request["payload"] ?? NSNull(), "origin": origin ?? "",
    ]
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
  func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
    host.quit()
    return .terminateNow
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
