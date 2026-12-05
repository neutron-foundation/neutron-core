// The controller channel: framed JSON over the pipes the controller gave this
// process as stdin and stdout. See docs/protocol.md. Everything here runs on
// the GLib main thread.
#pragma once

#include <json-glib/json-glib.h>

G_BEGIN_DECLS

typedef void (*ChannelRequestFn)(gint64 id, const char *method, JsonObject *params);
// response is the whole response object, holding "result" or "error".
typedef void (*ChannelResponseFn)(JsonObject *response, gpointer data);

// Moves the protocol pipes off stdin and stdout so that engine child
// processes, which inherit the standard streams, cannot write to them. Call
// once before the engine starts.
void channel_open(void);

// Starts reading on the main loop. on_close runs once at end of input or on
// a malformed frame.
void channel_start(ChannelRequestFn on_request, void (*on_close)(void));

// These take ownership of params and result, which may be NULL.
void channel_event(const char *name, JsonObject *params);
void channel_respond(gint64 id, JsonObject *result);
void channel_fail(gint64 id, const char *code, const char *message);
void channel_request(const char *method, JsonObject *params, ChannelResponseFn done, gpointer data);

G_END_DECLS
