# Builds neutron-core-host, the Chromium core host, against a CEF binary
# distribution:
#   cmake -G Ninja -S cores/cef-host -B build/cef-host -DCEF_ROOT=/path/to/cef_binary_...
# macOS builds the particle executable and core helper instead; see
# cores/cef-host/macos/build.sh.
cmake_minimum_required(VERSION 3.21)
project(neutron_cef_host C CXX)

if(NOT CEF_ROOT)
  message(FATAL_ERROR "Set -DCEF_ROOT to a CEF binary distribution")
endif()
set(CMAKE_CONFIGURATION_TYPES Release CACHE STRING "" FORCE)
if(NOT CMAKE_BUILD_TYPE)
  set(CMAKE_BUILD_TYPE Release)
endif()
list(APPEND CMAKE_MODULE_PATH "${CEF_ROOT}/cmake")
find_package(CEF REQUIRED)
add_subdirectory(${CEF_LIBCEF_DLL_WRAPPER_PATH} libcef_dll_wrapper)

file(STRINGS "${CEF_ROOT}/include/cef_version.h" _cef_version_line REGEX "^#define CEF_VERSION ")
string(REGEX REPLACE ".*chromium-([0-9.]+).*" "\\1" NEUTRON_CHROMIUM_VERSION "${_cef_version_line}")

set(SOURCES src/channel.cc src/host.cc)
ADD_LOGICAL_TARGET("libcef_lib" "${CEF_LIB_DEBUG}" "${CEF_LIB_RELEASE}")

if(OS_WINDOWS)
  add_executable(neutron-core-host WIN32 src/main.cc ${SOURCES} neutron-core-host.exe.manifest)
  target_link_libraries(neutron-core-host libcef_lib libcef_dll_wrapper ${CEF_STANDARD_LIBS} shell32.lib)
elseif(OS_LINUX)
  add_executable(neutron-core-host src/main.cc ${SOURCES})
  target_link_libraries(neutron-core-host libcef_lib libcef_dll_wrapper ${CEF_STANDARD_LIBS})
  # libcef.so sits next to the host inside the core directory.
  set_target_properties(neutron-core-host PROPERTIES BUILD_RPATH "$ORIGIN" INSTALL_RPATH "$ORIGIN")
else()
  message(FATAL_ERROR "macOS uses cores/cef-host/macos/build.sh")
endif()
SET_EXECUTABLE_TARGET_PROPERTIES(neutron-core-host)
# CEF's flags disable exceptions; std::filesystem is used with error_code only.
target_compile_features(neutron-core-host PRIVATE cxx_std_20)
target_compile_definitions(neutron-core-host PRIVATE NEUTRON_CHROMIUM_VERSION="${NEUTRON_CHROMIUM_VERSION}")
