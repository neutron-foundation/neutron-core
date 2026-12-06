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
  int debug_port;    // WebKit's Web Inspector on 127.0.0.1, or 0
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
  GtkWidget *menu_bar;                  // the application menu, above the page
  GtkEventController *menu_shortcuts;   // its accelerators, or NULL
  GSimpleActionGroup *menu_actions;     // its actions, held by the window
} Window;

static void attach_menu_bar(Window *w);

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

// Bridge messages over this size or nested deeper are refused, so a page
// cannot send the controller a frame over the protocol's 16 MB limit.
#define MAX_BRIDGE_REQUEST (8u * 1024 * 1024)
#define MAX_DEPTH 64
// Room for the frame's envelope under the protocol's 16 MB limit.
#define MAX_BRIDGE_FRAME (16u * 1024 * 1024 - 4096)

// Nesting depth of JSON text, counting brackets outside strings and
// stopping past limit. Checked before parsing, since json-glib parses
// recursively and a page could crash the host with deep enough nesting.
static int text_depth(const char *text, int limit) {
  int depth = 0, deepest = 0;
  gboolean in_string = FALSE;
  for (const char *c = text; *c && deepest <= limit; c++) {
    if (in_string) {
      if (*c == '\\' && c[1])
        c++;
      else if (*c == '"')
        in_string = FALSE;
    } else if (*c == '"') {
      in_string = TRUE;
    } else if (*c == '[' || *c == '{') {
      depth++;
      deepest = MAX(deepest, depth);
    } else if (*c == ']' || *c == '}') {
      depth--;
    }
  }
  return deepest;
}

static int json_depth(JsonNode *node, int limit) {
  if (limit < 0)
    return 1;
  int deepest = 0;
  if (JSON_NODE_HOLDS_OBJECT(node)) {
    GList *members = json_object_get_values(json_node_get_object(node));
    for (GList *l = members; l && deepest <= limit; l = l->next) {
      int d = json_depth(l->data, limit - 1);  // not inside MAX, which evaluates it twice
      deepest = MAX(deepest, d);
    }
    g_list_free(members);
    return deepest + 1;
  }
  if (JSON_NODE_HOLDS_ARRAY(node)) {
    JsonArray *a = json_node_get_array(node);
    for (guint i = 0; i < json_array_get_length(a) && deepest <= limit; i++) {
      int d = json_depth(json_array_get_element(a, i), limit - 1);
      deepest = MAX(deepest, d);
    }
    return deepest + 1;
  }
  return 0;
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
  if (strlen(text) > MAX_BRIDGE_REQUEST) {
    g_free(text);
    webkit_script_message_reply_return_error_message(reply, "request too large");
    return TRUE;
  }
  if (text_depth(text, MAX_DEPTH) > MAX_DEPTH) {
    g_free(text);
    webkit_script_message_reply_return_error_message(reply, "bad request");
    return TRUE;
  }
  JsonNode *root = parse_json(text);
  g_free(text);
  JsonObject *message = root && JSON_NODE_HOLDS_OBJECT(root) && json_depth(root, MAX_DEPTH) <= MAX_DEPTH
                            ? json_node_get_object(root)
                            : NULL;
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
  // Serializing escapes characters, so a request under the cap can still
  // make a frame over the protocol's limit, which would end the particle.
  JsonNode *sized = json_node_init_object(json_node_alloc(), params);
  char *serialized = json_to_string(sized, FALSE);
  gboolean too_large = strlen(serialized) > MAX_BRIDGE_FRAME;
  g_free(serialized);
  json_node_unref(sized);
  if (too_large) {
    json_object_unref(params);
    webkit_script_message_reply_return_error_message(reply, "request too large");
    return TRUE;
  }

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

static void popup_close_for_window(gint64 id);

static void on_window_destroy(GtkWidget *widget, gpointer data) {
  (void)widget;
  Window *w = data;
  gint64 id = w->id;
  // Closing a window dismisses its popup, before the view goes.
  popup_close_for_window(id);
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
  webkit_settings_set_enable_developer_extras(view_settings, settings.debug_port != 0);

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
  // The menu bar row (hidden without an application menu), then the page.
  GtkWidget *column = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
  w->menu_bar = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 0);
  gtk_box_append(GTK_BOX(column), w->menu_bar);
  gtk_widget_set_vexpand(GTK_WIDGET(w->view), TRUE);
  gtk_box_append(GTK_BOX(column), GTK_WIDGET(w->view));
  gtk_window_set_child(w->window, column);
  attach_menu_bar(w);
  g_signal_connect(w->window, "destroy", G_CALLBACK(on_window_destroy), w);
  g_hash_table_insert(windows, g_memdup2(&w->id, sizeof w->id), w);

  webkit_web_view_load_uri(w->view, url);
  if (show)
    gtk_window_present(w->window);
  return w;
}

// ---------------------------------------------------------------------------
// menu.setApplicationMenu: a row of menu buttons at the top of every window,
// one per top-level submenu, with shortcuts for the items' accelerators. The
// menu is host-wide; each window has its own actions ("appmenu.c<n>"), so a
// click reports the window it came from.

enum { ITEM_SEPARATOR, ITEM_NORMAL, ITEM_CHECKBOX, ITEM_SUBMENU, ITEM_ROLE };

typedef struct AppItem {
  int kind;
  char *label, *id, *role;
  gboolean enabled, checked;
  gboolean visible;    // FALSE: not shown, but its accelerator still works
  gboolean has_accel;  // a key to show
  gboolean bind;       // and to bind as a shortcut
  guint keyval;
  GdkModifierType mods;
  char *key;           // the protocol's lowercase key name, for test.appMenu
  GPtrArray *items;    // AppItem*, for submenus
  int command;
} AppItem;

static GPtrArray *app_menu;       // AppItem*, the top-level submenus
static GPtrArray *app_commands;   // command -> AppItem* (not owned)

static void app_item_free(gpointer data) {
  AppItem *item = data;
  g_free(item->label);
  g_free(item->id);
  g_free(item->role);
  g_free(item->key);
  if (item->items)
    g_ptr_array_unref(item->items);
  g_free(item);
}

// Parses an accelerator such as "CmdOrCtrl+Shift+N" (docs/protocol.md).
// FALSE when malformed. Cmd and Super bind no key here (*has_key FALSE).
static gboolean parse_accelerator(const char *text, AppItem *item, gboolean *has_key) {
  char *copy = g_strdup(text);
  // "Ctrl++" and a bare "+" end in the + key.
  gboolean bare_plus = !strcmp(copy, "+");
  gboolean plus_key = bare_plus || g_str_has_suffix(copy, "++");
  if (plus_key)
    copy[strlen(copy) - (bare_plus ? 1 : 2)] = 0;
  char **parts = *copy ? g_strsplit(copy, "+", -1) : g_new0(char *, 1);
  guint n = g_strv_length(parts);
  gboolean ok = FALSE;
  GdkModifierType mods = 0;
  *has_key = TRUE;
  const char *key_part = plus_key ? "+" : (n ? parts[n - 1] : "");
  guint mod_count = plus_key ? n : (n ? n - 1 : 0);
  for (guint i = 0; i < mod_count; i++) {
    char *m = g_ascii_strdown(parts[i], -1);
    if (!strcmp(m, "cmdorctrl") || !strcmp(m, "commandorcontrol") || !strcmp(m, "ctrl") || !strcmp(m, "control"))
      mods |= GDK_CONTROL_MASK;
    else if (!strcmp(m, "alt") || !strcmp(m, "option"))
      mods |= GDK_ALT_MASK;
    else if (!strcmp(m, "shift"))
      mods |= GDK_SHIFT_MASK;
    else if (!strcmp(m, "cmd") || !strcmp(m, "command") || !strcmp(m, "super") || !strcmp(m, "meta"))
      *has_key = FALSE;
    else {
      g_free(m);
      goto out;
    }
    g_free(m);
  }
  if (!*key_part)
    goto out;
  char *key = g_ascii_strdown(key_part, -1);
  static const struct { const char *name, *canonical; guint keyval; } named[] = {
      {"enter", "enter", GDK_KEY_Return}, {"return", "enter", GDK_KEY_Return},
      {"tab", "tab", GDK_KEY_Tab}, {"space", "space", GDK_KEY_space},
      {"backspace", "backspace", GDK_KEY_BackSpace}, {"delete", "delete", GDK_KEY_Delete},
      {"escape", "escape", GDK_KEY_Escape}, {"esc", "escape", GDK_KEY_Escape},
      {"up", "up", GDK_KEY_Up}, {"down", "down", GDK_KEY_Down}, {"left", "left", GDK_KEY_Left},
      {"right", "right", GDK_KEY_Right}, {"home", "home", GDK_KEY_Home}, {"end", "end", GDK_KEY_End},
      {"pageup", "pageup", GDK_KEY_Page_Up}, {"pagedown", "pagedown", GDK_KEY_Page_Down},
      {"plus", "plus", GDK_KEY_plus}, {"+", "plus", GDK_KEY_plus}};
  guint keyval = 0;
  const char *canonical = key;
  for (size_t i = 0; i < G_N_ELEMENTS(named); i++)
    if (!strcmp(key, named[i].name)) {
      keyval = named[i].keyval;
      canonical = named[i].canonical;
    }
  if (!keyval && key[0] == 'f' && key[1] && strlen(key) <= 3 && strspn(key + 1, "0123456789") == strlen(key + 1)) {
    int f = atoi(key + 1);
    if (f >= 1 && f <= 24)
      keyval = GDK_KEY_F1 + f - 1;
  } else if (!keyval && strlen(key) == 1 && g_ascii_isprint(key[0]) && key[0] != ' ') {
    keyval = gdk_unicode_to_keyval((guint32)key[0]);
  }
  if (keyval) {
    item->keyval = keyval;
    item->mods = mods;
    g_free(item->key);
    item->key = g_strdup(canonical);
    ok = TRUE;
  }
  g_free(key);
out:
  g_strfreev(parts);
  g_free(copy);
  return ok;
}

// Roles this host carries out. about, hide, hideOthers, and unhide are
// macOS-only and leave their item out (label NULL). Editing roles show
// their usual keys, which the page handles itself; the others bind them.
static const struct {
  const char *role, *label, *accelerator;
  gboolean bind;
} roles[] = {
    {"about", NULL, NULL, FALSE}, {"hide", NULL, NULL, FALSE}, {"hideOthers", NULL, NULL, FALSE},
    {"unhide", NULL, NULL, FALSE}, {"quit", "Quit", "Ctrl+Q", TRUE},
    {"undo", "Undo", "Ctrl+Z", FALSE}, {"redo", "Redo", "Ctrl+Shift+Z", FALSE},
    {"cut", "Cut", "Ctrl+X", FALSE}, {"copy", "Copy", "Ctrl+C", FALSE},
    {"paste", "Paste", "Ctrl+V", FALSE},
    {"pasteAndMatchStyle", "Paste and Match Style", "Ctrl+Shift+V", FALSE},
    {"delete", "Delete", NULL, FALSE}, {"selectAll", "Select All", "Ctrl+A", FALSE},
    {"minimize", "Minimize", "Ctrl+M", TRUE}, {"zoom", "Zoom", NULL, TRUE},
    {"close", "Close Window", "Ctrl+W", TRUE}, {"front", "Bring All to Front", NULL, TRUE},
    {"togglefullscreen", "Toggle Full Screen", "F11", TRUE},
};

static gboolean set_accel(AppItem *item, const char *text, char **error) {
  gboolean has_key;
  if (!parse_accelerator(text, item, &has_key)) {
    *error = g_strdup_printf("bad accelerator \"%s\"", text);
    return FALSE;
  }
  item->has_accel = has_key;
  return TRUE;
}

// Drops separators that would show first, last, or next to each other once
// hidden items are left out. Hidden items stay, for their accelerators.
static void tidy_separators(GPtrArray *items) {
  gboolean shown_since = FALSE;  // a shown item since the start or the last kept separator
  gint last_kept = -1;
  for (guint i = 0; i < items->len;) {
    AppItem *item = g_ptr_array_index(items, i);
    if (item->kind == ITEM_SEPARATOR) {
      if (!shown_since) {
        g_ptr_array_remove_index(items, i);
        continue;
      }
      shown_since = FALSE;
      last_kept = (gint)i;
    } else if (item->visible) {
      shown_since = TRUE;
    }
    i++;
  }
  // A kept separator with nothing shown after it would end the menu.
  if (!shown_since && last_kept >= 0)
    g_ptr_array_remove_index(items, (guint)last_kept);
}

static GPtrArray *parse_app_items(JsonArray *list, int depth, int *count, char **error) {
  if (depth > 4) {
    *error = g_strdup("menus nest at most 4 deep");
    return NULL;
  }
  GPtrArray *out = g_ptr_array_new_with_free_func(app_item_free);
  for (guint i = 0; i < json_array_get_length(list); i++) {
    if (++*count > 256) {
      *error = g_strdup("a menu has at most 256 items");
      goto fail;
    }
    JsonNode *node = json_array_get_element(list, i);
    if (!JSON_NODE_HOLDS_OBJECT(node)) {
      *error = g_strdup("menu items must be objects");
      goto fail;
    }
    JsonObject *o = json_node_get_object(node);
    JsonNode *type_node = json_object_get_member(o, "type");
    const char *type = type_node && json_node_get_value_type(type_node) == G_TYPE_STRING ? json_node_get_string(type_node) : "normal";
    AppItem *item = g_new0(AppItem, 1);
    g_ptr_array_add(out, item);
    if (!strcmp(type, "separator")) {
      item->kind = ITEM_SEPARATOR;
      continue;
    }
    JsonNode *enabled = json_object_get_member(o, "enabled");
    item->enabled = !(enabled && json_node_get_value_type(enabled) == G_TYPE_BOOLEAN && !json_node_get_boolean(enabled));
    JsonNode *visible = json_object_get_member(o, "visible");
    item->visible = !(visible && json_node_get_value_type(visible) == G_TYPE_BOOLEAN && !json_node_get_boolean(visible));
    JsonNode *label = json_object_get_member(o, "label");
    gboolean has_label = label && json_node_get_value_type(label) == G_TYPE_STRING;
    if (has_label)
      item->label = g_strdup(json_node_get_string(label));
    JsonNode *accel = json_object_get_member(o, "accelerator");
    if (accel && json_node_get_value_type(accel) != G_TYPE_STRING) {
      *error = g_strdup("bad accelerator");
      goto fail;
    }
    // An empty accelerator is the same as none.
    const char *accel_text = accel && *json_node_get_string(accel) ? json_node_get_string(accel) : NULL;
    if (json_object_has_member(o, "role")) {
      JsonNode *role = json_object_get_member(o, "role");
      const char *name = json_node_get_value_type(role) == G_TYPE_STRING ? json_node_get_string(role) : "";
      size_t r = 0;
      while (r < G_N_ELEMENTS(roles) && strcmp(roles[r].role, name))
        r++;
      if (r == G_N_ELEMENTS(roles)) {
        *error = g_strdup_printf("unknown menu role \"%s\"", name);
        goto fail;
      }
      item->kind = ITEM_ROLE;
      item->role = g_strdup(name);
      if (!has_label && roles[r].label)
        item->label = g_strdup(roles[r].label);
      item->bind = roles[r].bind || accel_text;
      const char *text = accel_text ? accel_text : roles[r].accelerator;
      if (text && !set_accel(item, text, error))
        goto fail;
      if (!roles[r].label)  // macOS-only roles are left out
        g_ptr_array_remove_index(out, out->len - 1);
      continue;
    }
    if (!has_label) {
      *error = g_strdup("menu item without a label");
      goto fail;
    }
    if (json_object_has_member(o, "submenu")) {
      JsonNode *sub = json_object_get_member(o, "submenu");
      if (!JSON_NODE_HOLDS_ARRAY(sub)) {
        *error = g_strdup("submenu must be an array");
        goto fail;
      }
      item->kind = ITEM_SUBMENU;
      item->visible = TRUE;  // visible applies to items, not submenus
      item->items = parse_app_items(json_node_get_array(sub), depth + 1, count, error);
      if (!item->items)
        goto fail;
      continue;
    }
    JsonNode *id = json_object_get_member(o, "id");
    if (!id || json_node_get_value_type(id) != G_TYPE_STRING || !*json_node_get_string(id) || strlen(json_node_get_string(id)) > 128) {
      *error = g_strdup_printf("menu item \"%s\" needs an id", item->label);
      goto fail;
    }
    item->id = g_strdup(json_node_get_string(id));
    if (!strcmp(type, "checkbox")) {
      item->kind = ITEM_CHECKBOX;
      JsonNode *checked = json_object_get_member(o, "checked");
      item->checked = checked && json_node_get_value_type(checked) == G_TYPE_BOOLEAN && json_node_get_boolean(checked);
    } else if (!strcmp(type, "normal")) {
      item->kind = ITEM_NORMAL;
    } else {
      *error = g_strdup_printf("unknown menu item type \"%s\"", type);
      goto fail;
    }
    item->bind = TRUE;
    if (accel_text && !set_accel(item, accel_text, error))
      goto fail;
  }
  tidy_separators(out);
  return out;
fail:
  g_ptr_array_unref(out);
  return NULL;
}

static void number_commands(GPtrArray *items) {
  for (guint i = 0; items && i < items->len; i++) {
    AppItem *item = g_ptr_array_index(items, i);
    if (item->kind == ITEM_SEPARATOR)
      continue;
    item->command = (int)app_commands->len;
    g_ptr_array_add(app_commands, item);
    number_commands(item->items);
  }
}

static Window *active_window(void) {
  GHashTableIter it;
  gpointer key, value;
  g_hash_table_iter_init(&it, windows);
  while (g_hash_table_iter_next(&it, &key, &value))
    if (gtk_window_is_active(((Window *)value)->window))
      return value;
  return NULL;
}

static void run_role(Window *w, const char *role) {
  if (!strcmp(role, "quit")) {
    quit();
    return;
  }
  if (!strcmp(role, "front")) {
    GList *list = g_hash_table_get_values(windows);
    for (GList *l = list; l; l = l->next)
      gtk_window_present(((Window *)l->data)->window);
    g_list_free(list);
    return;
  }
  if (!w)
    w = active_window();
  if (!w)
    return;
  static const struct { const char *role, *command; } editing[] = {
      {"undo", WEBKIT_EDITING_COMMAND_UNDO}, {"redo", WEBKIT_EDITING_COMMAND_REDO},
      {"cut", WEBKIT_EDITING_COMMAND_CUT}, {"copy", WEBKIT_EDITING_COMMAND_COPY},
      {"paste", WEBKIT_EDITING_COMMAND_PASTE},
      {"pasteAndMatchStyle", WEBKIT_EDITING_COMMAND_PASTE_AS_PLAIN_TEXT},
      {"delete", "Delete"}, {"selectAll", WEBKIT_EDITING_COMMAND_SELECT_ALL}};
  for (size_t i = 0; i < G_N_ELEMENTS(editing); i++)
    if (!strcmp(role, editing[i].role)) {
      webkit_web_view_execute_editing_command(w->view, editing[i].command);
      return;
    }
  if (!strcmp(role, "minimize"))
    gtk_window_minimize(w->window);
  else if (!strcmp(role, "zoom"))
    gtk_window_is_maximized(w->window) ? gtk_window_unmaximize(w->window) : gtk_window_maximize(w->window);
  else if (!strcmp(role, "close"))
    gtk_window_close(w->window);
  else if (!strcmp(role, "togglefullscreen"))
    gtk_window_is_fullscreen(w->window) ? gtk_window_unfullscreen(w->window) : gtk_window_fullscreen(w->window);
}

static void set_checked_everywhere(AppItem *item) {
  char name[32];
  g_snprintf(name, sizeof name, "c%d", item->command);
  GHashTableIter it;
  gpointer key, value;
  g_hash_table_iter_init(&it, windows);
  while (g_hash_table_iter_next(&it, &key, &value)) {
    GSimpleActionGroup *group = ((Window *)value)->menu_actions;
    GAction *action = group ? g_action_map_lookup_action(G_ACTION_MAP(group), name) : NULL;
    if (action)
      g_simple_action_set_state(G_SIMPLE_ACTION(action), g_variant_new_boolean(item->checked));
  }
}

static gboolean item_enabled(AppItem *item);

// A click, a shortcut, or test.clickAppMenu. |w| is NULL when no window is
// known; then the active window is the one reported.
static void run_app_command(Window *w, int command) {
  if (!app_commands || command < 0 || (guint)command >= app_commands->len)
    return;
  AppItem *item = g_ptr_array_index(app_commands, command);
  if (!item_enabled(item) || item->kind == ITEM_SUBMENU)
    return;
  if (item->kind == ITEM_ROLE) {
    run_role(w, item->role);
    return;
  }
  JsonObject *params = json_object_new();
  json_object_set_string_member(params, "id", item->id);
  if (item->kind == ITEM_CHECKBOX) {
    item->checked = !item->checked;
    json_object_set_boolean_member(params, "checked", item->checked);
    set_checked_everywhere(item);
  }
  if (!w)
    w = active_window();
  if (w)
    json_object_set_int_member(params, "windowId", w->id);
  channel_event("menu.clicked", params);
}

static void on_menu_action(GSimpleAction *action, GVariant *parameter, gpointer data) {
  (void)parameter;
  run_app_command(data, GPOINTER_TO_INT(g_object_get_data(G_OBJECT(action), "command")));
}

// An item is enabled when it and every submenu above it are; GTK cannot
// disable a nested submenu, so its items are disabled instead.
static GHashTable *disabled_by_parent;  // AppItem* set

static gboolean item_enabled(AppItem *item) {
  return item->enabled && !(disabled_by_parent && g_hash_table_contains(disabled_by_parent, item));
}

static void mark_disabled(GPtrArray *items, gboolean parent_disabled) {
  for (guint i = 0; items && i < items->len; i++) {
    AppItem *item = g_ptr_array_index(items, i);
    if (parent_disabled)
      g_hash_table_add(disabled_by_parent, item);
    mark_disabled(item->items, parent_disabled || !item->enabled);
  }
}

static GMenu *build_gmenu(GPtrArray *items, Window *w, GSimpleActionGroup *group, GtkShortcutController *shortcuts) {
  GMenu *menu = g_menu_new();
  GMenu *section = g_menu_new();
  for (guint i = 0; i < items->len; i++) {
    AppItem *item = g_ptr_array_index(items, i);
    if (item->kind == ITEM_SEPARATOR) {
      g_menu_append_section(menu, NULL, G_MENU_MODEL(section));
      g_object_unref(section);
      section = g_menu_new();
      continue;
    }
    if (item->kind == ITEM_SUBMENU) {
      GMenu *sub = build_gmenu(item->items, w, group, shortcuts);
      g_menu_append_submenu(section, item->label, G_MENU_MODEL(sub));
      g_object_unref(sub);
      continue;
    }
    char name[32], detailed[48];
    g_snprintf(name, sizeof name, "c%d", item->command);
    g_snprintf(detailed, sizeof detailed, "appmenu.%s", name);
    GSimpleAction *action = item->kind == ITEM_CHECKBOX
                                ? g_simple_action_new_stateful(name, NULL, g_variant_new_boolean(item->checked))
                                : g_simple_action_new(name, NULL);
    g_object_set_data(G_OBJECT(action), "command", GINT_TO_POINTER(item->command));
    g_simple_action_set_enabled(action, item_enabled(item));
    g_signal_connect(action, "activate", G_CALLBACK(on_menu_action), w);
    g_action_map_add_action(G_ACTION_MAP(group), G_ACTION(action));
    g_object_unref(action);
    GMenuItem *entry = g_menu_item_new(item->label, detailed);
    if (item->has_accel) {
      char *accel = gtk_accelerator_name(item->keyval, item->mods);
      g_menu_item_set_attribute(entry, "accel", "s", accel);
      g_free(accel);
      if (item->bind) {
        gtk_shortcut_controller_add_shortcut(
            shortcuts, gtk_shortcut_new(gtk_keyval_trigger_new(item->keyval, item->mods), gtk_named_action_new(detailed)));
        // Plus is the +/= key with or without Shift, and the keypad +.
        if (!strcmp(item->key, "plus"))
          for (guint k = 0; k < 2; k++)
            gtk_shortcut_controller_add_shortcut(
                shortcuts, gtk_shortcut_new(gtk_keyval_trigger_new(k ? GDK_KEY_KP_Add : GDK_KEY_equal, item->mods),
                                            gtk_named_action_new(detailed)));
      }
    }
    // A hidden item keeps its action and shortcut but is not shown.
    if (item->visible)
      g_menu_append_item(section, entry);
    g_object_unref(entry);
  }
  g_menu_append_section(menu, NULL, G_MENU_MODEL(section));
  g_object_unref(section);
  return menu;
}

// Shows the current application menu in a window, or hides its bar.
static void attach_menu_bar(Window *w) {
  GtkWidget *child;
  while ((child = gtk_widget_get_first_child(w->menu_bar)))
    gtk_box_remove(GTK_BOX(w->menu_bar), child);
  if (w->menu_shortcuts) {
    gtk_widget_remove_controller(GTK_WIDGET(w->window), w->menu_shortcuts);
    w->menu_shortcuts = NULL;
  }
  gboolean shown = app_menu && app_menu->len;
  gtk_widget_set_visible(w->menu_bar, shown);
  w->menu_actions = NULL;
  if (!shown) {
    gtk_widget_insert_action_group(GTK_WIDGET(w->window), "appmenu", NULL);
    return;
  }
  GSimpleActionGroup *group = g_simple_action_group_new();
  GtkShortcutController *shortcuts = GTK_SHORTCUT_CONTROLLER(gtk_shortcut_controller_new());
  // Before the page sees the key, as with menu accelerators elsewhere.
  gtk_event_controller_set_propagation_phase(GTK_EVENT_CONTROLLER(shortcuts), GTK_PHASE_CAPTURE);
  for (guint i = 0; i < app_menu->len; i++) {
    AppItem *top = g_ptr_array_index(app_menu, i);
    GMenu *menu = build_gmenu(top->items, w, group, shortcuts);
    GtkWidget *button = gtk_menu_button_new();
    // A label child rather than set_label, which adds a dropdown arrow.
    gtk_menu_button_set_child(GTK_MENU_BUTTON(button), gtk_label_new(top->label));
    gtk_menu_button_set_has_frame(GTK_MENU_BUTTON(button), FALSE);
    gtk_menu_button_set_menu_model(GTK_MENU_BUTTON(button), G_MENU_MODEL(menu));
    gtk_widget_set_sensitive(button, top->enabled);
    gtk_box_append(GTK_BOX(w->menu_bar), button);
    g_object_unref(menu);
  }
  gtk_widget_insert_action_group(GTK_WIDGET(w->window), "appmenu", G_ACTION_GROUP(group));
  w->menu_actions = group;
  g_object_unref(group);
  w->menu_shortcuts = GTK_EVENT_CONTROLLER(shortcuts);
  gtk_widget_add_controller(GTK_WIDGET(w->window), w->menu_shortcuts);
}

static gboolean set_application_menu(JsonNode *node, char **error) {
  if (!node || !JSON_NODE_HOLDS_ARRAY(node)) {
    *error = g_strdup("menu must be an array");
    return FALSE;
  }
  int count = 0;
  GPtrArray *menu = parse_app_items(json_node_get_array(node), 1, &count, error);
  if (!menu)
    return FALSE;
  for (guint i = 0; i < menu->len; i++)
    if (((AppItem *)g_ptr_array_index(menu, i))->kind != ITEM_SUBMENU) {
      *error = g_strdup("every top-level item of the application menu must be a submenu");
      g_ptr_array_unref(menu);
      return FALSE;
    }
  if (app_menu)
    g_ptr_array_unref(app_menu);
  app_menu = menu;
  if (app_commands)
    g_ptr_array_unref(app_commands);
  app_commands = g_ptr_array_new();
  number_commands(app_menu);
  if (disabled_by_parent)
    g_hash_table_unref(disabled_by_parent);
  disabled_by_parent = g_hash_table_new(NULL, NULL);
  for (guint i = 0; i < app_menu->len; i++) {
    AppItem *top = g_ptr_array_index(app_menu, i);
    mark_disabled(top->items, !top->enabled);
  }
  GList *list = g_hash_table_get_values(windows);
  for (GList *l = list; l; l = l->next)
    attach_menu_bar(l->data);
  g_list_free(list);
  return TRUE;
}

// test.appMenu: the menu as this host shows it.
static JsonArray *describe_app_menu(GPtrArray *items) {
  JsonArray *out = json_array_new();
  for (guint i = 0; items && i < items->len; i++) {
    AppItem *item = g_ptr_array_index(items, i);
    if (item->kind != ITEM_SEPARATOR && !item->visible)
      continue;
    JsonObject *o = json_object_new();
    if (item->kind == ITEM_SEPARATOR) {
      json_object_set_boolean_member(o, "separator", TRUE);
    } else {
      json_object_set_string_member(o, "label", item->label);
      json_object_set_boolean_member(o, "enabled", item_enabled(item));
      json_object_set_boolean_member(o, "checked", item->checked);
      json_object_set_string_member(o, "key", item->has_accel ? item->key : "");
      JsonArray *mods = json_array_new();
      if (item->has_accel && (item->mods & GDK_ALT_MASK))
        json_array_add_string_element(mods, "alt");
      if (item->has_accel && (item->mods & GDK_CONTROL_MASK))
        json_array_add_string_element(mods, "ctrl");
      if (item->has_accel && (item->mods & GDK_SHIFT_MASK))
        json_array_add_string_element(mods, "shift");
      json_object_set_array_member(o, "modifiers", mods);
      if (item->kind == ITEM_SUBMENU)
        json_object_set_array_member(o, "submenu", describe_app_menu(item->items));
    }
    json_array_add_object_element(out, o);
  }
  return out;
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

// ---------------------------------------------------------------------------
// menu.popup: a popover menu on the page, answered when it closes. One is
// open at a time; a newer one, or closing its window, dismisses it.

typedef struct {
  char *id;
  gboolean checkbox, checked;
} PopupCommand;

typedef struct {
  gint64 request, window;
  guint generation;
  GtkWidget *popover;   // parented to the window's web view
  GActionGroup *actions;  // its actions, held by the popover
  GPtrArray *commands;  // PopupCommand*, by action number
  GHashTable *paths;    // "i,j,..." (indexes into the request's items) -> action number + 1
  gboolean done;
} Popup;

static Popup *popup;  // the open one, or NULL
static guint popup_generation;

static void popup_command_free(gpointer data) {
  PopupCommand *c = data;
  g_free(c->id);
  g_free(c);
}

// Answers the request once: with the choice, or {} when dismissed.
static void popup_finish(Popup *p, JsonObject *result) {
  if (p->done) {
    if (result)
      json_object_unref(result);
    return;
  }
  p->done = TRUE;
  channel_respond(p->request, result);
}

// Dismisses (if still unanswered), closes, and frees the open popup.
static void popup_close(void) {
  Popup *p = popup;
  if (!p)
    return;
  popup = NULL;
  popup_finish(p, NULL);
  if (p->popover) {
    g_signal_handlers_disconnect_matched(p->popover, G_SIGNAL_MATCH_DATA, 0, 0, NULL, NULL, p);
    gtk_popover_popdown(GTK_POPOVER(p->popover));
    gtk_widget_unparent(p->popover);
  }
  g_ptr_array_unref(p->commands);
  g_hash_table_unref(p->paths);
  g_free(p);
}

static void on_popup_action(GSimpleAction *action, GVariant *param, gpointer data) {
  (void)param;
  Popup *p = data;
  guint n = GPOINTER_TO_UINT(g_object_get_data(G_OBJECT(action), "command"));
  PopupCommand *c = g_ptr_array_index(p->commands, n);
  JsonObject *result = json_object_new();
  json_object_set_string_member(result, "id", c->id);
  if (c->checkbox)
    json_object_set_boolean_member(result, "checked", !c->checked);
  popup_finish(p, result);
}

// The popover closes before its chosen action runs; answer "dismissed" only
// if no action has come by then.
static gboolean popup_closed_later(gpointer data) {
  if (popup && popup->generation == GPOINTER_TO_UINT(data))
    popup_close();
  return G_SOURCE_REMOVE;
}

static void on_popup_closed(GtkPopover *popover, gpointer data) {
  (void)popover;
  g_timeout_add(100, popup_closed_later, GUINT_TO_POINTER(((Popup *)data)->generation));
}

// Builds |menu| from the request's items; FALSE with *error set on bad input.
static gboolean build_popup(Popup *p, JsonArray *list, GMenu *menu, GSimpleActionGroup *group, const char *path,
                            gboolean enabled, int depth, int *count, char **error) {
  if (depth > 4) {
    *error = g_strdup("menus nest at most 4 deep");
    return FALSE;
  }
  GMenu *section = g_menu_new();
  gboolean ok = TRUE;
  for (guint i = 0; ok && i < json_array_get_length(list); i++) {
    if (++*count > 256) {
      *error = g_strdup("a menu has at most 256 items");
      ok = FALSE;
      break;
    }
    JsonNode *node = json_array_get_element(list, i);
    if (!JSON_NODE_HOLDS_OBJECT(node)) {
      *error = g_strdup("menu items must be objects");
      ok = FALSE;
      break;
    }
    JsonObject *o = json_node_get_object(node);
    const char *type = json_object_get_string_member_with_default(o, "type", "normal");
    if (!strcmp(type, "separator")) {
      g_menu_append_section(menu, NULL, G_MENU_MODEL(section));
      g_object_unref(section);
      section = g_menu_new();
      continue;
    }
    JsonNode *label = json_object_get_member(o, "label");
    if (!label || json_node_get_value_type(label) != G_TYPE_STRING) {
      *error = g_strdup("menu item without a label");
      ok = FALSE;
      break;
    }
    gboolean item_enabled = enabled && json_object_get_boolean_member_with_default(o, "enabled", TRUE);
    char *item_path = *path ? g_strdup_printf("%s,%u", path, i) : g_strdup_printf("%u", i);
    if (json_object_has_member(o, "submenu")) {
      JsonNode *sub = json_object_get_member(o, "submenu");
      if (!JSON_NODE_HOLDS_ARRAY(sub)) {
        *error = g_strdup("submenu must be an array");
        ok = FALSE;
      } else {
        GMenu *submenu = g_menu_new();
        ok = build_popup(p, json_node_get_array(sub), submenu, group, item_path, item_enabled, depth + 1, count, error);
        g_menu_append_submenu(section, json_node_get_string(label), G_MENU_MODEL(submenu));
        g_object_unref(submenu);
      }
      g_free(item_path);
      continue;
    }
    JsonNode *id = json_object_get_member(o, "id");
    if (!id || json_node_get_value_type(id) != G_TYPE_STRING || !*json_node_get_string(id)) {
      *error = g_strdup_printf("menu item \"%s\" needs an id", json_node_get_string(label));
      ok = FALSE;
    } else if (strcmp(type, "normal") && strcmp(type, "checkbox")) {
      *error = g_strdup_printf("unknown menu item type \"%s\"", type);
      ok = FALSE;
    }
    if (!ok) {
      g_free(item_path);
      break;
    }
    PopupCommand *c = g_new0(PopupCommand, 1);
    c->id = g_strdup(json_node_get_string(id));
    c->checkbox = !strcmp(type, "checkbox");
    c->checked = json_object_get_boolean_member_with_default(o, "checked", FALSE);
    guint n = p->commands->len;
    g_ptr_array_add(p->commands, c);
    g_hash_table_insert(p->paths, item_path, GUINT_TO_POINTER(n + 1));
    char name[24], detailed[40];
    g_snprintf(name, sizeof name, "c%u", n);
    g_snprintf(detailed, sizeof detailed, "popup.%s", name);
    GSimpleAction *action = c->checkbox ? g_simple_action_new_stateful(name, NULL, g_variant_new_boolean(c->checked))
                                        : g_simple_action_new(name, NULL);
    g_object_set_data(G_OBJECT(action), "command", GUINT_TO_POINTER(n));
    g_simple_action_set_enabled(action, item_enabled);
    g_signal_connect(action, "activate", G_CALLBACK(on_popup_action), p);
    g_action_map_add_action(G_ACTION_MAP(group), G_ACTION(action));
    g_object_unref(action);
    g_menu_append(section, json_node_get_string(label), detailed);
  }
  g_menu_append_section(menu, NULL, G_MENU_MODEL(section));
  g_object_unref(section);
  return ok;
}

static void popup_close_for_window(gint64 id) {
  if (popup && popup->window == id)
    popup_close();
}

static void show_popup(gint64 id, Window *w, JsonObject *params) {
  JsonNode *list = json_object_get_member(params, "menu");
  if (!list || !JSON_NODE_HOLDS_ARRAY(list)) {
    channel_fail(id, "bad_params", "menu must be an array");
    return;
  }
  Popup *p = g_new0(Popup, 1);
  p->request = id;
  p->window = w->id;
  p->generation = ++popup_generation;
  p->commands = g_ptr_array_new_with_free_func(popup_command_free);
  p->paths = g_hash_table_new_full(g_str_hash, g_str_equal, g_free, NULL);
  GMenu *menu = g_menu_new();
  GSimpleActionGroup *group = g_simple_action_group_new();
  char *error = NULL;
  int count = 0;
  if (!build_popup(p, json_node_get_array(list), menu, group, "", TRUE, 1, &count, &error)) {
    channel_fail(id, "bad_params", error);
    g_free(error);
    g_object_unref(menu);
    g_object_unref(group);
    g_ptr_array_unref(p->commands);
    g_hash_table_unref(p->paths);
    g_free(p);
    return;
  }
  popup_close();  // a newer popup dismisses the open one
  popup = p;
  p->popover = gtk_popover_menu_new_from_model(G_MENU_MODEL(menu));
  g_object_unref(menu);
  gtk_widget_insert_action_group(p->popover, "popup", G_ACTION_GROUP(group));
  p->actions = G_ACTION_GROUP(group);
  g_object_unref(group);
  gtk_widget_set_parent(p->popover, GTK_WIDGET(w->view));
  // x and y are in the page, in CSS pixels; the view's own pixels at zoom 1.
  double zoom = webkit_web_view_get_zoom_level(w->view);
  GdkRectangle at = {(int)(json_object_get_int_member_with_default(params, "x", 0) * zoom),
                     (int)(json_object_get_int_member_with_default(params, "y", 0) * zoom), 1, 1};
  gtk_popover_set_pointing_to(GTK_POPOVER(p->popover), &at);
  gtk_popover_set_position(GTK_POPOVER(p->popover), GTK_POS_BOTTOM);
  gtk_popover_set_has_arrow(GTK_POPOVER(p->popover), FALSE);
  gtk_widget_set_halign(p->popover, GTK_ALIGN_START);
  g_signal_connect(p->popover, "closed", G_CALLBACK(on_popup_closed), p);
  gtk_popover_popup(GTK_POPOVER(p->popover));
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
  if (!strcmp(method, "menu.setApplicationMenu")) {
    char *error = NULL;
    if (set_application_menu(json_object_get_member(p, "menu"), &error))
      channel_respond(id, NULL);
    else
      channel_fail(id, "bad_params", error);
    g_free(error);
    return;
  }
  // Test-only: every top-level window the host has, whoever opened it, with
  // the window ID and URL of the ones window.create made.
  if (settings.test_hooks && !strcmp(method, "test.pages")) {
    JsonArray *pages = json_array_new();
    GListModel *toplevels = gtk_window_get_toplevels();
    for (guint i = 0; i < g_list_model_get_n_items(toplevels); i++) {
      GtkWindow *win = g_list_model_get_item(toplevels, i);
      JsonObject *page = json_object_new();
      char *key = g_strdup_printf("%p", (void *)win);
      json_object_set_string_member(page, "id", key);
      g_free(key);
      GHashTableIter it;
      gpointer value;
      g_hash_table_iter_init(&it, windows);
      while (g_hash_table_iter_next(&it, NULL, &value)) {
        Window *w = value;
        if (w->window == win) {
          json_object_set_int_member(page, "windowId", w->id);
          json_object_set_string_member(page, "url", webkit_web_view_get_uri(w->view));
        }
      }
      if (!json_object_has_member(page, "url"))
        json_object_set_string_member(page, "title", gtk_window_get_title(win) ? gtk_window_get_title(win) : "");
      json_array_add_object_element(pages, page);
      g_object_unref(win);
    }
    JsonObject *result = json_object_new();
    json_object_set_array_member(result, "pages", pages);
    channel_respond(id, result);
    return;
  }
  if (settings.test_hooks && !strcmp(method, "test.appMenu")) {
    JsonObject *result = json_object_new();
    json_object_set_array_member(result, "menu", describe_app_menu(app_menu));
    channel_respond(id, result);
    return;
  }
  // Test-only: chooses an item of the open popup as a click would. |path|
  // indexes the request's items, separators included.
  if (settings.test_hooks && !strcmp(method, "test.choosePopup")) {
    JsonNode *path = json_object_get_member(p, "path");
    GString *key = g_string_new(NULL);
    for (guint i = 0; path && JSON_NODE_HOLDS_ARRAY(path) && i < json_array_get_length(json_node_get_array(path)); i++)
      g_string_append_printf(key, "%s%" G_GINT64_FORMAT, i ? "," : "", json_array_get_int_element(json_node_get_array(path), i));
    guint n = popup ? GPOINTER_TO_UINT(g_hash_table_lookup(popup->paths, key->str)) : 0;
    g_string_free(key, TRUE);
    if (!n) {
      channel_fail(id, "bad_params", "no open popup item at that path");
      return;
    }
    char name[24];
    g_snprintf(name, sizeof name, "c%u", n - 1);
    GActionGroup *group = popup->actions;
    if (g_action_group_get_action_enabled(group, name))
      g_action_group_activate_action(group, name, NULL);
    popup_close();
    channel_respond(id, NULL);
    return;
  }
  if (settings.test_hooks && !strcmp(method, "test.clickAppMenu")) {
    JsonNode *path = json_object_get_member(p, "path");
    GPtrArray *items = app_menu;
    AppItem *item = NULL;
    for (guint i = 0; path && JSON_NODE_HOLDS_ARRAY(path) && i < json_array_get_length(json_node_get_array(path)); i++) {
      gint64 index = json_array_get_int_element(json_node_get_array(path), i);
      if (!items || index < 0 || (guint)index >= items->len) {
        item = NULL;
        break;
      }
      item = g_ptr_array_index(items, index);
      items = item->items;
    }
    if (!item) {
      channel_fail(id, "bad_params", "no item at that path");
      return;
    }
    run_app_command(NULL, item->command);
    channel_respond(id, NULL);
    return;
  }

  static const char *window_methods[] = {"window.close", "window.setTitle", "window.focus",
                                         "webview.navigate", "webview.executeScript", "ipc.send",
                                         "dialog.openFile", "menu.popup", "test.evaluate", NULL};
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
      char *token_json = json_string_literal(bridge_token);
      char *script = g_strdup_printf(
          "window['__neutronDeliver_' + %s] && window['__neutronDeliver_' + %s](%s)", token_json, token_json, json);
      webkit_web_view_evaluate_javascript(w->view, script, -1, NULL, NULL, NULL, NULL, NULL);
      g_free(script);
      g_free(token_json);
      g_free(json);
      json_node_unref(node);
      json_object_unref(message);
    }
    channel_respond(id, NULL);
  } else if (!strcmp(method, "dialog.openFile")) {
    open_file_dialog(id, w, p);
  } else if (!strcmp(method, "menu.popup")) {
    show_popup(id, w, p);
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
    } else if (g_str_has_prefix(a, "--neutron-debug-port=")) {
      settings.debug_port = atoi(a + strlen("--neutron-debug-port="));
      if (settings.debug_port <= 0 || settings.debug_port > 65535)
        settings.debug_port = 0;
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
  // The debug port serves WebKit's Web Inspector, which any browser opens;
  // it speaks WebKit's inspector protocol, not Chromium's DevTools protocol.
  if (settings.debug_port) {
    char *server = g_strdup_printf("127.0.0.1:%d", settings.debug_port);
    g_setenv("WEBKIT_INSPECTOR_HTTP_SERVER", server, TRUE);
    g_free(server);
  }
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
  // Only particle:// pages may load, frame, or run particle:// resources, as
  // CEF's CEF_SCHEME_OPTION_DISPLAY_ISOLATED does in the Chromium host: no
  // foreign page, nor a foreign frame inside a particle page, gets a
  // particle document that could reach the bridge of the page above it.
  webkit_security_manager_register_uri_scheme_as_display_isolated(security, "particle");

  build_bridge_script();
  windows = g_hash_table_new_full(g_int64_hash, g_int64_equal, g_free, NULL);
  channel_start(handle_request, quit);

  JsonArray *caps = json_array_new();
  const char *names[] = {"window", "webview", "ipc", "dialog", "menu", "app-menu"};
  for (size_t i = 0; i < G_N_ELEMENTS(names); i++)
    json_array_add_string_element(caps, names[i]);
  if (settings.debug_port)
    json_array_add_string_element(caps, "inspector");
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
