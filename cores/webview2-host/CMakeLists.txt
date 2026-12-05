# Builds neutron-webview2-host.exe, the Windows system webview core host,
# over WebView2 with its static loader, so the core needs no extra DLL:
#   cmake -A x64 -S cores/webview2-host -B build/webview2-host
#   cmake --build build/webview2-host --config Release
# Downloads the WebView2 SDK (NuGet package) and nlohmann/json at configure
# time. assemble-core.ps1 turns the binary into an installable core.
cmake_minimum_required(VERSION 3.24)
project(neutron_webview2_host CXX)

if(NOT WIN32)
  message(FATAL_ERROR "The WebView2 core host builds on Windows only")
endif()

set(WEBVIEW2_VERSION 1.0.4314.35 CACHE STRING "Microsoft.Web.WebView2 NuGet package version")
set(WEBVIEW2_DIR "${CMAKE_CURRENT_BINARY_DIR}/webview2-${WEBVIEW2_VERSION}")
if(NOT EXISTS "${WEBVIEW2_DIR}/build/native/include/WebView2.h")
  file(DOWNLOAD
       "https://api.nuget.org/v3-flatcontainer/microsoft.web.webview2/${WEBVIEW2_VERSION}/microsoft.web.webview2.${WEBVIEW2_VERSION}.nupkg"
       "${CMAKE_CURRENT_BINARY_DIR}/webview2.zip" STATUS _status TLS_VERIFY ON)
  list(GET _status 0 _code)
  if(NOT _code EQUAL 0)
    message(FATAL_ERROR "Downloading the WebView2 SDK failed: ${_status}")
  endif()
  file(ARCHIVE_EXTRACT INPUT "${CMAKE_CURRENT_BINARY_DIR}/webview2.zip" DESTINATION "${WEBVIEW2_DIR}")
endif()
if(CMAKE_SYSTEM_PROCESSOR MATCHES "ARM64|arm64")
  set(WEBVIEW2_ARCH arm64)
else()
  set(WEBVIEW2_ARCH x64)
endif()

include(FetchContent)
FetchContent_Declare(json
  URL https://github.com/nlohmann/json/releases/download/v3.11.3/json.tar.xz
  URL_HASH SHA256=d6c65aca6b1ed68e7a182f4757257b107ae403032760ed6ef121c9d55e81757d
  DOWNLOAD_EXTRACT_TIMESTAMP ON)
FetchContent_MakeAvailable(json)

# The page bridge is plain JavaScript in src/bridge.js, embedded as a C string.
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS src/bridge.js)
file(READ src/bridge.js BRIDGE_HEX HEX)
string(REGEX REPLACE "([0-9a-f][0-9a-f])" "0x\\1," BRIDGE_BYTES "${BRIDGE_HEX}")
file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/bridge.h"
     "static const char kBridgeScript[] = {${BRIDGE_BYTES} 0};\n")

add_executable(neutron-webview2-host WIN32 src/main.cc neutron-webview2-host.exe.manifest)
target_include_directories(neutron-webview2-host PRIVATE
  "${CMAKE_CURRENT_BINARY_DIR}" "${WEBVIEW2_DIR}/build/native/include")
target_compile_definitions(neutron-webview2-host PRIVATE UNICODE _UNICODE NOMINMAX)
target_compile_features(neutron-webview2-host PRIVATE cxx_std_17)
target_link_libraries(neutron-webview2-host PRIVATE
  nlohmann_json::nlohmann_json
  "${WEBVIEW2_DIR}/build/native/${WEBVIEW2_ARCH}/WebView2LoaderStatic.lib"
  shell32 shlwapi ole32 user32 advapi32 version)
if(MSVC)
  target_compile_options(neutron-webview2-host PRIVATE /W3 /utf-8)
  # Link the C runtime statically, so the core is one self-contained file.
  set_property(TARGET neutron-webview2-host PROPERTY MSVC_RUNTIME_LIBRARY "MultiThreaded$<$<CONFIG:Debug>:Debug>")
endif()
