#include "host.h"

#include <algorithm>
#include <cctype>
#include <cstdio>
#include <cstdlib>
#include <filesystem>
#include <map>
#include <memory>
#include <random>
#include <set>

#include "channel.h"
#include "include/cef_browser.h"
#include "include/cef_command_line.h"
#include "include/cef_menu_model.h"
#include "include/cef_menu_model_delegate.h"
#include "include/cef_task.h"
#include "include/cef_parser.h"
#include "include/cef_scheme.h"
#include "include/cef_stream.h"
#include "include/views/cef_browser_view.h"
#include "include/views/cef_browser_view_delegate.h"
#include "include/views/cef_box_layout.h"
#include "include/views/cef_menu_button.h"
#include "include/views/cef_menu_button_delegate.h"
#include "include/views/cef_panel.h"
#include "include/views/cef_window.h"
#include "include/wrapper/cef_closure_task.h"
#include "include/wrapper/cef_helpers.h"
#include "include/base/cef_callback.h"
#include "include/wrapper/cef_stream_resource_handler.h"

namespace neutron {
namespace {

constexpr char kParticleOrigin[] = "particle://app";
constexpr int kProtocolVersion = 1;
// Bridge requests must fit in one protocol frame with room for the envelope.
constexpr size_t kMaxBridgeRequest = 8u * 1024 * 1024;
// serde_json, on the controller side, refuses JSON nested deeper than 128.
constexpr int kMaxDepth = 64;
// Room for the frame's envelope under the protocol's 16 MB limit.
constexpr size_t kMaxBridgeFrame = 16u * 1024 * 1024 - 4096;

int Depth(CefRefPtr<CefValue> v, int limit) {
  if (limit < 0)
    return 0;
  int best = 0;
  if (v->GetType() == VTYPE_DICTIONARY) {
    CefRefPtr<CefDictionaryValue> d = v->GetDictionary();
    CefDictionaryValue::KeyList keys;
    d->GetKeys(keys);
    for (const CefString& k : keys)
      best = std::max(best, Depth(d->GetValue(k), limit - 1));
    return best + 1;
  }
  if (v->GetType() == VTYPE_LIST) {
    CefRefPtr<CefListValue> l = v->GetList();
    for (size_t i = 0; i < l->GetSize(); ++i)
      best = std::max(best, Depth(l->GetValue(i), limit - 1));
    return best + 1;
  }
  return 0;
}

// ---------------------------------------------------------------------------
// Settings shared by every part of the browser process.

Settings g_settings;
// --neutron-test-hooks: accept test.evaluate. Test-only; see docs/protocol.md.
bool g_test_hooks = false;

// Every value of a repeatable switch. CefCommandLine::GetSwitches keeps only
// the last one, so read argv directly.
std::vector<std::string> SwitchValues(CefRefPtr<CefCommandLine> command_line,
                                      const std::string& name) {
  std::vector<CefString> argv;
  command_line->GetArgv(argv);
  std::vector<std::string> out;
  const std::string prefix = "--" + name + "=";
  for (const CefString& arg : argv) {
    std::string s = arg.ToString();
    if (s.rfind(prefix, 0) == 0)
      out.push_back(s.substr(prefix.size()));
  }
  return out;
}

std::string JSONString(const std::string& s) {
  CefRefPtr<CefValue> value = CefValue::Create();
  value->SetString(s);
  return ToJSON(value);
}

// ---------------------------------------------------------------------------
// particle://app serves the particle's content directory.

CefRefPtr<CefResourceHandler> NotFound() {
  const char body[] = "Not found";
  CefRefPtr<CefStreamReader> reader =
      CefStreamReader::CreateForData(const_cast<char*>(body), sizeof(body) - 1);
  return new CefStreamResourceHandler(404, "Not Found", "text/plain", {}, reader);
}

class ContentSchemeFactory : public CefSchemeHandlerFactory {
 public:
  explicit ContentSchemeFactory(std::filesystem::path root) : root_(std::move(root)) {}

  CefRefPtr<CefResourceHandler> Create(CefRefPtr<CefBrowser>,
                                       CefRefPtr<CefFrame>,
                                       const CefString&,
                                       CefRefPtr<CefRequest> request) override {
    namespace fs = std::filesystem;
    CefURLParts parts;
    if (!CefParseURL(request->GetURL(), parts))
      return NotFound();
    std::string path = CefURIDecode(CefString(&parts.path), true,
                                    static_cast<cef_uri_unescape_rule_t>(
                                        UU_SPACES | UU_URL_SPECIAL_CHARS_EXCEPT_PATH_SEPARATORS))
                           .ToString();
    if (path.empty() || path == "/")
      path = "/index.html";
    if (path.find('\0') != std::string::npos)
      return NotFound();

    // Resolve symlinks, then require the result to stay inside the root.
    std::error_code ec;
    fs::path file = fs::canonical(root_ / fs::u8path(path.substr(1)), ec);
    if (ec || !fs::is_regular_file(file, ec))
      return NotFound();
    fs::path rel = file.lexically_relative(root_);
    if (rel.empty() || *rel.begin() == "..")
      return NotFound();

    std::string ext = file.extension().string();
    std::string mime =
        ext.size() > 1 ? CefGetMimeType(ext.substr(1)).ToString() : std::string();
    if (mime.empty())
      mime = "application/octet-stream";
    CefRefPtr<CefStreamReader> reader = CefStreamReader::CreateForFile(file.string());
    if (!reader)
      return NotFound();
    return new CefStreamResourceHandler(mime, reader);
  }

 private:
  std::filesystem::path root_;
  IMPLEMENT_REFCOUNTING(ContentSchemeFactory);
};

// ---------------------------------------------------------------------------
// Windows, browsers, and the page bridge. Everything below runs on the UI
// thread.

class Client;
CefRefPtr<Client> g_client;
CefRefPtr<CefMessageRouterBrowserSide> g_router;
// Carries test.evaluate results, only with --neutron-test-hooks.
CefRefPtr<CefMessageRouterBrowserSide> g_test_router;

struct WindowEntry {
  CefRefPtr<CefBrowserView> view;
  CefRefPtr<CefWindow> window;  // set once the window exists
  CefRefPtr<CefPanel> menu_bar;  // the application menu, above the page
};
std::map<int, WindowEntry> g_windows;
int g_next_window = 1;
int g_open_browsers = 0;
bool g_quitting = false;

CefRefPtr<CefBrowser> BrowserFor(int window_id) {
  auto it = g_windows.find(window_id);
  return it == g_windows.end() ? nullptr : it->second.view->GetBrowser();
}

int WindowIdFor(CefRefPtr<CefBrowser> browser) {
  for (auto& [id, entry] : g_windows) {
    CefRefPtr<CefBrowser> b = entry.view->GetBrowser();
    if (b && b->IsSame(browser))
      return id;
  }
  return 0;
}

void QuitIfDone() {
  if (g_quitting && g_open_browsers == 0)
    CefQuitMessageLoop();
}

void Quit() {
  g_quitting = true;
  // Force-close: a page's beforeunload handler must not keep the engine
  // running after its controller is gone.
  for (auto& [id, entry] : g_windows)
    if (CefRefPtr<CefBrowser> browser = entry.view->GetBrowser())
      browser->GetHost()->CloseBrowser(true);
  QuitIfDone();
}

// Persistent bridge subscriptions, which carry ipc.send to pages.
struct Subscription {
  int browser_id;
  CefRefPtr<CefMessageRouterBrowserSide::Callback> callback;
};
std::map<int64_t, Subscription> g_subscriptions;

// test.evaluate requests waiting for their page result, by nonce.
std::map<std::string, int> g_evaluations;

// Runs a test.evaluate script in the main frame; the page reports the result
// through neutronTestQuery, which only main frames get with test hooks.
constexpr char kEvaluateScript[] = R"JS((function (nonce, script) {
  const report = (msg) => window.neutronTestQuery({
    request: JSON.stringify(Object.assign({ type: 'test.result', nonce }, msg)),
    persistent: false, onSuccess: () => {}, onFailure: () => {},
  });
  Promise.resolve().then(() => (0, eval)(script)).then(
    (v) => report({ value: v === undefined ? null : v }),
    (e) => report({ error: String((e && e.stack) || e) }));
})(%NONCE%, %SCRIPT%);)JS";

// Answers a pending test.evaluate from a test.result query. Returns false for
// any other query.
bool HandleTestResult(CefRefPtr<CefFrame> frame, const CefString& request) {
  if (!g_test_hooks || !frame->IsMain())
    return false;
  CefRefPtr<CefValue> parsed = CefParseJSON(request, JSON_PARSER_RFC);
  if (!parsed || parsed->GetType() != VTYPE_DICTIONARY)
    return false;
  Dict message = parsed->GetDictionary();
  if (message->GetString("type").ToString() != "test.result")
    return false;
  auto it = g_evaluations.find(message->GetString("nonce").ToString());
  if (it == g_evaluations.end())
    return false;
  int id = it->second;
  g_evaluations.erase(it);
  if (message->HasKey("error")) {
    Channel::Get()->Fail(id, "internal", message->GetString("error").ToString());
  } else {
    Dict result = NewDict();
    result->SetValue("value", message->GetValue("value"));
    Channel::Get()->Respond(id, result);
  }
  return true;
}

class BridgeHandler : public CefMessageRouterBrowserSide::Handler {
 public:
  bool OnQuery(CefRefPtr<CefBrowser> browser,
               CefRefPtr<CefFrame> frame,
               int64_t query_id,
               const CefString& request,
               bool persistent,
               CefRefPtr<Callback> callback) override {
    // The origin check is the security boundary: the query function exists
    // only in frames whose URL is allowed, but a page can navigate a frame
    // after it got the function, so check again here. Every ancestor must be
    // allowed too, so a foreign page cannot frame
    // particle://app and drive the bridge through it.
    std::string url = frame->GetURL().ToString();
    for (CefRefPtr<CefFrame> f = frame; f; f = f->GetParent()) {
      if (!g_settings.AllowsBridge(f->GetURL().ToString())) {
        callback->Failure(403, "denied");
        return true;
      }
    }
    if (request.length() > kMaxBridgeRequest) {
      callback->Failure(413, "request too large");
      return true;
    }
    CefRefPtr<CefValue> parsed = CefParseJSON(request, JSON_PARSER_RFC);
    if (!parsed || parsed->GetType() != VTYPE_DICTIONARY || Depth(parsed, kMaxDepth) > kMaxDepth) {
      callback->Failure(400, "bad request");
      return true;
    }
    Dict message = parsed->GetDictionary();
    std::string type = message->GetString("type").ToString();
    int window_id = WindowIdFor(browser);

    if (type == "subscribe" && persistent) {
      g_subscriptions[query_id] = {browser->GetIdentifier(), callback};
      return true;
    }
    if (type != "invoke" && type != "send") {
      callback->Failure(400, "bad request");
      return true;
    }
    Dict params = NewDict();
    params->SetInt("windowId", window_id);
    params->SetString("channel", message->GetString("channel"));
    params->SetValue("payload", message->HasKey("payload") ? message->GetValue("payload")
                                                          : CefValue::Create());
    params->SetString("origin", OriginOf(url));
    // The request cap counts UTF-16 units, and serializing escapes some
    // characters (such as U+2028) to six bytes, so the frame can still be
    // over the protocol's limit; the channel would drop it, leaving an
    // invoke unanswered.
    CefRefPtr<CefValue> sized = CefValue::Create();
    sized->SetDictionary(params);
    if (ToJSON(sized).size() > kMaxBridgeFrame) {
      callback->Failure(413, "request too large");
      return true;
    }

    if (type == "send") {
      Channel::Get()->Event("ipc.message", params);
      callback->Success("");
      return true;
    }
    Channel::Get()->Request("ipc.invoke", params, [callback](Dict response) {
      if (response->GetType("result") == VTYPE_DICTIONARY) {
        Dict result = response->GetDictionary("result");
        callback->Success(ToJSON(result->HasKey("value") ? result->GetValue("value")
                                                         : CefValue::Create()));
      } else {
        Dict error = response->GetType("error") == VTYPE_DICTIONARY
                         ? response->GetDictionary("error")
                         : NewDict();
        std::string text = error->GetString("message").ToString();
        callback->Failure(500, text.empty() ? "invoke failed" : text);
      }
    });
    return true;
  }

  void OnQueryCanceled(CefRefPtr<CefBrowser>, CefRefPtr<CefFrame>, int64_t query_id) override {
    g_subscriptions.erase(query_id);
  }
};
BridgeHandler g_bridge_handler;

// Answers test.evaluate results from main frames and refuses anything else.
class TestHandler : public CefMessageRouterBrowserSide::Handler {
 public:
  bool OnQuery(CefRefPtr<CefBrowser>,
               CefRefPtr<CefFrame> frame,
               int64_t,
               const CefString& request,
               bool,
               CefRefPtr<Callback> callback) override {
    if (HandleTestResult(frame, request))
      callback->Success("");
    else
      callback->Failure(403, "denied");
    return true;
  }
};
TestHandler g_test_handler;

class Client : public CefClient,
               public CefJSDialogHandler,
               public CefLifeSpanHandler,
               public CefLoadHandler,
               public CefRequestHandler {
 public:
  CefRefPtr<CefJSDialogHandler> GetJSDialogHandler() override { return this; }
  CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }

  // CefJSDialogHandler. Once the host is quitting, a page's beforeunload
  // handler must not keep the engine alive; leave without asking.
  bool OnBeforeUnloadDialog(CefRefPtr<CefBrowser>,
                            const CefString&,
                            bool,
                            CefRefPtr<CefJSDialogCallback> callback) override {
    if (!g_quitting)
      return false;
    callback->Continue(true, CefString());
    return true;
  }
  CefRefPtr<CefLoadHandler> GetLoadHandler() override { return this; }
  CefRefPtr<CefRequestHandler> GetRequestHandler() override { return this; }

  bool OnProcessMessageReceived(CefRefPtr<CefBrowser> browser,
                                CefRefPtr<CefFrame> frame,
                                CefProcessId source,
                                CefRefPtr<CefProcessMessage> message) override {
    if (g_test_router && g_test_router->OnProcessMessageReceived(browser, frame, source, message))
      return true;
    return g_router->OnProcessMessageReceived(browser, frame, source, message);
  }

  // CefLifeSpanHandler
  bool OnBeforePopup(CefRefPtr<CefBrowser>,
                     CefRefPtr<CefFrame>,
                     int,
                     const CefString&,
                     const CefString&,
                     CefLifeSpanHandler::WindowOpenDisposition,
                     bool,
                     const CefPopupFeatures&,
                     CefWindowInfo&,
                     CefRefPtr<CefClient>&,
                     CefBrowserSettings&,
                     CefRefPtr<CefDictionaryValue>&,
                     bool*) override {
    // Particles open windows through window.create; page popups are blocked.
    return true;
  }
  void OnAfterCreated(CefRefPtr<CefBrowser>) override { ++g_open_browsers; }
  void OnBeforeClose(CefRefPtr<CefBrowser> browser) override {
    g_router->OnBeforeClose(browser);
    if (g_test_router)
      g_test_router->OnBeforeClose(browser);
    for (auto it = g_subscriptions.begin(); it != g_subscriptions.end();)
      it = it->second.browser_id == browser->GetIdentifier() ? g_subscriptions.erase(it)
                                                             : std::next(it);
    --g_open_browsers;
    QuitIfDone();
  }

  // CefLoadHandler
  void OnLoadEnd(CefRefPtr<CefBrowser> browser, CefRefPtr<CefFrame> frame, int) override {
    if (!frame->IsMain())
      return;
    Dict params = NewDict();
    params->SetInt("windowId", WindowIdFor(browser));
    params->SetString("url", frame->GetURL());
    Channel::Get()->Event("webview.loaded", params);
  }

  // CefRequestHandler
  // Subscriptions end when a new document starts loading. Cancelling them
  // in OnBeforeBrowse would also drop them for navigations that never
  // commit, such as 204 responses and downloads.
  void OnLoadStart(CefRefPtr<CefBrowser> browser,
                   CefRefPtr<CefFrame> frame,
                   TransitionType) override {
    g_router->OnBeforeBrowse(browser, frame);
    if (g_test_router)
      g_test_router->OnBeforeBrowse(browser, frame);
  }
  void OnRenderProcessTerminated(CefRefPtr<CefBrowser> browser,
                                 TerminationStatus,
                                 int,
                                 const CefString&) override {
    g_router->OnRenderProcessTerminated(browser);
    if (g_test_router)
      g_test_router->OnRenderProcessTerminated(browser);
  }

 private:
  IMPLEMENT_REFCOUNTING(Client);
};

// The application menu (defined below, after the popup menu).
void AttachMenuBar(int window_id);
bool RunAppCommand(int window_id, int command);
// A window keeps one accelerator per command ID, so an item's extra keys
// (Plus) use the item's command plus multiples of this.
constexpr int kAcceleratorAlias = 100000;

// Alloy style gives a bare web view: no Chrome tabs, shortcuts, or
// browser windows that would bypass the Client and outlive the controller.
class BrowserViewDelegate : public CefBrowserViewDelegate {
 public:
  cef_runtime_style_t GetBrowserRuntimeStyle() override { return CEF_RUNTIME_STYLE_ALLOY; }

 private:
  IMPLEMENT_REFCOUNTING(BrowserViewDelegate);
};

class WindowDelegate : public CefWindowDelegate {
 public:
  cef_runtime_style_t GetWindowRuntimeStyle() override { return CEF_RUNTIME_STYLE_ALLOY; }
  WindowDelegate(int id, CefRefPtr<CefBrowserView> view, std::string title, int w, int h, bool show)
      : id_(id), view_(view), title_(std::move(title)), size_(w, h), show_(show) {}

  void OnWindowCreated(CefRefPtr<CefWindow> window) override {
    g_windows[id_].window = window;
    // The menu bar row (hidden without an application menu), then the page.
    CefBoxLayoutSettings column;
    column.horizontal = false;
    CefRefPtr<CefBoxLayout> layout = window->SetToBoxLayout(column);
    CefRefPtr<CefPanel> bar = CefPanel::CreatePanel(nullptr);
    CefBoxLayoutSettings row;
    row.horizontal = true;
    bar->SetToBoxLayout(row);
    g_windows[id_].menu_bar = bar;
    window->AddChildView(bar);
    window->AddChildView(view_);
    layout->SetFlexForView(view_, 1);
    AttachMenuBar(id_);
    window->SetTitle(title_);
    if (show_) {
      window->CenterWindow(size_);
      window->Show();
      view_->RequestFocus();
    }
  }
  void OnWindowDestroyed(CefRefPtr<CefWindow>) override {
    g_windows.erase(id_);
    view_ = nullptr;
    Dict params = NewDict();
    params->SetInt("windowId", id_);
    Channel::Get()->Event("window.closed", params);
  }
  bool CanClose(CefRefPtr<CefWindow>) override {
    // Quit force-closes browsers; asking again would show beforeunload.
    if (g_quitting)
      return true;
    CefRefPtr<CefBrowser> browser = view_ ? view_->GetBrowser() : nullptr;
    return browser ? browser->GetHost()->TryCloseBrowser() : true;
  }
  CefSize GetPreferredSize(CefRefPtr<CefView>) override { return size_; }
  bool OnAccelerator(CefRefPtr<CefWindow>, int command_id) override {
    return RunAppCommand(id_, command_id % kAcceleratorAlias);
  }
#if defined(__linux__)
  // Desktop files match windows by WM_CLASS on X11 and app_id on Wayland.
  bool GetLinuxWindowProperties(CefRefPtr<CefWindow>, CefLinuxWindowProperties& props) override {
    CefString(&props.wayland_app_id) = g_settings.particle;
    CefString(&props.wm_class_class) = g_settings.particle;
    CefString(&props.wm_class_name) = g_settings.particle;
    return true;
  }
#endif

 private:
  int id_;
  CefRefPtr<CefBrowserView> view_;
  std::string title_;
  CefSize size_;
  bool show_;
  IMPLEMENT_REFCOUNTING(WindowDelegate);
};

// ---------------------------------------------------------------------------
// menu.popup: one popup menu at a time. The request is answered when the
// menu closes, with the chosen item's id or nothing.

struct MenuCommand {
  std::string id;
  bool checkbox = false;
  bool checked = false;
  bool enabled = true;  // the item and every submenu above it
};

class PopupMenu : public CefMenuModelDelegate {
 public:
  explicit PopupMenu(int request_id) : request_id_(request_id) {}

  // Fills |model| from a menu array; false with |error| set on bad input.
  bool Build(CefRefPtr<CefMenuModel> model, CefRefPtr<CefListValue> items, int depth,
             std::string& error, const std::string& path = "", bool parent_enabled = true) {
    if (depth > 4) {
      error = "menus nest at most 4 deep";
      return false;
    }
    for (size_t i = 0; i < items->GetSize(); ++i) {
      if (++count_ > 256) {
        error = "a menu has at most 256 items";
        return false;
      }
      Dict item = items->GetType(i) == VTYPE_DICTIONARY ? items->GetDictionary(i) : nullptr;
      if (!item) {
        error = "menu items must be objects";
        return false;
      }
      std::string type = item->GetType("type") == VTYPE_STRING ? item->GetString("type").ToString() : "normal";
      if (type == "separator") {
        model->AddSeparator();
        continue;
      }
      if (item->GetType("label") != VTYPE_STRING) {
        error = "menu item without a label";
        return false;
      }
      std::string label = item->GetString("label").ToString();
      bool enabled = item->GetType("enabled") != VTYPE_BOOL || item->GetBool("enabled");
      int command = MENU_ID_USER_FIRST + static_cast<int>(commands_.size());
      std::string item_path = path + (path.empty() ? "" : ",") + std::to_string(i);
      if (item->HasKey("submenu")) {
        if (item->GetType("submenu") != VTYPE_LIST) {
          error = "submenu must be an array";
          return false;
        }
        commands_.push_back({});
        CefRefPtr<CefMenuModel> sub = model->AddSubMenu(command, label);
        model->SetEnabled(command, enabled);
        if (!Build(sub, item->GetList("submenu"), depth + 1, error, item_path, parent_enabled && enabled))
          return false;
        continue;
      }
      if (item->GetType("id") != VTYPE_STRING || item->GetString("id").empty()) {
        error = "menu item \"" + label + "\" needs an id";
        return false;
      }
      MenuCommand c{item->GetString("id").ToString()};
      c.enabled = parent_enabled && enabled;
      paths_[item_path] = command;
      if (type == "checkbox") {
        c.checkbox = true;
        c.checked = item->GetType("checked") == VTYPE_BOOL && item->GetBool("checked");
        model->AddCheckItem(command, label);
        model->SetChecked(command, c.checked);
      } else if (type == "normal") {
        model->AddItem(command, label);
      } else {
        error = "unknown menu item type \"" + type + "\"";
        return false;
      }
      model->SetEnabled(command, enabled);
      commands_.push_back(c);
    }
    return true;
  }

  void ExecuteCommand(CefRefPtr<CefMenuModel>, int command, cef_event_flags_t) override {
    size_t i = command - MENU_ID_USER_FIRST;
    if (i >= commands_.size() || commands_[i].id.empty())
      return;
    Dict result = NewDict();
    result->SetString("id", commands_[i].id);
    if (commands_[i].checkbox)
      result->SetBool("checked", !commands_[i].checked);
    Finish(result);
  }

  void MenuClosed(CefRefPtr<CefMenuModel>) override {
    // ExecuteCommand may arrive just after MenuClosed; answer "dismissed"
    // only if it has not come by then.
    CefRefPtr<PopupMenu> self = this;
    CefPostDelayedTask(TID_UI, CefCreateClosureTask(base::BindOnce([](CefRefPtr<PopupMenu> m) { m->Finish(NewDict()); }, self)), 100);
  }

  // test.choosePopup: chooses the item at |path| as a click would; false when
  // there is none. A disabled item chooses nothing.
  bool Choose(const std::string& path) {
    auto it = paths_.find(path);
    if (it == paths_.end())
      return false;
    if (commands_[it->second - MENU_ID_USER_FIRST].enabled)
      ExecuteCommand(nullptr, it->second, EVENTFLAG_NONE);
    return true;
  }

  int window_id = 0;

  // Answers the request once.
  void Finish(Dict result) {
    if (done_)
      return;
    done_ = true;
    Channel::Get()->Respond(request_id_, result);
    ReleaseGlobal();
  }

 private:
  int request_id_;
  bool done_ = false;
  int count_ = 0;
  std::vector<MenuCommand> commands_;  // index = command - MENU_ID_USER_FIRST
  std::map<std::string, int> paths_;   // "i,j,..." in the request's items -> command
  void ReleaseGlobal();
  IMPLEMENT_REFCOUNTING(PopupMenu);
};

CefRefPtr<PopupMenu> g_popup;

void PopupMenu::ReleaseGlobal() {
  if (g_popup.get() == this)
    g_popup = nullptr;
}

// ---------------------------------------------------------------------------
// menu.setApplicationMenu: a menu bar of buttons at the top of every window,
// one per top-level submenu, and window accelerators for the items' keys.
// The menu is host-wide; each window shows it and reports clicks as its own.

struct Accel {
  int key_code = 0;
  bool shift = false, ctrl = false, alt = false;
  std::string key;  // the protocol's lowercase name, for test.appMenu
};

struct AppItem {
  enum Kind { kSeparator, kNormal, kCheckbox, kSubmenu, kRole } kind = kNormal;
  std::string label, id, role;
  bool enabled = true, checked = false;
  bool visible = true;  // false: not shown, but its accelerator still works
  bool has_accel = false;
  bool bind = true;  // whether the accelerator is a window key, not only shown
  Accel accel;
  std::vector<AppItem> items;
  int command = 0;
};

std::vector<AppItem> g_app_menu;
std::vector<AppItem*> g_app_commands;  // command - MENU_ID_USER_FIRST -> item

// Fills |out| from an accelerator such as "CmdOrCtrl+Shift+N" (see
// docs/protocol.md). False when it is malformed. Cmd and Super have no key
// here; |out_has_key| is false for them.
bool ParseAccelerator(std::string text, Accel& out, bool& out_has_key) {
  std::vector<std::string> parts;
  // "Ctrl++" and a bare "+" end in the + key.
  bool plus_key = text == "+" || (text.size() >= 2 && text.compare(text.size() - 2, 2, "++") == 0);
  if (plus_key)
    text.resize(text.size() - (text == "+" ? 1 : 2));
  size_t start = 0;
  if (!text.empty()) {
    for (;;) {
      size_t at = text.find('+', start);
      parts.push_back(text.substr(start, at == std::string::npos ? std::string::npos : at - start));
      if (at == std::string::npos)
        break;
      start = at + 1;
    }
  }
  if (plus_key)
    parts.push_back("+");
  if (parts.empty() || parts.back().empty())
    return false;
  auto lower = [](std::string v) {
    for (char& c : v)
      c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return v;
  };
  out_has_key = true;
  for (size_t i = 0; i + 1 < parts.size(); ++i) {
    std::string m = lower(parts[i]);
    if (m == "cmdorctrl" || m == "commandorcontrol" || m == "ctrl" || m == "control")
      out.ctrl = true;
    else if (m == "alt" || m == "option")
      out.alt = true;
    else if (m == "shift")
      out.shift = true;
    else if (m == "cmd" || m == "command" || m == "super" || m == "meta")
      out_has_key = false;
    else
      return false;
  }
  std::string key = lower(parts.back());
  static const std::map<std::string, int> named = {
      {"enter", 0x0D}, {"return", 0x0D}, {"tab", 0x09}, {"space", 0x20}, {"backspace", 0x08},
      {"delete", 0x2E}, {"escape", 0x1B}, {"esc", 0x1B}, {"up", 0x26}, {"down", 0x28},
      {"left", 0x25}, {"right", 0x27}, {"home", 0x24}, {"end", 0x23}, {"pageup", 0x21},
      {"pagedown", 0x22}, {"plus", 0xBB}, {"+", 0xBB}};
  static const std::map<std::string, std::string> aliases = {{"return", "enter"}, {"esc", "escape"}, {"+", "plus"}};
  if (auto it = named.find(key); it != named.end()) {
    out.key_code = it->second;
    out.key = aliases.count(key) ? aliases.at(key) : key;
    return true;
  }
  if (key.size() >= 2 && key.size() <= 3 && key[0] == 'f' &&
      key.find_first_not_of("0123456789", 1) == std::string::npos) {
    int n = std::stoi(key.substr(1));
    if (n < 1 || n > 24)
      return false;
    out.key_code = 0x70 + n - 1;
    out.key = key;
    return true;
  }
  if (key.size() != 1)
    return false;
  char c = key[0];
  static const std::map<char, int> punctuation = {
      {'=', 0xBB}, {'-', 0xBD}, {',', 0xBC}, {'.', 0xBE}, {'/', 0xBF}, {';', 0xBA},
      {'\'', 0xDE}, {'[', 0xDB}, {']', 0xDD}, {'\\', 0xDC}, {'`', 0xC0}};
  if (c >= 'a' && c <= 'z')
    out.key_code = 'A' + (c - 'a');
  else if (c >= '0' && c <= '9')
    out.key_code = c;
  else if (punctuation.count(c))
    out.key_code = punctuation.at(c);
  else
    return false;
  out.key = key;
  return true;
}

// Roles this host carries out. about, hide, hideOthers, and unhide are
// macOS-only and leave their item out. Edit roles show their usual keys,
// which the page already handles; the others bind them.
struct RoleDef {
  const char* label;
  const char* accelerator;
  bool bind;
};
const std::map<std::string, RoleDef>& Roles() {
#if defined(_WIN32)
  static const std::map<std::string, RoleDef> roles = {
      {"quit", {"Exit", "", true}},
      {"redo", {"Redo", "Ctrl+Y", false}},
#else
  static const std::map<std::string, RoleDef> roles = {
      {"quit", {"Quit", "Ctrl+Q", true}},
      {"redo", {"Redo", "Ctrl+Shift+Z", false}},
#endif
      {"about", {nullptr, "", false}},
      {"hide", {nullptr, "", false}},
      {"hideOthers", {nullptr, "", false}},
      {"unhide", {nullptr, "", false}},
      {"undo", {"Undo", "Ctrl+Z", false}},
      {"cut", {"Cut", "Ctrl+X", false}},
      {"copy", {"Copy", "Ctrl+C", false}},
      {"paste", {"Paste", "Ctrl+V", false}},
      {"pasteAndMatchStyle", {"Paste and Match Style", "Ctrl+Shift+V", false}},
      {"delete", {"Delete", "", false}},
      {"selectAll", {"Select All", "Ctrl+A", false}},
      {"minimize", {"Minimize", "Ctrl+M", true}},
      {"zoom", {"Zoom", "", true}},
      {"close", {"Close Window", "Ctrl+W", true}},
      {"front", {"Bring All to Front", "", true}},
      {"togglefullscreen", {"Toggle Full Screen", "F11", true}},
  };
  return roles;
}

bool SetAccel(AppItem& item, const std::string& text, std::string& error) {
  Accel accel;
  bool has_key = true;
  if (!ParseAccelerator(text, accel, has_key)) {
    error = "bad accelerator \"" + text + "\"";
    return false;
  }
  item.accel = accel;
  item.has_accel = has_key;
  return true;
}

// Drops separators that would show first, last, or next to each other once
// hidden items are left out. Hidden items stay, for their accelerators.
void TidySeparators(std::vector<AppItem>& items) {
  std::vector<AppItem> out;
  bool shown_since = false;  // a shown item since the start or the last kept separator
  for (AppItem& item : items) {
    if (item.kind == AppItem::kSeparator) {
      if (!shown_since)
        continue;
      shown_since = false;
    } else if (item.visible) {
      shown_since = true;
    }
    out.push_back(std::move(item));
  }
  // A kept separator with nothing shown after it would end the menu.
  if (!shown_since)
    for (size_t i = out.size(); i-- > 0;)
      if (out[i].kind == AppItem::kSeparator) {
        out.erase(out.begin() + static_cast<std::ptrdiff_t>(i));
        break;
      }
  items = std::move(out);
}

bool ParseAppItems(CefRefPtr<CefListValue> list, int depth, int& count, std::vector<AppItem>& out,
                   std::string& error) {
  if (depth > 4) {
    error = "menus nest at most 4 deep";
    return false;
  }
  for (size_t i = 0; i < list->GetSize(); ++i) {
    if (++count > 256) {
      error = "a menu has at most 256 items";
      return false;
    }
    Dict d = list->GetType(i) == VTYPE_DICTIONARY ? list->GetDictionary(i) : nullptr;
    if (!d) {
      error = "menu items must be objects";
      return false;
    }
    std::string type = d->GetType("type") == VTYPE_STRING ? d->GetString("type").ToString() : "normal";
    AppItem item;
    if (type == "separator") {
      item.kind = AppItem::kSeparator;
      out.push_back(std::move(item));
      continue;
    }
    item.enabled = d->GetType("enabled") != VTYPE_BOOL || d->GetBool("enabled");
    item.visible = d->GetType("visible") != VTYPE_BOOL || d->GetBool("visible");
    bool has_label = d->GetType("label") == VTYPE_STRING;
    if (has_label)
      item.label = d->GetString("label").ToString();
    std::string accel_text;
    if (d->HasKey("accelerator")) {
      if (d->GetType("accelerator") != VTYPE_STRING) {
        error = "bad accelerator";
        return false;
      }
      accel_text = d->GetString("accelerator").ToString();
    }
    if (d->HasKey("role")) {
      std::string role = d->GetType("role") == VTYPE_STRING ? d->GetString("role").ToString() : "";
      auto it = Roles().find(role);
      if (it == Roles().end()) {
        error = "unknown menu role \"" + role + "\"";
        return false;
      }
      item.kind = AppItem::kRole;
      item.role = role;
      if (!has_label && it->second.label)
        item.label = it->second.label;
      item.bind = it->second.bind;
      if (!accel_text.empty()) {
        item.bind = true;
        if (!SetAccel(item, accel_text, error))
          return false;
      } else if (*it->second.accelerator && !SetAccel(item, it->second.accelerator, error)) {
        return false;
      }
      if (it->second.label)  // macOS-only roles are left out
        out.push_back(std::move(item));
      continue;
    }
    if (!has_label) {
      error = "menu item without a label";
      return false;
    }
    if (d->HasKey("submenu")) {
      if (d->GetType("submenu") != VTYPE_LIST) {
        error = "submenu must be an array";
        return false;
      }
      item.kind = AppItem::kSubmenu;
      item.visible = true;  // visible applies to items, not submenus
      if (!ParseAppItems(d->GetList("submenu"), depth + 1, count, item.items, error))
        return false;
      out.push_back(std::move(item));
      continue;
    }
    if (d->GetType("id") != VTYPE_STRING || d->GetString("id").empty() ||
        d->GetString("id").ToString().size() > 128) {
      error = "menu item \"" + item.label + "\" needs an id";
      return false;
    }
    item.id = d->GetString("id").ToString();
    if (type == "checkbox") {
      item.kind = AppItem::kCheckbox;
      item.checked = d->GetType("checked") == VTYPE_BOOL && d->GetBool("checked");
    } else if (type != "normal") {
      error = "unknown menu item type \"" + type + "\"";
      return false;
    }
    if (!accel_text.empty() && !SetAccel(item, accel_text, error))
      return false;
    out.push_back(std::move(item));
  }
  TidySeparators(out);
  return true;
}

void NumberCommands(std::vector<AppItem>& items) {
  for (AppItem& item : items) {
    if (item.kind == AppItem::kSeparator)
      continue;
    item.command = MENU_ID_USER_FIRST + static_cast<int>(g_app_commands.size());
    g_app_commands.push_back(&item);
    NumberCommands(item.items);
  }
}

// The window an accelerator or a test click belongs to when none is known:
// the active one, if it is this host's.
int ActiveWindowId() {
  for (auto& [id, entry] : g_windows)
    if (entry.window && entry.window->IsActive())
      return id;
  return 0;
}

void RunRole(int window_id, const std::string& role) {
  if (role == "quit") {
    Quit();
    return;
  }
  if (role == "front") {
    for (auto& [id, entry] : g_windows)
      if (entry.window)
        entry.window->Show();
    return;
  }
  auto it = g_windows.find(window_id ? window_id : ActiveWindowId());
  if (it == g_windows.end() || !it->second.window)
    return;
  CefRefPtr<CefWindow> window = it->second.window;
  CefRefPtr<CefBrowser> browser = it->second.view->GetBrowser();
  CefRefPtr<CefFrame> frame = browser ? browser->GetFocusedFrame() : nullptr;
  if (role == "minimize")
    window->Minimize();
  else if (role == "zoom")
    window->IsMaximized() ? window->Restore() : window->Maximize();
  else if (role == "close")
    window->Close();
  else if (role == "togglefullscreen")
    window->SetFullscreen(!window->IsFullscreen());
  else if (!frame)
    return;
  else if (role == "undo")
    frame->Undo();
  else if (role == "redo")
    frame->Redo();
  else if (role == "cut")
    frame->Cut();
  else if (role == "copy")
    frame->Copy();
  else if (role == "paste")
    frame->Paste();
  else if (role == "pasteAndMatchStyle")
    frame->PasteAndMatchStyle();
  else if (role == "delete")
    frame->Delete();
  else if (role == "selectAll")
    frame->SelectAll();
}

bool RunAppCommand(int window_id, int command) {
  size_t i = static_cast<size_t>(command - MENU_ID_USER_FIRST);
  if (command < MENU_ID_USER_FIRST || i >= g_app_commands.size())
    return false;
  AppItem* item = g_app_commands[i];
  if (!item->enabled || item->kind == AppItem::kSubmenu || item->kind == AppItem::kSeparator)
    return true;
  if (item->kind == AppItem::kRole) {
    RunRole(window_id, item->role);
    return true;
  }
  Dict params = NewDict();
  params->SetString("id", item->id);
  if (item->kind == AppItem::kCheckbox) {
    item->checked = !item->checked;
    params->SetBool("checked", item->checked);
  }
  if (!window_id)
    window_id = ActiveWindowId();
  if (window_id)
    params->SetInt("windowId", window_id);
  Channel::Get()->Event("menu.clicked", params);
  return true;
}

// Counts application menus; a dropdown opened before the menu was replaced
// numbers its items for the old one and chooses nothing.
int g_app_generation = 0;

class AppMenuDelegate : public CefMenuModelDelegate {
 public:
  explicit AppMenuDelegate(int window_id) : window_id_(window_id), generation_(g_app_generation) {}
  void ExecuteCommand(CefRefPtr<CefMenuModel>, int command, cef_event_flags_t) override {
    if (generation_ == g_app_generation)
      RunAppCommand(window_id_, command);
  }

 private:
  int window_id_;
  int generation_;
  IMPLEMENT_REFCOUNTING(AppMenuDelegate);
};

void FillModel(CefRefPtr<CefMenuModel> model, const std::vector<AppItem>& items) {
  for (const AppItem& item : items) {
    if (!item.visible)
      continue;
    switch (item.kind) {
      case AppItem::kSeparator:
        model->AddSeparator();
        continue;
      case AppItem::kSubmenu:
        FillModel(model->AddSubMenu(item.command, item.label), item.items);
        break;
      case AppItem::kCheckbox:
        model->AddCheckItem(item.command, item.label);
        model->SetChecked(item.command, item.checked);
        break;
      default:
        model->AddItem(item.command, item.label);
    }
    model->SetEnabled(item.command, item.enabled);
    if (item.has_accel)
      model->SetAccelerator(item.command, item.accel.key_code, item.accel.shift, item.accel.ctrl,
                            item.accel.alt);
  }
}

// One top-level submenu's button: opens the submenu below itself.
class MenuBarButton : public CefMenuButtonDelegate {
 public:
  MenuBarButton(int window_id, size_t index) : window_id_(window_id), index_(index) {}
  void OnMenuButtonPressed(CefRefPtr<CefMenuButton> button, const CefPoint&,
                           CefRefPtr<CefMenuButtonPressedLock>) override {
    if (index_ >= g_app_menu.size())
      return;
    CefRefPtr<CefMenuModel> model = CefMenuModel::CreateMenuModel(new AppMenuDelegate(window_id_));
    FillModel(model, g_app_menu[index_].items);
    CefPoint below(0, button->GetBounds().height);
    button->ConvertPointToScreen(below);
    button->ShowMenu(model, below, CEF_MENU_ANCHOR_TOPLEFT);
  }
  void OnButtonPressed(CefRefPtr<CefButton>) override {}

 private:
  int window_id_;
  size_t index_;
  IMPLEMENT_REFCOUNTING(MenuBarButton);
};

void BindAccelerators(CefRefPtr<CefWindow> window, const std::vector<AppItem>& items) {
  for (const AppItem& item : items) {
    if (item.has_accel && item.bind && item.enabled) {
      window->SetAccelerator(item.command, item.accel.key_code, item.accel.shift, item.accel.ctrl,
                             item.accel.alt, true);
      // Plus is the +/= key with or without Shift, and the keypad +.
      if (item.accel.key == "plus") {
        window->SetAccelerator(item.command + kAcceleratorAlias, 0xBB, !item.accel.shift, item.accel.ctrl,
                               item.accel.alt, true);
        window->SetAccelerator(item.command + 2 * kAcceleratorAlias, 0x6B, item.accel.shift, item.accel.ctrl,
                               item.accel.alt, true);
      }
    }
    if (item.enabled)
      BindAccelerators(window, item.items);
  }
}

// Shows the current application menu in a window, or hides its bar.
void AttachMenuBar(int window_id) {
  WindowEntry& entry = g_windows[window_id];
  if (!entry.window || !entry.menu_bar)
    return;
  entry.menu_bar->RemoveAllChildViews();
  entry.window->RemoveAllAccelerators();
  for (size_t i = 0; i < g_app_menu.size(); ++i) {
    CefRefPtr<CefMenuButton> button =
        CefMenuButton::CreateMenuButton(new MenuBarButton(window_id, i), g_app_menu[i].label);
    button->SetEnabled(g_app_menu[i].enabled);
    button->SetInkDropEnabled(true);
    entry.menu_bar->AddChildView(button);
  }
  BindAccelerators(entry.window, g_app_menu);
  entry.menu_bar->SetVisible(!g_app_menu.empty());
  entry.window->Layout();
}

bool SetApplicationMenu(CefRefPtr<CefListValue> list, std::string& error) {
  std::vector<AppItem> menu;
  int count = 0;
  if (!ParseAppItems(list, 1, count, menu, error))
    return false;
  for (const AppItem& item : menu) {
    if (item.kind != AppItem::kSubmenu) {
      error = "every top-level item of the application menu must be a submenu";
      return false;
    }
  }
  g_app_menu = std::move(menu);
  g_app_commands.clear();
  ++g_app_generation;
  NumberCommands(g_app_menu);
  for (auto& [id, entry] : g_windows)
    AttachMenuBar(id);
  return true;
}

// test.appMenu: the menu as this host shows it.
CefRefPtr<CefListValue> DescribeAppMenu(const std::vector<AppItem>& items) {
  CefRefPtr<CefListValue> list = CefListValue::Create();
  for (const AppItem& item : items) {
    if (!item.visible)
      continue;
    Dict d = NewDict();
    if (item.kind == AppItem::kSeparator) {
      d->SetBool("separator", true);
    } else {
      d->SetString("label", item.label);
      d->SetBool("enabled", item.enabled);
      d->SetBool("checked", item.checked);
      d->SetString("key", item.has_accel ? item.accel.key : "");
      CefRefPtr<CefListValue> mods = CefListValue::Create();
      if (item.has_accel) {
        if (item.accel.alt)
          mods->SetString(mods->GetSize(), "alt");
        if (item.accel.ctrl)
          mods->SetString(mods->GetSize(), "ctrl");
        if (item.accel.shift)
          mods->SetString(mods->GetSize(), "shift");
      }
      d->SetList("modifiers", mods);
      if (item.kind == AppItem::kSubmenu)
        d->SetList("submenu", DescribeAppMenu(item.items));
    }
    list->SetDictionary(list->GetSize(), d);
  }
  return list;
}

class FileDialogCallback : public CefRunFileDialogCallback {
 public:
  explicit FileDialogCallback(int id) : id_(id) {}
  void OnFileDialogDismissed(const std::vector<CefString>& paths) override {
    CefRefPtr<CefListValue> list = CefListValue::Create();
    for (size_t i = 0; i < paths.size(); ++i)
      list->SetString(i, paths[i]);
    Dict result = NewDict();
    result->SetList("paths", list);
    Channel::Get()->Respond(id_, result);
  }

 private:
  int id_;
  IMPLEMENT_REFCOUNTING(FileDialogCallback);
};

// ---------------------------------------------------------------------------
// Controller requests.

void HandleRequest(int id, const std::string& method, Dict p) {
  Channel* ch = Channel::Get();
  auto need_browser = [&](CefRefPtr<CefBrowser>& out) {
    if (p->GetType("windowId") != VTYPE_INT) {
      ch->Fail(id, "bad_params", "windowId is required");
      return false;
    }
    out = BrowserFor(p->GetInt("windowId"));
    if (!out)
      ch->Fail(id, "no_window", "no such window");
    return out != nullptr;
  };
  auto int_or = [&](const char* key, int fallback) {
    return p->GetType(key) == VTYPE_INT ? p->GetInt(key) : fallback;
  };
  auto bool_or = [&](const char* key, bool fallback) {
    return p->GetType(key) == VTYPE_BOOL ? p->GetBool(key) : fallback;
  };

  if (method == "window.create") {
    if (p->GetType("url") != VTYPE_STRING) {
      ch->Fail(id, "bad_params", "url is required");
      return;
    }
    if (g_quitting) {
      ch->Fail(id, "denied", "the host is quitting");
      return;
    }
    int window_id = g_next_window++;
    CefBrowserSettings browser_settings;
    CefRefPtr<CefBrowserView> view = CefBrowserView::CreateBrowserView(
        g_client, p->GetString("url"), browser_settings, nullptr, nullptr,
        new BrowserViewDelegate);
    g_windows[window_id].view = view;
    std::string title = p->GetType("title") == VTYPE_STRING ? p->GetString("title").ToString()
                                                            : g_settings.particle;
    CefWindow::CreateTopLevelWindow(new WindowDelegate(window_id, view, title,
                                                       int_or("width", 800),
                                                       int_or("height", 600),
                                                       bool_or("show", true)));
    Dict result = NewDict();
    result->SetInt("windowId", window_id);
    ch->Respond(id, result);
    return;
  }

  if (method == "app.quit") {
    ch->Respond(id, nullptr);
    Quit();
    return;
  }

  CefRefPtr<CefBrowser> browser;
  if (method == "window.close" || method == "window.setTitle" || method == "window.focus") {
    if (!need_browser(browser))
      return;
    CefRefPtr<CefWindow> window = g_windows[p->GetInt("windowId")].window;
    if (window) {
      if (method == "window.close")
        window->Close();
      else if (method == "window.setTitle")
        window->SetTitle(p->GetString("title"));
      else
        window->Activate();
    }
    ch->Respond(id, nullptr);
  } else if (method == "webview.navigate") {
    if (!need_browser(browser))
      return;
    browser->GetMainFrame()->LoadURL(p->GetString("url"));
    ch->Respond(id, nullptr);
  } else if (method == "webview.executeScript") {
    if (!need_browser(browser))
      return;
    CefRefPtr<CefFrame> frame = browser->GetMainFrame();
    frame->ExecuteJavaScript(p->GetString("script"), frame->GetURL(), 0);
    ch->Respond(id, nullptr);
  } else if (method == "ipc.send") {
    if (!need_browser(browser))
      return;
    Dict message = NewDict();
    message->SetString("channel", p->GetString("channel"));
    message->SetValue("payload",
                      p->HasKey("payload") ? p->GetValue("payload") : CefValue::Create());
    CefRefPtr<CefValue> value = CefValue::Create();
    value->SetDictionary(message);
    std::string json = ToJSON(value);
    // Subscriptions exist only in frames that passed the origin check, but
    // the main frame may have navigated since; check again before delivery.
    if (g_settings.AllowsBridge(browser->GetMainFrame()->GetURL().ToString()))
      for (auto& [query, sub] : g_subscriptions)
        if (sub.browser_id == browser->GetIdentifier())
          sub.callback->Success(json);
    ch->Respond(id, nullptr);
  } else if (method == "dialog.openFile") {
    if (!need_browser(browser))
      return;
    auto mode = bool_or("directory", false) ? FILE_DIALOG_OPEN_FOLDER
                : bool_or("multiple", false) ? FILE_DIALOG_OPEN_MULTIPLE
                                             : FILE_DIALOG_OPEN;
    browser->GetHost()->RunFileDialog(mode, p->GetString("title"), CefString(), {},
                                      new FileDialogCallback(id));
  } else if (method == "menu.popup") {
    if (!need_browser(browser))
      return;
    WindowEntry& entry = g_windows[p->GetInt("windowId")];
    if (!entry.window) {
      ch->Fail(id, "no_window", "the window is not shown yet");
      return;
    }
    if (p->GetType("menu") != VTYPE_LIST) {
      ch->Fail(id, "bad_params", "menu must be an array");
      return;
    }
    CefRefPtr<PopupMenu> popup = new PopupMenu(id);
    CefRefPtr<CefMenuModel> model = CefMenuModel::CreateMenuModel(popup);
    std::string error;
    if (!popup->Build(model, p->GetList("menu"), 1, error)) {
      ch->Fail(id, "bad_params", error);
      return;
    }
    // x and y are in the window's content, in CSS pixels; default top left.
    CefPoint point(int_or("x", 0), int_or("y", 0));
    entry.view->ConvertPointToScreen(point);
    // A newer popup replaces one still open.
    if (g_popup) {
      g_popup->Finish(NewDict());
      entry.window->CancelMenu();
    }
    g_popup = popup;
    popup->window_id = p->GetInt("windowId");
    entry.window->ShowMenu(model, point, CEF_MENU_ANCHOR_TOPLEFT);
  } else if (method == "menu.setApplicationMenu") {
    std::string error;
    if (p->GetType("menu") != VTYPE_LIST) {
      ch->Fail(id, "bad_params", "menu must be an array");
    } else if (!SetApplicationMenu(p->GetList("menu"), error)) {
      ch->Fail(id, "bad_params", error);
    } else {
      ch->Respond(id, nullptr);
    }
  } else if (method == "test.choosePopup" && g_test_hooks) {
    std::string path;
    CefRefPtr<CefListValue> list = p->GetType("path") == VTYPE_LIST ? p->GetList("path") : nullptr;
    for (size_t i = 0; list && i < list->GetSize(); ++i)
      path += (i ? "," : "") + std::to_string(list->GetType(i) == VTYPE_INT ? list->GetInt(i) : -1);
    CefRefPtr<PopupMenu> popup = g_popup;
    if (!popup || !popup->Choose(path)) {
      ch->Fail(id, "bad_params", "no open popup item at that path");
      return;
    }
    // Closes the menu; MenuClosed answers "dismissed" if nothing was chosen.
    WindowEntry& entry = g_windows[popup->window_id];
    if (entry.window)
      entry.window->CancelMenu();
    ch->Respond(id, nullptr);
  } else if (method == "test.appMenu" && g_test_hooks) {
    Dict result = NewDict();
    result->SetList("menu", DescribeAppMenu(g_app_menu));
    ch->Respond(id, result);
  } else if (method == "test.clickAppMenu" && g_test_hooks) {
    const std::vector<AppItem>* items = &g_app_menu;
    AppItem* item = nullptr;
    CefRefPtr<CefListValue> path = p->GetType("path") == VTYPE_LIST ? p->GetList("path") : nullptr;
    for (size_t i = 0; path && i < path->GetSize(); ++i) {
      int index = path->GetType(i) == VTYPE_INT ? path->GetInt(i) : -1;
      if (index < 0 || static_cast<size_t>(index) >= items->size()) {
        item = nullptr;
        break;
      }
      item = const_cast<AppItem*>(&(*items)[index]);
      items = &item->items;
    }
    if (!item) {
      ch->Fail(id, "bad_params", "no item at that path");
      return;
    }
    RunAppCommand(0, item->command);
    ch->Respond(id, nullptr);
  } else if (method == "test.evaluate" && g_test_hooks) {
    if (!need_browser(browser))
      return;
    static std::mt19937_64 random{std::random_device{}()};
    std::string nonce = std::to_string(random());
    g_evaluations[nonce] = id;
    std::string script = kEvaluateScript;
    script.replace(script.find("%NONCE%"), 7, JSONString(nonce));
    script.replace(script.find("%SCRIPT%"), 8, JSONString(p->GetString("script").ToString()));
    CefRefPtr<CefFrame> frame = browser->GetMainFrame();
    frame->ExecuteJavaScript(script, frame->GetURL(), 0);
  } else {
    ch->Fail(id, "unknown_method", method);
  }
}

// The page bridge, evaluated in frames whose origin is allowed. The query
// functions come from CefMessageRouterRendererSide.
constexpr char kBridgeScript[] = R"JS((function (q, id) {
  const listeners = new Map();
  let subscribed = false;
  const norm = (v) => (v === undefined ? null : v);
  const call = (msg) => new Promise((resolve, reject) => q({
    request: JSON.stringify(msg), persistent: false,
    onSuccess: (r) => resolve(r === '' ? undefined : JSON.parse(r)),
    onFailure: (code, message) => reject(new Error(message)),
  }));
  const subscribe = () => {
    if (subscribed) return;
    subscribed = true;
    q({
      request: JSON.stringify({ type: 'subscribe' }), persistent: true,
      onSuccess: (r) => {
        const m = JSON.parse(r);
        for (const l of [...(listeners.get(m.channel) || [])]) {
          try { l(m.payload); } catch (e) { setTimeout(() => { throw e; }); }
        }
      },
      onFailure: () => {},
    });
  };
  const neutron = Object.freeze({
    invoke: (channel, payload) => call({ type: 'invoke', channel: String(channel), payload: norm(payload) }),
    send: (channel, payload) => { call({ type: 'send', channel: String(channel), payload: norm(payload) }).catch(() => {}); },
    on: (channel, listener) => {
      if (typeof listener !== 'function') throw new TypeError('listener must be a function');
      subscribe();
      channel = String(channel);
      if (!listeners.has(channel)) listeners.set(channel, new Set());
      listeners.get(channel).add(listener);
      return () => { listeners.get(channel).delete(listener); };
    },
    particle: Object.freeze({ id }),
  });
  Object.defineProperty(window, 'neutron', { value: neutron, enumerable: true });
})(window.neutronQuery, %ID%);)JS";

}  // namespace

// ---------------------------------------------------------------------------

std::string OriginOf(const std::string& url) {
  CefURLParts parts;
  if (!CefParseURL(url, parts))
    return "";
  std::string scheme = CefString(&parts.scheme).ToString();
  std::string host = CefString(&parts.host).ToString();
  if (scheme.empty() || host.empty())
    return "";
  std::string origin = scheme + "://" + host;
  std::string port = CefString(&parts.port).ToString();
  if (!port.empty())
    origin += ":" + port;
  return origin;
}

bool Settings::AllowsBridge(const std::string& url) const {
  std::string origin = OriginOf(url);
  if (origin.empty())
    return false;
  for (const std::string& allowed : allowed_origins)
    if (origin == allowed)
      return true;
  return false;
}

Settings Settings::FromCommandLine(CefRefPtr<CefCommandLine> command_line) {
  Settings s;
  s.particle = command_line->GetSwitchValue("neutron-particle").ToString();
  s.content = command_line->GetSwitchValue("neutron-content").ToString();
  s.allowed_origins.push_back(kParticleOrigin);
  for (const std::string& origin : SwitchValues(command_line, "neutron-allow-origin")) {
    // Store the normalized origin so "https://a.com/" matches "https://a.com".
    std::string normalized = OriginOf(origin);
    if (!normalized.empty())
      s.allowed_origins.push_back(normalized);
  }
  return s;
}

CefMessageRouterConfig RouterConfig() {
  CefMessageRouterConfig config;
  config.js_query_function = "neutronQuery";
  config.js_cancel_function = "neutronQueryCancel";
  return config;
}

// test.evaluate results, only with --neutron-test-hooks.
CefMessageRouterConfig TestRouterConfig() {
  CefMessageRouterConfig config;
  config.js_query_function = "neutronTestQuery";
  config.js_cancel_function = "neutronTestQueryCancel";
  return config;
}

void App::OnRegisterCustomSchemes(CefRawPtr<CefSchemeRegistrar> registrar) {
  registrar->AddCustomScheme("particle", CEF_SCHEME_OPTION_STANDARD | CEF_SCHEME_OPTION_SECURE |
                                             CEF_SCHEME_OPTION_DISPLAY_ISOLATED |
                                             CEF_SCHEME_OPTION_CORS_ENABLED |
                                             CEF_SCHEME_OPTION_FETCH_ENABLED);
}

void App::OnContextInitialized() {
  CEF_REQUIRE_UI_THREAD();
  if (!g_settings.content.empty()) {
    std::error_code ec;
    std::filesystem::path root =
        std::filesystem::canonical(std::filesystem::u8path(g_settings.content), ec);
    if (!ec)
      CefRegisterSchemeHandlerFactory("particle", "app", new ContentSchemeFactory(root));
  }
  g_client = new Client;
  g_router = CefMessageRouterBrowserSide::Create(RouterConfig());
  g_router->AddHandler(&g_bridge_handler, false);
  if (g_test_hooks) {
    g_test_router = CefMessageRouterBrowserSide::Create(TestRouterConfig());
    g_test_router->AddHandler(&g_test_handler, false);
  }

  Channel::Get()->Start(HandleRequest, [] { Quit(); });

  CefRefPtr<CefListValue> caps = CefListValue::Create();
  const char* names[] = {"window", "webview", "ipc", "dialog", "menu", "app-menu", "devtools"};
  for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); ++i)
    caps->SetString(i, names[i]);
  if (g_test_hooks)
    caps->SetString(caps->GetSize(), "test-hooks");
  Dict hello = NewDict();
  hello->SetInt("protocol", kProtocolVersion);
  hello->SetString("engine", "chromium");
  hello->SetString("engineVersion", NEUTRON_CHROMIUM_VERSION);
  hello->SetList("capabilities", caps);
  Channel::Get()->Event("core.hello", hello);
}

void App::OnBeforeChildProcessLaunch(CefRefPtr<CefCommandLine> command_line) {
  // Renderers need the particle ID and allowed origins to decide which
  // frames get window.neutron.
  command_line->AppendSwitchWithValue("neutron-particle", g_settings.particle);
  if (g_test_hooks)
    command_line->AppendSwitch("neutron-test-hooks");
  for (const std::string& origin : g_settings.allowed_origins)
    if (origin != kParticleOrigin)
      command_line->AppendSwitchWithValue("neutron-allow-origin", origin);
}

void App::OnWebKitInitialized() {
  renderer_settings_ = Settings::FromCommandLine(CefCommandLine::GetGlobalCommandLine());
  renderer_test_hooks_ = CefCommandLine::GetGlobalCommandLine()->HasSwitch("neutron-test-hooks");
  renderer_router_ = CefMessageRouterRendererSide::Create(RouterConfig());
  if (renderer_test_hooks_)
    renderer_test_router_ = CefMessageRouterRendererSide::Create(TestRouterConfig());
}

void App::OnContextCreated(CefRefPtr<CefBrowser> browser,
                           CefRefPtr<CefFrame> frame,
                           CefRefPtr<CefV8Context> context) {
  bool allowed = renderer_settings_.AllowsBridge(frame->GetURL().ToString());
  // A sandboxed document keeps its URL but has an opaque origin; it must not
  // reach the bridge even on an allowed URL.
  CefRefPtr<CefV8Value> origin = context->GetGlobal()->GetValue("origin");
  if (allowed && (!origin || !origin->IsString() || origin->GetStringValue() == "null"))
    allowed = false;
  // Test hooks report results through their own query function in every
  // main frame, which carries nothing but test results, so it gives a
  // sandboxed document on an allowed URL no way to the bridge.
  if (renderer_test_hooks_ && frame->IsMain())
    renderer_test_router_->OnContextCreated(browser, frame, context);
  if (!allowed)
    return;
  renderer_router_->OnContextCreated(browser, frame, context);
  std::string script = kBridgeScript;
  script.replace(script.find("%ID%"), 4, JSONString(renderer_settings_.particle));
  CefRefPtr<CefV8Value> retval;
  CefRefPtr<CefV8Exception> exception;
  context->Enter();
  context->Eval(script, "neutron://bridge.js", 1, retval, exception);
  context->Exit();
}

void App::OnContextReleased(CefRefPtr<CefBrowser> browser,
                            CefRefPtr<CefFrame> frame,
                            CefRefPtr<CefV8Context> context) {
  renderer_router_->OnContextReleased(browser, frame, context);
  if (renderer_test_router_)
    renderer_test_router_->OnContextReleased(browser, frame, context);
}

bool App::OnProcessMessageReceived(CefRefPtr<CefBrowser> browser,
                                   CefRefPtr<CefFrame> frame,
                                   CefProcessId source,
                                   CefRefPtr<CefProcessMessage> message) {
  if (renderer_test_router_ && renderer_test_router_->OnProcessMessageReceived(browser, frame, source, message))
    return true;
  return renderer_router_->OnProcessMessageReceived(browser, frame, source, message);
}

int RunBrowser(const CefMainArgs& main_args,
               CefRefPtr<CefCommandLine> command_line,
               CefSettings& settings,
               CefRefPtr<App> app) {
  std::string profile = command_line->GetSwitchValue("neutron-profile").ToString();
  if (profile.empty())
    return 2;
  g_settings = Settings::FromCommandLine(command_line);
  g_test_hooks = command_line->HasSwitch("neutron-test-hooks");
  Channel::Open();

  CefString(&settings.root_cache_path) = profile;
  CefString(&settings.cache_path) = profile;
  std::string port = command_line->GetSwitchValue("neutron-debug-port").ToString();
  if (!port.empty())
    settings.remote_debugging_port = std::atoi(port.c_str());

  if (!CefInitialize(main_args, settings, app, nullptr))
    return CefGetExitCode();
  CefRunMessageLoop();
  g_router = nullptr;
  g_test_router = nullptr;
  g_client = nullptr;
  CefShutdown();
  return 0;
}

}  // namespace neutron
