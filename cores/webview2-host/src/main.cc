// Neutron's Windows system webview core host, over WebView2 in plain Win32
// windows. See docs/protocol.md for the contract it serves; it behaves like
// the Chromium host in cores/cef-host.

#include <windows.h>
#include <objbase.h>
#include <shellapi.h>
#include <shlwapi.h>
#include <shobjidl.h>
#include <wrl.h>

#include <algorithm>
#include <cctype>
#include <cstdint>
#include <cstdio>
#include <cwctype>
#include <filesystem>
#include <functional>
#include <map>
#include <memory>
#include <random>
#include <string>
#include <thread>
#include <vector>

#include <nlohmann/json.hpp>

#include "WebView2.h"
#include "WebView2EnvironmentOptions.h"
#include "bridge.h"  // kBridgeScript, generated from src/bridge.js

using Microsoft::WRL::Callback;
using Microsoft::WRL::ComPtr;
using Microsoft::WRL::Make;
using json = nlohmann::json;
namespace fs = std::filesystem;

namespace {

constexpr int kProtocolVersion = 1;
constexpr char kParticleOrigin[] = "particle://app";
constexpr uint32_t kMaxFrame = 16u * 1024 * 1024;
constexpr UINT kChannelMessage = WM_APP + 1;  // lParam: std::string* frame body
constexpr UINT kChannelClosed = WM_APP + 2;
constexpr UINT kShowPopup = WM_APP + 3;  // to a particle window: open the pending popup

// ---------------------------------------------------------------------------
// Strings.

std::string Utf8(const std::wstring& w) {
  if (w.empty())
    return {};
  int n = WideCharToMultiByte(CP_UTF8, 0, w.data(), (int)w.size(), nullptr, 0, nullptr, nullptr);
  std::string s(n, '\0');
  WideCharToMultiByte(CP_UTF8, 0, w.data(), (int)w.size(), s.data(), n, nullptr, nullptr);
  return s;
}

std::wstring Wide(const std::string& s) {
  if (s.empty())
    return {};
  int n = MultiByteToWideChar(CP_UTF8, 0, s.data(), (int)s.size(), nullptr, 0);
  std::wstring w(n, L'\0');
  MultiByteToWideChar(CP_UTF8, 0, s.data(), (int)s.size(), w.data(), n);
  return w;
}

// Takes a string the WebView2 API allocated.
std::string TakeString(LPWSTR s) {
  std::string out = s ? Utf8(s) : std::string();
  CoTaskMemFree(s);
  return out;
}

std::string Dump(const json& j) {
  return j.dump(-1, ' ', false, json::error_handler_t::replace);
}

// Typed reads that never throw: page messages are untrusted, and
// nlohmann::json::value throws on a type mismatch.
std::string StringAt(const json& j, const char* key) {
  auto it = j.find(key);
  return it != j.end() && it->is_string() ? it->get<std::string>() : std::string();
}
bool BoolAt(const json& j, const char* key, bool fallback) {
  auto it = j.find(key);
  return it != j.end() && it->is_boolean() ? it->get<bool>() : fallback;
}
json ValueAt(const json& j, const char* key) {
  auto it = j.find(key);
  return it != j.end() ? *it : json();
}

std::string Lower(std::string s) {
  for (char& c : s)
    if (c >= 'A' && c <= 'Z')
      c = c - 'A' + 'a';
  return s;
}

// Origin of a URL as "scheme://host[:port]", or "" when it has none.
std::string OriginOf(const std::string& url) {
  size_t colon = url.find("://");
  if (colon == std::string::npos || colon == 0)
    return "";
  std::string scheme = Lower(url.substr(0, colon));
  size_t start = colon + 3;
  size_t end = url.find_first_of("/?#", start);
  std::string authority = url.substr(start, end == std::string::npos ? std::string::npos : end - start);
  size_t at = authority.rfind('@');
  if (at != std::string::npos)
    authority = authority.substr(at + 1);
  std::string host = authority, port;
  size_t bracket = authority.rfind(']');
  size_t port_colon = authority.rfind(':');
  if (port_colon != std::string::npos && (bracket == std::string::npos || port_colon > bracket)) {
    host = authority.substr(0, port_colon);
    port = authority.substr(port_colon + 1);
  }
  host = Lower(host);
  if (host.empty())
    return "";
  if ((port == "80" && (scheme == "http" || scheme == "ws")) ||
      (port == "443" && (scheme == "https" || scheme == "wss")))
    port.clear();
  return scheme + "://" + host + (port.empty() ? "" : ":" + port);
}

// ---------------------------------------------------------------------------
// Settings, read from --neutron-* switches.

struct Settings {
  std::string particle;
  std::wstring profile;
  fs::path content;  // canonical, or empty
  std::vector<std::string> allowed_origins{kParticleOrigin};
  std::string debug_port;
  bool test_hooks = false;

  bool AllowsBridge(const std::string& url) const {
    std::string origin = OriginOf(url);
    if (origin.empty())
      return false;
    for (const std::string& allowed : allowed_origins)
      if (origin == allowed)
        return true;
    return false;
  }
} g_settings;

void ParseSwitches() {
  int argc = 0;
  LPWSTR* argv = CommandLineToArgvW(GetCommandLineW(), &argc);
  auto value = [](const std::wstring& arg, const wchar_t* name, std::wstring& out) {
    std::wstring prefix = std::wstring(L"--") + name + L"=";
    if (arg.rfind(prefix, 0) != 0)
      return false;
    out = arg.substr(prefix.size());
    return true;
  };
  for (int i = 1; i < argc; ++i) {
    std::wstring arg = argv[i], v;
    if (value(arg, L"neutron-particle", v)) {
      g_settings.particle = Utf8(v);
    } else if (value(arg, L"neutron-profile", v)) {
      g_settings.profile = v;
    } else if (value(arg, L"neutron-content", v)) {
      std::error_code ec;
      fs::path root = fs::canonical(fs::path(v), ec);
      if (!ec)
        g_settings.content = root;
    } else if (value(arg, L"neutron-allow-origin", v)) {
      // Store the normalized origin so "https://a.com/" matches "https://a.com".
      std::string origin = OriginOf(Utf8(v));
      if (!origin.empty())
        g_settings.allowed_origins.push_back(origin);
    } else if (value(arg, L"neutron-debug-port", v)) {
      g_settings.debug_port = Utf8(v);
    } else if (arg == L"--neutron-test-hooks") {
      g_settings.test_hooks = true;
    }
  }
  LocalFree(argv);
}

// ---------------------------------------------------------------------------
// The controller channel: framed JSON over the pipes the controller gave this
// process as its standard handles. Frames are read on a thread and handed to
// the UI thread through a message-only window, in order.

HANDLE g_in = nullptr;
HANDLE g_out = nullptr;
HWND g_channel_hwnd = nullptr;
std::function<void(const json&)> g_on_message;
std::function<void()> g_on_close;

// Moves the protocol pipes off the standard handles so that engine child
// processes, which inherit them, cannot write to them.
void OpenChannel() {
  HANDLE self = GetCurrentProcess();
  HANDLE in = GetStdHandle(STD_INPUT_HANDLE);
  HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
  // Private, non-inheritable copies for the protocol.
  DuplicateHandle(self, in, self, &g_in, 0, FALSE, DUPLICATE_SAME_ACCESS);
  DuplicateHandle(self, out, self, &g_out, 0, FALSE, DUPLICATE_SAME_ACCESS);
  HANDLE nul = CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr,
                           OPEN_EXISTING, 0, nullptr);
  SetStdHandle(STD_INPUT_HANDLE, nul);
  SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE));
  CloseHandle(in);
  CloseHandle(out);
}

bool ReadAll(char* data, DWORD size) {
  while (size > 0) {
    DWORD got = 0;
    if (!ReadFile(g_in, data, size, &got, nullptr) || got == 0)
      return false;
    data += got;
    size -= got;
  }
  return true;
}

LRESULT CALLBACK ChannelWndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  if (msg == kChannelMessage) {
    std::unique_ptr<std::string> body(reinterpret_cast<std::string*>(lp));
    json message = json::parse(*body, nullptr, false);
    if (message.is_object())
      g_on_message(message);
    else
      g_on_close();
    return 0;
  }
  if (msg == kChannelClosed) {
    g_on_close();
    return 0;
  }
  return DefWindowProcW(hwnd, msg, wp, lp);
}

void StartChannel(std::function<void(const json&)> on_message, std::function<void()> on_close) {
  g_on_message = std::move(on_message);
  g_on_close = std::move(on_close);
  WNDCLASSW wc{};
  wc.lpfnWndProc = ChannelWndProc;
  wc.hInstance = GetModuleHandleW(nullptr);
  wc.lpszClassName = L"NeutronChannel";
  RegisterClassW(&wc);
  g_channel_hwnd = CreateWindowW(L"NeutronChannel", L"", 0, 0, 0, 0, 0, HWND_MESSAGE, nullptr,
                                 wc.hInstance, nullptr);
  std::thread([] {
    for (;;) {
      unsigned char header[4];
      if (!ReadAll(reinterpret_cast<char*>(header), 4))
        break;
      uint32_t size = header[0] | (header[1] << 8) | (header[2] << 16) |
                      (static_cast<uint32_t>(header[3]) << 24);
      if (size > kMaxFrame)
        break;
      auto body = std::make_unique<std::string>(size, '\0');
      if (size && !ReadAll(body->data(), size))
        break;
      PostMessageW(g_channel_hwnd, kChannelMessage, 0, reinterpret_cast<LPARAM>(body.release()));
    }
    PostMessageW(g_channel_hwnd, kChannelClosed, 0, 0);
  }).detach();
}

// Called on the UI thread only.
void Send(const json& message) {
  std::string text = Dump(message);
  // A frame over the limit would end the controller's channel; drop it.
  if (text.size() > kMaxFrame) {
    fprintf(stderr, "neutron: dropped a %zu-byte message over the frame limit\n", text.size());
    return;
  }
  uint32_t size = static_cast<uint32_t>(text.size());
  char header[4] = {static_cast<char>(size & 0xff), static_cast<char>((size >> 8) & 0xff),
                    static_cast<char>((size >> 16) & 0xff), static_cast<char>(size >> 24)};
  std::string frame(header, 4);
  frame += text;
  const char* data = frame.data();
  size_t left = frame.size();
  while (left > 0) {
    DWORD put = 0;
    if (!WriteFile(g_out, data, static_cast<DWORD>(left), &put, nullptr))
      return;
    data += put;
    left -= put;
  }
}

void Event(const std::string& name, json params = json::object()) {
  Send({{"event", name}, {"params", std::move(params)}});
}
void Respond(int64_t id, json result = json::object()) {
  Send({{"id", id}, {"result", std::move(result)}});
}
void Fail(int64_t id, const std::string& code, const std::string& message) {
  Send({{"id", id}, {"error", {{"code", code}, {"message", message}}}});
}

int64_t g_next_request = 1;
std::map<int64_t, std::function<void(const json&)>> g_pending;

void Request(const std::string& method, json params, std::function<void(const json&)> done) {
  int64_t id = g_next_request++;
  g_pending[id] = std::move(done);
  Send({{"id", id}, {"method", method}, {"params", std::move(params)}});
}

// ---------------------------------------------------------------------------
// particle://app serves the particle's content directory.

// Percent-decodes a URL path, leaving %2F and %5C encoded like Chromium does,
// so an encoded separator never becomes a path separator. false on %00.
bool DecodePath(const std::string& in, std::string& out) {
  auto hex = [](char c) {
    if (c >= '0' && c <= '9')
      return c - '0';
    if (c >= 'a' && c <= 'f')
      return c - 'a' + 10;
    if (c >= 'A' && c <= 'F')
      return c - 'A' + 10;
    return -1;
  };
  out.clear();
  for (size_t i = 0; i < in.size(); ++i) {
    if (in[i] == '%' && i + 2 < in.size() && hex(in[i + 1]) >= 0 && hex(in[i + 2]) >= 0) {
      char c = static_cast<char>(hex(in[i + 1]) * 16 + hex(in[i + 2]));
      if (c == '\0')
        return false;
      if (c != '/' && c != '\\') {
        out += c;
        i += 2;
        continue;
      }
    }
    out += in[i];
  }
  return true;
}

std::wstring MimeType(const fs::path& file) {
  static const std::map<std::wstring, std::wstring> known = {
      {L".html", L"text/html"},        {L".htm", L"text/html"},
      {L".js", L"text/javascript"},    {L".mjs", L"text/javascript"},
      {L".css", L"text/css"},          {L".json", L"application/json"},
      {L".svg", L"image/svg+xml"},     {L".png", L"image/png"},
      {L".jpg", L"image/jpeg"},        {L".jpeg", L"image/jpeg"},
      {L".gif", L"image/gif"},         {L".webp", L"image/webp"},
      {L".ico", L"image/x-icon"},      {L".wasm", L"application/wasm"},
      {L".txt", L"text/plain"},        {L".woff", L"font/woff"},
      {L".woff2", L"font/woff2"},      {L".map", L"application/json"},
  };
  std::wstring ext = file.extension().wstring();
  for (wchar_t& c : ext)
    c = towlower(c);
  auto it = known.find(ext);
  if (it != known.end())
    return it->second;
  wchar_t type[256];
  DWORD size = sizeof(type);
  if (!ext.empty() && RegGetValueW(HKEY_CLASSES_ROOT, ext.c_str(), L"Content Type",
                                   RRF_RT_REG_SZ, nullptr, type, &size) == ERROR_SUCCESS)
    return type;
  return L"application/octet-stream";
}

ComPtr<ICoreWebView2Environment> g_env;

ComPtr<ICoreWebView2WebResourceResponse> NotFound() {
  static const char body[] = "Not found";
  ComPtr<IStream> stream;
  stream.Attach(SHCreateMemStream(reinterpret_cast<const BYTE*>(body), sizeof(body) - 1));
  ComPtr<ICoreWebView2WebResourceResponse> response;
  g_env->CreateWebResourceResponse(stream.Get(), 404, L"Not Found",
                                   L"Content-Type: text/plain", &response);
  return response;
}

ComPtr<ICoreWebView2WebResourceResponse> ServeContent(const std::string& url) {
  const std::string prefix = "particle://app/";
  if (g_settings.content.empty() || Lower(url.substr(0, prefix.size())) != prefix)
    return NotFound();
  std::string raw = url.substr(prefix.size() - 1);
  raw = raw.substr(0, raw.find_first_of("?#"));
  std::string path;
  if (!DecodePath(raw, path))
    return NotFound();
  if (path.empty() || path == "/")
    path = "/index.html";

  // Resolve symlinks, then require the result to stay inside the root.
  const fs::path& root = g_settings.content;
  std::error_code ec;
  fs::path file = fs::canonical(root / fs::u8path(path.substr(1)), ec);
  if (ec || !fs::is_regular_file(file, ec))
    return NotFound();
  fs::path rel = file.lexically_relative(root);
  if (rel.empty() || *rel.begin() == "..")
    return NotFound();

  ComPtr<IStream> stream;
  if (FAILED(SHCreateStreamOnFileEx(file.c_str(), STGM_READ | STGM_SHARE_DENY_WRITE, 0, FALSE,
                                    nullptr, &stream)))
    return NotFound();
  std::wstring headers = L"Content-Type: " + MimeType(file);
  ComPtr<ICoreWebView2WebResourceResponse> response;
  g_env->CreateWebResourceResponse(stream.Get(), 200, L"OK", headers.c_str(), &response);
  return response;
}

// ---------------------------------------------------------------------------
// Windows and the page bridge. Everything below runs on the UI thread.

struct Window {
  int64_t id = 0;
  HWND hwnd = nullptr;
  ComPtr<ICoreWebView2Controller> controller;
  ComPtr<ICoreWebView2> webview;
  // Requests that arrived before the webview was ready.
  std::vector<std::function<void()>> deferred;
  HMENU menu = nullptr;  // this window's copy of the application menu
  // Full screen (the togglefullscreen role) hides the frame and the menu bar.
  bool fullscreen = false;
  WINDOWPLACEMENT placement{sizeof(WINDOWPLACEMENT)};
  // The document the view shows, from ContentLoading: unlike Source, it is
  // not the target of a navigation still pending, which the old page could
  // race to load particle files.
  std::string committed;
  // The bridge in the current document said it is ready, with its token;
  // cleared when a navigation starts. Replies and pushes go only to it.
  bool bridge_ready = false;
};
std::map<int64_t, std::unique_ptr<Window>> g_windows;
std::map<HWND, int64_t> g_window_ids;
int64_t g_next_window = 1;
bool g_quitting = false;
std::wstring g_bridge_script;
std::string g_bridge_token;
// test.evaluate requests waiting for their page result, by nonce.
std::map<std::string, int64_t> g_evaluations;

Window* WindowFor(int64_t id) {
  auto it = g_windows.find(id);
  return it == g_windows.end() ? nullptr : it->second.get();
}

std::string CurrentUrl(Window* w) {
  LPWSTR uri = nullptr;
  if (!w->webview || FAILED(w->webview->get_Source(&uri)))
    return "";
  return TakeString(uri);
}

void QuitIfDone() {
  if (g_quitting && g_windows.empty())
    PostQuitMessage(0);
}

void Quit() {
  g_quitting = true;
  std::vector<HWND> hwnds;
  for (auto& [id, w] : g_windows)
    hwnds.push_back(w->hwnd);
  for (HWND hwnd : hwnds)
    DestroyWindow(hwnd);
  QuitIfDone();
}

void DismissPopup(int64_t window);

void OnWindowDestroyed(HWND hwnd) {
  auto it = g_window_ids.find(hwnd);
  if (it == g_window_ids.end())
    return;
  int64_t id = it->second;
  g_window_ids.erase(it);
  // Closing a window dismisses its popup.
  DismissPopup(id);
  std::unique_ptr<Window> w = std::move(g_windows[id]);
  g_windows.erase(id);
  // A window destroys the menu it shows; a full-screen one shows none.
  if (w->fullscreen && w->menu)
    DestroyMenu(w->menu);
  if (w->controller)
    w->controller->Close();
  Event("window.closed", {{"windowId", id}});
  // Deferred requests now get no_window.
  for (auto& run : w->deferred)
    run();
  QuitIfDone();
}

// ---------------------------------------------------------------------------
// menu.setApplicationMenu: a Win32 menu bar in every window, as the Chromium
// host does it (cores/cef-host). The menu is host-wide; each window shows its
// own HMENU copy and reports clicks as its own. This host matches the items'
// accelerators itself, from its message loop and, while the page has focus,
// from WebView2's AcceleratorKeyPressed.

// Each application menu numbers its commands from its own base, so a choice
// from a menu that has since been replaced (a dropdown left open, a queued
// WM_COMMAND) matches nothing. WM_COMMAND carries 16 bits; 200 bases of 300
// commands (a menu has at most 256 items) stay below that.
constexpr UINT kFirstCommand = 1000;
constexpr UINT kCommandSpan = 300;
UINT g_command_base = kFirstCommand;

struct Accel {
  UINT vk = 0;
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
  UINT command = 0;
};

std::vector<AppItem> g_app_menu;
std::vector<AppItem*> g_app_commands;  // command - g_command_base -> item
std::vector<AppItem*> g_bound;         // items whose accelerator this host binds

// Fills |out| from an accelerator such as "CmdOrCtrl+Shift+N" (see
// docs/protocol.md). False when it is malformed. Cmd and Super have no key
// here; |out_has_key| is false for them.
bool ParseAccelerator(std::string text, Accel& out, bool& out_has_key) {
  std::vector<std::string> parts;
  // "Ctrl++" and a bare "+" end in the + key.
  bool bare_plus = text == "+";
  bool plus_key = bare_plus || (text.size() >= 2 && text.compare(text.size() - 2, 2, "++") == 0);
  if (plus_key)
    text.resize(text.size() - (bare_plus ? 1 : 2));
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
  out_has_key = true;
  for (size_t i = 0; i + 1 < parts.size(); ++i) {
    std::string m = Lower(parts[i]);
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
  std::string key = Lower(parts.back());
  static const std::map<std::string, UINT> named = {
      {"enter", VK_RETURN}, {"return", VK_RETURN}, {"tab", VK_TAB}, {"space", VK_SPACE},
      {"backspace", VK_BACK}, {"delete", VK_DELETE}, {"escape", VK_ESCAPE}, {"esc", VK_ESCAPE},
      {"up", VK_UP}, {"down", VK_DOWN}, {"left", VK_LEFT}, {"right", VK_RIGHT}, {"home", VK_HOME},
      {"end", VK_END}, {"pageup", VK_PRIOR}, {"pagedown", VK_NEXT}, {"plus", VK_OEM_PLUS},
      {"+", VK_OEM_PLUS}};
  static const std::map<std::string, std::string> aliases = {{"return", "enter"}, {"esc", "escape"}, {"+", "plus"}};
  if (auto it = named.find(key); it != named.end()) {
    out.vk = it->second;
    out.key = aliases.count(key) ? aliases.at(key) : key;
    return true;
  }
  if (key.size() >= 2 && key.size() <= 3 && key[0] == 'f' &&
      key.find_first_not_of("0123456789", 1) == std::string::npos) {
    int n = std::stoi(key.substr(1));
    if (n < 1 || n > 24)
      return false;
    out.vk = VK_F1 + n - 1;
    out.key = key;
    return true;
  }
  if (key.size() != 1)
    return false;
  char c = key[0];
  static const std::map<char, UINT> punctuation = {
      {'=', VK_OEM_PLUS}, {'-', VK_OEM_MINUS}, {',', VK_OEM_COMMA}, {'.', VK_OEM_PERIOD},
      {'/', VK_OEM_2},    {';', VK_OEM_1},     {'\'', VK_OEM_7},    {'[', VK_OEM_4},
      {']', VK_OEM_6},    {'\\', VK_OEM_5},    {'`', VK_OEM_3}};
  if (c >= 'a' && c <= 'z')
    out.vk = 'A' + (c - 'a');
  else if (c >= '0' && c <= '9')
    out.vk = c;
  else if (punctuation.count(c))
    out.vk = punctuation.at(c);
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
  static const std::map<std::string, RoleDef> roles = {
      {"quit", {"Exit", "", true}},
      {"about", {nullptr, "", false}},
      {"hide", {nullptr, "", false}},
      {"hideOthers", {nullptr, "", false}},
      {"unhide", {nullptr, "", false}},
      {"undo", {"Undo", "Ctrl+Z", false}},
      {"redo", {"Redo", "Ctrl+Y", false}},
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

bool ParseAppItems(const json& list, int depth, int& count, std::vector<AppItem>& out,
                   std::string& error) {
  if (depth > 4) {
    error = "menus nest at most 4 deep";
    return false;
  }
  for (const json& d : list) {
    if (++count > 256) {
      error = "a menu has at most 256 items";
      return false;
    }
    if (!d.is_object()) {
      error = "menu items must be objects";
      return false;
    }
    std::string type = StringAt(d, "type");
    AppItem item;
    if (type == "separator") {
      item.kind = AppItem::kSeparator;
      out.push_back(std::move(item));
      continue;
    }
    item.enabled = BoolAt(d, "enabled", true);
    item.visible = BoolAt(d, "visible", true);
    bool has_label = d.contains("label") && d["label"].is_string();
    if (has_label)
      item.label = StringAt(d, "label");
    std::string accel_text;
    if (d.contains("accelerator")) {
      if (!d["accelerator"].is_string()) {
        error = "bad accelerator";
        return false;
      }
      accel_text = StringAt(d, "accelerator");
    }
    if (d.contains("role")) {
      std::string role = StringAt(d, "role");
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
    if (d.contains("submenu")) {
      if (!d["submenu"].is_array()) {
        error = "submenu must be an array";
        return false;
      }
      item.kind = AppItem::kSubmenu;
      item.visible = true;  // visible applies to items, not submenus
      if (!ParseAppItems(d["submenu"], depth + 1, count, item.items, error))
        return false;
      out.push_back(std::move(item));
      continue;
    }
    std::string id = StringAt(d, "id");
    if (id.empty() || id.size() > 128) {
      error = "menu item \"" + item.label + "\" needs an id";
      return false;
    }
    item.id = id;
    if (type == "checkbox") {
      item.kind = AppItem::kCheckbox;
      item.checked = BoolAt(d, "checked", false);
    } else if (!type.empty() && type != "normal") {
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
    item.command = g_command_base + static_cast<UINT>(g_app_commands.size());
    g_app_commands.push_back(&item);
    NumberCommands(item.items);
  }
}

// Items in disabled submenus bind no key, as their menu cannot be opened.
void BindAccelerators(std::vector<AppItem>& items) {
  for (AppItem& item : items) {
    if (item.has_accel && item.bind && item.enabled)
      g_bound.push_back(&item);
    if (item.enabled)
      BindAccelerators(item.items);
  }
}

// The text a menu shows after an item's label, such as "Ctrl+Shift+N".
std::wstring AccelText(const Accel& accel) {
  static const std::map<std::string, std::string> names = {
      {"plus", "+"}, {"pageup", "PgUp"}, {"pagedown", "PgDn"}, {"escape", "Esc"}, {"delete", "Del"}};
  std::string key = names.count(accel.key) ? names.at(accel.key) : accel.key;
  if (!key.empty())
    key[0] = static_cast<char>(std::toupper(static_cast<unsigned char>(key[0])));
  return Wide(std::string(accel.ctrl ? "Ctrl+" : "") + (accel.alt ? "Alt+" : "") +
              (accel.shift ? "Shift+" : "") + key);
}

// Win32 menus read & as a mnemonic marker; protocol labels are plain text.
std::wstring MenuLabel(const std::string& label) {
  std::wstring out;
  for (wchar_t c : Wide(label)) {
    out += c;
    if (c == L'&')
      out += L'&';
  }
  return out;
}

HMENU BuildMenu(const std::vector<AppItem>& items, bool bar) {
  HMENU menu = bar ? CreateMenu() : CreatePopupMenu();
  for (const AppItem& item : items) {
    if (!item.visible)
      continue;
    UINT grayed = item.enabled ? 0 : MF_GRAYED;
    if (item.kind == AppItem::kSeparator) {
      AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
    } else if (item.kind == AppItem::kSubmenu) {
      AppendMenuW(menu, MF_POPUP | grayed, reinterpret_cast<UINT_PTR>(BuildMenu(item.items, false)),
                  MenuLabel(item.label).c_str());
    } else {
      std::wstring text = MenuLabel(item.label);
      if (item.has_accel)
        text += L"\t" + AccelText(item.accel);
      AppendMenuW(menu, MF_STRING | grayed | (item.checked ? MF_CHECKED : 0), item.command, text.c_str());
    }
  }
  return menu;
}

// Keeps the page filling the client area, which the menu bar shares.
void FitWebView(Window* w) {
  if (!w->controller)
    return;
  RECT bounds;
  GetClientRect(w->hwnd, &bounds);
  w->controller->put_Bounds(bounds);
}

// Shows the current application menu in a window, or removes its bar.
void AttachMenu(Window* w) {
  HMENU old = w->menu;
  w->menu = g_app_menu.empty() ? nullptr : BuildMenu(g_app_menu, true);
  if (!w->fullscreen) {
    SetMenu(w->hwnd, w->menu);
    DrawMenuBar(w->hwnd);
    FitWebView(w);
  }
  if (old)
    DestroyMenu(old);
}

bool SetApplicationMenu(const json& list, std::string& error) {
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
  // Closes a dropdown of the old menu, then numbers the new one apart from it.
  EndMenu();
  g_command_base = kFirstCommand + (g_command_base - kFirstCommand + kCommandSpan) % (200 * kCommandSpan);
  g_bound.clear();
  NumberCommands(g_app_menu);
  BindAccelerators(g_app_menu);
  for (auto& [id, w] : g_windows)
    AttachMenu(w.get());
  return true;
}

// test.appMenu: the menu as this host shows it.
json DescribeAppMenu(const std::vector<AppItem>& items) {
  json list = json::array();
  for (const AppItem& item : items) {
    if (!item.visible)
      continue;
    if (item.kind == AppItem::kSeparator) {
      list.push_back(json{{"separator", true}});
      continue;
    }
    json mods = json::array();
    if (item.has_accel) {
      if (item.accel.alt)
        mods.push_back("alt");
      if (item.accel.ctrl)
        mods.push_back("ctrl");
      if (item.accel.shift)
        mods.push_back("shift");
    }
    json d = {{"label", item.label},
              {"enabled", item.enabled},
              {"checked", item.checked},
              {"key", item.has_accel ? item.accel.key : ""},
              {"modifiers", mods}};
    if (item.kind == AppItem::kSubmenu)
      d["submenu"] = DescribeAppMenu(item.items);
    list.push_back(d);
  }
  return list;
}

// The window a test click belongs to: the foreground one, if it is this
// host's.
int64_t ActiveWindowId() {
  auto it = g_window_ids.find(GetForegroundWindow());
  return it == g_window_ids.end() ? 0 : it->second;
}

void ToggleFullscreen(Window* w) {
  LONG style = GetWindowLongW(w->hwnd, GWL_STYLE);
  if (!w->fullscreen) {
    MONITORINFO monitor{sizeof(monitor)};
    GetWindowPlacement(w->hwnd, &w->placement);
    GetMonitorInfoW(MonitorFromWindow(w->hwnd, MONITOR_DEFAULTTONEAREST), &monitor);
    w->fullscreen = true;
    SetMenu(w->hwnd, nullptr);
    SetWindowLongW(w->hwnd, GWL_STYLE, style & ~WS_OVERLAPPEDWINDOW);
    const RECT& r = monitor.rcMonitor;
    SetWindowPos(w->hwnd, HWND_TOP, r.left, r.top, r.right - r.left, r.bottom - r.top,
                 SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
  } else {
    w->fullscreen = false;
    SetWindowLongW(w->hwnd, GWL_STYLE, style | WS_OVERLAPPEDWINDOW);
    SetMenu(w->hwnd, w->menu);
    SetWindowPlacement(w->hwnd, &w->placement);
    SetWindowPos(w->hwnd, nullptr, 0, 0, 0, 0,
                 SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED);
  }
  FitWebView(w);
}

// WebView2 has no editing commands, so the edit roles run Blink's through
// the DevTools protocol, as Puppeteer does: a key event that carries the
// command, applied to the page's focused element. It needs neither the
// foreground nor keyboard focus.
void RunEditCommand(Window* w, const char* command) {
  if (!w->webview)
    return;
  for (const char* type : {"rawKeyDown", "keyUp"}) {
    json params = {{"type", type}};
    if (std::string(type) == "rawKeyDown")
      params["commands"] = json::array({command});
    w->webview->CallDevToolsProtocolMethod(L"Input.dispatchKeyEvent", Wide(Dump(params)).c_str(), nullptr);
  }
}

void RunRole(int64_t window_id, const std::string& role) {
  if (role == "quit")
    return Quit();
  if (role == "front") {
    for (auto& [id, w] : g_windows)
      ShowWindow(w->hwnd, IsIconic(w->hwnd) ? SW_RESTORE : SW_SHOW);
    return;
  }
  Window* w = WindowFor(window_id ? window_id : ActiveWindowId());
  if (!w)
    return;
  if (role == "minimize")
    ShowWindow(w->hwnd, SW_MINIMIZE);
  else if (role == "zoom")
    ShowWindow(w->hwnd, IsZoomed(w->hwnd) ? SW_RESTORE : SW_MAXIMIZE);
  else if (role == "close")
    PostMessageW(w->hwnd, WM_CLOSE, 0, 0);
  else if (role == "togglefullscreen")
    ToggleFullscreen(w);
  else if (role == "undo")
    RunEditCommand(w, "undo");
  else if (role == "redo")
    RunEditCommand(w, "redo");
  else if (role == "cut")
    RunEditCommand(w, "cut");
  else if (role == "copy")
    RunEditCommand(w, "copy");
  else if (role == "paste")
    RunEditCommand(w, "paste");
  else if (role == "pasteAndMatchStyle")
    RunEditCommand(w, "pasteAndMatchStyle");
  else if (role == "delete")
    RunEditCommand(w, "delete");
  else if (role == "selectAll")
    RunEditCommand(w, "selectAll");
}

void RunAppCommand(int64_t window_id, UINT command) {
  size_t i = command - g_command_base;
  if (command < g_command_base || i >= g_app_commands.size())
    return;
  AppItem* item = g_app_commands[i];
  if (!item->enabled || item->kind == AppItem::kSubmenu || item->kind == AppItem::kSeparator)
    return;
  if (item->kind == AppItem::kRole)
    return RunRole(window_id, item->role);
  json params = {{"id", item->id}};
  if (item->kind == AppItem::kCheckbox) {
    item->checked = !item->checked;
    params["checked"] = item->checked;
    for (auto& [id, w] : g_windows)
      if (w->menu)
        CheckMenuItem(w->menu, command, MF_BYCOMMAND | (item->checked ? MF_CHECKED : MF_UNCHECKED));
  }
  if (!window_id)
    window_id = ActiveWindowId();
  if (window_id)
    params["windowId"] = window_id;
  Event("menu.clicked", params);
}

// Whether |vk|, with the modifiers held when the key was pressed, is a bound
// accelerator. When |run| is set, its item is chosen in |hwnd| through
// WM_COMMAND, so it never runs inside a WebView2 callback. GetKeyState gives
// the state as of the key event being handled (WebView2 keeps it in step for
// AcceleratorKeyPressed); GetAsyncKeyState would miss modifiers already let go.
bool MatchAccelerator(HWND hwnd, UINT vk, bool run) {
  auto held = [](int key) { return (GetKeyState(key) & 0x8000) != 0; };
  bool ctrl = held(VK_CONTROL), alt = held(VK_MENU), shift = held(VK_SHIFT);
  for (AppItem* item : g_bound) {
    // Plus is the +/= key with or without Shift, and the keypad +.
    bool plus = item->accel.key == "plus";
    bool key_ok = item->accel.vk == vk || (plus && vk == VK_ADD);
    bool shift_ok = item->accel.shift == shift || (plus && vk == VK_OEM_PLUS);
    if (!key_ok || !shift_ok || item->accel.ctrl != ctrl || item->accel.alt != alt)
      continue;
    if (run)
      PostMessageW(hwnd, WM_COMMAND, MAKEWPARAM(item->command, 1), 0);
    return true;
  }
  return false;
}

// ---------------------------------------------------------------------------
// menu.popup: a Win32 popup menu on the page, answered when it closes.
// TrackPopupMenuEx runs its own message loop until the menu closes, so a
// request only posts kShowPopup to the window; channel messages are still
// handled while the menu is open. A newer popup closes the open one and
// opens after it.

struct PopupChoice {
  std::string id;
  bool checkbox = false, checked = false, enabled = true;
};

struct Popup {
  int64_t request = 0, window = 0;
  HMENU menu = CreatePopupMenu();
  int x = 0, y = 0;  // CSS pixels in the page
  std::vector<PopupChoice> choices;     // command - 1 -> choice
  std::map<std::string, UINT> paths;    // "i,j,..." in the request's items -> command
  bool answered = false;
  int count = 0;
  ~Popup() { DestroyMenu(menu); }
};
std::shared_ptr<Popup> g_popup;  // the newest, open or about to open
bool g_popup_showing = false;

// Answers the request once: with the choice (command > 0), or {} when dismissed.
void FinishPopup(Popup* p, UINT command) {
  if (p->answered)
    return;
  p->answered = true;
  json result = json::object();
  if (command > 0 && command <= p->choices.size() && p->choices[command - 1].enabled) {
    const PopupChoice& c = p->choices[command - 1];
    result["id"] = c.id;
    if (c.checkbox)
      result["checked"] = !c.checked;
  }
  Respond(p->request, result);
}

bool BuildPopup(Popup* p, HMENU menu, const json& list, const std::string& path, bool enabled, int depth,
                std::string& error) {
  if (depth > 4) {
    error = "menus nest at most 4 deep";
    return false;
  }
  for (size_t i = 0; i < list.size(); ++i) {
    const json& d = list[i];
    if (++p->count > 256) {
      error = "a menu has at most 256 items";
      return false;
    }
    if (!d.is_object()) {
      error = "menu items must be objects";
      return false;
    }
    std::string type = StringAt(d, "type");
    if (type == "separator") {
      AppendMenuW(menu, MF_SEPARATOR, 0, nullptr);
      continue;
    }
    if (!d.contains("label") || !d["label"].is_string()) {
      error = "menu item without a label";
      return false;
    }
    std::string label = StringAt(d, "label");
    bool item_enabled = enabled && BoolAt(d, "enabled", true);
    UINT grayed = item_enabled ? 0 : MF_GRAYED;
    std::string item_path = path + (path.empty() ? "" : ",") + std::to_string(i);
    if (d.contains("submenu")) {
      if (!d["submenu"].is_array()) {
        error = "submenu must be an array";
        return false;
      }
      HMENU sub = CreatePopupMenu();
      AppendMenuW(menu, MF_POPUP | grayed, reinterpret_cast<UINT_PTR>(sub), MenuLabel(label).c_str());
      if (!BuildPopup(p, sub, d["submenu"], item_path, item_enabled, depth + 1, error))
        return false;
      continue;
    }
    std::string id = StringAt(d, "id");
    if (id.empty()) {
      error = "menu item \"" + label + "\" needs an id";
      return false;
    }
    if (!type.empty() && type != "normal" && type != "checkbox") {
      error = "unknown menu item type \"" + type + "\"";
      return false;
    }
    PopupChoice c{id, type == "checkbox", BoolAt(d, "checked", false), item_enabled};
    p->choices.push_back(c);
    UINT command = static_cast<UINT>(p->choices.size());
    p->paths[item_path] = command;
    AppendMenuW(menu, MF_STRING | grayed | (c.checked ? MF_CHECKED : 0), command, MenuLabel(label).c_str());
  }
  return true;
}

void RunPopup() {
  std::shared_ptr<Popup> p = g_popup;
  Window* w = p ? WindowFor(p->window) : nullptr;
  if (!p || p->answered || !w)
    return;
  // CSS pixels to screen pixels: the window's DPI and the page's zoom.
  double zoom = 1;
  if (w->controller)
    w->controller->get_ZoomFactor(&zoom);
  double scale = GetDpiForWindow(w->hwnd) / 96.0 * zoom;
  POINT at = {static_cast<LONG>(p->x * scale), static_cast<LONG>(p->y * scale)};
  // The window may be destroyed while the menu is open; only its handle is used after.
  HWND hwnd = w->hwnd;
  ClientToScreen(hwnd, &at);
  g_popup_showing = true;
  SetForegroundWindow(hwnd);
  UINT command = static_cast<UINT>(TrackPopupMenuEx(
      p->menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RIGHTBUTTON, at.x, at.y,
      hwnd, nullptr));
  PostMessageW(hwnd, WM_NULL, 0, 0);  // as TrackPopupMenu's documentation asks
  g_popup_showing = false;
  FinishPopup(p.get(), command);
  if (g_popup == p)
    g_popup = nullptr;
  // A newer popup asked for while this one was open.
  if (g_popup && !g_popup->answered)
    if (Window* next = WindowFor(g_popup->window))
      PostMessageW(next->hwnd, kShowPopup, 0, 0);
}

// Dismisses the open or pending popup, if any (or only |window|'s).
void DismissPopup(int64_t window) {
  if (!g_popup || (window && g_popup->window != window))
    return;
  FinishPopup(g_popup.get(), 0);
  if (g_popup_showing)
    EndMenu();
  else
    g_popup = nullptr;
}

void ShowPopup(int64_t id, Window* w, const json& params) {
  auto list = params.find("menu");
  if (list == params.end() || !list->is_array())
    return Fail(id, "bad_params", "menu must be an array");
  auto p = std::make_shared<Popup>();
  p->request = id;
  p->window = w->id;
  std::string error;
  if (!BuildPopup(p.get(), p->menu, *list, "", true, 1, error))
    return Fail(id, "bad_params", error);
  auto int_at = [&](const char* key) {
    auto it = params.find(key);
    return it != params.end() && it->is_number_integer() ? it->get<int>() : 0;
  };
  p->x = int_at("x");
  p->y = int_at("y");
  DismissPopup(0);
  g_popup = p;
  if (!g_popup_showing)
    PostMessageW(w->hwnd, kShowPopup, 0, 0);
}

LRESULT CALLBACK WindowProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
  auto it = g_window_ids.find(hwnd);
  Window* w = it == g_window_ids.end() ? nullptr : WindowFor(it->second);
  switch (msg) {
    case WM_SIZE:
      if (w && w->controller) {
        RECT bounds;
        GetClientRect(hwnd, &bounds);
        w->controller->put_Bounds(bounds);
      }
      break;
    case kShowPopup:
      RunPopup();
      return 0;
    case WM_COMMAND:
      // A menu bar choice (0) or an accelerator MatchAccelerator posted (1).
      if (w && lp == 0 && HIWORD(wp) <= 1) {
        RunAppCommand(w->id, LOWORD(wp));
        return 0;
      }
      break;
    case WM_SETFOCUS:
      if (w && w->controller)
        w->controller->MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
      break;
    case WM_CLOSE:
      DestroyWindow(hwnd);
      return 0;
    case WM_DESTROY:
      OnWindowDestroyed(hwnd);
      return 0;
  }
  return DefWindowProcW(hwnd, msg, wp, lp);
}

// Delivers a message to the page's bridge, if the page is still allowed.
void PostToBridge(Window* w, const json& message) {
  if (!w->webview || !w->bridge_ready || !g_settings.AllowsBridge(CurrentUrl(w)))
    return;
  w->webview->PostWebMessageAsJson(Wide(Dump(message)).c_str());
}

// Answers a pending test.evaluate from a "test.result" message. Returns false
// for any other message.
bool HandleTestResult(const json& message) {
  if (!g_settings.test_hooks || StringAt(message, "type") != "test.result")
    return false;
  auto it = g_evaluations.find(StringAt(message, "nonce"));
  if (it == g_evaluations.end())
    return false;
  int64_t id = it->second;
  g_evaluations.erase(it);
  if (message.contains("error"))
    Fail(id, "internal", StringAt(message, "error"));
  else
    Respond(id, {{"value", ValueAt(message, "value")}});
  return true;
}

// Bridge messages over this size or nested deeper are refused, so a page
// cannot send the controller a frame over the protocol's 16 MB limit.
constexpr size_t kMaxBridgeRequest = 8u * 1024 * 1024;
constexpr int kMaxDepth = 64;

// Nesting depth of a JSON value, counting up to limit + 1.
int Depth(const json& v, int limit) {
  if (limit < 0 || !v.is_structured())
    return v.is_structured() ? 1 : 0;
  int deepest = 0;
  for (const json& child : v) {
    deepest = std::max(deepest, Depth(child, limit - 1));
    if (deepest > limit)
      break;
  }
  return deepest + 1;
}

void OnWebMessage(int64_t window_id, ICoreWebView2WebMessageReceivedEventArgs* args) {
  Window* w = WindowFor(window_id);
  LPWSTR raw = nullptr;
  if (!w || FAILED(args->TryGetWebMessageAsString(&raw)))
    return;
  json message = json::parse(TakeString(raw), nullptr, false);
  if (!message.is_object())
    return;
  if (HandleTestResult(message))
    return;
  // The origin check is the security boundary: chrome.webview.postMessage
  // exists in every page, so pages that never got window.neutron can still
  // call it. Check the sender's actual origin and the bridge's token.
  LPWSTR source = nullptr;
  args->get_Source(&source);
  std::string url = TakeString(source);
  if (!g_settings.AllowsBridge(url) || StringAt(message, "token") != g_bridge_token)
    return;
  std::string type = StringAt(message, "type");
  if (type == "ready") {
    w->bridge_ready = true;
    return;
  }
  if (type != "invoke" && type != "send")
    return;
  // Depth first: Dump recurses.
  const char* refused = Depth(message, kMaxDepth) > kMaxDepth            ? "bad request"
                        : Dump(message).size() > kMaxBridgeRequest       ? "request too large"
                                                                         : nullptr;
  if (refused) {
    if (type == "invoke")
      PostToBridge(w, {{"type", "reply"}, {"id", ValueAt(message, "id")}, {"error", refused}});
    return;
  }
  json params = {{"windowId", window_id},
                 {"channel", StringAt(message, "channel")},
                 {"payload", ValueAt(message, "payload")},
                 {"origin", OriginOf(url)}};
  if (type == "send") {
    Event("ipc.message", std::move(params));
    return;
  }
  json reply_id = ValueAt(message, "id");
  Request("ipc.invoke", std::move(params), [window_id, reply_id](const json& response) {
    Window* w = WindowFor(window_id);
    if (!w)
      return;
    json reply = {{"type", "reply"}, {"id", reply_id}};
    if (response.contains("result") && response["result"].is_object()) {
      reply["value"] = ValueAt(response["result"], "value");
    } else {
      std::string text;
      if (response.contains("error") && response["error"].is_object())
        text = StringAt(response["error"], "message");
      reply["error"] = text.empty() ? "invoke failed" : text;
    }
    PostToBridge(w, reply);
  });
}

void SetUpWebView(Window* w, const std::wstring& url, bool show) {
  int64_t id = w->id;
  ICoreWebView2* webview = w->webview.Get();
  ComPtr<ICoreWebView2Settings> settings;
  webview->get_Settings(&settings);
  settings->put_IsStatusBarEnabled(FALSE);
  settings->put_AreDevToolsEnabled(g_settings.debug_port.empty() ? FALSE : TRUE);

  webview->AddScriptToExecuteOnDocumentCreated(g_bridge_script.c_str(), nullptr);

  // particle://app, from every frame and worker where the runtime supports it.
  ComPtr<ICoreWebView2_22> webview22;
  if (SUCCEEDED(w->webview.As(&webview22)))
    webview22->AddWebResourceRequestedFilterWithRequestSourceKinds(
        L"particle://*", COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
        COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL);
  else
    webview->AddWebResourceRequestedFilter(L"particle://*", COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL);
  EventRegistrationToken token;
  webview->add_WebResourceRequested(
      Callback<ICoreWebView2WebResourceRequestedEventHandler>(
          [id](ICoreWebView2*, ICoreWebView2WebResourceRequestedEventArgs* args) -> HRESULT {
            ComPtr<ICoreWebView2WebResourceRequest> request;
            args->get_Request(&request);
            LPWSTR uri = nullptr;
            request->get_Uri(&uri);
            std::string url = TakeString(uri);
            // Serve navigations, and the particle's own pages: not the
            // scripts, fetches, and other subresources of another page in
            // the view. A foreign page may still frame particle://app, but
            // the frame gets no bridge.
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
            args->get_ResourceContext(&context);
            Window* win = WindowFor(id);
            bool own = context == COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT ||
                       (win && OriginOf(win->committed) == kParticleOrigin);
            args->put_Response((own ? ServeContent(url) : NotFound()).Get());
            return S_OK;
          })
          .Get(),
      &token);

  webview->add_WebMessageReceived(
      Callback<ICoreWebView2WebMessageReceivedEventHandler>(
          [id](ICoreWebView2*, ICoreWebView2WebMessageReceivedEventArgs* args) -> HRESULT {
            OnWebMessage(id, args);
            return S_OK;
          })
          .Get(),
      &token);

  webview->add_NavigationStarting(
      Callback<ICoreWebView2NavigationStartingEventHandler>(
          [id](ICoreWebView2*, ICoreWebView2NavigationStartingEventArgs*) -> HRESULT {
            if (Window* win = WindowFor(id))
              win->bridge_ready = false;
            return S_OK;
          })
          .Get(),
      &token);

  webview->add_ContentLoading(
      Callback<ICoreWebView2ContentLoadingEventHandler>(
          [id](ICoreWebView2* sender, ICoreWebView2ContentLoadingEventArgs*) -> HRESULT {
            LPWSTR source = nullptr;
            sender->get_Source(&source);
            if (Window* win = WindowFor(id))
              win->committed = TakeString(source);
            return S_OK;
          })
          .Get(),
      &token);

  webview->add_NavigationCompleted(
      Callback<ICoreWebView2NavigationCompletedEventHandler>(
          [id](ICoreWebView2* sender, ICoreWebView2NavigationCompletedEventArgs*) -> HRESULT {
            LPWSTR source = nullptr;
            sender->get_Source(&source);
            Event("webview.loaded", {{"windowId", id}, {"url", TakeString(source)}});
            return S_OK;
          })
          .Get(),
      &token);

  // Particles open windows through window.create; page popups are blocked:
  // handled without a new window, window.open returns null.
  webview->add_NewWindowRequested(
      Callback<ICoreWebView2NewWindowRequestedEventHandler>(
          [](ICoreWebView2*, ICoreWebView2NewWindowRequestedEventArgs* args) -> HRESULT {
            args->put_Handled(TRUE);
            return S_OK;
          })
          .Get(),
      &token);

  // While the page has focus, keys go to it, not to this host's message
  // loop; WebView2 shows this host the ones with Ctrl or Alt and the
  // function keys first.
  w->controller->add_AcceleratorKeyPressed(
      Callback<ICoreWebView2AcceleratorKeyPressedEventHandler>(
          [id](ICoreWebView2Controller*, ICoreWebView2AcceleratorKeyPressedEventArgs* args) -> HRESULT {
            COREWEBVIEW2_KEY_EVENT_KIND kind;
            args->get_KeyEventKind(&kind);
            if (kind != COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN &&
                kind != COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN)
              return S_OK;
            UINT vk = 0;
            COREWEBVIEW2_PHYSICAL_KEY_STATUS status{};
            args->get_VirtualKey(&vk);
            args->get_PhysicalKeyStatus(&status);
            // A held key chooses the item once and still never reaches the page.
            Window* w = WindowFor(id);
            bool matched = w && MatchAccelerator(w->hwnd, vk, !status.WasKeyDown);
            if (matched)
              args->put_Handled(TRUE);
            if (g_settings.test_hooks)
              fprintf(stderr, "neutron keys: page vk=%02x ctrl=%d shift=%d matched=%d\n", vk,
                      GetKeyState(VK_CONTROL) < 0, GetKeyState(VK_SHIFT) < 0, matched);
            return S_OK;
          })
          .Get(),
      &token);

  webview->add_WindowCloseRequested(
      Callback<ICoreWebView2WindowCloseRequestedEventHandler>(
          [id](ICoreWebView2*, IUnknown*) -> HRESULT {
            if (Window* w = WindowFor(id))
              DestroyWindow(w->hwnd);
            return S_OK;
          })
          .Get(),
      &token);

  RECT bounds;
  GetClientRect(w->hwnd, &bounds);
  w->controller->put_Bounds(bounds);
  w->controller->put_IsVisible(show ? TRUE : FALSE);
  webview->Navigate(url.c_str());
}

void CreateParticleWindow(Window* w, const std::wstring& title, int width, int height, bool show) {
  HINSTANCE instance = GetModuleHandleW(nullptr);
  RECT work{};
  SystemParametersInfoW(SPI_GETWORKAREA, 0, &work, 0);
  UINT dpi = GetDpiForSystem();
  int wpx = MulDiv(width, dpi, 96), hpx = MulDiv(height, dpi, 96);
  RECT frame = {0, 0, wpx, hpx};
  AdjustWindowRectExForDpi(&frame, WS_OVERLAPPEDWINDOW, g_app_menu.empty() ? FALSE : TRUE, 0, dpi);
  int fw = frame.right - frame.left, fh = frame.bottom - frame.top;
  int x = work.left + ((work.right - work.left) - fw) / 2;
  int y = work.top + ((work.bottom - work.top) - fh) / 2;
  w->hwnd = CreateWindowExW(0, L"NeutronParticleWindow", title.c_str(), WS_OVERLAPPEDWINDOW, x, y,
                            fw, fh, nullptr, nullptr, instance, nullptr);
  g_window_ids[w->hwnd] = w->id;
  AttachMenu(w);
  if (show) {
    ShowWindow(w->hwnd, SW_SHOWNORMAL);
    UpdateWindow(w->hwnd);
  }
}

// ---------------------------------------------------------------------------
// Controller requests.

void HandleRequest(int64_t id, const std::string& method, const json& p);

std::vector<std::string> OpenFileDialog(HWND owner, const json& p) {
  std::vector<std::string> paths;
  ComPtr<IFileOpenDialog> dialog;
  if (FAILED(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER,
                              IID_PPV_ARGS(&dialog))))
    return paths;
  FILEOPENDIALOGOPTIONS options = 0;
  dialog->GetOptions(&options);
  options |= FOS_FORCEFILESYSTEM;
  if (BoolAt(p, "directory", false))
    options |= FOS_PICKFOLDERS;
  else if (BoolAt(p, "multiple", false))
    options |= FOS_ALLOWMULTISELECT;
  dialog->SetOptions(options);
  if (!StringAt(p, "title").empty())
    dialog->SetTitle(Wide(StringAt(p, "title")).c_str());
  if (FAILED(dialog->Show(owner)))
    return paths;
  ComPtr<IShellItemArray> items;
  if (FAILED(dialog->GetResults(&items)))
    return paths;
  DWORD count = 0;
  items->GetCount(&count);
  for (DWORD i = 0; i < count; ++i) {
    ComPtr<IShellItem> item;
    LPWSTR name = nullptr;
    if (SUCCEEDED(items->GetItemAt(i, &item)) &&
        SUCCEEDED(item->GetDisplayName(SIGDN_FILESYSPATH, &name)))
      paths.push_back(TakeString(name));
  }
  return paths;
}

void HandleRequest(int64_t id, const std::string& method, const json& p) {
  auto int_or = [&](const char* key, int fallback) {
    return p.contains(key) && p[key].is_number_integer() ? p[key].get<int>() : fallback;
  };
  auto string_of = [&](const char* key) { return StringAt(p, key); };

  if (method == "window.create") {
    if (!p.contains("url") || !p["url"].is_string())
      return Fail(id, "bad_params", "url is required");
    if (g_quitting)
      return Fail(id, "denied", "the host is quitting");
    auto owned = std::make_unique<Window>();
    Window* w = owned.get();
    w->id = g_next_window++;
    g_windows[w->id] = std::move(owned);
    std::string title = p.contains("title") && p["title"].is_string() ? string_of("title")
                                                                       : g_settings.particle;
    bool show = BoolAt(p, "show", true);
    CreateParticleWindow(w, Wide(title), int_or("width", 800), int_or("height", 600), show);
    int64_t window_id = w->id;
    std::wstring url = Wide(string_of("url"));
    g_env->CreateCoreWebView2Controller(
        w->hwnd,
        Callback<ICoreWebView2CreateCoreWebView2ControllerCompletedHandler>(
            [window_id, url, show](HRESULT hr, ICoreWebView2Controller* controller) -> HRESULT {
              Window* w = WindowFor(window_id);
              if (!w)
                return S_OK;
              if (FAILED(hr) || !controller) {
                fprintf(stderr, "neutron: creating a webview failed: 0x%08lx\n", hr);
                DestroyWindow(w->hwnd);
                return S_OK;
              }
              w->controller = controller;
              controller->get_CoreWebView2(&w->webview);
              SetUpWebView(w, url, show);
              std::vector<std::function<void()>> deferred = std::move(w->deferred);
              for (auto& run : deferred)
                run();
              return S_OK;
            })
            .Get());
    return Respond(id, {{"windowId", window_id}});
  }
  if (method == "app.quit") {
    Respond(id);
    return Quit();
  }
  if (method == "menu.setApplicationMenu") {
    auto menu = p.find("menu");
    if (menu == p.end() || !menu->is_array())
      return Fail(id, "bad_params", "menu must be an array");
    std::string error;
    if (!SetApplicationMenu(*menu, error))
      return Fail(id, "bad_params", error);
    return Respond(id);
  }
  if (method == "test.appMenu" && g_settings.test_hooks)
    return Respond(id, {{"menu", DescribeAppMenu(g_app_menu)}});
  if (method == "test.choosePopup" && g_settings.test_hooks) {
    std::string path;
    auto list = p.find("path");
    for (size_t i = 0; list != p.end() && list->is_array() && i < list->size(); ++i)
      path += (i ? "," : "") + std::to_string((*list)[i].is_number_integer() ? (*list)[i].get<int64_t>() : -1);
    auto found = g_popup && !g_popup->answered ? g_popup->paths.find(path) : std::map<std::string, UINT>::iterator();
    if (!g_popup || g_popup->answered || found == g_popup->paths.end())
      return Fail(id, "bad_params", "no open popup item at that path");
    FinishPopup(g_popup.get(), found->second);
    DismissPopup(0);
    return Respond(id);
  }
  if (method == "test.clickAppMenu" && g_settings.test_hooks) {
    const std::vector<AppItem>* items = &g_app_menu;
    const AppItem* item = nullptr;
    auto path = p.find("path");
    for (size_t i = 0; path != p.end() && path->is_array() && i < path->size(); ++i) {
      const json& step = (*path)[i];
      int64_t index = step.is_number_integer() ? step.get<int64_t>() : -1;
      if (index < 0 || static_cast<size_t>(index) >= items->size()) {
        item = nullptr;
        break;
      }
      item = &(*items)[index];
      items = &item->items;
    }
    if (!item)
      return Fail(id, "bad_params", "no item at that path");
    RunAppCommand(0, item->command);
    return Respond(id);
  }

  static const char* window_methods[] = {"window.close",   "window.setTitle", "window.focus",
                                         "webview.navigate", "webview.executeScript", "ipc.send",
                                         "dialog.openFile", "menu.popup"};
  bool known = std::find(std::begin(window_methods), std::end(window_methods), method) !=
                   std::end(window_methods) ||
               (method == "test.evaluate" && g_settings.test_hooks);
  if (!known)
    return Fail(id, "unknown_method", method);
  if (!p.contains("windowId") || !p["windowId"].is_number_integer())
    return Fail(id, "bad_params", "windowId is required");
  Window* w = WindowFor(p["windowId"].get<int64_t>());
  if (!w)
    return Fail(id, "no_window", "no such window");
  if (!w->webview) {
    w->deferred.push_back([id, method, p] { HandleRequest(id, method, p); });
    return;
  }

  if (method == "window.close") {
    DestroyWindow(w->hwnd);
    Respond(id);
  } else if (method == "window.setTitle") {
    SetWindowTextW(w->hwnd, Wide(string_of("title")).c_str());
    Respond(id);
  } else if (method == "window.focus") {
    ShowWindow(w->hwnd, IsIconic(w->hwnd) ? SW_RESTORE : SW_SHOW);
    SetForegroundWindow(w->hwnd);
    w->controller->put_IsVisible(TRUE);
    Respond(id);
  } else if (method == "webview.navigate") {
    w->webview->Navigate(Wide(string_of("url")).c_str());
    Respond(id);
  } else if (method == "webview.executeScript") {
    w->webview->ExecuteScript(Wide(string_of("script")).c_str(), nullptr);
    Respond(id);
  } else if (method == "ipc.send") {
    // The bridge exists only in pages that passed the origin check, but the
    // main frame may have navigated since; PostToBridge checks again.
    PostToBridge(w, {{"type", "push"},
                     {"channel", string_of("channel")},
                     {"payload", ValueAt(p, "payload")}});
    Respond(id);
  } else if (method == "menu.popup") {
    ShowPopup(id, w, p);
  } else if (method == "dialog.openFile") {
    Respond(id, {{"paths", OpenFileDialog(w->hwnd, p)}});
  } else if (method == "test.evaluate") {
    // Test-only (--neutron-test-hooks): the page reports the awaited result
    // with chrome.webview.postMessage as a "test.result".
    static std::mt19937_64 random{std::random_device{}()};
    std::string nonce = std::to_string(random());
    g_evaluations[nonce] = id;
    std::string script = R"JS((function (nonce, script) {
  const report = (m) => window.chrome.webview.postMessage(JSON.stringify(Object.assign({ type: 'test.result', nonce }, m)));
  Promise.resolve().then(() => (0, eval)(script)).then(
    (v) => report({ value: v === undefined ? null : v }),
    (e) => report({ error: String((e && e.stack) || e) }));
})()JS" + Dump(nonce) + ", " + Dump(string_of("script")) + ");";
    w->webview->ExecuteScript(Wide(script).c_str(), nullptr);
  }
}

std::wstring BuildBridgeScript() {
  std::random_device rd;
  char token[33];
  snprintf(token, sizeof(token), "%08x%08x%08x%08x", rd(), rd(), rd(), rd());
  g_bridge_token = token;
  std::string source = kBridgeScript;
  auto replace = [&](const std::string& key, const std::string& value) {
    size_t at = source.rfind(key);
    source.replace(at, key.size(), value);
  };
  replace("__ID__", Dump(g_settings.particle));
  replace("__TOKEN__", Dump(g_bridge_token));
  replace("__ALLOWED__", Dump(g_settings.allowed_origins));
  return Wide(source);
}

}  // namespace

int APIENTRY wWinMain(HINSTANCE instance, HINSTANCE, LPWSTR, int) {
  ParseSwitches();
  if (g_settings.profile.empty())
    return 2;
  OpenChannel();
  SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
  // The taskbar groups windows by AppUserModelID, so each particle gets its
  // own taskbar button even though every particle runs this binary.
  SetCurrentProcessExplicitAppUserModelID(Wide("Neutron.Particle." + g_settings.particle).c_str());
  CoInitializeEx(nullptr, COINIT_APARTMENTTHREADED);

  WNDCLASSEXW wc{sizeof(wc)};
  wc.lpfnWndProc = WindowProc;
  wc.hInstance = instance;
  wc.hCursor = LoadCursor(nullptr, IDC_ARROW);
  wc.hbrBackground = reinterpret_cast<HBRUSH>(COLOR_WINDOW + 1);
  wc.lpszClassName = L"NeutronParticleWindow";
  RegisterClassExW(&wc);
  g_bridge_script = BuildBridgeScript();

  auto options = Make<CoreWebView2EnvironmentOptions>();
  // particle://app is a standard, secure scheme with a host, so pages on it
  // get a real origin; same-origin fetch needs it listed as allowed.
  auto scheme = Make<CoreWebView2CustomSchemeRegistration>(L"particle");
  scheme->put_TreatAsSecure(TRUE);
  scheme->put_HasAuthorityComponent(TRUE);
  const wchar_t* allowed[] = {L"particle://app"};
  scheme->SetAllowedOrigins(1, allowed);
  ComPtr<ICoreWebView2EnvironmentOptions4> options4;
  options.As(&options4);
  ICoreWebView2CustomSchemeRegistration* schemes[] = {scheme.Get()};
  options4->SetCustomSchemeRegistrations(1, schemes);
  if (!g_settings.debug_port.empty())
    options->put_AdditionalBrowserArguments(
        Wide("--remote-debugging-port=" + g_settings.debug_port).c_str());

  // The profile is the user data folder: the particle's own storage.
  HRESULT hr = CreateCoreWebView2EnvironmentWithOptions(
      nullptr, g_settings.profile.c_str(), options.Get(),
      Callback<ICoreWebView2CreateCoreWebView2EnvironmentCompletedHandler>(
          [](HRESULT hr, ICoreWebView2Environment* env) -> HRESULT {
            if (FAILED(hr) || !env) {
              fprintf(stderr, "neutron: starting WebView2 failed: 0x%08lx\n", hr);
              PostQuitMessage(1);
              return S_OK;
            }
            g_env = env;
            StartChannel(
                [](const json& message) {
                  if (message.contains("method") && message["method"].is_string()) {
                    int64_t id = message.contains("id") && message["id"].is_number_integer()
                                     ? message["id"].get<int64_t>()
                                     : 0;
                    json params = message.contains("params") && message["params"].is_object()
                                      ? message["params"]
                                      : json::object();
                    HandleRequest(id, message["method"].get<std::string>(), params);
                  } else if (message.contains("id") && message["id"].is_number_integer()) {
                    auto it = g_pending.find(message["id"].get<int64_t>());
                    if (it != g_pending.end()) {
                      auto done = std::move(it->second);
                      g_pending.erase(it);
                      done(message);
                    }
                  }
                  // The controller sends no events in protocol version 1.
                },
                [] { Quit(); });

            LPWSTR version = nullptr;
            env->get_BrowserVersionString(&version);
            json caps = {"window", "webview", "ipc", "dialog", "menu", "app-menu"};
            // A real Chrome DevTools Protocol endpoint, from the runtime itself.
            if (!g_settings.debug_port.empty())
              caps.push_back("devtools");
            if (g_settings.test_hooks)
              caps.push_back("test-hooks");
            Event("core.hello", {{"protocol", kProtocolVersion},
                                 {"engine", "webview2"},
                                 {"engineVersion", TakeString(version)},
                                 {"capabilities", caps}});
            return S_OK;
          })
          .Get());
  if (FAILED(hr)) {
    fprintf(stderr, "neutron: WebView2 is not available: 0x%08lx\n", hr);
    return 1;
  }

  MSG msg;
  int exit_code = 0;
  while (GetMessageW(&msg, nullptr, 0, 0) > 0) {
    // Application menu accelerators, while a window itself has focus.
    if (msg.message == WM_KEYDOWN || msg.message == WM_SYSKEYDOWN) {
      HWND root = msg.hwnd ? GetAncestor(msg.hwnd, GA_ROOT) : nullptr;
      bool repeat = (msg.lParam & (1 << 30)) != 0;
      bool matched = root && g_window_ids.count(root) && MatchAccelerator(root, static_cast<UINT>(msg.wParam), !repeat);
      if (g_settings.test_hooks)
        fprintf(stderr, "neutron keys: loop vk=%02x ctrl=%d shift=%d matched=%d\n", static_cast<unsigned>(msg.wParam),
                GetKeyState(VK_CONTROL) < 0, GetKeyState(VK_SHIFT) < 0, matched);
      if (matched)
        continue;
    }
    TranslateMessage(&msg);
    DispatchMessageW(&msg);
  }
  if (msg.message == WM_QUIT)
    exit_code = static_cast<int>(msg.wParam);
  g_env = nullptr;
  CoUninitialize();
  return exit_code;
}
