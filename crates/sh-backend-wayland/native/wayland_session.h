#pragma once
#include "dbus_common.h"
#include "pw_capture.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct sh_wl_session sh_wl_session;

enum sh_wl_mode {
    SH_WL_MODE_AUTO = 0,
    SH_WL_MODE_MUTTER = 1,
    SH_WL_MODE_PORTAL = 2,
};

int sh_wl_is_available(int mode);

int sh_wl_query_displays(
    int mode,
    sh_wl_display_info *out,
    int max_out,
    char *err_buf,
    size_t err_len
);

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
);

void sh_wl_input_pointer_abs(sh_wl_session *sess, uint16_t norm_x, uint16_t norm_y);
void sh_wl_input_button(sh_wl_session *sess, uint16_t norm_x, uint16_t norm_y, uint8_t proto_btn, int pressed);
void sh_wl_input_scroll(sh_wl_session *sess, int has_pos, uint16_t norm_x, uint16_t norm_y, int16_t v120, int16_t h120);
void sh_wl_input_key(sh_wl_session *sess, uint32_t evdev_code, int pressed);
void sh_wl_input_release_all(sh_wl_session *sess);
void sh_wl_session_close(sh_wl_session *sess);

#ifdef __cplusplus
}
#endif
