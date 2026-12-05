// Entry point of the Chromium core host on Linux and Windows. The host lives
// in the core directory next to libcef; every engine process runs it. See
// docs/protocol.md for the switches and the controller channel.

#include "host.h"

#include "include/cef_command_line.h"

#if defined(_WIN32)
#include <windows.h>
#include <shobjidl.h>
#endif

#if defined(_WIN32)
int APIENTRY wWinMain(HINSTANCE instance, HINSTANCE, LPWSTR, int) {
  CefMainArgs main_args(instance);
#else
int main(int argc, char* argv[]) {
  CefMainArgs main_args(argc, argv);
#endif
  CefRefPtr<neutron::App> app = new neutron::App;

  // Renderer, GPU, and utility processes re-run this binary and exit here.
  int exit_code = CefExecuteProcess(main_args, app, nullptr);
  if (exit_code >= 0)
    return exit_code;

  CefRefPtr<CefCommandLine> command_line = CefCommandLine::CreateCommandLine();
#if defined(_WIN32)
  command_line->InitFromString(::GetCommandLineW());
  // The taskbar groups windows by AppUserModelID, so each particle gets its
  // own taskbar button even though every particle runs this binary.
  std::wstring aumid =
      L"Neutron.Particle." + command_line->GetSwitchValue("neutron-particle").ToWString();
  ::SetCurrentProcessExplicitAppUserModelID(aumid.c_str());
#else
  command_line->InitFromArgv(argc, argv);
#endif

  CefSettings settings;
#if defined(_WIN32)
  // The Windows sandbox needs CEF's bootstrap executable (Phase 3 packaging).
  settings.no_sandbox = true;
#else
  // Linux needs user namespaces or a SUID chrome-sandbox; the launcher passes
  // --no-sandbox only where neither is available.
  settings.no_sandbox = command_line->HasSwitch("no-sandbox");
#endif
  return neutron::RunBrowser(main_args, command_line, settings, app);
}
