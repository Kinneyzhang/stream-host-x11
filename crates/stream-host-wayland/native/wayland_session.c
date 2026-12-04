// Thin composition layer combining D-Bus session negotiation (Mutter or Portal),
// PipeWire capture (`pw_capture.c`), libei input (`ei_input.c`), and Portal D-Bus input fallback.

#define _GNU_SOURCE
#include "wayland_session.h"
#include "dbus_mutter.h"
#include "dbus_portal.h"
#include "ei_input.h"

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#ifndef BTN_LEFT
#define BTN_LEFT 0x110
#define BTN_RIGHT 0x111
#define BTN_MIDDLE 0x112
#define BTN_SIDE 0x113
#define BTN_EXTRA 0x114
#endif

struct stream_wl_session {
    int effective_mode;
    DBusConnection *bus;
    pthread_mutex_t bus_mu;
    char session_path[256];
    uint32_t pw_node;
    uint32_t portal_w;
    uint32_t portal_h;
    stream_pw_capture *pw;
    stream_ei_input *ei;
};

static int resolve_mode(DBusConnection *bus, int requested) {
    if (requested == STREAM_WL_MODE_MUTTER) return STREAM_WL_MODE_MUTTER;
    if (requested == STREAM_WL_MODE_PORTAL) return STREAM_WL_MODE_PORTAL;
    if (stream_dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
        stream_dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast")) {
        return STREAM_WL_MODE_MUTTER;
    }
    return STREAM_WL_MODE_PORTAL;
}

void stream_wl_probe(stream_wl_probe_info *out) {
    if (!out) return;
    memset(out, 0, sizeof(*out));
    char err[128];
    DBusConnection *bus = stream_dbus_open_private(err, sizeof(err));
    if (!bus) return;
    out->dbus_ok = 1;
    out->mutter_ready = stream_dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
                        stream_dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast");
    out->portal_ready = stream_dbus_name_has_owner(bus, "org.freedesktop.portal.Desktop");
    stream_dbus_close_private(bus);
}

int stream_wl_is_available(int mode) {
    stream_wl_probe_info info;
    stream_wl_probe(&info);
    if (!info.dbus_ok) return 0;
    if (mode == STREAM_WL_MODE_MUTTER) return info.mutter_ready;
    if (mode == STREAM_WL_MODE_PORTAL) return info.portal_ready || getenv("WAYLAND_DISPLAY") != NULL;
    return info.mutter_ready || info.portal_ready || getenv("WAYLAND_DISPLAY") != NULL;
}

int stream_wl_query_displays(
    int mode,
    int include_virtual,
    stream_wl_display_info *out,
    int max_out,
    char *err_buf,
    size_t err_len
) {
    if (!out || max_out <= 0) {
        stream_dbus_set_err(err_buf, err_len, "invalid display output buffer");
        return -1;
    }
    DBusConnection *bus = stream_dbus_open_private(err_buf, err_len);
    if (!bus) return -1;

    int count = stream_mutter_query_displays(bus, out, max_out);
    int eff = resolve_mode(bus, mode);
    stream_dbus_close_private(bus);

    if (count > 0) {
        if (include_virtual && eff == STREAM_WL_MODE_MUTTER && count < max_out) {
            memset(&out[count], 0, sizeof(out[count]));
            snprintf(out[count].name, sizeof(out[count].name), "Mutter-Virtual");
            out[count].width = 1920;
            out[count].height = 1080;
            out[count].refresh_num = 60;
            out[count].refresh_den = 1;
            out[count].primary = 0;
            count++;
        }
        return count;
    }

    if (eff == STREAM_WL_MODE_MUTTER) {
        if (include_virtual) {
            memset(&out[0], 0, sizeof(out[0]));
            snprintf(out[0].name, sizeof(out[0].name), "Mutter-Virtual");
            out[0].width = 1920;
            out[0].height = 1080;
            out[0].refresh_num = 60;
            out[0].refresh_den = 1;
            out[0].primary = 1;
            return 1;
        }
        stream_dbus_set_err(err_buf, err_len, "Mutter DisplayConfig returned no active monitors");
        return -1;
    }

    memset(&out[0], 0, sizeof(out[0]));
    snprintf(out[0].name, sizeof(out[0].name), "Wayland-Portal");
    out[0].width = 1920;
    out[0].height = 1080;
    out[0].refresh_num = 60;
    out[0].refresh_den = 1;
    out[0].primary = 1;
    return 1;
}

stream_wl_session *stream_wl_session_open(
    int mode,
    const char *connector,
    int32_t origin_x,
    int32_t origin_y,
    uint32_t disp_w,
    uint32_t disp_h,
    const char *token_path,
    int ext_cursor,
    uint32_t target_fps,
    stream_pw_frame_cb frame_cb,
    stream_pw_cursor_cb cursor_cb,
    void *userdata,
    char *err_buf,
    size_t err_len
) {
    stream_wl_session *s = (stream_wl_session *)calloc(1, sizeof(stream_wl_session));
    if (!s) {
        stream_dbus_set_err(err_buf, err_len, "out of memory");
        return NULL;
    }
    pthread_mutex_init(&s->bus_mu, NULL);
    s->bus = stream_dbus_open_private(err_buf, err_len);
    if (!s->bus) {
        pthread_mutex_destroy(&s->bus_mu);
        free(s);
        return NULL;
    }
    s->effective_mode = resolve_mode(s->bus, mode);

    uint32_t pw_node = 0;
    int pw_fd = -1;
    int eis_fd = -1;
    int rc = -1;
    char mapping_id[128] = {0};
    int32_t target_x = origin_x;
    int32_t target_y = origin_y;
    uint32_t target_w = disp_w;
    uint32_t target_h = disp_h;

    if (s->effective_mode == STREAM_WL_MODE_MUTTER) {
        rc = stream_mutter_open_session(
            s->bus, connector, ext_cursor,
            s->session_path, sizeof(s->session_path),
            &pw_node, &eis_fd, err_buf, err_len
        );
    } else {
        stream_portal_stream_info pinfo;
        rc = stream_portal_open_session(
            s->bus, token_path, ext_cursor,
            s->session_path, sizeof(s->session_path),
            &pinfo, &pw_fd, &eis_fd, err_buf, err_len
        );
        if (rc == 0) {
            pw_node = pinfo.pw_node_id;
            if (pinfo.width > 0 && pinfo.height > 0) {
                target_w = pinfo.width;
                target_h = pinfo.height;
                target_x = pinfo.origin_x;
                target_y = pinfo.origin_y;
            }
            snprintf(mapping_id, sizeof(mapping_id), "%s", pinfo.mapping_id);
        }
    }
    if (rc < 0) {
        stream_wl_session_close(s);
        return NULL;
    }
    s->pw_node = pw_node;
    s->portal_w = target_w > 0 ? target_w : 1920;
    s->portal_h = target_h > 0 ? target_h : 1080;

    if (eis_fd >= 0) {
        char ei_err[256] = {0};
        s->ei = stream_ei_input_open(eis_fd, ei_err, sizeof(ei_err));
        if (s->ei) {
            stream_ei_input_set_target_region(s->ei, mapping_id, target_x, target_y, target_w, target_h);
        } else {
            fprintf(stderr, "wayland libei init warning (using Portal D-Bus input fallback if available): %s\n", ei_err);
        }
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL) {
        fprintf(stderr, "wayland portal: ConnectToEIS unavailable, using D-Bus Notify* input fallback\n");
    }

    s->pw = stream_pw_capture_open(
        pw_node, pw_fd, ext_cursor, target_fps,
        frame_cb, cursor_cb, userdata, err_buf, err_len
    );
    if (!s->pw) {
        stream_wl_session_close(s);
        return NULL;
    }

    fprintf(
        stderr,
        "wayland session opened (%s): pw_node=%u ext_cursor=%d input=%s\n",
        s->effective_mode == STREAM_WL_MODE_MUTTER ? "mutter" : "portal",
        pw_node, ext_cursor ? 1 : 0,
        s->ei ? "libei" : (s->effective_mode == STREAM_WL_MODE_PORTAL ? "portal-dbus" : "none")
    );
    return s;
}

static uint32_t proto_btn_to_evdev(uint8_t b) {
    switch (b) {
        case 1: return BTN_LEFT;
        case 2: return BTN_MIDDLE;
        case 3: return BTN_RIGHT;
        case 4: return BTN_SIDE;
        case 5: return BTN_EXTRA;
        default: return 0;
    }
}

static void portal_dims(stream_wl_session *s, double *w, double *h) {
    uint32_t pw_w = 0, pw_h = 0;
    stream_pw_capture_dimensions(s->pw, &pw_w, &pw_h);
    *w = (double)(pw_w > 0 ? pw_w : (s->portal_w > 0 ? s->portal_w : 1920));
    *h = (double)(pw_h > 0 ? pw_h : (s->portal_h > 0 ? s->portal_h : 1080));
}

void stream_wl_input_pointer_abs(stream_wl_session *s, uint16_t nx, uint16_t ny) {
    if (!s) return;
    if (s->ei) {
        uint32_t w = 0, h = 0;
        stream_pw_capture_dimensions(s->pw, &w, &h);
        stream_ei_input_pointer_abs(s->ei, nx, ny, w, h);
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL && s->bus) {
        double w, h;
        portal_dims(s, &w, &h);
        double x = ((double)nx / 65535.0) * (w > 1.0 ? w - 1.0 : 0.0);
        double y = ((double)ny / 65535.0) * (h > 1.0 ? h - 1.0 : 0.0);
        pthread_mutex_lock(&s->bus_mu);
        stream_portal_notify_pointer_abs(s->bus, s->session_path, s->pw_node, x, y);
        pthread_mutex_unlock(&s->bus_mu);
    }
}

void stream_wl_input_button(stream_wl_session *s, uint16_t nx, uint16_t ny, uint8_t proto_btn, int pressed) {
    if (!s) return;
    if (s->ei) {
        uint32_t w = 0, h = 0;
        stream_pw_capture_dimensions(s->pw, &w, &h);
        stream_ei_input_button(s->ei, nx, ny, w, h, proto_btn, pressed);
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL && s->bus) {
        uint32_t code = proto_btn_to_evdev(proto_btn);
        if (code == 0) return;
        double w, h;
        portal_dims(s, &w, &h);
        double x = ((double)nx / 65535.0) * (w > 1.0 ? w - 1.0 : 0.0);
        double y = ((double)ny / 65535.0) * (h > 1.0 ? h - 1.0 : 0.0);
        pthread_mutex_lock(&s->bus_mu);
        stream_portal_notify_pointer_abs(s->bus, s->session_path, s->pw_node, x, y);
        stream_portal_notify_button(s->bus, s->session_path, (int32_t)code, pressed ? 1u : 0u);
        pthread_mutex_unlock(&s->bus_mu);
    }
}

void stream_wl_input_scroll(stream_wl_session *s, int has_pos, uint16_t nx, uint16_t ny, int16_t v120, int16_t h120) {
    if (!s) return;
    if (s->ei) {
        uint32_t w = 0, h = 0;
        stream_pw_capture_dimensions(s->pw, &w, &h);
        stream_ei_input_scroll(s->ei, has_pos, nx, ny, w, h, v120, h120);
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL && s->bus) {
        pthread_mutex_lock(&s->bus_mu);
        if (has_pos) {
            double w, h;
            portal_dims(s, &w, &h);
            double x = ((double)nx / 65535.0) * (w > 1.0 ? w - 1.0 : 0.0);
            double y = ((double)ny / 65535.0) * (h > 1.0 ? h - 1.0 : 0.0);
            stream_portal_notify_pointer_abs(s->bus, s->session_path, s->pw_node, x, y);
        }
        stream_portal_notify_scroll(s->bus, s->session_path, v120, h120);
        pthread_mutex_unlock(&s->bus_mu);
    }
}

void stream_wl_input_key(stream_wl_session *s, uint32_t evdev_code, int pressed) {
    if (!s || evdev_code == 0) return;
    if (s->ei) {
        stream_ei_input_key(s->ei, evdev_code, pressed);
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL && s->bus) {
        pthread_mutex_lock(&s->bus_mu);
        stream_portal_notify_key(s->bus, s->session_path, (int32_t)evdev_code, pressed ? 1u : 0u);
        pthread_mutex_unlock(&s->bus_mu);
    }
}

void stream_wl_input_touch(stream_wl_session *s, uint32_t contact_id, int phase, uint16_t nx, uint16_t ny) {
    if (!s) return;
    if (s->ei) {
        uint32_t w = 0, h = 0;
        stream_pw_capture_dimensions(s->pw, &w, &h);
        stream_ei_input_touch(s->ei, contact_id, phase, nx, ny, w, h);
    } else if (s->effective_mode == STREAM_WL_MODE_PORTAL && s->bus) {
        double w, h;
        portal_dims(s, &w, &h);
        double x = ((double)nx / 65535.0) * (w > 1.0 ? w - 1.0 : 0.0);
        double y = ((double)ny / 65535.0) * (h > 1.0 ? h - 1.0 : 0.0);
        pthread_mutex_lock(&s->bus_mu);
        stream_portal_notify_touch(s->bus, s->session_path, s->pw_node, contact_id, phase, x, y);
        pthread_mutex_unlock(&s->bus_mu);
    }
}

void stream_wl_input_release_all(stream_wl_session *s) {
    if (!s) return;
    if (s->ei) {
        stream_ei_input_release_all(s->ei);
    }
}

void stream_wl_session_close(stream_wl_session *s) {
    if (!s) return;
    if (s->pw) { stream_pw_capture_close(s->pw); s->pw = NULL; }
    if (s->ei) { stream_ei_input_close(s->ei); s->ei = NULL; }
    pthread_mutex_lock(&s->bus_mu);
    if (s->bus) {
        if (s->effective_mode == STREAM_WL_MODE_MUTTER) {
            stream_mutter_stop_session(s->bus, s->session_path);
        } else {
            stream_portal_close_session(s->bus, s->session_path);
        }
        stream_dbus_close_private(s->bus);
        s->bus = NULL;
    }
    pthread_mutex_unlock(&s->bus_mu);
    pthread_mutex_destroy(&s->bus_mu);
    free(s);
}
