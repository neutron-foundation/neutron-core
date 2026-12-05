// Shared by every Chromium core host entry point: one window holding one
// browser, configured from --neutron-* switches. See main.cc for the switches.
#pragma once

#include <string>

#include "include/cef_app.h"
#include "include/cef_browser.h"
#include "include/cef_command_line.h"
#include "include/views/cef_browser_view.h"
#include "include/views/cef_window.h"

namespace neutron {

inline std::string Switch(const char* name) {
  return CefCommandLine::GetGlobalCommandLine()->GetSwitchValue(name);
}

class WindowDelegate : public CefWindowDelegate {
 public:
  explicit WindowDelegate(CefRefPtr<CefBrowserView> view) : view_(view) {}

  void OnWindowCreated(CefRefPtr<CefWindow> window) override {
    window->AddChildView(view_);
    window->SetTitle("Neutron particle: " + Switch("neutron-particle"));
    window->Show();
    view_->RequestFocus();
  }
  void OnWindowDestroyed(CefRefPtr<CefWindow>) override { view_ = nullptr; }
  bool CanClose(CefRefPtr<CefWindow>) override {
    CefRefPtr<CefBrowser> browser = view_->GetBrowser();
    return browser ? browser->GetHost()->TryCloseBrowser() : true;
  }
  CefSize GetPreferredSize(CefRefPtr<CefView>) override {
    return CefSize(800, 600);
  }
#if defined(__linux__)
  // Desktop files match windows by WM_CLASS on X11 and app_id on Wayland,
  // so each particle needs its own even though they share this binary.
  bool GetLinuxWindowProperties(CefRefPtr<CefWindow>,
                                CefLinuxWindowProperties& props) override {
    std::string id = Switch("neutron-particle");
    CefString(&props.wayland_app_id) = id;
    CefString(&props.wm_class_class) = id;
    CefString(&props.wm_class_name) = id;
    return true;
  }
#endif

 private:
  CefRefPtr<CefBrowserView> view_;
  IMPLEMENT_REFCOUNTING(WindowDelegate);
};

class Client : public CefClient, public CefLifeSpanHandler {
 public:
  CefRefPtr<CefLifeSpanHandler> GetLifeSpanHandler() override { return this; }
  void OnBeforeClose(CefRefPtr<CefBrowser>) override { CefQuitMessageLoop(); }

 private:
  IMPLEMENT_REFCOUNTING(Client);
};

class App : public CefApp, public CefBrowserProcessHandler {
 public:
  CefRefPtr<CefBrowserProcessHandler> GetBrowserProcessHandler() override {
    return this;
  }
  void OnContextInitialized() override {
    std::string url = Switch("neutron-url");
    if (url.empty())
      url = "about:blank";
    CefBrowserSettings settings;
    CefRefPtr<CefBrowserView> view = CefBrowserView::CreateBrowserView(
        new Client, url, settings, nullptr, nullptr, nullptr);
    CefWindow::CreateTopLevelWindow(new WindowDelegate(view));
  }

 private:
  IMPLEMENT_REFCOUNTING(App);
};

}  // namespace neutron
