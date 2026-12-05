// Phase 0 spike: the smallest Chromium core host.
//
// The core host lives inside a shared core directory next to libcef. Each
// particle launcher starts its own copy of it with a distinct profile, so
// particles share engine binaries but never a running engine.
//
// Switches read here:
//   --neutron-particle=<id>    particle ID, used for the window title
//   --neutron-profile=<dir>    per-particle user-data directory (required)
//   --neutron-url=<url>        first page to load
//   --neutron-debug-port=<n>   DevTools port, used by the spike's checks

#include <cstdlib>
#include <string>

#include "app.h"

#if defined(_WIN32)
#include <windows.h>
#include <shobjidl.h>
#endif

using neutron::App;

#if defined(_WIN32)
int APIENTRY wWinMain(HINSTANCE instance, HINSTANCE, LPWSTR, int) {
  CefMainArgs main_args(instance);
#else
int main(int argc, char* argv[]) {
  CefMainArgs main_args(argc, argv);
#endif
  CefRefPtr<App> app = new App;

  // Renderer, GPU, and utility processes re-run this binary and exit here.
  int exit_code = CefExecuteProcess(main_args, app, nullptr);
  if (exit_code >= 0)
    return exit_code;

  CefRefPtr<CefCommandLine> command_line = CefCommandLine::CreateCommandLine();
#if defined(_WIN32)
  command_line->InitFromString(::GetCommandLineW());
#else
  command_line->InitFromArgv(argc, argv);
#endif

  std::string profile = command_line->GetSwitchValue("neutron-profile");
  if (profile.empty())
    return 2;

#if defined(_WIN32)
  // The taskbar groups windows by AppUserModelID, so each particle gets its
  // own taskbar button even though every particle runs this same binary.
  std::wstring aumid =
      L"Neutron.Particle." +
      command_line->GetSwitchValue("neutron-particle").ToWString();
  ::SetCurrentProcessExplicitAppUserModelID(aumid.c_str());
#endif

  CefSettings settings;
  CefString(&settings.root_cache_path) = profile;
  CefString(&settings.cache_path) = profile;
  std::string port = command_line->GetSwitchValue("neutron-debug-port");
  if (!port.empty())
    settings.remote_debugging_port = std::atoi(port.c_str());
#if defined(_WIN32)
  // The Windows sandbox needs CEF's bootstrap executable, which is outside
  // this spike.
  settings.no_sandbox = true;
#else
  // The Linux sandbox needs user namespaces or a SUID chrome-sandbox, which
  // some test machines lack; check-sandbox.sh tests it separately.
  settings.no_sandbox = command_line->HasSwitch("no-sandbox");
#endif

  if (!CefInitialize(main_args, settings, app, nullptr))
    return CefGetExitCode();
  CefRunMessageLoop();
  CefShutdown();
  return 0;
}
