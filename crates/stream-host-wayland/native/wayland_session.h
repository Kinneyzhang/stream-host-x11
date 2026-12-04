#pragma once
#include "dbus_common.h"
#include "pw_capture.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct stream_wl_session stream_wl_session;

enum stream_wl_mode {
    STREAM_WL_MODE_AUTO = 0,
    STREAM_WL_MODE_MUTTER = 1,
    STREAM_WL_MODE_PORTAL = 2,
};

int stream_wl_is_available(int mode);
void stream_wl_probe(stream_wl_probe_info *out);

int stream_wl_query_displays(
    int mode,
    int include_virtual,
    stream_wl_display_info *out,
    int max_out,
    char *err_buf,
    size_t err_len
);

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
);

void stream_wl_input_pointer_abs(stream_wl_session *sess, uint16_t norm_x, uint16_t norm_y);
void stream_wl_input_button(stream_wl_session *sess, uint16_t norm_x, uint16_t norm_y, uint8_t proto_btn, int pressed);
void stream_wl_input_scroll(stream_wl_session *sess, int has_pos, uint16_t norm_x, uint16_t norm_y, int16_t v120, int16_t h120);
void stream_wl_input_key(stream_wl_session *sess, uint32_t evdev_code, int pressed);
void stream_wl_input_touch(stream_wl_session *sess, uint32_t contact_id, int phase, uint16_t norm_x, uint16_t norm_y);
void stream_wl_input_release_all(stream_wl_session *sess);
void stream_wl_session_close(stream_wl_session *sess);

#ifdef __cplusplus
}
#endif
