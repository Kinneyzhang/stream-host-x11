#define _GNU_SOURCE
#include "dbus_portal.h"

#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static void load_portal_token(const char *path, char *out, size_t len) {
    out[0] = '\0';
    if (!path || !path[0]) return;
    FILE *f = fopen(path, "r");
    if (!f) return;
    if (fgets(out, (int)len, f)) {
        size_t n = strlen(out);
        while (n > 0 && (out[n - 1] == '\n' || out[n - 1] == '\r' || out[n - 1] == ' ')) {
            out[--n] = '\0';
        }
    }
    fclose(f);
}

static void save_portal_token(const char *path, const char *token) {
    if (!path || !path[0] || !token || !token[0]) return;
    int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd < 0) return;
    ssize_t unused = write(fd, token, strlen(token));
    (void)unused;
    close(fd);
}

static void format_portal_sender(DBusConnection *bus, char *out, size_t len) {
    const char *uniq = dbus_bus_get_unique_name(bus);
    if (!uniq) {
        snprintf(out, len, "unknown");
        return;
    }
    if (*uniq == ':') uniq++;
    size_t j = 0;
    for (size_t i = 0; uniq[i] && j + 1 < len; i++) {
        out[j++] = (uniq[i] == '.') ? '_' : uniq[i];
    }
    out[j] = '\0';
}

static DBusMessage *wait_portal_response(
    DBusConnection *bus,
    const char *req_path,
    int timeout_ms,
    dbus_uint32_t *out_status,
    char *err_buf,
    size_t err_len
) {
    uint64_t deadline = sh_dbus_monotonic_us() + (uint64_t)timeout_ms * 1000ULL;
    while (sh_dbus_monotonic_us() < deadline) {
        if (!dbus_connection_read_write(bus, 100)) break;
        DBusMessage *incoming = NULL;
        while ((incoming = dbus_connection_pop_message(bus)) != NULL) {
            if (dbus_message_is_signal(incoming, "org.freedesktop.portal.Request", "Response")) {
                const char *p = dbus_message_get_path(incoming);
                if (p && strcmp(p, req_path) == 0) {
                    DBusMessageIter it;
                    dbus_uint32_t st = 2;
                    if (dbus_message_iter_init(incoming, &it) &&
                        dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UINT32) {
                        dbus_message_iter_get_basic(&it, &st);
                    }
                    *out_status = st;
                    return incoming;
                }
            }
            dbus_message_unref(incoming);
        }
    }
    sh_dbus_set_err(err_buf, err_len, "timed out waiting for xdg-desktop-portal Response");
    return NULL;
}

static void portal_prepare_request(
    DBusConnection *bus,
    const char *sender_id,
    int seq,
    char *handle_tok,
    size_t tok_len,
    char *req_path,
    size_t path_len
) {
    snprintf(handle_tok, tok_len, "sh_%d_%d", (int)getpid(), seq);
    snprintf(req_path, path_len, "/org/freedesktop/portal/desktop/request/%s/%s", sender_id, handle_tok);
    char match[512];
    snprintf(
        match, sizeof(match),
        "type='signal',interface='org.freedesktop.portal.Request',member='Response',path='%s'",
        req_path
    );
    DBusError err;
    dbus_error_init(&err);
    dbus_bus_add_match(bus, match, &err);
    dbus_error_free(&err);
    dbus_connection_flush(bus);
}

int sh_portal_open_session(
    DBusConnection *bus,
    const char *token_path,
    int ext_cursor,
    char *sess_path_out,
    size_t sess_path_len,
    uint32_t *pw_node_out,
    int *pw_fd_out,
    int *eis_fd_out,
    char *err_buf,
    size_t err_len
) {
    char sender_id[128];
    format_portal_sender(bus, sender_id, sizeof(sender_id));

    char saved_token[256];
    load_portal_token(token_path, saved_token, sizeof(saved_token));

    char handle_tok[64], req_path[384], sess_tok[64];
    DBusError err;
    dbus_error_init(&err);

    // 1. RemoteDesktop.CreateSession
    portal_prepare_request(bus, sender_id, 1, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    snprintf(sess_tok, sizeof(sess_tok), "sh_sess_%d_%u", (int)getpid(), (unsigned)(sh_dbus_monotonic_us() & 0xffff));
    DBusMessage *msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "CreateSession"
    );
    {
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        sh_dbus_append_dict_string(&dict, "handle_token", handle_tok);
        sh_dbus_append_dict_string(&dict, "session_handle_token", sess_tok);
        dbus_message_iter_close_container(&args, &dict);
    }
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal RemoteDesktop.CreateSession failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *actual_req = NULL;
    if (dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &actual_req, DBUS_TYPE_INVALID) && actual_req) {
        snprintf(req_path, sizeof(req_path), "%s", actual_req);
    }
    dbus_error_free(&err);
    dbus_message_unref(reply);

    dbus_uint32_t pstatus = 2;
    DBusMessage *resp = wait_portal_response(bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal CreateSession denied/failed (status=%u)", pstatus);
        return -1;
    }
    sess_path_out[0] = '\0';
    {
        DBusMessageIter it, dict;
        dbus_message_iter_init(resp, &it);
        dbus_message_iter_next(&it);
        if (dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
            dbus_message_iter_recurse(&it, &dict);
            while (dbus_message_iter_get_arg_type(&dict) == DBUS_TYPE_DICT_ENTRY) {
                DBusMessageIter kv, var;
                dbus_message_iter_recurse(&dict, &kv);
                const char *k = NULL;
                dbus_message_iter_get_basic(&kv, &k);
                dbus_message_iter_next(&kv);
                if (k && strcmp(k, "session_handle") == 0 &&
                    dbus_message_iter_get_arg_type(&kv) == DBUS_TYPE_VARIANT) {
                    dbus_message_iter_recurse(&kv, &var);
                    const char *sh = NULL;
                    if (dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_STRING ||
                        dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_OBJECT_PATH) {
                        dbus_message_iter_get_basic(&var, &sh);
                        if (sh) snprintf(sess_path_out, sess_path_len, "%s", sh);
                    }
                }
                dbus_message_iter_next(&dict);
            }
        }
    }
    dbus_message_unref(resp);
    if (sess_path_out[0] == '\0') {
        sh_dbus_set_err(err_buf, err_len, "Portal CreateSession returned no session_handle");
        return -1;
    }

    // 2. RemoteDesktop.SelectDevices
    portal_prepare_request(bus, sender_id, 2, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "SelectDevices"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = sess_path_out;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        sh_dbus_append_dict_string(&dict, "handle_token", handle_tok);
        sh_dbus_append_dict_uint32(&dict, "types", 3u);
        sh_dbus_append_dict_uint32(&dict, "persist_mode", 2u);
        if (saved_token[0]) sh_dbus_append_dict_string(&dict, "restore_token", saved_token);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal SelectDevices failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal SelectDevices failed (status=%u)", pstatus);
        return -1;
    }
    dbus_message_unref(resp);

    // 3. ScreenCast.SelectSources
    portal_prepare_request(bus, sender_id, 3, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "SelectSources"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = sess_path_out;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        sh_dbus_append_dict_string(&dict, "handle_token", handle_tok);
        sh_dbus_append_dict_uint32(&dict, "types", 1u);
        sh_dbus_append_dict_uint32(&dict, "cursor_mode", ext_cursor ? 4u : 2u);
        sh_dbus_append_dict_uint32(&dict, "persist_mode", 2u);
        if (saved_token[0]) sh_dbus_append_dict_string(&dict, "restore_token", saved_token);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal SelectSources failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal SelectSources failed (status=%u)", pstatus);
        return -1;
    }
    dbus_message_unref(resp);

    // 4. RemoteDesktop.Start (interactive consent up to 60 s on first run)
    portal_prepare_request(bus, sender_id, 4, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "Start"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = sess_path_out;
        const char *parent = "";
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &parent);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        sh_dbus_append_dict_string(&dict, "handle_token", handle_tok);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal Start failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(bus, req_path, 60000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal Start cancelled/denied (status=%u)", pstatus);
        return -1;
    }
    uint32_t pw_node = 0;
    {
        DBusMessageIter it, dict;
        dbus_message_iter_init(resp, &it);
        dbus_message_iter_next(&it);
        if (dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_ARRAY) {
            dbus_message_iter_recurse(&it, &dict);
            while (dbus_message_iter_get_arg_type(&dict) == DBUS_TYPE_DICT_ENTRY) {
                DBusMessageIter kv, var;
                dbus_message_iter_recurse(&dict, &kv);
                const char *k = NULL;
                dbus_message_iter_get_basic(&kv, &k);
                dbus_message_iter_next(&kv);
                if (k && strcmp(k, "restore_token") == 0 &&
                    dbus_message_iter_get_arg_type(&kv) == DBUS_TYPE_VARIANT) {
                    dbus_message_iter_recurse(&kv, &var);
                    const char *rt = NULL;
                    if (dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_STRING) {
                        dbus_message_iter_get_basic(&var, &rt);
                        if (rt && rt[0]) save_portal_token(token_path, rt);
                    }
                } else if (k && strcmp(k, "streams") == 0 &&
                           dbus_message_iter_get_arg_type(&kv) == DBUS_TYPE_VARIANT) {
                    dbus_message_iter_recurse(&kv, &var);
                    if (dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_ARRAY) {
                        DBusMessageIter arr;
                        dbus_message_iter_recurse(&var, &arr);
                        if (dbus_message_iter_get_arg_type(&arr) == DBUS_TYPE_STRUCT) {
                            DBusMessageIter st;
                            dbus_message_iter_recurse(&arr, &st);
                            if (dbus_message_iter_get_arg_type(&st) == DBUS_TYPE_UINT32) {
                                dbus_uint32_t nid = 0;
                                dbus_message_iter_get_basic(&st, &nid);
                                pw_node = nid;
                            }
                        }
                    }
                }
                dbus_message_iter_next(&dict);
            }
        }
    }
    dbus_message_unref(resp);
    if (pw_node == 0) {
        sh_dbus_set_err(err_buf, err_len, "Portal Start returned no PipeWire streams");
        return -1;
    }

    // 5. ConnectToEIS (optional; video still runs if compositor lacks EIS)
    *eis_fd_out = -1;
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "ConnectToEIS"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = sess_path_out;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (reply && !dbus_error_is_set(&err)) {
        DBusMessageIter it;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&it, eis_fd_out);
        }
        dbus_message_unref(reply);
    } else {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
    }

    // 6. OpenPipeWireRemote
    *pw_fd_out = -1;
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "OpenPipeWireRemote"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = sess_path_out;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal OpenPipeWireRemote failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        if (*eis_fd_out >= 0) { close(*eis_fd_out); *eis_fd_out = -1; }
        return -1;
    }
    {
        DBusMessageIter it;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&it, pw_fd_out);
        }
    }
    dbus_message_unref(reply);
    *pw_node_out = pw_node;
    return 0;
}

void sh_portal_close_session(DBusConnection *bus, const char *sess_path) {
    if (!bus || !sess_path || !sess_path[0]) return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        sess_path,
        "org.freedesktop.portal.Session",
        "Close"
    );
    if (m) {
        dbus_connection_send(bus, m, NULL);
        dbus_connection_flush(bus);
        dbus_message_unref(m);
    }
}
