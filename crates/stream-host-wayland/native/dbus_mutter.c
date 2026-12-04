#define _GNU_SOURCE
#include "dbus_mutter.h"

#include <stdio.h>
#include <string.h>
#include <unistd.h>

static uint32_t gcd_u32(uint32_t a, uint32_t b) {
    while (b != 0) {
        uint32_t t = a % b;
        a = b;
        b = t;
    }
    return a ? a : 1;
}

int stream_mutter_query_displays(DBusConnection *bus, stream_wl_display_info *out, int max_out) {
    if (!stream_dbus_name_has_owner(bus, "org.gnome.Mutter.DisplayConfig")) return 0;

    DBusMessage *msg = dbus_message_new_method_call(
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        "org.gnome.Mutter.DisplayConfig",
        "GetCurrentState"
    );
    if (!msg) return -1;

    DBusError err;
    dbus_error_init(&err);
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, msg, 3000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return 0;
    }

    int count = 0;
    DBusMessageIter root;
    if (!dbus_message_iter_init(reply, &root)) {
        dbus_message_unref(reply);
        return 0;
    }
    dbus_message_iter_next(&root); // skip serial

    if (dbus_message_iter_get_arg_type(&root) == DBUS_TYPE_ARRAY) {
        DBusMessageIter mons;
        dbus_message_iter_recurse(&root, &mons);
        while (dbus_message_iter_get_arg_type(&mons) == DBUS_TYPE_STRUCT && count < max_out) {
            DBusMessageIter mon_st;
            dbus_message_iter_recurse(&mons, &mon_st);

            const char *connector = "Wayland-0";
            if (dbus_message_iter_get_arg_type(&mon_st) == DBUS_TYPE_STRUCT) {
                DBusMessageIter id_st;
                dbus_message_iter_recurse(&mon_st, &id_st);
                if (dbus_message_iter_get_arg_type(&id_st) == DBUS_TYPE_STRING) {
                    dbus_message_iter_get_basic(&id_st, &connector);
                }
            }
            dbus_message_iter_next(&mon_st);

            uint32_t cur_w = 0, cur_h = 0, cur_rnum = 60, cur_rden = 1;
            int found_current = 0;
            if (dbus_message_iter_get_arg_type(&mon_st) == DBUS_TYPE_ARRAY) {
                DBusMessageIter modes;
                dbus_message_iter_recurse(&mon_st, &modes);
                while (dbus_message_iter_get_arg_type(&modes) == DBUS_TYPE_STRUCT) {
                    DBusMessageIter mode_st;
                    dbus_message_iter_recurse(&modes, &mode_st);
                    dbus_message_iter_next(&mode_st); // id
                    dbus_int32_t mw = 0, mh = 0;
                    double mhz = 60.0;
                    if (dbus_message_iter_get_arg_type(&mode_st) == DBUS_TYPE_INT32)
                        dbus_message_iter_get_basic(&mode_st, &mw);
                    dbus_message_iter_next(&mode_st);
                    if (dbus_message_iter_get_arg_type(&mode_st) == DBUS_TYPE_INT32)
                        dbus_message_iter_get_basic(&mode_st, &mh);
                    dbus_message_iter_next(&mode_st);
                    if (dbus_message_iter_get_arg_type(&mode_st) == DBUS_TYPE_DOUBLE)
                        dbus_message_iter_get_basic(&mode_st, &mhz);
                    dbus_message_iter_next(&mode_st); // pref_scale
                    dbus_message_iter_next(&mode_st); // supported_scales
                    dbus_message_iter_next(&mode_st); // props

                    int is_cur = 0;
                    if (dbus_message_iter_get_arg_type(&mode_st) == DBUS_TYPE_ARRAY) {
                        DBusMessageIter props;
                        dbus_message_iter_recurse(&mode_st, &props);
                        while (dbus_message_iter_get_arg_type(&props) == DBUS_TYPE_DICT_ENTRY) {
                            DBusMessageIter kv;
                            dbus_message_iter_recurse(&props, &kv);
                            const char *k = NULL;
                            if (dbus_message_iter_get_arg_type(&kv) == DBUS_TYPE_STRING)
                                dbus_message_iter_get_basic(&kv, &k);
                            dbus_message_iter_next(&kv);
                            if (k && strcmp(k, "is-current") == 0 &&
                                dbus_message_iter_get_arg_type(&kv) == DBUS_TYPE_VARIANT) {
                                DBusMessageIter v;
                                dbus_message_iter_recurse(&kv, &v);
                                if (dbus_message_iter_get_arg_type(&v) == DBUS_TYPE_BOOLEAN) {
                                    dbus_bool_t b = FALSE;
                                    dbus_message_iter_get_basic(&v, &b);
                                    if (b) is_cur = 1;
                                }
                            }
                            dbus_message_iter_next(&props);
                        }
                    }

                    if ((is_cur || !found_current) && mw > 0 && mh > 0) {
                        cur_w = (uint32_t)mw;
                        cur_h = (uint32_t)mh;
                        uint32_t milli = (uint32_t)(mhz * 1000.0 + 0.5);
                        if (milli < 10000) milli = 60000;
                        if (milli > 240000) milli = 240000;
                        uint32_t g = gcd_u32(milli, 1000);
                        cur_rnum = milli / g;
                        cur_rden = 1000 / g;
                        if (is_cur) found_current = 1;
                    }
                    dbus_message_iter_next(&modes);
                }
            }

            if (cur_w > 0 && cur_h > 0) {
                memset(&out[count], 0, sizeof(out[count]));
                snprintf(out[count].name, sizeof(out[count].name), "%s", connector);
                out[count].width = cur_w;
                out[count].height = cur_h;
                out[count].refresh_num = cur_rnum;
                out[count].refresh_den = cur_rden;
                out[count].primary = (count == 0) ? 1 : 0;
                count++;
            }
            dbus_message_iter_next(&mons);
        }
    }

    dbus_message_iter_next(&root);
    if (count > 0 && dbus_message_iter_get_arg_type(&root) == DBUS_TYPE_ARRAY) {
        DBusMessageIter lms;
        dbus_message_iter_recurse(&root, &lms);
        while (dbus_message_iter_get_arg_type(&lms) == DBUS_TYPE_STRUCT) {
            DBusMessageIter lm;
            dbus_message_iter_recurse(&lms, &lm);
            dbus_int32_t lx = 0, ly = 0;
            dbus_bool_t lprim = FALSE;
            if (dbus_message_iter_get_arg_type(&lm) == DBUS_TYPE_INT32)
                dbus_message_iter_get_basic(&lm, &lx);
            dbus_message_iter_next(&lm);
            if (dbus_message_iter_get_arg_type(&lm) == DBUS_TYPE_INT32)
                dbus_message_iter_get_basic(&lm, &ly);
            dbus_message_iter_next(&lm); // scale
            dbus_message_iter_next(&lm); // transform
            if (dbus_message_iter_get_arg_type(&lm) == DBUS_TYPE_BOOLEAN)
                dbus_message_iter_get_basic(&lm, &lprim);
            dbus_message_iter_next(&lm); // monitors
            if (dbus_message_iter_get_arg_type(&lm) == DBUS_TYPE_ARRAY) {
                DBusMessageIter lm_mons;
                dbus_message_iter_recurse(&lm, &lm_mons);
                while (dbus_message_iter_get_arg_type(&lm_mons) == DBUS_TYPE_STRUCT) {
                    DBusMessageIter id_st;
                    dbus_message_iter_recurse(&lm_mons, &id_st);
                    const char *cname = NULL;
                    if (dbus_message_iter_get_arg_type(&id_st) == DBUS_TYPE_STRING)
                        dbus_message_iter_get_basic(&id_st, &cname);
                    if (cname) {
                        for (int i = 0; i < count; i++) {
                            if (strcmp(out[i].name, cname) == 0) {
                                out[i].origin_x = lx;
                                out[i].origin_y = ly;
                                out[i].primary = lprim ? 1 : 0;
                            }
                        }
                    }
                    dbus_message_iter_next(&lm_mons);
                }
            }
            dbus_message_iter_next(&lms);
        }
    }

    dbus_message_unref(reply);
    return count;
}

int stream_mutter_open_session(
    DBusConnection *bus,
    const char *connector,
    int ext_cursor,
    char *rd_path_out,
    size_t rd_path_len,
    uint32_t *pw_node_out,
    int *eis_fd_out,
    char *err_buf,
    size_t err_len
) {
    DBusError err;
    dbus_error_init(&err);

    DBusMessage *msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        "/org/gnome/Mutter/RemoteDesktop",
        "org.gnome.Mutter.RemoteDesktop",
        "CreateSession"
    );
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter RemoteDesktop.CreateSession failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *rd_path = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &rd_path, DBUS_TYPE_INVALID);
    if (!rd_path || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        dbus_message_unref(reply);
        stream_dbus_set_err(err_buf, err_len, "Mutter RemoteDesktop.CreateSession missing object path");
        return -1;
    }
    snprintf(rd_path_out, rd_path_len, "%s", rd_path);
    dbus_message_unref(reply);

    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        rd_path_out,
        "org.freedesktop.DBus.Properties",
        "Get"
    );
    const char *iface_rd = "org.gnome.Mutter.RemoteDesktop.Session";
    const char *prop_sid = "SessionId";
    dbus_message_append_args(msg, DBUS_TYPE_STRING, &iface_rd, DBUS_TYPE_STRING, &prop_sid, DBUS_TYPE_INVALID);
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter SessionId get failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    char session_id[256] = {0};
    {
        DBusMessageIter it, var;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_VARIANT) {
            dbus_message_iter_recurse(&it, &var);
            if (dbus_message_iter_get_arg_type(&var) == DBUS_TYPE_STRING) {
                const char *sid = NULL;
                dbus_message_iter_get_basic(&var, &sid);
                if (sid) snprintf(session_id, sizeof(session_id), "%s", sid);
            }
        }
    }
    dbus_message_unref(reply);
    if (session_id[0] == '\0') {
        stream_dbus_set_err(err_buf, err_len, "Mutter RemoteDesktop SessionId empty");
        return -1;
    }

    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.ScreenCast",
        "/org/gnome/Mutter/ScreenCast",
        "org.gnome.Mutter.ScreenCast",
        "CreateSession"
    );
    {
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        stream_dbus_append_dict_string(&dict, "remote-desktop-session-id", session_id);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter ScreenCast.CreateSession failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *sc_path_tmp = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &sc_path_tmp, DBUS_TYPE_INVALID);
    if (!sc_path_tmp || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        dbus_message_unref(reply);
        stream_dbus_set_err(err_buf, err_len, "Mutter ScreenCast.CreateSession missing path");
        return -1;
    }
    char sc_path[256];
    snprintf(sc_path, sizeof(sc_path), "%s", sc_path_tmp);
    dbus_message_unref(reply);

    int use_virtual = (connector && strcmp(connector, "Mutter-Virtual") == 0);
    if (use_virtual) {
        msg = dbus_message_new_method_call(
            "org.gnome.Mutter.ScreenCast",
            sc_path,
            "org.gnome.Mutter.ScreenCast.Session",
            "RecordVirtual"
        );
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        stream_dbus_append_dict_uint32(&dict, "cursor-mode", ext_cursor ? 2u : 1u);
        stream_dbus_append_dict_bool(&dict, "is-platform", FALSE);
        dbus_message_iter_close_container(&args, &dict);
    } else {
        const char *mon_name = (connector && connector[0]) ? connector : "Meta-0";
        msg = dbus_message_new_method_call(
            "org.gnome.Mutter.ScreenCast",
            sc_path,
            "org.gnome.Mutter.ScreenCast.Session",
            "RecordMonitor"
        );
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &mon_name);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        stream_dbus_append_dict_uint32(&dict, "cursor-mode", ext_cursor ? 2u : 1u);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter %s failed: %s",
                 use_virtual ? "RecordVirtual" : "RecordMonitor",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *st_path_tmp = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &st_path_tmp, DBUS_TYPE_INVALID);
    if (!st_path_tmp || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        dbus_message_unref(reply);
        stream_dbus_set_err(err_buf, err_len, "Mutter ScreenCast stream missing path");
        return -1;
    }
    char st_path[256];
    snprintf(st_path, sizeof(st_path), "%s", st_path_tmp);
    dbus_message_unref(reply);

    char match[512];
    snprintf(
        match, sizeof(match),
        "type='signal',interface='org.gnome.Mutter.ScreenCast.Stream',member='PipeWireStreamAdded',path='%s'",
        st_path
    );
    dbus_bus_add_match(bus, match, &err);
    if (dbus_error_is_set(&err)) dbus_error_free(&err);
    dbus_connection_flush(bus);

    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        rd_path_out,
        "org.gnome.Mutter.RemoteDesktop.Session",
        "Start"
    );
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter RemoteDesktop.Session.Start failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);

    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        rd_path_out,
        "org.gnome.Mutter.RemoteDesktop.Session",
        "ConnectToEIS"
    );
    {
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter ConnectToEIS failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    int eis_fd = -1;
    {
        DBusMessageIter it;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&it, &eis_fd);
        }
    }
    dbus_message_unref(reply);
    if (eis_fd < 0) {
        stream_dbus_set_err(err_buf, err_len, "Mutter ConnectToEIS returned invalid fd");
        return -1;
    }

    uint32_t pw_node = 0;
    uint64_t deadline = stream_dbus_monotonic_us() + 5000000ULL;
    while (stream_dbus_monotonic_us() < deadline && pw_node == 0) {
        if (!dbus_connection_read_write(bus, 100)) break;
        DBusMessage *incoming = NULL;
        while ((incoming = dbus_connection_pop_message(bus)) != NULL) {
            if (dbus_message_is_signal(incoming, "org.gnome.Mutter.ScreenCast.Stream", "PipeWireStreamAdded")) {
                dbus_uint32_t nid = 0;
                DBusError serr;
                dbus_error_init(&serr);
                if (dbus_message_get_args(incoming, &serr, DBUS_TYPE_UINT32, &nid, DBUS_TYPE_INVALID)) {
                    pw_node = nid;
                }
                dbus_error_free(&serr);
            }
            dbus_message_unref(incoming);
        }
    }
    if (pw_node == 0) {
        close(eis_fd);
        stream_dbus_set_err(err_buf, err_len, "timed out waiting for Mutter PipeWireStreamAdded");
        return -1;
    }
    *pw_node_out = pw_node;
    *eis_fd_out = eis_fd;
    return 0;
}

void stream_mutter_stop_session(DBusConnection *bus, const char *rd_path) {
    if (!bus || !rd_path || !rd_path[0]) return;
    DBusMessage *m = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        rd_path,
        "org.gnome.Mutter.RemoteDesktop.Session",
        "Stop"
    );
    if (m) {
        dbus_connection_send(bus, m, NULL);
        dbus_connection_flush(bus);
        dbus_message_unref(m);
    }
}
