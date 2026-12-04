#pragma once
#include <stddef.h>
#include <stdint.h>

// Standalone reusable PipeWire video + SPA_META_Cursor receiver.
// Zero dependency on D-Bus, Portal, Mutter, or libei: connects to any PipeWire node_id
// (either on the default PipeWire daemon or via a Portal-provided pw_remote_fd).

typedef struct stream_pw_capture stream_pw_capture;

typedef void (*stream_pw_frame_cb)(
    void *userdata,
    const uint8_t *bgra,
    uint32_t width,
    uint32_t height,
    uint32_t stride,
    uint64_t capture_us
);

typedef void (*stream_pw_cursor_cb)(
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

// Start capturing `pw_node_id`.
// If `pw_remote_fd >= 0`, ownership is transferred to PipeWire (even on error); pass -1 for default daemon.
stream_pw_capture *stream_pw_capture_open(
    uint32_t pw_node_id,
    int pw_remote_fd,
    int ext_cursor,
    uint32_t target_fps,
    stream_pw_frame_cb frame_cb,
    stream_pw_cursor_cb cursor_cb,
    void *userdata,
    char *err_buf,
    size_t err_len
);

void stream_pw_capture_dimensions(const stream_pw_capture *cap, uint32_t *out_w, uint32_t *out_h);
void stream_pw_capture_close(stream_pw_capture *cap);
