// Neutron's WebKitGTK core host (GTK 4, WebKitGTK 6.0). See docs/protocol.md
// for the contract it serves; it behaves like the Chromium host in
// cores/cef-host.

#include <errno.h>
#include <gtk/gtk.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <webkit/webkit.h>

#include "bridge.h"  // kBridgeScript, generated from src/bridge.js
#include "channel.h"

#define PROTOCOL_VERSION 1
#define PARTICLE_ORIGIN "particle://app"

// ---------------------------------------------------------------------------
// Settings, read from --neutron-* switches.

static struct {
  char *particle;
  char *profile;
  char *content;     // canonical path, or NULL
  GPtrArray *allowed_origins;  // char*, always includes particle://app
  gboolean test_hooks;
  gboolean no_sandbox;
} settings;

// Origin of a URL as "scheme://host[:port]", or NULL when it has none.
static char *origin_of(const char *url) {
  if (!url)
    return NULL;
  GUri *uri = g_uri_parse(url, G_URI_FLAGS_ENCODED, NULL);
  if (!uri)
    return NULL;
  const char *scheme = g_uri_get_scheme(uri);
  const char *host = g_uri_get_host(uri);
  char *origin = NULL;
  if (scheme && host && *host) {
    char *s = g_ascii_strdown(scheme, -1);
    char *h = g_ascii_strdown(host, -1);
    int port = g_uri_get_port(uri);
    if ((port == 80 && (!strcmp(s, "http") || !strcmp(s, "ws"))) ||
        (port == 443 && (!strcmp(s, "https") || !strcmp(s, "wss"))))
      port = -1;
    const char *open = strchr(h, ':') ? "[" : "";
    const char *close = strchr(h, ':') ? "]" : "";
    origin = port > 0 ? g_strdup_printf("%s://%s%s%s:%d", s, open, h, close, port)
                      : g_strdup_printf("%s://%s%s%s", s, open, h, close);
    g_free(s);
    g_free(h);
  }
  g_uri_unref(uri);
  return origin;
}

static gboolean allows_bridge(const char *url) {
  char *origin = origin_of(url);
  gboolean allowed = FALSE;
  for (guint i = 0; origin && i < settings.allowed_origins->len; i++)
    if (!strcmp(origin, g_ptr_array_index(settings.allowed_origins, i)))
      allowed = TRUE;
  g_free(origin);
  return allowed;
}

static char *json_string_literal(const char *s) {
  JsonNode *node = json_node_new(JSON_NODE_VALUE);
  json_node_set_string(node, s);
  char *out = json_to_string(node, FALSE);
  json_node_unref(node);
  return out;
}

static char *node_to_json(JsonNode *node) {
  if (!node)
    return g_strdup("null");
  return json_to_string(node, FALSE);
}

static JsonNode *parse_json(const char *text) {
  JsonParser *parser = json_parser_new();
  JsonNode *node = NULL;
  if (text && json_parser_load_from_data(parser, text, -1, NULL) && json_parser_get_root(parser))
    node = json_node_copy(json_parser_get_root(parser));
  g_object_unref(parser);
  return node ? node : json_node_init_null(json_node_alloc());
}

// ---------------------------------------------------------------------------
// particle://app serves the particle's content directory.

// Percent-decodes a URL path, leaving %2F and %5C encoded like Chromium does,
// so an encoded separator never becomes a path separator. NULL on %00.
static char *decode_path(const char *path) {
  GString *out = g_string_new(NULL);
  for (const char *p = path; *p; p++) {
    if (p[0] == '%' && g_ascii_isxdigit(p[1]) && g_ascii_isxdigit(p[2])) {
      int c = g_ascii_xdigit_value(p[1]) * 16 + g_ascii_xdigit_value(p[2]);
      if (c == 0) {
        g_string_free(out, TRUE);
        return NULL;
      }
      if (c != '/' && c != '\\') {
        g_string_append_c(out, (char)c);
        p += 2;
        continue;
      }
    }
    g_string_append_c(out, *p);
  }
  return g_string_free(out, FALSE);
}

static void finish_not_found(WebKitURISchemeRequest *request) {
  static const char body[] = "Not found";
  GInputStream *stream = g_memory_input_stream_new_from_data(body, sizeof body - 1, NULL);
  WebKitURISchemeResponse *response = webkit_uri_scheme_response_new(stream, sizeof body - 1);
  webkit_uri_scheme_response_set_status(response, 404, "Not Found");
  webkit_uri_scheme_response_set_content_type(response, "text/plain");
  webkit_uri_scheme_request_finish_with_response(request, response);
  g_object_unref(response);
  g_object_unref(stream);
}

static void on_particle_request(WebKitURISchemeRequest *request, gpointer data) {
  (void)data;
  GUri *uri = g_uri_parse(webkit_uri_scheme_request_get_uri(request), G_URI_FLAGS_ENCODED, NULL);
  if (!uri || !settings.content || g_strcmp0(g_uri_get_host(uri), "app") != 0) {
    if (uri)
      g_uri_unref(uri);
    finish_not_found(request);
    return;
  }
  char *path = decode_path(g_uri_get_path(uri));
  g_uri_unref(uri);
  if (!path) {
    finish_not_found(request);
    return;
  }
  if (!*path || !strcmp(path, "/")) {
    g_free(path);
    path = g_strdup("/index.html");
  }

  // Resolve symlinks, then require the result to stay inside the root.
  char *joined = g_strconcat(settings.content, path, NULL);
  g_free(path);
  char resolved[PATH_MAX];
  gboolean ok = realpath(joined, resolved) != NULL;
  g_free(joined);
  size_t root_len = strlen(settings.content);
  struct stat st;
  if (!ok || strncmp(resolved, settings.content, root_len) != 0 || resolved[root_len] != '/' ||
      stat(resolved, &st) != 0 || !S_ISREG(st.st_mode)) {
    finish_not_found(request);
    return;
  }

  GFile *file = g_file_new_for_path(resolved);
  GFileInputStream *stream = g_file_read(file, NULL, NULL);
  g_object_unref(file);
  if (!stream) {
    finish_not_found(request);
    return;
  }
  char *type = g_content_type_guess(resolved, NULL, 0, NULL);
  char *mime = type ? g_content_type_get_mime_type(type) : NULL;
  WebKitURISchemeResponse *response =
      webkit_uri_scheme_response_new(G_INPUT_STREAM(stream), (gint64)st.st_size);
  webkit_uri_scheme_response_set_status(response, 200, "OK");
  webkit_uri_scheme_response_set_content_type(response, mime ? mime : "application/octet-stream");
  webkit_uri_scheme_request_finish_with_response(request, response);
  g_object_unref(response);
  g_object_unref(stream);
  g_free(mime);
  g_free(type);
}

// ---------------------------------------------------------------------------
// Windows and the page bridge.

typedef struct {
  gint64 id;
  GtkWindow *window;
  WebKitWebView *view;
} Window;

static WebKitWebContext *web_context;
static WebKitNetworkSession *network_session;
static WebKitUserScript *bridge_script;
static char *bridge_token;
static GHashTable *windows;  // gint64* -> Window*
static gint64 next_window = 1;
static gboolean quitting;
static gboolean done;

static Window *window_for(gint64 id) {
  return g_hash_table_lookup(windows, &id);
}

static void quit_if_done(void) {
  if (quitting && g_hash_table_size(windows) == 0)
    done = TRUE;
}

static void quit(void) {
  quitting = TRUE;
  GList *list = g_hash_table_get_values(windows);
  for (GList *l = list; l; l = l->next)
    gtk_window_destroy(((Window *)l->data)->window);
  g_list_free(list);
  quit_if_done();
}

typedef struct {
  WebKitScriptMessageReply *reply;
  JSCContext *context;
} PendingInvoke;

static void on_invoke_response(JsonObject *response, gpointer data) {
  PendingInvoke *p = data;
  JsonNode *result = json_object_get_member(response, "result");
  if (result && JSON_NODE_HOLDS_OBJECT(result)) {
    JsonNode *value = json_object_get_member(json_node_get_object(result), "value");
    char *json = node_to_json(value);
    JSCValue *reply = jsc_value_new_string(p->context, json);
    webkit_script_message_reply_return_value(p->reply, reply);
    g_object_unref(reply);
    g_free(json);
  } else {
    JsonNode *error = json_object_get_member(response, "error");
    const char *text = error && JSON_NODE_HOLDS_OBJECT(error)
                           ? json_object_get_string_member_with_default(
                                 json_node_get_object(error), "message", "")
                           : "";
    webkit_script_message_reply_return_error_message(p->reply, *text ? text : "invoke failed");
  }
  webkit_script_message_reply_unref(p->reply);
  g_object_unref(p->context);
  g_free(p);
}

static gboolean on_script_message(WebKitUserContentManager *manager,
                                  JSCValue *value,
                                  WebKitScriptMessageReply *reply,
                                  gpointer data) {
  (void)manager;
  Window *w = data;
  // The origin check is the security boundary: the message handler is
  // reachable from every frame of every page in this view, so check the
  // token (only the bridge closure in the main frame has it) and the main
  // frame's current URL.
  const char *url = webkit_web_view_get_uri(w->view);
  if (!allows_bridge(url) || !jsc_value_is_string(value)) {
    webkit_script_message_reply_return_error_message(reply, "denied");
    return TRUE;
  }
  char *text = jsc_value_to_string(value);
  JsonNode *root = parse_json(text);
  g_free(text);
  JsonObject *message = JSON_NODE_HOLDS_OBJECT(root) ? json_node_get_object(root) : NULL;
  if (!message ||
      g_strcmp0(json_object_get_string_member_with_default(message, "token", ""), bridge_token)) {
    webkit_script_message_reply_return_error_message(reply, message ? "denied" : "bad request");
    json_node_unref(root);
    return TRUE;
  }
  const char *type = json_object_get_string_member_with_default(message, "type", "");
  if (strcmp(type, "invoke") && strcmp(type, "send")) {
    webkit_script_message_reply_return_error_message(reply, "bad request");
    json_node_unref(root);
    return TRUE;
  }
  gboolean is_send = !strcmp(type, "send");
  JsonObject *params = json_object_new();
  json_object_set_int_member(params, "windowId", w->id);
  json_object_set_string_member(params, "channel",
                                json_object_get_string_member_with_default(message, "channel", ""));
  JsonNode *payload = json_object_get_member(message, "payload");
  json_object_set_member(params, "payload",
                         payload ? json_node_copy(payload) : json_node_init_null(json_node_alloc()));
  char *origin = origin_of(url);
  json_object_set_string_member(params, "origin", origin);
  g_free(origin);
  json_node_unref(root);

  if (is_send) {
    channel_event("ipc.message", params);
    JSCValue *empty = jsc_value_new_string(jsc_value_get_context(value), "");
    webkit_script_message_reply_return_value(reply, empty);
    g_object_unref(empty);
    return TRUE;
  }
  PendingInvoke *p = g_new0(PendingInvoke, 1);
  p->reply = webkit_script_message_reply_ref(reply);
  p->context = g_object_ref(jsc_value_get_context(value));
  channel_request("ipc.invoke", params, on_invoke_response, p);
  return TRUE;
}

static void on_load_changed(WebKitWebView *view, WebKitLoadEvent event, gpointer data) {
  Window *w = data;
  if (event != WEBKIT_LOAD_FINISHED)
    return;
  JsonObject *params = json_object_new();
  json_object_set_int_member(params, "windowId", w->id);
  json_object_set_string_member(params, "url", webkit_web_view_get_uri(view));
  channel_event("webview.loaded", params);
}

// Particles open windows through window.create; page popups are blocked.
static GtkWidget *on_create(WebKitWebView *view, WebKitNavigationAction *action, gpointer data) {
  (void)view;
  (void)action;
  (void)data;
  return NULL;
}

static void on_view_close(WebKitWebView *view, gpointer data) {
  (void)view;
  gtk_window_destroy(((Window *)data)->window);
}

static void on_window_destroy(GtkWidget *widget, gpointer data) {
  (void)widget;
  Window *w = data;
  gint64 id = w->id;
  g_hash_table_remove(windows, &id);
  g_free(w);
  JsonObject *params = json_object_new();
  json_object_set_int_member(params, "windowId", id);
  channel_event("window.closed", params);
  quit_if_done();
}

static Window *create_window(const char *url, const char *title, int width, int height, gboolean show) {
  Window *w = g_new0(Window, 1);
  w->id = next_window++;

  // One content manager per view, so a script message names its view.
  WebKitUserContentManager *manager = webkit_user_content_manager_new();
  webkit_user_content_manager_add_script(manager, bridge_script);
  g_signal_connect(manager, "script-message-with-reply-received::neutron",
                   G_CALLBACK(on_script_message), w);
  webkit_user_content_manager_register_script_message_handler_with_reply(manager, "neutron", NULL);

  WebKitSettings *view_settings = webkit_settings_new();
  webkit_settings_set_javascript_can_open_windows_automatically(view_settings, FALSE);
  webkit_settings_set_enable_developer_extras(view_settings, FALSE);

  w->view = WEBKIT_WEB_VIEW(g_object_new(WEBKIT_TYPE_WEB_VIEW, "web-context", web_context,
                                         "network-session", network_session,
                                         "user-content-manager", manager, "settings",
                                         view_settings, NULL));
  g_object_unref(manager);
  g_object_unref(view_settings);
  g_signal_connect(w->view, "load-changed", G_CALLBACK(on_load_changed), w);
  g_signal_connect(w->view, "create", G_CALLBACK(on_create), w);
  g_signal_connect(w->view, "close", G_CALLBACK(on_view_close), w);

  w->window = GTK_WINDOW(gtk_window_new());
  gtk_window_set_title(w->window, title);
  gtk_window_set_default_size(w->window, width, height);
  gtk_window_set_child(w->window, GTK_WIDGET(w->view));
  g_signal_connect(w->window, "destroy", G_CALLBACK(on_window_destroy), w);
  g_hash_table_insert(windows, g_memdup2(&w->id, sizeof w->id), w);

  webkit_web_view_load_uri(w->view, url);
  if (show)
    gtk_window_present(w->window);
  return w;
}

// ---------------------------------------------------------------------------
// Controller requests.

// GtkFileChooserNative uses the desktop portal where there is one. It is
// deprecated since GTK 4.10 in favor of GtkFileDialog, which GTK 4.8 (Debian
// 12) lacks.
G_GNUC_BEGIN_IGNORE_DEPRECATIONS
static void on_file_dialog(GtkNativeDialog *dialog, int response, gpointer data) {
  gint64 id = GPOINTER_TO_SIZE(data);
  JsonArray *paths = json_array_new();
  if (response == GTK_RESPONSE_ACCEPT) {
    GListModel *files = gtk_file_chooser_get_files(GTK_FILE_CHOOSER(dialog));
    for (guint i = 0; files && i < g_list_model_get_n_items(files); i++) {
      GFile *file = g_list_model_get_item(files, i);
      char *path = g_file_get_path(file);
      if (path)
        json_array_add_string_element(paths, path);
      g_free(path);
      g_object_unref(file);
    }
    if (files)
      g_object_unref(files);
  }
  JsonObject *out = json_object_new();
  json_object_set_array_member(out, "paths", paths);
  channel_respond(id, out);
  gtk_native_dialog_destroy(dialog);
  g_object_unref(dialog);
}

static void open_file_dialog(gint64 id, Window *w, JsonObject *p) {
  gboolean directory = json_object_get_boolean_member_with_default(p, "directory", FALSE);
  GtkFileChooserNative *dialog = gtk_file_chooser_native_new(
      json_object_get_string_member_with_default(p, "title", NULL), w->window,
      directory ? GTK_FILE_CHOOSER_ACTION_SELECT_FOLDER : GTK_FILE_CHOOSER_ACTION_OPEN, NULL, NULL);
  gtk_native_dialog_set_modal(GTK_NATIVE_DIALOG(dialog), TRUE);
  if (!directory)
    gtk_file_chooser_set_select_multiple(
        GTK_FILE_CHOOSER(dialog), json_object_get_boolean_member_with_default(p, "multiple", FALSE));
  g_signal_connect(dialog, "response", G_CALLBACK(on_file_dialog), GSIZE_TO_POINTER(id));
  gtk_native_dialog_show(GTK_NATIVE_DIALOG(dialog));
}
G_GNUC_END_IGNORE_DEPRECATIONS

static void on_test_evaluate(GObject *source, GAsyncResult *result, gpointer data) {
  gint64 id = GPOINTER_TO_SIZE(data);
  GError *error = NULL;
  JSCValue *value =
      webkit_web_view_call_async_javascript_function_finish(WEBKIT_WEB_VIEW(source), result, &error);
  if (!value) {
    channel_fail(id, "internal", error ? error->message : "evaluation failed");
    g_clear_error(&error);
    return;
  }
  char *json = jsc_value_is_undefined(value) ? NULL : jsc_value_to_json(value, 0);
  JsonObject *out = json_object_new();
  json_object_set_member(out, "value", parse_json(json));
  channel_respond(id, out);
  g_free(json);
  g_object_unref(value);
}

static void handle_request(gint64 id, const char *method, JsonObject *p) {
  int width = (int)json_object_get_int_member_with_default(p, "width", 800);
  int height = (int)json_object_get_int_member_with_default(p, "height", 600);

  if (!strcmp(method, "window.create")) {
    JsonNode *url = json_object_get_member(p, "url");
    if (!url || json_node_get_value_type(url) != G_TYPE_STRING) {
      channel_fail(id, "bad_params", "url is required");
      return;
    }
    if (quitting) {
      channel_fail(id, "denied", "the host is quitting");
      return;
    }
    const char *title = json_object_get_string_member_with_default(p, "title", settings.particle);
    gboolean show = json_object_get_boolean_member_with_default(p, "show", TRUE);
    Window *w = create_window(json_node_get_string(url), title, width, height, show);
    JsonObject *result = json_object_new();
    json_object_set_int_member(result, "windowId", w->id);
    channel_respond(id, result);
    return;
  }
  if (!strcmp(method, "app.quit")) {
    channel_respond(id, NULL);
    quit();
    return;
  }

  static const char *window_methods[] = {"window.close", "window.setTitle", "window.focus",
                                         "webview.navigate", "webview.executeScript", "ipc.send",
                                         "dialog.openFile", "test.evaluate", NULL};
  gboolean known = FALSE;
  for (const char **m = window_methods; *m; m++)
    if (!strcmp(method, *m))
      known = TRUE;
  if (!strcmp(method, "test.evaluate") && !settings.test_hooks)
    known = FALSE;
  if (!known) {
    channel_fail(id, "unknown_method", method);
    return;
  }
  JsonNode *window_id = json_object_get_member(p, "windowId");
  if (!window_id || json_node_get_value_type(window_id) != G_TYPE_INT64) {
    channel_fail(id, "bad_params", "windowId is required");
    return;
  }
  Window *w = window_for(json_node_get_int(window_id));
  if (!w) {
    channel_fail(id, "no_window", "no such window");
    return;
  }

  if (!strcmp(method, "window.close")) {
    gtk_window_destroy(w->window);
    channel_respond(id, NULL);
  } else if (!strcmp(method, "window.setTitle")) {
    gtk_window_set_title(w->window, json_object_get_string_member_with_default(p, "title", ""));
    channel_respond(id, NULL);
  } else if (!strcmp(method, "window.focus")) {
    gtk_window_present(w->window);
    channel_respond(id, NULL);
  } else if (!strcmp(method, "webview.navigate")) {
    webkit_web_view_load_uri(w->view, json_object_get_string_member_with_default(p, "url", ""));
    channel_respond(id, NULL);
  } else if (!strcmp(method, "webview.executeScript")) {
    const char *script = json_object_get_string_member_with_default(p, "script", "");
    webkit_web_view_evaluate_javascript(w->view, script, -1, NULL, NULL, NULL, NULL, NULL);
    channel_respond(id, NULL);
  } else if (!strcmp(method, "ipc.send")) {
    // Listeners exist only in pages that passed the origin check, but the
    // main frame may have navigated since; check again before delivery.
    if (allows_bridge(webkit_web_view_get_uri(w->view))) {
      JsonObject *message = json_object_new();
      json_object_set_string_member(message, "channel",
                                    json_object_get_string_member_with_default(p, "channel", ""));
      JsonNode *payload = json_object_get_member(p, "payload");
      json_object_set_member(message, "payload",
                             payload ? json_node_copy(payload) : json_node_init_null(json_node_alloc()));
      JsonNode *node = json_node_init_object(json_node_alloc(), message);
      char *json = json_to_string(node, FALSE);
      char *script = g_strdup_printf(
          "window.__neutronDeliver && window.__neutronDeliver(%s)", json);
      webkit_web_view_evaluate_javascript(w->view, script, -1, NULL, NULL, NULL, NULL, NULL);
      g_free(script);
      g_free(json);
      json_node_unref(node);
      json_object_unref(message);
    }
    channel_respond(id, NULL);
  } else if (!strcmp(method, "dialog.openFile")) {
    open_file_dialog(id, w, p);
  } else if (!strcmp(method, "test.evaluate")) {
    // Test-only (--neutron-test-hooks): the JSON result of awaiting the
    // script in the main frame's page world.
    GVariantDict args;
    g_variant_dict_init(&args, NULL);
    g_variant_dict_insert(&args, "script", "s",
                          json_object_get_string_member_with_default(p, "script", ""));
    webkit_web_view_call_async_javascript_function(
        w->view, "return (0, eval)(script);", -1, g_variant_dict_end(&args), NULL, NULL, NULL,
        on_test_evaluate, GSIZE_TO_POINTER(id));
  }
}

// ---------------------------------------------------------------------------

static gboolean parse_switches(int argc, char **argv) {
  settings.allowed_origins = g_ptr_array_new_with_free_func(g_free);
  g_ptr_array_add(settings.allowed_origins, g_strdup(PARTICLE_ORIGIN));
  for (int i = 1; i < argc; i++) {
    const char *a = argv[i];
    if (g_str_has_prefix(a, "--neutron-particle="))
      settings.particle = g_strdup(a + strlen("--neutron-particle="));
    else if (g_str_has_prefix(a, "--neutron-profile="))
      settings.profile = g_strdup(a + strlen("--neutron-profile="));
    else if (g_str_has_prefix(a, "--neutron-content=")) {
      char resolved[PATH_MAX];
      if (realpath(a + strlen("--neutron-content="), resolved))
        settings.content = g_strdup(resolved);
    } else if (g_str_has_prefix(a, "--neutron-allow-origin=")) {
      // Store the normalized origin so "https://a.com/" matches "https://a.com".
      char *origin = origin_of(a + strlen("--neutron-allow-origin="));
      if (origin)
        g_ptr_array_add(settings.allowed_origins, origin);
    } else if (!strcmp(a, "--neutron-test-hooks"))
      settings.test_hooks = TRUE;
    else if (!strcmp(a, "--no-sandbox"))
      settings.no_sandbox = TRUE;
  }
  if (!settings.particle)
    settings.particle = g_strdup("");
  return settings.profile && *settings.profile;
}

static void build_bridge_script(void) {
  bridge_token = g_uuid_string_random();
  char *id = json_string_literal(settings.particle);
  char *token = json_string_literal(bridge_token);
  JsonArray *allowed = json_array_new();
  for (guint i = 0; i < settings.allowed_origins->len; i++)
    json_array_add_string_element(allowed, g_ptr_array_index(settings.allowed_origins, i));
  JsonNode *allowed_node = json_node_init_array(json_node_alloc(), allowed);
  char *allowed_json = json_to_string(allowed_node, FALSE);
  json_node_unref(allowed_node);
  json_array_unref(allowed);

  GString *source = g_string_new(kBridgeScript);
  g_string_replace(source, "__ID__", id, 0);
  g_string_replace(source, "__TOKEN__", token, 0);
  g_string_replace(source, "__ALLOWED__", allowed_json, 0);
  bridge_script = webkit_user_script_new(source->str, WEBKIT_USER_CONTENT_INJECT_TOP_FRAME,
                                         WEBKIT_USER_SCRIPT_INJECT_AT_DOCUMENT_START, NULL, NULL);
  g_string_free(source, TRUE);
  g_free(id);
  g_free(token);
  g_free(allowed_json);
}

int main(int argc, char **argv) {
  if (!parse_switches(argc, argv))
    return 2;
  channel_open();

  // Desktop files match windows by WM_CLASS on X11 and app_id on Wayland;
  // GTK derives both from the program name.
  if (*settings.particle)
    g_set_prgname(settings.particle);
  // WebKit's bubblewrap sandbox needs user namespaces; the launcher passes
  // --no-sandbox only where they are unavailable, as for the Chromium core.
  if (settings.no_sandbox)
    g_setenv("WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS", "1", TRUE);
  gtk_init();

  char *data_dir = g_build_filename(settings.profile, "data", NULL);
  char *cache_dir = g_build_filename(settings.profile, "cache", NULL);
  g_mkdir_with_parents(data_dir, 0700);
  g_mkdir_with_parents(cache_dir, 0700);
  // The particle's own storage: cookies, localStorage, IndexedDB, caches.
  network_session = webkit_network_session_new(data_dir, cache_dir);
  g_free(data_dir);
  g_free(cache_dir);

  web_context = webkit_web_context_new();
  webkit_web_context_register_uri_scheme(web_context, "particle", on_particle_request, NULL, NULL);
  WebKitSecurityManager *security = webkit_web_context_get_security_manager(web_context);
  webkit_security_manager_register_uri_scheme_as_secure(security, "particle");
  webkit_security_manager_register_uri_scheme_as_cors_enabled(security, "particle");

  build_bridge_script();
  windows = g_hash_table_new_full(g_int64_hash, g_int64_equal, g_free, NULL);
  channel_start(handle_request, quit);

  JsonArray *caps = json_array_new();
  const char *names[] = {"window", "webview", "ipc", "dialog"};
  for (size_t i = 0; i < G_N_ELEMENTS(names); i++)
    json_array_add_string_element(caps, names[i]);
  if (settings.test_hooks)
    json_array_add_string_element(caps, "test-hooks");
  char *version = g_strdup_printf("%u.%u.%u", webkit_get_major_version(),
                                  webkit_get_minor_version(), webkit_get_micro_version());
  JsonObject *hello = json_object_new();
  json_object_set_int_member(hello, "protocol", PROTOCOL_VERSION);
  json_object_set_string_member(hello, "engine", "webkitgtk");
  json_object_set_string_member(hello, "engineVersion", version);
  json_object_set_array_member(hello, "capabilities", caps);
  channel_event("core.hello", hello);
  g_free(version);

  while (!done)
    g_main_context_iteration(NULL, TRUE);
  return 0;
}
