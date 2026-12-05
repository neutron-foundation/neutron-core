# Builds neutron-webkitgtk-host, the Linux system webview core host, over
# WebKitGTK 6.0 (GTK 4):
#   cmake -G Ninja -S cores/webkitgtk-host -B build/webkitgtk-host && ninja -C build/webkitgtk-host
# Needs libwebkitgtk-6.0-dev and libjson-glib-dev. assemble-core.sh turns the
# binary into an installable core directory.
cmake_minimum_required(VERSION 3.21)
project(neutron_webkitgtk_host C)

if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()
find_package(PkgConfig REQUIRED)
pkg_check_modules(DEPS REQUIRED IMPORTED_TARGET webkitgtk-6.0 gtk4 json-glib-1.0)

# The page bridge is plain JavaScript in src/bridge.js, embedded as a C string.
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS src/bridge.js)
file(READ src/bridge.js BRIDGE_HEX HEX)
string(REGEX REPLACE "([0-9a-f][0-9a-f])" "0x\\1," BRIDGE_BYTES "${BRIDGE_HEX}")
file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/bridge.h"
     "static const char kBridgeScript[] = {${BRIDGE_BYTES} 0};\n")

add_executable(neutron-webkitgtk-host src/host.c src/channel.c)
target_include_directories(neutron-webkitgtk-host PRIVATE "${CMAKE_CURRENT_BINARY_DIR}")
target_link_libraries(neutron-webkitgtk-host PRIVATE PkgConfig::DEPS)
set_target_properties(neutron-webkitgtk-host PROPERTIES C_STANDARD 11 C_STANDARD_REQUIRED ON)
target_compile_options(neutron-webkitgtk-host PRIVATE -Wall -Wextra)
