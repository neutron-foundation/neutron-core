// Phase 0 spike, macOS: the core's helper executable. Copies of it live in
// the core as "Neutron Helper.app" and its (GPU), (Renderer), (Plugin), and
// (Alerts) variants, next to the framework, which LoadInHelper finds three
// directories up from Contents/MacOS.

#include "include/cef_app.h"
#include "include/wrapper/cef_library_loader.h"

int main(int argc, char* argv[]) {
  CefScopedLibraryLoader library_loader;
  if (!library_loader.LoadInHelper())
    return 1;
  CefMainArgs main_args(argc, argv);
  return CefExecuteProcess(main_args, nullptr, nullptr);
}
