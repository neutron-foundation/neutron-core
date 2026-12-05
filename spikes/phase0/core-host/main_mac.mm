// Phase 0 spike, macOS: the particle's own main executable.
//
// On macOS the dock, menu bar, and privacy prompts belong to the bundle of
// the main executable, so this binary lives inside each particle's .app and
// loads the Chromium framework from the shared core at runtime. Renderer,
// GPU, and other child processes run the core's helper apps.
//
// The core directory comes from the particle's Info.plist (NeutronCoreDir).
// Switches are the same as main.cc; --neutron-particle defaults to the
// bundle identifier and --neutron-profile to
// ~/Library/Application Support/Neutron/particles/<id>/profile.

#import <Cocoa/Cocoa.h>

#include <cstdio>
#include <cstdlib>
#include <string>

#include "app.h"
#include "include/cef_application_mac.h"
#include "include/wrapper/cef_library_loader.h"

@interface NeutronApplication : NSApplication <CefAppProtocol> {
  BOOL handlingSendEvent_;
}
@end

@implementation NeutronApplication
- (BOOL)isHandlingSendEvent {
  return handlingSendEvent_;
}
- (void)setHandlingSendEvent:(BOOL)handlingSendEvent {
  handlingSendEvent_ = handlingSendEvent;
}
- (void)sendEvent:(NSEvent*)event {
  CefScopedSendingEvent sendingEventScoper;
  [super sendEvent:event];
}
@end

int main(int argc, char* argv[]) {
  @autoreleasepool {
    NSBundle* bundle = [NSBundle mainBundle];
    NSString* coreDir = [bundle objectForInfoDictionaryKey:@"NeutronCoreDir"];
    if (!coreDir) {
      fprintf(stderr, "neutron: Info.plist has no NeutronCoreDir\n");
      return 2;
    }
    std::string core = coreDir.UTF8String;
    std::string framework = core + "/Chromium Embedded Framework.framework";
    std::string library = framework + "/Chromium Embedded Framework";
    if (!cef_load_library(library.c_str())) {
      // dlopen reasons, such as library validation, go to stderr above.
      fprintf(stderr, "neutron: could not load %s\n", library.c_str());
      return 3;
    }
    fprintf(stderr, "neutron: loaded %s\n", library.c_str());

    CefMainArgs main_args(argc, argv);
    [NeutronApplication sharedApplication];

    CefRefPtr<CefCommandLine> command_line =
        CefCommandLine::CreateCommandLine();
    command_line->InitFromArgv(argc, argv);

    std::string id = command_line->GetSwitchValue("neutron-particle");
    if (id.empty())
      id = bundle.bundleIdentifier.UTF8String;
    std::string profile = command_line->GetSwitchValue("neutron-profile");
    if (profile.empty())
      profile = std::string(getenv("HOME")) +
                "/Library/Application Support/Neutron/particles/" + id +
                "/profile";

    CefSettings settings;
    CefString(&settings.framework_dir_path) = framework;
    CefString(&settings.browser_subprocess_path) =
        core + "/Neutron Helper.app/Contents/MacOS/Neutron Helper";
    CefString(&settings.main_bundle_path) = bundle.bundlePath.UTF8String;
    CefString(&settings.root_cache_path) = profile;
    CefString(&settings.cache_path) = profile;
    std::string port = command_line->GetSwitchValue("neutron-debug-port");
    if (!port.empty())
      settings.remote_debugging_port = std::atoi(port.c_str());
    // The macOS sandbox needs the helpers to link cef_sandbox, which is
    // outside this spike.
    settings.no_sandbox = true;

    CefRefPtr<neutron::App> app = new neutron::App;
    if (!CefInitialize(main_args, settings, app, nullptr))
      return CefGetExitCode();
    CefRunMessageLoop();
    CefShutdown();
  }
  cef_unload_library();
  return 0;
}
