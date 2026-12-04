// Thin composition layer combining D-Bus session negotiation (Mutter or Portal),
// PipeWire capture (`pw_capture.c`), and libei input (`ei_input.c`).

#define _GNU_SOURCE
#include "wayland_session.h"
#include "dbus_mutter.h"
#include "dbus_portal.h"
#include "ei_input.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

struct sh_wl_session {
    int effective_mode;
    DBusConnection *bus;
    char session_path[256];
    sh_pw_capture *pw;
    sh_ei_input *ei;
};

static int resolve_mode(DBusConnection *bus, int requested) {
    if (requested == SH_WL_MODE_MUTTER) return SH_WL_MODE_MUTTER;
    if (requested == SH_WL_MODE_PORTAL) return SH_WL_MODE_PORTAL;
    if (sh_dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
        sh_dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast")) {
        return SH_WL_MODE_MUTTER;
    }
    return SH_WL_MODE_PORTAL;
}

int sh_wl_is_available(int mode) {
    char err[128];
    DBusConnection *bus = sh_dbus_open_private(err, sizeof(err));
    if (!bus) return 0;
    int ok = 0;
    if (mode == SH_WL_MODE_MUTTER) {
        ok = sh_dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
             sh_dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast");
    } else if (mode == SH_WL_MODE_PORTAL) {
        ok = sh_dbus_name_has_owner(bus, "org.freedesktop.portal.Desktop") ||
             getenv("WAYLAND_DISPLAY") != NULL;
    } else {
        ok = (sh_dbus_name_has_owner(bus, "org.gnome.Mutter.RemoteDesktop") &&
              sh_dbus_name_has_owner(bus, "org.gnome.Mutter.ScreenCast")) ||
             getenv("WAYLAND_DISPLAY") != NULL;
    }
    sh_dbus_close_private(bus);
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
        sh_dbus_set_err(err_buf, err_len, "invalid display output buffer");
        return -1;
    }
    DBusConnection *bus = sh_dbus_open_private(err_buf, err_len);
    if (!bus) return -1;

    int count = sh_mutter_query_displays(bus, out, max_out);
    if (count > 0) {
        sh_dbus_close_private(bus);
        return count;
    }
    int eff = resolve_mode(bus, mode);
    sh_dbus_close_private(bus);

    if (eff == SH_WL_MODE_MUTTER) {
        sh_dbus_set_err(err_buf, err_len, "Mutter DisplayConfig returned no active monitors");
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

sh_wl_session *sh_wl_session_open(
    int mode,
    const char *connector,
    const char *token_path,
    int ext_cursor,
    uint32_t target_fps,
    sh_pw_frame_cb frame_cb,
    sh_pw_cursor_cb cursor_cb,
    void *userdata,
    char *err_buf,
    size_t err_len
) {
    sh_wl_session *s = (sh_wl_session *)calloc(1, sizeof(sh_wl_session));
    if (!s) {
        sh_dbus_set_err(err_buf, err_len, "out of memory");
        return NULL;
    }
    s->bus = sh_dbus_open_private(err_buf, err_len);
    if (!s->bus) {
        free(s);
        return NULL;
    }
    s->effective_mode = resolve_mode(s->bus, mode);

    uint32_t pw_node = 0;
    int pw_fd = -1;
    int eis_fd = -1;
    int rc = -1;
    if (s->effective_mode == SH_WL_MODE_MUTTER) {
        rc = sh_mutter_open_session(
            s->bus, connector, ext_cursor,
            s->session_path, sizeof(s->session_path),
            &pw_node, &eis_fd, err_buf, err_len
        );
    } else {
        rc = sh_portal_open_session(
            s->bus, token_path, ext_cursor,
            s->session_path, sizeof(s->session_path),
            &pw_node, &pw_fd, &eis_fd, err_buf, err_len
        );
    }
    if (rc < 0) {
        sh_wl_session_close(s);
        return NULL;
    }

    if (eis_fd >= 0) {
        char ei_err[256] = {0};
        s->ei = sh_ei_input_open(eis_fd, ei_err, sizeof(ei_err));
        if (!s->ei) {
            fprintf(stderr, "wayland libei init warning (continuing video-only): %s\n", ei_err);
        }
    }

    s->pw = sh_pw_capture_open(
        pw_node, pw_fd, ext_cursor, target_fps,
        frame_cb, cursor_cb, userdata, err_buf, err_len
    );
    if (!s->pw) {
        sh_wl_session_close(s);
        return NULL;
    }

    fprintf(
        stderr,
        "wayland session opened (%s): pw_node=%u ext_cursor=%d\n",
        s->effective_mode == SH_WL_MODE_MUTTER ? "mutter" : "portal",
        pw_node, ext_cursor ? 1 : 0
    );
    return s;
}

void sh_wl_input_pointer_abs(sh_wl_session *s, uint16_t nx, uint16_t ny) {
    if (!s || !s->ei) return;
    uint32_t w = 0, h = 0;
    sh_pw_capture_dimensions(s->pw, &w, &h);
    sh_ei_input_pointer_abs(s->ei, nx, ny, w, h);
}

void sh_wl_input_button(sh_wl_session *s, uint16_t nx, uint16_t ny, uint8_t proto_btn, int pressed) {
    if (!s || !s->ei) return;
    uint32_t w = 0, h = 0;
    sh_pw_capture_dimensions(s->pw, &w, &h);
    sh_ei_input_button(s->ei, nx, ny, w, h, proto_btn, pressed);
}

void sh_wl_input_scroll(sh_wl_session *s, int has_pos, uint16_t nx, uint16_t ny, int16_t v120, int16_t h120) {
    if (!s || !s->ei) return;
    uint32_t w = 0, h = 0;
    sh_pw_capture_dimensions(s->pw, &w, &h);
    sh_ei_input_scroll(s->ei, has_pos, nx, ny, w, h, v120, h120);
}

void sh_wl_input_key(sh_wl_session *s, uint32_t evdev_code, int pressed) {
    if (!s || !s->ei) return;
    sh_ei_input_key(s->ei, evdev_code, pressed);
}

void sh_wl_input_release_all(sh_wl_session *s) {
    if (!s || !s->ei) return;
    sh_ei_input_release_all(s->ei);
}

void sh_wl_session_close(sh_wl_session *s) {
    if (!s) return;
    if (s->pw) { sh_pw_capture_close(s->pw); s->pw = NULL; }
    if (s->ei) { sh_ei_input_close(s->ei); s->ei = NULL; }
    if (s->bus) {
        if (s->effective_mode == SH_WL_MODE_MUTTER) {
            sh_mutter_stop_session(s->bus, s->session_path);
        } else {
            sh_portal_close_session(s->bus, s->session_path);
        }
        sh_dbus_close_private(s->bus);
        s->bus = NULL;
    }
    free(s);
}
