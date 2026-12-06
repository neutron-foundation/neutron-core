// Neutron's Chromium core host: one CefApp used by the browser process and
// by renderer processes. See docs/protocol.md for the contract it serves.
#pragma once

#include <string>
#include <vector>

#include "include/cef_app.h"
#include "include/wrapper/cef_message_router.h"

namespace neutron {

// Origin of a URL as "scheme://host[:port]", or "" when it has none.
std::string OriginOf(const std::string& url);

// Per-particle settings, read from --neutron-* switches. Renderer processes
// receive the ones they need through OnBeforeChildProcessLaunch.
struct Settings {
  std::string particle;
  std::string content;
  std::vector<std::string> allowed_origins;  // always includes particle://app
  bool AllowsBridge(const std::string& url) const;
  static Settings FromCommandLine(CefRefPtr<CefCommandLine> command_line);
};

class App : public CefApp, public CefBrowserProcessHandler, public CefRenderProcessHandler {
 public:
  App() = default;

  // CefApp
  void OnRegisterCustomSchemes(CefRawPtr<CefSchemeRegistrar> registrar) override;
  CefRefPtr<CefBrowserProcessHandler> GetBrowserProcessHandler() override { return this; }
  CefRefPtr<CefRenderProcessHandler> GetRenderProcessHandler() override { return this; }

  // CefBrowserProcessHandler
  void OnContextInitialized() override;
  void OnBeforeChildProcessLaunch(CefRefPtr<CefCommandLine> command_line) override;
  // A second host started on the same profile must not make this one open
  // an unmanaged browser window.
  bool OnAlreadyRunningAppRelaunch(CefRefPtr<CefCommandLine>, const CefString&) override {
    return true;
  }

  // CefRenderProcessHandler
  void OnWebKitInitialized() override;
  void OnContextCreated(CefRefPtr<CefBrowser> browser,
                        CefRefPtr<CefFrame> frame,
                        CefRefPtr<CefV8Context> context) override;
  void OnContextReleased(CefRefPtr<CefBrowser> browser,
                         CefRefPtr<CefFrame> frame,
                         CefRefPtr<CefV8Context> context) override;
  bool OnProcessMessageReceived(CefRefPtr<CefBrowser> browser,
                                CefRefPtr<CefFrame> frame,
                                CefProcessId source_process,
                                CefRefPtr<CefProcessMessage> message) override;

 private:
  Settings renderer_settings_;
  bool renderer_test_hooks_ = false;
  CefRefPtr<CefMessageRouterRendererSide> renderer_router_;
  CefRefPtr<CefMessageRouterRendererSide> renderer_test_router_;
  IMPLEMENT_REFCOUNTING(App);
};

// Shared by every entry point: opens the controller channel, applies the
// common settings, runs the browser, and returns the exit code. Platform
// entry points fill in platform settings first.
int RunBrowser(const CefMainArgs& main_args,
               CefRefPtr<CefCommandLine> command_line,
               CefSettings& settings,
               CefRefPtr<App> app);

CefMessageRouterConfig RouterConfig();

}  // namespace neutron
