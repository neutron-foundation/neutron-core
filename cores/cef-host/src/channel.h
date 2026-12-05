// The controller channel: framed JSON over the pipes the controller gave this
// process as stdin and stdout. See docs/protocol.md.
#pragma once

#include <functional>
#include <map>
#include <mutex>
#include <string>

#include "include/cef_values.h"

namespace neutron {

using Dict = CefRefPtr<CefDictionaryValue>;

class Channel {
 public:
  // Moves the protocol pipes off stdin and stdout so that engine child
  // processes, which inherit the standard streams, cannot write to them.
  // Call once in the browser process before CefInitialize.
  static Channel* Open();
  static Channel* Get();

  // Starts the reader thread. Requests and events arrive on the UI thread;
  // on_close runs on the UI thread at end of input.
  void Start(std::function<void(int id, const std::string& method, Dict params)> on_request,
             std::function<void()> on_close);

  // All of these may be called on any thread.
  void Event(const std::string& name, Dict params);
  void Respond(int id, Dict result);
  void Fail(int id, const std::string& code, const std::string& message);
  // Sends a request; done runs on the UI thread with the whole response
  // object, which holds "result" or "error".
  void Request(const std::string& method, Dict params, std::function<void(Dict response)> done);

 private:
  Channel() = default;
  void Send(Dict message);
  void ReadLoop();
  void Dispatch(Dict message);

#if defined(_WIN32)
  void* in_ = nullptr;
  void* out_ = nullptr;
#else
  int in_ = -1;
  int out_ = -1;
#endif
  std::mutex write_mutex_;
  std::function<void(int, const std::string&, Dict)> on_request_;
  std::function<void()> on_close_;
  // Touched only on the UI thread.
  int next_id_ = 1;
  std::map<int, std::function<void(Dict)>> pending_;
  std::mutex id_mutex_;
};

Dict NewDict();
std::string ToJSON(CefRefPtr<CefValue> value);

}  // namespace neutron
