// Universal Wayland ScreenCast + RemoteDesktop capture and input backend:
// - Session negotiation via either:
//     1) Headless GNOME Mutter (org.gnome.Mutter.RemoteDesktop + org.gnome.Mutter.ScreenCast)
//        — zero interactive consent dialog, ideal for unattended headless servers (e.g. DGX Spark)
//     2) Standard xdg-desktop-portal (org.freedesktop.portal.RemoteDesktop + ScreenCast)
//        — universal across GNOME, KDE Plasma 6, Hyprland, Sway/wlroots with persist_mode=2 restore_token
// - Video & hardware cursor capture via libpipewire-0.3 (drop-stale-keep-latest + SPA_META_Cursor)
// - Input injection via libei-1.0 (ConnectToEIS: absolute pointer, buttons, discrete scroll, keyboard)

#define _GNU_SOURCE
#include "wayland_backend.h"

#include <dbus/dbus.h>
#include <libei-1.0/libei.h>
#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#ifndef BTN_LEFT
#define BTN_LEFT 0x110
#define BTN_RIGHT 0x111
#define BTN_MIDDLE 0x112
#define BTN_SIDE 0x113
#define BTN_EXTRA 0x114
#endif

static pthread_once_t g_init_once = PTHREAD_ONCE_INIT;

static void init_libs_once(void) {
    dbus_threads_init_default();
    pw_init(NULL, NULL);
}

static uint64_t monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static void set_err(char *buf, size_t len, const char *msg) {
    if (!buf || len == 0) return;
    snprintf(buf, len, "%s", msg ? msg : "unknown error");
}

static int dbus_name_has_owner(DBusConnection *bus, const char *name) {
    DBusError err;
    dbus_error_init(&err);
    dbus_bool_t has = dbus_bus_name_has_owner(bus, name, &err);
    if (dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        return 0;
    }
    return has ? 1 : 0;
}

static DBusConnection *open_private_session_bus(char *err_buf, size_t err_len) {
    pthread_once(&g_init_once, init_libs_once);
    DBusError err;
    dbus_error_init(&err);
    DBusConnection *bus = dbus_bus_get_private(DBUS_BUS_SESSION, &err);
    if (!bus || dbus_error_is_set(&err)) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "D-Bus session connect failed: %s",
                     dbus_error_is_set(&err) ? err.message : "unknown");
        }
        dbus_error_free(&err);
        if (bus) {
            dbus_connection_close(bus);
            dbus_connection_unref(bus);
        }
        return NULL;
    }
    dbus_connection_set_exit_on_disconnect(bus, FALSE);
    return bus;
}

static void close_private_bus(DBusConnection *bus) {
    if (!bus) return;
    dbus_connection_close(bus);
    dbus_connection_unref(bus);
}

static int resolve_effective_mode(DBusConnection *bus, int requested_mode) {
    if (requested_mode == SH_WL_MODE_MUTTER) return SH_WL_MODE_MUTTER;
    if (requested_mode == SH_WL_MODE_PORTAL) return SH_WL_MODE_PORTAL;
    // AUTO: use Mutter directly when GNOME Mutter RemoteDesktop is active on session bus,
    // otherwise use universal xdg-desktop-portal.
    if (dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
        dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast")) {
        return SH_WL_MODE_MUTTER;
    }
    return SH_WL_MODE_PORTAL;
}

// ============================================================================
// Display discovery (org.gnome.Mutter.DisplayConfig + Portal fallback)
// ============================================================================

static uint32_t gcd_u32(uint32_t a, uint32_t b) {
    while (b != 0) {
        uint32_t t = a % b;
        a = b;
        b = t;
    }
    return a ? a : 1;
}

static int query_mutter_displays(DBusConnection *bus, sh_wl_display_info *out, int max_out) {
    if (!dbus_name_has_owner(bus, "org.gnome.Mutter.DisplayConfig")) {
        return 0;
    }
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

    // Return signature: (u a((ssss)a(siiddada{sv})a{sv}) a(iiduba(ssss)a{sv}) a{sv})
    int count = 0;
    DBusMessageIter root;
    if (!dbus_message_iter_init(reply, &root)) {
        dbus_message_unref(reply);
        return 0;
    }
    // 1. serial (u)
    dbus_message_iter_next(&root);

    // 2. monitors array: a((ssss) a(siiddada{sv}) a{sv})
    if (dbus_message_iter_get_arg_type(&root) == DBUS_TYPE_ARRAY) {
        DBusMessageIter mons;
        dbus_message_iter_recurse(&root, &mons);
        while (dbus_message_iter_get_arg_type(&mons) == DBUS_TYPE_STRUCT && count < max_out) {
            DBusMessageIter mon_st;
            dbus_message_iter_recurse(&mons, &mon_st);

            // (ssss): connector, vendor, product, serial
            const char *connector = "Wayland-0";
            if (dbus_message_iter_get_arg_type(&mon_st) == DBUS_TYPE_STRUCT) {
                DBusMessageIter id_st;
                dbus_message_iter_recurse(&mon_st, &id_st);
                if (dbus_message_iter_get_arg_type(&id_st) == DBUS_TYPE_STRING) {
                    dbus_message_iter_get_basic(&id_st, &connector);
                }
            }
            dbus_message_iter_next(&mon_st);

            // a(siiddada{sv}): modes
            uint32_t cur_w = 0, cur_h = 0, cur_rnum = 60, cur_rden = 1;
            int found_current = 0;
            if (dbus_message_iter_get_arg_type(&mon_st) == DBUS_TYPE_ARRAY) {
                DBusMessageIter modes;
                dbus_message_iter_recurse(&mon_st, &modes);
                while (dbus_message_iter_get_arg_type(&modes) == DBUS_TYPE_STRUCT) {
                    DBusMessageIter mode_st;
                    dbus_message_iter_recurse(&modes, &mode_st);
                    // s id, i w, i h, d refresh, d pref_scale, ad scales, a{sv} props
                    dbus_message_iter_next(&mode_st); // skip id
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
                    dbus_message_iter_next(&mode_st); // props a{sv}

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
                out[count].origin_x = 0;
                out[count].origin_y = 0;
                out[count].primary = (count == 0) ? 1 : 0;
                count++;
            }
            dbus_message_iter_next(&mons);
        }
    }

    // 3. logical_monitors: a(iiduba(ssss)a{sv}) -> update origin_x, origin_y, primary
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
            dbus_message_iter_next(&lm); // scale (d)
            dbus_message_iter_next(&lm); // transform (u)
            if (dbus_message_iter_get_arg_type(&lm) == DBUS_TYPE_BOOLEAN)
                dbus_message_iter_get_basic(&lm, &lprim);
            dbus_message_iter_next(&lm); // monitors a(ssss)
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

int sh_wl_is_available(int mode) {
    char err[128];
    DBusConnection *bus = open_private_session_bus(err, sizeof(err));
    if (!bus) return 0;
    int ok = 0;
    if (mode == SH_WL_MODE_MUTTER) {
        ok = dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
             dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast");
    } else if (mode == SH_WL_MODE_PORTAL) {
        ok = dbus_name_has_owner(bus, "org.freedesktop.portal.Desktop") ||
             getenv("WAYLAND_DISPLAY") != NULL;
    } else {
        ok = (dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
              dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast")) ||
             getenv("WAYLAND_DISPLAY") != NULL;
    }
    close_private_bus(bus);
    return ok ? 1 : 0;
}

int sh_wl_query_displays(
    int mode,
    sh_wl_display_info *out,
    int max_out,
    char *err_buf,
    size_t err_len
) {
    if (!out || max_out <= 0) {
        set_err(err_buf, err_len, "invalid display output buffer");
        return -1;
    }
    DBusConnection *bus = open_private_session_bus(err_buf, err_len);
    if (!bus) return -1;

    int count = query_mutter_displays(bus, out, max_out);
    if (count > 0) {
        close_private_bus(bus);
        return count;
    }

    int eff = resolve_effective_mode(bus, mode);
    close_private_bus(bus);

    if (eff == SH_WL_MODE_MUTTER) {
        set_err(err_buf, err_len, "Mutter DisplayConfig returned no active monitors");
        return -1;
    }

    // Generic Wayland Portal compositor (KDE/Hyprland/Sway): exact geometry comes from PipeWire format.
    memset(&out[0], 0, sizeof(out[0]));
    snprintf(out[0].name, sizeof(out[0].name), "Wayland-Portal");
    out[0].width = 1920;
    out[0].height = 1080;
    out[0].refresh_num = 60;
    out[0].refresh_den = 1;
    out[0].origin_x = 0;
    out[0].origin_y = 0;
    out[0].primary = 1;
    return 1;
}

// ============================================================================
// D-Bus dict helpers
// ============================================================================

static void append_dict_string(DBusMessageIter *dict, const char *key, const char *val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

static void append_dict_uint32(DBusMessageIter *dict, const char *key, dbus_uint32_t val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

// ============================================================================
// Active Wayland session struct
// ============================================================================

#define MAX_HELD_KEYS 32
#define MAX_HELD_BUTTONS 8

struct sh_wl_session {
    int effective_mode;
    int ext_cursor;
    uint32_t target_fps;

    // D-Bus session (kept alive for lifetime of ScreenCast + RemoteDesktop)
    DBusConnection *bus;
    char rd_session_path[256];
    char sc_session_path[256];
    char sc_stream_path[256];
    uint32_t pw_node_id;
    int pw_remote_fd; // >= 0 for Portal OpenPipeWireRemote, -1 for direct PipeWire (Mutter)

    // libei input context
    pthread_mutex_t ei_mu;
    struct ei *ei;
    struct ei_seat *ei_seat;
    struct ei_device *ptr_dev;
    struct ei_device *btn_dev;
    struct ei_device *scroll_dev;
    struct ei_device *kbd_dev;
    uint32_t ei_seq;
    double reg_x, reg_y, reg_w, reg_h;
    int has_region;
    uint32_t held_keys[MAX_HELD_KEYS];
    int n_held_keys;
    uint32_t held_buttons[MAX_HELD_BUTTONS];
    int n_held_buttons;

    // PipeWire capture loop
    struct pw_thread_loop *pw_loop;
    struct pw_context *pw_ctx;
    struct pw_core *pw_core;
    struct pw_stream *pw_stream;
    struct spa_hook stream_listener;
    struct spa_video_info_raw video_info;
    uint32_t video_w;
    uint32_t video_h;
    uint8_t *swap_buf;
    size_t swap_cap;
    uint8_t *cursor_swap_buf;
    size_t cursor_swap_cap;
    int closing;

    // Rust callbacks
    sh_wl_frame_cb frame_cb;
    sh_wl_cursor_cb cursor_cb;
    void *userdata;
};

// ============================================================================
// libei event handling & input injection
// ============================================================================

static void ei_update_region(sh_wl_session *s, struct ei_device *dev) {
    struct ei_region *reg = ei_device_get_region(dev, 0);
    if (!reg) return;
    uint32_t w = ei_region_get_width(reg);
    uint32_t h = ei_region_get_height(reg);
    if (w > 0 && h > 0) {
        s->reg_x = (double)ei_region_get_x(reg);
        s->reg_y = (double)ei_region_get_y(reg);
        s->reg_w = (double)w;
        s->reg_h = (double)h;
        s->has_region = 1;
    }
}

static void ei_drain_events_locked(sh_wl_session *s) {
    if (!s->ei) return;
    ei_dispatch(s->ei);
    struct ei_event *ev = NULL;
    while ((ev = ei_get_event(s->ei)) != NULL) {
        enum ei_event_type t = ei_event_get_type(ev);
        switch (t) {
            case EI_EVENT_SEAT_ADDED: {
                struct ei_seat *seat = ei_event_get_seat(ev);
                if (seat) {
                    if (s->ei_seat) ei_seat_unref(s->ei_seat);
                    s->ei_seat = ei_seat_ref(seat);
                    ei_seat_bind_capabilities(
                        seat,
                        EI_DEVICE_CAP_POINTER_ABSOLUTE,
                        EI_DEVICE_CAP_BUTTON,
                        EI_DEVICE_CAP_SCROLL,
                        EI_DEVICE_CAP_KEYBOARD,
                        NULL
                    );
                }
                break;
            }
            case EI_EVENT_DEVICE_ADDED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_POINTER_ABSOLUTE)) {
                        if (s->ptr_dev) ei_device_unref(s->ptr_dev);
                        s->ptr_dev = ei_device_ref(dev);
                        ei_update_region(s, dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_BUTTON)) {
                        if (s->btn_dev) ei_device_unref(s->btn_dev);
                        s->btn_dev = ei_device_ref(dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_SCROLL)) {
                        if (s->scroll_dev) ei_device_unref(s->scroll_dev);
                        s->scroll_dev = ei_device_ref(dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_KEYBOARD)) {
                        if (s->kbd_dev) ei_device_unref(s->kbd_dev);
                        s->kbd_dev = ei_device_ref(dev);
                    }
                }
                break;
            }
            case EI_EVENT_DEVICE_RESUMED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    s->ei_seq++;
                    ei_device_start_emulating(dev, s->ei_seq);
                    if (dev == s->ptr_dev) {
                        ei_update_region(s, dev);
                    }
                }
                break;
            }
            case EI_EVENT_DEVICE_REMOVED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    if (dev == s->ptr_dev) { ei_device_unref(s->ptr_dev); s->ptr_dev = NULL; }
                    if (dev == s->btn_dev) { ei_device_unref(s->btn_dev); s->btn_dev = NULL; }
                    if (dev == s->scroll_dev) { ei_device_unref(s->scroll_dev); s->scroll_dev = NULL; }
                    if (dev == s->kbd_dev) { ei_device_unref(s->kbd_dev); s->kbd_dev = NULL; }
                }
                break;
            }
            default:
                break;
        }
        ei_event_unref(ev);
    }
}

static int ei_init_from_fd(sh_wl_session *s, int eis_fd, char *err_buf, size_t err_len) {
    s->ei = ei_new_sender(NULL);
    if (!s->ei) {
        close(eis_fd);
        set_err(err_buf, err_len, "ei_new_sender failed");
        return -1;
    }
    ei_configure_name(s->ei, "stream-host");
    int r = ei_setup_backend_fd(s->ei, eis_fd);
    if (r != 0) {
        close(eis_fd);
        ei_unref(s->ei);
        s->ei = NULL;
        snprintf(err_buf, err_len, "ei_setup_backend_fd failed: %s", strerror(-r));
        return -1;
    }

    // Complete initial seat/device negotiation (typically < 10 ms).
    uint64_t deadline = monotonic_us() + 1500000ULL;
    while (monotonic_us() < deadline) {
        ei_drain_events_locked(s);
        if (s->ptr_dev && s->kbd_dev && s->ei_seq > 0) {
            break;
        }
        struct pollfd pfd = { .fd = ei_get_fd(s->ei), .events = POLLIN };
        int pr = poll(&pfd, 1, 25);
        if (pr < 0 && errno != EINTR) break;
    }
    ei_drain_events_locked(s);
    fprintf(
        stderr,
        "wayland libei ready: ptr=%d btn=%d scroll=%d kbd=%d seq=%u region=%s(%.0fx%.0f)\n",
        s->ptr_dev != NULL,
        s->btn_dev != NULL,
        s->scroll_dev != NULL,
        s->kbd_dev != NULL,
        s->ei_seq,
        s->has_region ? "yes" : "fallback",
        s->has_region ? s->reg_w : 0.0,
        s->has_region ? s->reg_h : 0.0
    );
    return 0;
}

static void map_norm_to_ei(sh_wl_session *s, uint16_t nx, uint16_t ny, double *ox, double *oy) {
    double rx = s->has_region ? s->reg_x : 0.0;
    double ry = s->has_region ? s->reg_y : 0.0;
    double rw = s->has_region ? s->reg_w : (s->video_w > 0 ? (double)s->video_w : 1920.0);
    double rh = s->has_region ? s->reg_h : (s->video_h > 0 ? (double)s->video_h : 1080.0);
    *ox = rx + ((double)nx / 65535.0) * (rw > 1.0 ? rw - 1.0 : 0.0);
    *oy = ry + ((double)ny / 65535.0) * (rh > 1.0 ? rh - 1.0 : 0.0);
}

void sh_wl_input_pointer_abs(sh_wl_session *s, uint16_t norm_x, uint16_t norm_y) {
    if (!s) return;
    pthread_mutex_lock(&s->ei_mu);
    ei_drain_events_locked(s);
    if (s->ei && s->ptr_dev) {
        double x, y;
        map_norm_to_ei(s, norm_x, norm_y, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        ei_device_frame(s->ptr_dev, ei_now(s->ei));
    }
    pthread_mutex_unlock(&s->ei_mu);
}

static uint32_t proto_btn_to_evdev(uint8_t proto_btn) {
    switch (proto_btn) {
        case 1: return BTN_LEFT;
        case 2: return BTN_MIDDLE;
        case 3: return BTN_RIGHT;
        case 4: return BTN_SIDE;
        case 5: return BTN_EXTRA;
        default: return 0;
    }
}

static void track_held_add(uint32_t *arr, int *n, int cap, uint32_t code) {
    for (int i = 0; i < *n; i++) {
        if (arr[i] == code) return;
    }
    if (*n < cap) arr[(*n)++] = code;
}

static int track_held_remove(uint32_t *arr, int *n, uint32_t code) {
    for (int i = 0; i < *n; i++) {
        if (arr[i] == code) {
            arr[i] = arr[--(*n)];
            return 1;
        }
    }
    return 0;
}

static int track_held_contains(const uint32_t *arr, int n, uint32_t code) {
    for (int i = 0; i < n; i++) {
        if (arr[i] == code) return 1;
    }
    return 0;
}

void sh_wl_input_button(
    sh_wl_session *s,
    uint16_t norm_x,
    uint16_t norm_y,
    uint8_t proto_btn,
    int pressed
) {
    if (!s) return;
    uint32_t code = proto_btn_to_evdev(proto_btn);
    if (code == 0) return;

    pthread_mutex_lock(&s->ei_mu);
    ei_drain_events_locked(s);
    if (s->ei && s->ptr_dev) {
        double x, y;
        map_norm_to_ei(s, norm_x, norm_y, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        if (s->btn_dev && s->btn_dev != s->ptr_dev) {
            ei_device_frame(s->ptr_dev, ei_now(s->ei));
        }
    }
    if (s->ei && s->btn_dev) {
        int emit = 0;
        if (pressed) {
            if (!track_held_contains(s->held_buttons, s->n_held_buttons, code)) {
                track_held_add(s->held_buttons, &s->n_held_buttons, MAX_HELD_BUTTONS, code);
                emit = 1;
            }
        } else if (track_held_remove(s->held_buttons, &s->n_held_buttons, code)) {
            emit = 1;
        }
        if (emit) {
            ei_device_button_button(s->btn_dev, code, pressed ? true : false);
            ei_device_frame(s->btn_dev, ei_now(s->ei));
        }
    }
    pthread_mutex_unlock(&s->ei_mu);
}

void sh_wl_input_scroll(
    sh_wl_session *s,
    int has_pos,
    uint16_t norm_x,
    uint16_t norm_y,
    int16_t v120,
    int16_t h120
) {
    if (!s) return;
    pthread_mutex_lock(&s->ei_mu);
    ei_drain_events_locked(s);
    if (has_pos && s->ei && s->ptr_dev) {
        double x, y;
        map_norm_to_ei(s, norm_x, norm_y, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        if (s->scroll_dev && s->scroll_dev != s->ptr_dev) {
            ei_device_frame(s->ptr_dev, ei_now(s->ei));
        }
    }
    if (s->ei && s->scroll_dev && (v120 != 0 || h120 != 0)) {
        // stream-wire positive vertical = UP; Wayland/libei positive Y = DOWN.
        ei_device_scroll_discrete(s->scroll_dev, (int32_t)h120, -(int32_t)v120);
        ei_device_frame(s->scroll_dev, ei_now(s->ei));
    }
    pthread_mutex_unlock(&s->ei_mu);
}

void sh_wl_input_key(sh_wl_session *s, uint32_t evdev_code, int pressed) {
    if (!s || evdev_code == 0) return;
    pthread_mutex_lock(&s->ei_mu);
    ei_drain_events_locked(s);
    if (s->ei && s->kbd_dev) {
        int emit = 0;
        if (pressed) {
            if (!track_held_contains(s->held_keys, s->n_held_keys, evdev_code)) {
                track_held_add(s->held_keys, &s->n_held_keys, MAX_HELD_KEYS, evdev_code);
                emit = 1;
            }
        } else if (track_held_remove(s->held_keys, &s->n_held_keys, evdev_code)) {
            emit = 1;
        }
        if (emit) {
            ei_device_keyboard_key(s->kbd_dev, evdev_code, pressed ? true : false);
            ei_device_frame(s->kbd_dev, ei_now(s->ei));
        }
    }
    pthread_mutex_unlock(&s->ei_mu);
}

void sh_wl_input_release_all(sh_wl_session *s) {
    if (!s) return;
    pthread_mutex_lock(&s->ei_mu);
    if (s->ei) {
        if (s->kbd_dev && s->n_held_keys > 0) {
            for (int i = 0; i < s->n_held_keys; i++) {
                ei_device_keyboard_key(s->kbd_dev, s->held_keys[i], false);
            }
            ei_device_frame(s->kbd_dev, ei_now(s->ei));
            s->n_held_keys = 0;
        }
        if (s->btn_dev && s->n_held_buttons > 0) {
            for (int i = 0; i < s->n_held_buttons; i++) {
                ei_device_button_button(s->btn_dev, s->held_buttons[i], false);
            }
            ei_device_frame(s->btn_dev, ei_now(s->ei));
            s->n_held_buttons = 0;
        }
    }
    pthread_mutex_unlock(&s->ei_mu);
}

// ============================================================================
// Mutter D-Bus handshake (headless GNOME, zero consent popup)
// ============================================================================

static int open_mutter_session(
    sh_wl_session *s,
    const char *connector,
    char *err_buf,
    size_t err_len,
    int *out_eis_fd
) {
    DBusError err;
    dbus_error_init(&err);

    // 1. RemoteDesktop.CreateSession() -> rd_path
    DBusMessage *msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        "/org/gnome/Mutter/RemoteDesktop",
        "org.gnome.Mutter.RemoteDesktop",
        "CreateSession"
    );
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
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
        set_err(err_buf, err_len, "Mutter RemoteDesktop.CreateSession missing object path");
        return -1;
    }
    snprintf(s->rd_session_path, sizeof(s->rd_session_path), "%s", rd_path);
    dbus_message_unref(reply);

    // 2. Properties.Get(rd_path, "org.gnome.Mutter.RemoteDesktop.Session", "SessionId")
    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        s->rd_session_path,
        "org.freedesktop.DBus.Properties",
        "Get"
    );
    const char *iface_rd = "org.gnome.Mutter.RemoteDesktop.Session";
    const char *prop_sid = "SessionId";
    dbus_message_append_args(
        msg,
        DBUS_TYPE_STRING, &iface_rd,
        DBUS_TYPE_STRING, &prop_sid,
        DBUS_TYPE_INVALID
    );
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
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
        set_err(err_buf, err_len, "Mutter RemoteDesktop SessionId empty");
        return -1;
    }

    // 3. ScreenCast.CreateSession({"remote-desktop-session-id": session_id}) -> sc_path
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
        append_dict_string(&dict, "remote-desktop-session-id", session_id);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter ScreenCast.CreateSession failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *sc_path = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &sc_path, DBUS_TYPE_INVALID);
    if (!sc_path || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        dbus_message_unref(reply);
        set_err(err_buf, err_len, "Mutter ScreenCast.CreateSession missing object path");
        return -1;
    }
    snprintf(s->sc_session_path, sizeof(s->sc_session_path), "%s", sc_path);
    dbus_message_unref(reply);

    // 4. ScreenCast.Session.RecordMonitor(connector, {"cursor-mode": 2 (metadata) or 1 (embedded)})
    const char *mon_name = (connector && connector[0]) ? connector : "Meta-0";
    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.ScreenCast",
        s->sc_session_path,
        "org.gnome.Mutter.ScreenCast.Session",
        "RecordMonitor"
    );
    {
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &mon_name);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        append_dict_uint32(&dict, "cursor-mode", s->ext_cursor ? 2u : 1u);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter RecordMonitor(%s) failed: %s",
                 mon_name, dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    const char *st_path = NULL;
    dbus_message_get_args(reply, &err, DBUS_TYPE_OBJECT_PATH, &st_path, DBUS_TYPE_INVALID);
    if (!st_path || dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        dbus_message_unref(reply);
        set_err(err_buf, err_len, "Mutter RecordMonitor missing stream path");
        return -1;
    }
    snprintf(s->sc_stream_path, sizeof(s->sc_stream_path), "%s", st_path);
    dbus_message_unref(reply);

    // 5. Subscribe to PipeWireStreamAdded BEFORE Start() so we never miss the signal.
    char match[512];
    snprintf(
        match, sizeof(match),
        "type='signal',interface='org.gnome.Mutter.ScreenCast.Stream',member='PipeWireStreamAdded',path='%s'",
        s->sc_stream_path
    );
    dbus_bus_add_match(s->bus, match, &err);
    if (dbus_error_is_set(&err)) {
        dbus_error_free(&err);
    }
    dbus_connection_flush(s->bus);

    // 6. RemoteDesktop.Session.Start() (starts both RemoteDesktop and linked ScreenCast session!)
    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        s->rd_session_path,
        "org.gnome.Mutter.RemoteDesktop.Session",
        "Start"
    );
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Mutter RemoteDesktop.Session.Start failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);

    // 7. RemoteDesktop.Session.ConnectToEIS({}) -> eis_fd
    msg = dbus_message_new_method_call(
        "org.gnome.Mutter.RemoteDesktop",
        s->rd_session_path,
        "org.gnome.Mutter.RemoteDesktop.Session",
        "ConnectToEIS"
    );
    {
        DBusMessageIter args, dict;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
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
        set_err(err_buf, err_len, "Mutter ConnectToEIS returned invalid fd");
        return -1;
    }
    *out_eis_fd = eis_fd;

    // 8. Wait for PipeWireStreamAdded(u node_id) signal.
    uint64_t deadline = monotonic_us() + 5000000ULL;
    while (monotonic_us() < deadline && s->pw_node_id == 0) {
        if (!dbus_connection_read_write(s->bus, 100)) {
            break;
        }
        DBusMessage *incoming = NULL;
        while ((incoming = dbus_connection_pop_message(s->bus)) != NULL) {
            if (dbus_message_is_signal(incoming, "org.gnome.Mutter.ScreenCast.Stream", "PipeWireStreamAdded")) {
                dbus_uint32_t nid = 0;
                DBusError serr;
                dbus_error_init(&serr);
                if (dbus_message_get_args(incoming, &serr, DBUS_TYPE_UINT32, &nid, DBUS_TYPE_INVALID)) {
                    s->pw_node_id = nid;
                }
                dbus_error_free(&serr);
            }
            dbus_message_unref(incoming);
        }
    }
    if (s->pw_node_id == 0) {
        close(eis_fd);
        *out_eis_fd = -1;
        set_err(err_buf, err_len, "timed out waiting for Mutter PipeWireStreamAdded");
        return -1;
    }
    return 0;
}

// ============================================================================
// Universal xdg-desktop-portal handshake (GNOME, KDE Plasma, Hyprland, Sway)
// ============================================================================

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
    uint64_t deadline = monotonic_us() + (uint64_t)timeout_ms * 1000ULL;
    while (monotonic_us() < deadline) {
        if (!dbus_connection_read_write(bus, 100)) {
            break;
        }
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
    set_err(err_buf, err_len, "timed out waiting for xdg-desktop-portal Response");
    return NULL;
}

static int portal_prepare_request(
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
    return 0;
}

static int open_portal_session(
    sh_wl_session *s,
    const char *token_path,
    char *err_buf,
    size_t err_len,
    int *out_eis_fd
) {
    char sender_id[128];
    format_portal_sender(s->bus, sender_id, sizeof(sender_id));

    char saved_token[256];
    load_portal_token(token_path, saved_token, sizeof(saved_token));

    char handle_tok[64], req_path[384], sess_tok[64];
    DBusError err;
    dbus_error_init(&err);

    // 1. RemoteDesktop.CreateSession
    portal_prepare_request(s->bus, sender_id, 1, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    snprintf(sess_tok, sizeof(sess_tok), "sh_sess_%d_%u", (int)getpid(), (unsigned)(monotonic_us() & 0xffff));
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
        append_dict_string(&dict, "handle_token", handle_tok);
        append_dict_string(&dict, "session_handle_token", sess_tok);
        dbus_message_iter_close_container(&args, &dict);
    }
    DBusMessage *reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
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
    DBusMessage *resp = wait_portal_response(s->bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal CreateSession denied/failed (status=%u)", pstatus);
        return -1;
    }
    // Extract session_handle string from results dict
    {
        DBusMessageIter it, dict;
        dbus_message_iter_init(resp, &it);
        dbus_message_iter_next(&it); // skip status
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
                        if (sh) snprintf(s->rd_session_path, sizeof(s->rd_session_path), "%s", sh);
                    }
                }
                dbus_message_iter_next(&dict);
            }
        }
    }
    dbus_message_unref(resp);
    if (s->rd_session_path[0] == '\0') {
        set_err(err_buf, err_len, "Portal CreateSession returned no session_handle");
        return -1;
    }

    // 2. RemoteDesktop.SelectDevices (keyboard=1 | pointer=2 -> 3, persist_mode=2)
    portal_prepare_request(s->bus, sender_id, 2, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "SelectDevices"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = s->rd_session_path;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        append_dict_string(&dict, "handle_token", handle_tok);
        append_dict_uint32(&dict, "types", 3u);
        append_dict_uint32(&dict, "persist_mode", 2u);
        if (saved_token[0]) append_dict_string(&dict, "restore_token", saved_token);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal SelectDevices failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(s->bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal SelectDevices failed (status=%u)", pstatus);
        return -1;
    }
    dbus_message_unref(resp);

    // 3. ScreenCast.SelectSources (monitor=1, cursor_mode=4 metadata or 2 embedded, persist_mode=2)
    portal_prepare_request(s->bus, sender_id, 3, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "SelectSources"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = s->rd_session_path;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        append_dict_string(&dict, "handle_token", handle_tok);
        append_dict_uint32(&dict, "types", 1u);
        append_dict_uint32(&dict, "cursor_mode", s->ext_cursor ? 4u : 2u);
        append_dict_uint32(&dict, "persist_mode", 2u);
        if (saved_token[0]) append_dict_string(&dict, "restore_token", saved_token);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal SelectSources failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(s->bus, req_path, 5000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal SelectSources failed (status=%u)", pstatus);
        return -1;
    }
    dbus_message_unref(resp);

    // 4. RemoteDesktop.Start (allows interactive consent up to 60 s on first run)
    portal_prepare_request(s->bus, sender_id, 4, handle_tok, sizeof(handle_tok), req_path, sizeof(req_path));
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "Start"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = s->rd_session_path;
        const char *parent = "";
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_STRING, &parent);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        append_dict_string(&dict, "handle_token", handle_tok);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal Start failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    dbus_message_unref(reply);
    resp = wait_portal_response(s->bus, req_path, 60000, &pstatus, err_buf, err_len);
    if (!resp || pstatus != 0) {
        if (resp) dbus_message_unref(resp);
        if (pstatus != 0) snprintf(err_buf, err_len, "Portal Start cancelled/denied (status=%u)", pstatus);
        return -1;
    }
    // Parse streams[0].node_id and persist new restore_token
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
                                s->pw_node_id = nid;
                            }
                        }
                    }
                }
                dbus_message_iter_next(&dict);
            }
        }
    }
    dbus_message_unref(resp);
    if (s->pw_node_id == 0) {
        set_err(err_buf, err_len, "Portal Start returned no PipeWire streams");
        return -1;
    }

    // 5. RemoteDesktop.ConnectToEIS
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.RemoteDesktop",
        "ConnectToEIS"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = s->rd_session_path;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (reply && !dbus_error_is_set(&err)) {
        DBusMessageIter it;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&it, out_eis_fd);
        }
        dbus_message_unref(reply);
    } else {
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        *out_eis_fd = -1;
    }

    // 6. ScreenCast.OpenPipeWireRemote
    msg = dbus_message_new_method_call(
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
        "OpenPipeWireRemote"
    );
    {
        DBusMessageIter args, dict;
        const char *sh = s->rd_session_path;
        dbus_message_iter_init_append(msg, &args);
        dbus_message_iter_append_basic(&args, DBUS_TYPE_OBJECT_PATH, &sh);
        dbus_message_iter_open_container(&args, DBUS_TYPE_ARRAY, "{sv}", &dict);
        dbus_message_iter_close_container(&args, &dict);
    }
    reply = dbus_connection_send_with_reply_and_block(s->bus, msg, 5000, &err);
    dbus_message_unref(msg);
    if (!reply || dbus_error_is_set(&err)) {
        snprintf(err_buf, err_len, "Portal OpenPipeWireRemote failed: %s",
                 dbus_error_is_set(&err) ? err.message : "no reply");
        dbus_error_free(&err);
        if (reply) dbus_message_unref(reply);
        return -1;
    }
    {
        DBusMessageIter it;
        if (dbus_message_iter_init(reply, &it) && dbus_message_iter_get_arg_type(&it) == DBUS_TYPE_UNIX_FD) {
            dbus_message_iter_get_basic(&it, &s->pw_remote_fd);
        }
    }
    dbus_message_unref(reply);
    return 0;
}

// ============================================================================
// PipeWire video + SPA_META_Cursor stream receiver (shared by Portal & Mutter)
// ============================================================================

static void rgba_to_bgra(const uint8_t *src, uint8_t *dst, uint32_t w, uint32_t h, uint32_t src_stride) {
    uint32_t dst_stride = w * 4;
    for (uint32_t y = 0; y < h; y++) {
        const uint8_t *srow = src + (size_t)y * src_stride;
        uint8_t *drow = dst + (size_t)y * dst_stride;
        for (uint32_t x = 0; x < w; x++) {
            drow[x * 4 + 0] = srow[x * 4 + 2];
            drow[x * 4 + 1] = srow[x * 4 + 1];
            drow[x * 4 + 2] = srow[x * 4 + 0];
            drow[x * 4 + 3] = srow[x * 4 + 3];
        }
    }
}

static void on_pw_param_changed(void *userdata, uint32_t id, const struct spa_pod *param) {
    sh_wl_session *s = (sh_wl_session *)userdata;
    if (!param || id != SPA_PARAM_Format) return;
    if (spa_format_video_raw_parse(param, &s->video_info) < 0) return;

    s->video_w = s->video_info.size.width;
    s->video_h = s->video_info.size.height;

    uint8_t buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[3];
    uint32_t n_params = 0;

    uint32_t stride = s->video_w * 4;
    uint32_t blocks = 1;
    uint32_t size = stride * s->video_h;

    params[n_params++] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(blocks),
        SPA_PARAM_BUFFERS_size, SPA_POD_Int(size),
        SPA_PARAM_BUFFERS_stride, SPA_POD_Int(stride),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int((1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr))
    );

    if (s->ext_cursor) {
        uint32_t min_cur = (uint32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 16 * 16 * 4);
        uint32_t def_cur = (uint32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 64 * 64 * 4);
        uint32_t max_cur = (uint32_t)(sizeof(struct spa_meta_cursor) + sizeof(struct spa_meta_bitmap) + 256 * 256 * 4);
        params[n_params++] = spa_pod_builder_add_object(
            &b,
            SPA_TYPE_OBJECT_ParamMeta, SPA_PARAM_Meta,
            SPA_PARAM_META_type, SPA_POD_Id(SPA_META_Cursor),
            SPA_PARAM_META_size, SPA_POD_CHOICE_RANGE_Int(def_cur, min_cur, max_cur)
        );
    }

    pw_stream_update_params(s->pw_stream, params, n_params);
}

static void handle_cursor_meta(sh_wl_session *s, struct spa_buffer *buf) {
    if (!s->ext_cursor || !s->cursor_cb || s->video_w == 0 || s->video_h == 0) return;
    struct spa_meta_cursor *mc = spa_buffer_find_meta_data(buf, SPA_META_Cursor, sizeof(*mc));
    if (!mc || !spa_meta_cursor_is_valid(mc)) return;

    int has_bitmap = 0;
    uint32_t bw = 0, bh = 0;
    int32_t hx = mc->hotspot.x, hy = mc->hotspot.y;
    const uint8_t *bgra = NULL;
    size_t bgra_len = 0;
    static const uint8_t hidden_px[4] = {0, 0, 0, 0};

    if (mc->bitmap_offset >= sizeof(struct spa_meta_cursor)) {
        struct spa_meta_bitmap *mb = SPA_MEMBER(mc, mc->bitmap_offset, struct spa_meta_bitmap);
        if (mb->format != 0) {
            has_bitmap = 1;
            if (mb->offset == 0 || mb->size.width == 0 || mb->size.height == 0) {
                bw = 1;
                bh = 1;
                bgra = hidden_px;
                bgra_len = 4;
            } else if (mb->offset >= sizeof(struct spa_meta_bitmap)) {
                bw = mb->size.width;
                bh = mb->size.height;
                uint32_t bstride = mb->stride > 0 ? (uint32_t)mb->stride : bw * 4;
                const uint8_t *raw = SPA_MEMBER(mb, mb->offset, const uint8_t);
                size_t need = (size_t)bw * bh * 4;
                if (mb->format == SPA_VIDEO_FORMAT_RGBA || mb->format == SPA_VIDEO_FORMAT_RGBx) {
                    if (s->cursor_swap_cap < need) {
                        uint8_t *nb = (uint8_t *)realloc(s->cursor_swap_buf, need);
                        if (nb) {
                            s->cursor_swap_buf = nb;
                            s->cursor_swap_cap = need;
                        }
                    }
                    if (s->cursor_swap_cap >= need) {
                        rgba_to_bgra(raw, s->cursor_swap_buf, bw, bh, bstride);
                        bgra = s->cursor_swap_buf;
                        bgra_len = need;
                    }
                } else if (bstride == bw * 4) {
                    bgra = raw;
                    bgra_len = need;
                } else {
                    if (s->cursor_swap_cap < need) {
                        uint8_t *nb = (uint8_t *)realloc(s->cursor_swap_buf, need);
                        if (nb) {
                            s->cursor_swap_buf = nb;
                            s->cursor_swap_cap = need;
                        }
                    }
                    if (s->cursor_swap_cap >= need) {
                        for (uint32_t y = 0; y < bh; y++) {
                            memcpy(s->cursor_swap_buf + (size_t)y * bw * 4, raw + (size_t)y * bstride, (size_t)bw * 4);
                        }
                        bgra = s->cursor_swap_buf;
                        bgra_len = need;
                    }
                }
            }
        }
    }

    s->cursor_cb(
        s->userdata,
        s->video_w,
        s->video_h,
        mc->position.x,
        mc->position.y,
        has_bitmap,
        bw,
        bh,
        hx,
        hy,
        bgra,
        bgra_len
    );
}

static void on_pw_process(void *userdata) {
    sh_wl_session *s = (sh_wl_session *)userdata;
    if (s->closing) return;

    uint64_t t0 = monotonic_us();
    struct pw_buffer *latest = NULL;
    struct pw_buffer *b = NULL;
    // Always drain stale queued PipeWire buffers so capture latency never accumulates.
    while ((b = pw_stream_dequeue_buffer(s->pw_stream)) != NULL) {
        if (latest) {
            pw_stream_queue_buffer(s->pw_stream, latest);
        }
        latest = b;
    }
    if (!latest) return;

    struct spa_buffer *buf = latest->buffer;
    handle_cursor_meta(s, buf);

    if (s->frame_cb && buf->n_datas > 0 && s->video_w > 0 && s->video_h > 0) {
        struct spa_data *d = &buf->datas[0];
        if (d->data && d->chunk && d->chunk->size > 0 && !(d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED)) {
            uint32_t stride = d->chunk->stride > 0 ? (uint32_t)d->chunk->stride : (s->video_w * 4);
            size_t need = (size_t)stride * s->video_h;
            if (d->chunk->offset + need <= d->maxsize) {
                const uint8_t *px = (const uint8_t *)d->data + d->chunk->offset;
                uint32_t out_stride = stride;
                if (s->video_info.format == SPA_VIDEO_FORMAT_RGBx ||
                    s->video_info.format == SPA_VIDEO_FORMAT_RGBA) {
                    size_t tight = (size_t)s->video_w * s->video_h * 4;
                    if (s->swap_cap < tight) {
                        uint8_t *nb = (uint8_t *)realloc(s->swap_buf, tight);
                        if (nb) {
                            s->swap_buf = nb;
                            s->swap_cap = tight;
                        }
                    }
                    if (s->swap_cap >= tight) {
                        rgba_to_bgra(px, s->swap_buf, s->video_w, s->video_h, stride);
                        px = s->swap_buf;
                        out_stride = s->video_w * 4;
                    }
                }
                uint64_t cap_us = monotonic_us() - t0;
                s->frame_cb(s->userdata, px, s->video_w, s->video_h, out_stride, cap_us);
            }
        }
    }

    pw_stream_queue_buffer(s->pw_stream, latest);
}

static const struct pw_stream_events g_pw_stream_events = {
    PW_VERSION_STREAM_EVENTS,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

static int start_pipewire_capture(sh_wl_session *s, char *err_buf, size_t err_len) {
    s->pw_loop = pw_thread_loop_new("stream-pw-cap", NULL);
    if (!s->pw_loop) {
        set_err(err_buf, err_len, "pw_thread_loop_new failed");
        return -1;
    }
    s->pw_ctx = pw_context_new(pw_thread_loop_get_loop(s->pw_loop), NULL, 0);
    if (!s->pw_ctx) {
        set_err(err_buf, err_len, "pw_context_new failed");
        return -1;
    }
    if (s->pw_remote_fd >= 0) {
        int fd = s->pw_remote_fd;
        s->pw_remote_fd = -1; // pw_context_connect_fd takes ownership
        s->pw_core = pw_context_connect_fd(s->pw_ctx, fd, NULL, 0);
    } else {
        s->pw_core = pw_context_connect(s->pw_ctx, NULL, 0);
    }
    if (!s->pw_core) {
        set_err(err_buf, err_len, "pw_context_connect failed");
        return -1;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL
    );
    s->pw_stream = pw_stream_new(s->pw_core, "stream-host-video", props);
    if (!s->pw_stream) {
        set_err(err_buf, err_len, "pw_stream_new failed");
        return -1;
    }
    pw_stream_add_listener(s->pw_stream, &s->stream_listener, &g_pw_stream_events, s);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    uint32_t fps = s->target_fps > 0 ? s->target_fps : 60;
    const struct spa_pod *params[1];
    params[0] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_Format, SPA_PARAM_EnumFormat,
        SPA_FORMAT_mediaType, SPA_POD_Id(SPA_MEDIA_TYPE_video),
        SPA_FORMAT_mediaSubtype, SPA_POD_Id(SPA_MEDIA_SUBTYPE_raw),
        SPA_FORMAT_VIDEO_format, SPA_POD_CHOICE_ENUM_Id(
            5,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRx,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBx,
            SPA_VIDEO_FORMAT_RGBA
        ),
        SPA_FORMAT_VIDEO_size, SPA_POD_CHOICE_RANGE_Rectangle(
            &SPA_RECTANGLE(1920, 1080),
            &SPA_RECTANGLE(16, 16),
            &SPA_RECTANGLE(8192, 8192)
        ),
        SPA_FORMAT_VIDEO_framerate, SPA_POD_CHOICE_RANGE_Fraction(
            &SPA_FRACTION(0, 1),
            &SPA_FRACTION(0, 1),
            &SPA_FRACTION(fps, 1)
        )
    );

    enum pw_stream_flags flags = (enum pw_stream_flags)(
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS
    );
    int r = pw_stream_connect(
        s->pw_stream,
        PW_DIRECTION_INPUT,
        s->pw_node_id,
        flags,
        params,
        1
    );
    if (r < 0) {
        snprintf(err_buf, err_len, "pw_stream_connect(node=%u) failed: %s", s->pw_node_id, strerror(-r));
        return -1;
    }
    if (pw_thread_loop_start(s->pw_loop) < 0) {
        set_err(err_buf, err_len, "pw_thread_loop_start failed");
        return -1;
    }
    return 0;
}

// ============================================================================
// Public session open / close
// ============================================================================

sh_wl_session *sh_wl_session_open(
    int mode,
    const char *connector,
    const char *token_path,
    int ext_cursor,
    uint32_t target_fps,
    sh_wl_frame_cb frame_cb,
    sh_wl_cursor_cb cursor_cb,
    void *userdata,
    char *err_buf,
    size_t err_len
) {
    pthread_once(&g_init_once, init_libs_once);

    sh_wl_session *s = (sh_wl_session *)calloc(1, sizeof(sh_wl_session));
    if (!s) {
        set_err(err_buf, err_len, "out of memory");
        return NULL;
    }
    pthread_mutex_init(&s->ei_mu, NULL);
    s->pw_remote_fd = -1;
    s->ext_cursor = ext_cursor ? 1 : 0;
    s->target_fps = target_fps > 0 ? target_fps : 60;
    s->frame_cb = frame_cb;
    s->cursor_cb = cursor_cb;
    s->userdata = userdata;

    s->bus = open_private_session_bus(err_buf, err_len);
    if (!s->bus) {
        sh_wl_session_close(s);
        return NULL;
    }

    s->effective_mode = resolve_effective_mode(s->bus, mode);
    int eis_fd = -1;
    int rc = -1;
    if (s->effective_mode == SH_WL_MODE_MUTTER) {
        rc = open_mutter_session(s, connector, err_buf, err_len, &eis_fd);
    } else {
        rc = open_portal_session(s, token_path, err_buf, err_len, &eis_fd);
    }
    if (rc < 0) {
        sh_wl_session_close(s);
        return NULL;
    }

    if (eis_fd >= 0) {
        char ei_err[256] = {0};
        if (ei_init_from_fd(s, eis_fd, ei_err, sizeof(ei_err)) < 0) {
            fprintf(stderr, "wayland libei init warning (continuing video-only): %s\n", ei_err);
        }
    }

    if (start_pipewire_capture(s, err_buf, err_len) < 0) {
        sh_wl_session_close(s);
        return NULL;
    }

    fprintf(
        stderr,
        "wayland session opened (%s): pw_node=%u ext_cursor=%d\n",
        s->effective_mode == SH_WL_MODE_MUTTER ? "mutter" : "portal",
        s->pw_node_id,
        s->ext_cursor
    );
    return s;
}

void sh_wl_session_close(sh_wl_session *s) {
    if (!s) return;
    s->closing = 1;

    if (s->pw_loop) {
        pw_thread_loop_stop(s->pw_loop);
    }
    if (s->pw_stream) {
        pw_stream_disconnect(s->pw_stream);
        pw_stream_destroy(s->pw_stream);
        s->pw_stream = NULL;
    }
    if (s->pw_core) {
        pw_core_disconnect(s->pw_core);
        s->pw_core = NULL;
    }
    if (s->pw_ctx) {
        pw_context_destroy(s->pw_ctx);
        s->pw_ctx = NULL;
    }
    if (s->pw_loop) {
        pw_thread_loop_destroy(s->pw_loop);
        s->pw_loop = NULL;
    }
    if (s->pw_remote_fd >= 0) {
        close(s->pw_remote_fd);
        s->pw_remote_fd = -1;
    }

    sh_wl_input_release_all(s);
    pthread_mutex_lock(&s->ei_mu);
    if (s->ptr_dev) { ei_device_unref(s->ptr_dev); s->ptr_dev = NULL; }
    if (s->btn_dev) { ei_device_unref(s->btn_dev); s->btn_dev = NULL; }
    if (s->scroll_dev) { ei_device_unref(s->scroll_dev); s->scroll_dev = NULL; }
    if (s->kbd_dev) { ei_device_unref(s->kbd_dev); s->kbd_dev = NULL; }
    if (s->ei_seat) { ei_seat_unref(s->ei_seat); s->ei_seat = NULL; }
    if (s->ei) { ei_unref(s->ei); s->ei = NULL; }
    pthread_mutex_unlock(&s->ei_mu);
    pthread_mutex_destroy(&s->ei_mu);

    // Gracefully stop Mutter / Portal session before closing D-Bus connection.
    if (s->bus) {
        if (s->effective_mode == SH_WL_MODE_MUTTER && s->rd_session_path[0]) {
            DBusMessage *m = dbus_message_new_method_call(
                "org.gnome.Mutter.RemoteDesktop",
                s->rd_session_path,
                "org.gnome.Mutter.RemoteDesktop.Session",
                "Stop"
            );
            if (m) {
                dbus_connection_send(s->bus, m, NULL);
                dbus_connection_flush(s->bus);
                dbus_message_unref(m);
            }
        } else if (s->effective_mode == SH_WL_MODE_PORTAL && s->rd_session_path[0]) {
            DBusMessage *m = dbus_message_new_method_call(
                "org.freedesktop.portal.Desktop",
                s->rd_session_path,
                "org.freedesktop.portal.Session",
                "Close"
            );
            if (m) {
                dbus_connection_send(s->bus, m, NULL);
                dbus_connection_flush(s->bus);
                dbus_message_unref(m);
            }
        }
        close_private_bus(s->bus);
        s->bus = NULL;
    }

    free(s->swap_buf);
    free(s->cursor_swap_buf);
    free(s);
}
