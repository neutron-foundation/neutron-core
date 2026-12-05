#include "channel.h"

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <thread>
#include <vector>

#include "include/base/cef_callback.h"
#include "include/cef_parser.h"
#include "include/cef_task.h"
#include "include/wrapper/cef_closure_task.h"

#if defined(_WIN32)
#include <windows.h>
#else
#include <fcntl.h>
#include <unistd.h>
#endif

namespace neutron {
namespace {

constexpr uint32_t kMaxFrame = 16u * 1024 * 1024;
Channel* g_channel = nullptr;

#if defined(_WIN32)
bool ReadAll(void* handle, char* data, size_t size) {
  while (size > 0) {
    DWORD got = 0;
    if (!ReadFile(handle, data, static_cast<DWORD>(size), &got, nullptr) || got == 0)
      return false;
    data += got;
    size -= got;
  }
  return true;
}
bool WriteAll(void* handle, const char* data, size_t size) {
  while (size > 0) {
    DWORD put = 0;
    if (!WriteFile(handle, data, static_cast<DWORD>(size), &put, nullptr))
      return false;
    data += put;
    size -= put;
  }
  return true;
}
#else
bool ReadAll(int fd, char* data, size_t size) {
  while (size > 0) {
    ssize_t got = read(fd, data, size);
    if (got < 0 && errno == EINTR)
      continue;
    if (got <= 0)
      return false;
    data += got;
    size -= static_cast<size_t>(got);
  }
  return true;
}
bool WriteAll(int fd, const char* data, size_t size) {
  while (size > 0) {
    ssize_t put = write(fd, data, size);
    if (put < 0 && errno == EINTR)
      continue;
    if (put <= 0)
      return false;
    data += put;
    size -= static_cast<size_t>(put);
  }
  return true;
}
#endif

}  // namespace

Dict NewDict() {
  return CefDictionaryValue::Create();
}

std::string ToJSON(CefRefPtr<CefValue> value) {
  if (!value || value->GetType() == VTYPE_INVALID)
    return "null";
  return CefWriteJSON(value, JSON_WRITER_DEFAULT).ToString();
}

Channel* Channel::Get() {
  return g_channel;
}

Channel* Channel::Open() {
  g_channel = new Channel;
#if defined(_WIN32)
  HANDLE self = GetCurrentProcess();
  HANDLE in = GetStdHandle(STD_INPUT_HANDLE);
  HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
  // Private, non-inheritable copies for the protocol.
  DuplicateHandle(self, in, self, &g_channel->in_, 0, FALSE, DUPLICATE_SAME_ACCESS);
  DuplicateHandle(self, out, self, &g_channel->out_, 0, FALSE, DUPLICATE_SAME_ACCESS);
  HANDLE nul = CreateFileW(L"NUL", GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, nullptr,
                           OPEN_EXISTING, 0, nullptr);
  SetStdHandle(STD_INPUT_HANDLE, nul);
  SetStdHandle(STD_OUTPUT_HANDLE, GetStdHandle(STD_ERROR_HANDLE));
  CloseHandle(in);
  CloseHandle(out);
#else
  // Engine children inherit fds 0 and 1, so failing to move the protocol
  // off them must stop the host rather than leak the channel.
  g_channel->in_ = fcntl(0, F_DUPFD_CLOEXEC, 3);
  g_channel->out_ = fcntl(1, F_DUPFD_CLOEXEC, 3);
  int null_fd = open("/dev/null", O_RDONLY);
  if (g_channel->in_ < 0 || g_channel->out_ < 0 || null_fd < 0 || dup2(null_fd, 0) < 0 ||
      dup2(2, 1) < 0) {
    fprintf(stderr, "neutron: cannot move the protocol channel off stdin and stdout\n");
    _exit(70);
  }
  close(null_fd);
#endif
  return g_channel;
}

void Channel::Start(std::function<void(int, const std::string&, Dict)> on_request,
                    std::function<void()> on_close) {
  on_request_ = std::move(on_request);
  on_close_ = std::move(on_close);
  std::thread([this] { ReadLoop(); }).detach();
}

void Channel::ReadLoop() {
  std::vector<char> buffer;
  for (;;) {
    unsigned char header[4];
    if (!ReadAll(in_, reinterpret_cast<char*>(header), 4))
      break;
    uint32_t size = header[0] | (header[1] << 8) | (header[2] << 16) |
                    (static_cast<uint32_t>(header[3]) << 24);
    if (size > kMaxFrame)
      break;
    buffer.resize(size);
    if (size && !ReadAll(in_, buffer.data(), size))
      break;
    CefRefPtr<CefValue> value =
        CefParseJSON(std::string(buffer.data(), size), JSON_PARSER_RFC);
    if (!value || value->GetType() != VTYPE_DICTIONARY)
      break;
    CefPostTask(TID_UI, base::BindOnce(&Channel::Dispatch, base::Unretained(this),
                                       value->GetDictionary()));
  }
  CefPostTask(TID_UI, base::BindOnce([](Channel* self) { self->on_close_(); },
                                     base::Unretained(this)));
}

void Channel::Dispatch(Dict message) {
  if (message->HasKey("method")) {
    int id = message->GetInt("id");
    Dict params = message->GetType("params") == VTYPE_DICTIONARY
                      ? message->GetDictionary("params")
                      : NewDict();
    on_request_(id, message->GetString("method").ToString(), params);
    return;
  }
  if (message->HasKey("id")) {
    std::function<void(Dict)> done;
    {
      std::lock_guard<std::mutex> lock(id_mutex_);
      auto it = pending_.find(message->GetInt("id"));
      if (it == pending_.end())
        return;
      done = std::move(it->second);
      pending_.erase(it);
    }
    done(message);
  }
  // The controller sends no events in protocol version 1.
}

void Channel::Send(Dict message) {
  CefRefPtr<CefValue> value = CefValue::Create();
  value->SetDictionary(message);
  std::string json = ToJSON(value);
  if (json.size() > kMaxFrame) {
    fprintf(stderr, "neutron: dropped a %zu-byte message over the frame limit\n", json.size());
    return;
  }
  uint32_t size = static_cast<uint32_t>(json.size());
  char header[4] = {static_cast<char>(size & 0xff), static_cast<char>((size >> 8) & 0xff),
                    static_cast<char>((size >> 16) & 0xff), static_cast<char>(size >> 24)};
  std::lock_guard<std::mutex> lock(write_mutex_);
  if (WriteAll(out_, header, 4))
    WriteAll(out_, json.data(), json.size());
}

void Channel::Event(const std::string& name, Dict params) {
  Dict message = NewDict();
  message->SetString("event", name);
  message->SetDictionary("params", params ? params : NewDict());
  Send(message);
}

void Channel::Respond(int id, Dict result) {
  Dict message = NewDict();
  message->SetInt("id", id);
  message->SetDictionary("result", result ? result : NewDict());
  Send(message);
}

void Channel::Fail(int id, const std::string& code, const std::string& text) {
  Dict error = NewDict();
  error->SetString("code", code);
  error->SetString("message", text);
  Dict message = NewDict();
  message->SetInt("id", id);
  message->SetDictionary("error", error);
  Send(message);
}

void Channel::Request(const std::string& method, Dict params, std::function<void(Dict)> done) {
  Dict message = NewDict();
  {
    std::lock_guard<std::mutex> lock(id_mutex_);
    int id = next_id_++;
    pending_[id] = std::move(done);
    message->SetInt("id", id);
  }
  message->SetString("method", method);
  message->SetDictionary("params", params ? params : NewDict());
  Send(message);
}

}  // namespace neutron
