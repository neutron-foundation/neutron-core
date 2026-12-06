#include "channel.h"

#include <errno.h>
#include <fcntl.h>
#include <glib-unix.h>
#include <string.h>
#include <unistd.h>

#define MAX_FRAME (16u * 1024 * 1024)

typedef struct {
  ChannelResponseFn done;
  gpointer data;
} Pending;

static int in_fd = -1;
static int out_fd = -1;
static GByteArray *buffer;
static ChannelRequestFn on_request_fn;
static void (*on_close_fn)(void);
static gboolean closed;
static gint64 next_id = 1;
static GHashTable *pending;  // gint64* -> Pending*

void channel_open(void) {
  in_fd = fcntl(0, F_DUPFD_CLOEXEC, 3);
  out_fd = fcntl(1, F_DUPFD_CLOEXEC, 3);
  int null_fd = open("/dev/null", O_RDONLY);
  dup2(null_fd, 0);
  close(null_fd);
  dup2(2, 1);
}

static void close_channel(void) {
  if (closed)
    return;
  closed = TRUE;
  on_close_fn();
}

static void dispatch(JsonObject *message) {
  if (json_object_has_member(message, "method")) {
    gint64 id = json_object_get_int_member_with_default(message, "id", 0);
    const char *method = json_object_get_string_member_with_default(message, "method", "");
    JsonNode *params_node = json_object_get_member(message, "params");
    JsonObject *params = params_node && JSON_NODE_HOLDS_OBJECT(params_node)
                             ? json_object_ref(json_node_get_object(params_node))
                             : json_object_new();
    on_request_fn(id, method, params);
    json_object_unref(params);
    return;
  }
  if (json_object_has_member(message, "id")) {
    gint64 id = json_object_get_int_member_with_default(message, "id", 0);
    Pending *p = g_hash_table_lookup(pending, &id);
    if (!p)
      return;
    g_hash_table_steal(pending, &id);
    p->done(message, p->data);
    g_free(p);
  }
  // The controller sends no events in protocol version 1.
}

// Parses every complete frame in the buffer. Returns FALSE on a bad frame.
static gboolean drain(void) {
  while (buffer->len >= 4) {
    const guint8 *h = buffer->data;
    guint32 size = h[0] | (h[1] << 8) | (h[2] << 16) | ((guint32)h[3] << 24);
    if (size > MAX_FRAME)
      return FALSE;
    if (buffer->len < 4 + size)
      break;
    JsonParser *parser = json_parser_new();
    gboolean ok = json_parser_load_from_data(parser, (const char *)buffer->data + 4, size, NULL);
    JsonNode *root = ok ? json_parser_get_root(parser) : NULL;
    if (!root || !JSON_NODE_HOLDS_OBJECT(root)) {
      g_object_unref(parser);
      return FALSE;
    }
    JsonObject *message = json_object_ref(json_node_get_object(root));
    g_object_unref(parser);
    g_byte_array_remove_range(buffer, 0, 4 + size);
    dispatch(message);
    json_object_unref(message);
    if (closed)
      return FALSE;
  }
  return TRUE;
}

static gboolean on_readable(gint fd, GIOCondition condition, gpointer data) {
  (void)condition;
  (void)data;
  guint8 chunk[65536];
  for (;;) {
    ssize_t got = read(fd, chunk, sizeof chunk);
    if (got > 0) {
      g_byte_array_append(buffer, chunk, (guint)got);
      if ((size_t)got < sizeof chunk)
        break;
      continue;
    }
    if (got < 0 && errno == EINTR)
      continue;
    if (got < 0 && (errno == EAGAIN || errno == EWOULDBLOCK))
      break;
    // End of input or a read error.
    drain();
    close_channel();
    return G_SOURCE_REMOVE;
  }
  if (!drain()) {
    close_channel();
    return G_SOURCE_REMOVE;
  }
  return G_SOURCE_CONTINUE;
}

void channel_start(ChannelRequestFn on_request, void (*on_close)(void)) {
  on_request_fn = on_request;
  on_close_fn = on_close;
  buffer = g_byte_array_new();
  pending = g_hash_table_new_full(g_int64_hash, g_int64_equal, g_free, NULL);
  g_unix_set_fd_nonblocking(in_fd, TRUE, NULL);
  g_unix_fd_add(in_fd, G_IO_IN | G_IO_HUP | G_IO_ERR, on_readable, NULL);
}

static gboolean write_all(const char *data, size_t size) {
  while (size > 0) {
    ssize_t put = write(out_fd, data, size);
    if (put < 0 && errno == EINTR)
      continue;
    if (put <= 0)
      return FALSE;
    data += put;
    size -= (size_t)put;
  }
  return TRUE;
}

static void send_message(JsonObject *message) {
  JsonNode *node = json_node_new(JSON_NODE_OBJECT);
  json_node_take_object(node, message);
  gsize length = 0;
  char *json = json_to_string(node, FALSE);
  length = strlen(json);
  json_node_unref(node);
  // A frame over the limit would end the controller's channel; drop it.
  if (length > MAX_FRAME) {
    g_printerr("neutron: dropping a %zu-byte message over the frame limit\n", (size_t)length);
    g_free(json);
    return;
  }
  guint32 size = (guint32)length;
  char header[4] = {(char)(size & 0xff), (char)((size >> 8) & 0xff), (char)((size >> 16) & 0xff),
                    (char)(size >> 24)};
  if (write_all(header, 4))
    write_all(json, length);
  g_free(json);
}

void channel_event(const char *name, JsonObject *params) {
  JsonObject *message = json_object_new();
  json_object_set_string_member(message, "event", name);
  json_object_set_object_member(message, "params", params ? params : json_object_new());
  send_message(message);
}

void channel_respond(gint64 id, JsonObject *result) {
  JsonObject *message = json_object_new();
  json_object_set_int_member(message, "id", id);
  json_object_set_object_member(message, "result", result ? result : json_object_new());
  send_message(message);
}

void channel_fail(gint64 id, const char *code, const char *text) {
  JsonObject *error = json_object_new();
  json_object_set_string_member(error, "code", code);
  json_object_set_string_member(error, "message", text);
  JsonObject *message = json_object_new();
  json_object_set_int_member(message, "id", id);
  json_object_set_object_member(message, "error", error);
  send_message(message);
}

void channel_request(const char *method, JsonObject *params, ChannelResponseFn done, gpointer data) {
  gint64 id = next_id++;
  Pending *p = g_new0(Pending, 1);
  p->done = done;
  p->data = data;
  g_hash_table_insert(pending, g_memdup2(&id, sizeof id), p);
  JsonObject *message = json_object_new();
  json_object_set_int_member(message, "id", id);
  json_object_set_string_member(message, "method", method);
  json_object_set_object_member(message, "params", params ? params : json_object_new());
  send_message(message);
}
