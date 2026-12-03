#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct sh_wl_session sh_wl_session;

enum sh_wl_mode {
    SH_WL_MODE_AUTO = 0,   // Prefer headless GNOME Mutter if available, else universal xdg-desktop-portal
    SH_WL_MODE_MUTTER = 1, // org.gnome.Mutter.RemoteDesktop + ScreenCast (zero consent dialog, headless GNOME)
    SH_WL_MODE_PORTAL = 2, // org.freedesktop.portal.RemoteDesktop + ScreenCast (GNOME, KDE, Hyprland, Sway)
};

typedef struct sh_wl_display_info {
    char name[64];
    uint32_t width;
    uint32_t height;
    uint32_t refresh_num;
    uint32_t refresh_den;
    int32_t origin_x;
    int32_t origin_y;
    int primary;
} sh_wl_display_info;

typedef void (*sh_wl_frame_cb)(
    void *userdata,
    const uint8_t *bgra,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint64_t capture_us
);

typedef void (*sh_wl_cursor_cb)(
    void *userdata,
    uint32_t src_w,
    uint32_t src_h,
    int32_t x,
    int32_t y,
    int has_bitmap,
    uint32_t bmp_w,
    uint32_t bmp_h,
    int32_t hot_x,
    int32_t hot_y,
    const uint8_t *bgra,
    size_t bgra_len
);

// Returns 1 if an active Wayland compositor (Mutter or xdg-desktop-portal) is reachable on session D-Bus.
int sh_wl_is_available(int mode);

// Query available Wayland outputs (via Mutter DisplayConfig when available, or Portal placeholder).
// Returns number of displays written (>= 1 on success), or < 0 on error.
int sh_wl_query_displays(
    int mode,
    sh_wl_display_info *out,
    int max_out,
    char *err_buf,
    size_t err_len
);

// Open a combined Wayland ScreenCast (PipeWire) + RemoteDesktop (libei) session and start capturing.
// - `connector`: monitor name (e.g. "Meta-0") for Mutter RecordMonitor; ignored for Portal.
// - `token_path`: optional path to load/save Portal `restore_token` (persist_mode=2).
// - `ext_cursor`: 1 for separate hardware cursor metadata (SPA_META_Cursor), 0 for embedded cursor.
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
);

// Input injection via libei (EIS) bound to the active RemoteDesktop session.
void sh_wl_input_pointer_abs(sh_wl_session *sess, uint16_t norm_x, uint16_t norm_y);
void sh_wl_input_button(sh_wl_session *sess, uint16_t norm_x, uint16_t norm_y, uint8_t proto_btn, int pressed);
void sh_wl_input_scroll(sh_wl_session *sess, int has_pos, uint16_t norm_x, uint16_t norm_y, int16_t v120, int16_t h120);
void sh_wl_input_key(sh_wl_session *sess, uint32_t evdev_code, int pressed);
void sh_wl_input_release_all(sh_wl_session *sess);

// Stop PipeWire stream, release held inputs, close libei and D-Bus session cleanly.
void sh_wl_session_close(sh_wl_session *sess);

#ifdef __cplusplus
}
#endif
