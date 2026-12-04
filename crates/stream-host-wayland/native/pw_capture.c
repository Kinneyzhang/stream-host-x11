#define _GNU_SOURCE
#include "pw_capture.h"

#include <pipewire/pipewire.h>
#include <spa/buffer/meta.h>
#include <spa/param/video/format-utils.h>
#include <spa/pod/builder.h>

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static pthread_once_t g_pw_once = PTHREAD_ONCE_INIT;
static void init_pw_once(void) { pw_init(NULL, NULL); }

static uint64_t monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static void set_err(char *buf, size_t len, const char *msg) {
    if (buf && len > 0) snprintf(buf, len, "%s", msg ? msg : "unknown error");
}

struct stream_pw_capture {
    int ext_cursor;
    uint32_t target_fps;
    struct pw_thread_loop *loop;
    struct pw_context *ctx;
    struct pw_core *core;
    struct pw_stream *stream;
    struct spa_hook listener;
    struct spa_video_info_raw video_info;
    uint32_t video_w;
    uint32_t video_h;
    uint8_t *swap_buf;
    size_t swap_cap;
    uint8_t *cursor_swap_buf;
    size_t cursor_swap_cap;
    int closing;
    stream_pw_frame_cb frame_cb;
    stream_pw_cursor_cb cursor_cb;
    void *userdata;
};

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
    stream_pw_capture *c = (stream_pw_capture *)userdata;
    if (!param || id != SPA_PARAM_Format) return;
    if (spa_format_video_raw_parse(param, &c->video_info) < 0) return;

    c->video_w = c->video_info.size.width;
    c->video_h = c->video_info.size.height;

    uint8_t buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(buf, sizeof(buf));
    const struct spa_pod *params[2];
    uint32_t n_params = 0;

    uint32_t stride = c->video_w * 4;
    uint32_t size = stride * c->video_h;
    params[n_params++] = spa_pod_builder_add_object(
        &b,
        SPA_TYPE_OBJECT_ParamBuffers, SPA_PARAM_Buffers,
        SPA_PARAM_BUFFERS_buffers, SPA_POD_CHOICE_RANGE_Int(4, 2, 8),
        SPA_PARAM_BUFFERS_blocks, SPA_POD_Int(1),
        SPA_PARAM_BUFFERS_size, SPA_POD_Int(size),
        SPA_PARAM_BUFFERS_stride, SPA_POD_Int(stride),
        SPA_PARAM_BUFFERS_dataType, SPA_POD_CHOICE_FLAGS_Int((1u << SPA_DATA_MemFd) | (1u << SPA_DATA_MemPtr))
    );

    if (c->ext_cursor) {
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

    pw_stream_update_params(c->stream, params, n_params);
}

static void handle_cursor_meta(stream_pw_capture *c, struct spa_buffer *buf) {
    if (!c->ext_cursor || !c->cursor_cb || c->video_w == 0 || c->video_h == 0) return;
    struct spa_meta_cursor *mc = spa_buffer_find_meta_data(buf, SPA_META_Cursor, sizeof(*mc));
    if (!mc || !spa_meta_cursor_is_valid(mc)) return;

    int has_bitmap = 0;
    uint32_t bw = 0, bh = 0;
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
                    if (c->cursor_swap_cap < need) {
                        uint8_t *nb = (uint8_t *)realloc(c->cursor_swap_buf, need);
                        if (nb) { c->cursor_swap_buf = nb; c->cursor_swap_cap = need; }
                    }
                    if (c->cursor_swap_cap >= need) {
                        rgba_to_bgra(raw, c->cursor_swap_buf, bw, bh, bstride);
                        bgra = c->cursor_swap_buf;
                        bgra_len = need;
                    }
                } else if (bstride == bw * 4) {
                    bgra = raw;
                    bgra_len = need;
                } else {
                    if (c->cursor_swap_cap < need) {
                        uint8_t *nb = (uint8_t *)realloc(c->cursor_swap_buf, need);
                        if (nb) { c->cursor_swap_buf = nb; c->cursor_swap_cap = need; }
                    }
                    if (c->cursor_swap_cap >= need) {
                        for (uint32_t y = 0; y < bh; y++) {
                            memcpy(c->cursor_swap_buf + (size_t)y * bw * 4, raw + (size_t)y * bstride, (size_t)bw * 4);
                        }
                        bgra = c->cursor_swap_buf;
                        bgra_len = need;
                    }
                }
            }
        }
    }

    c->cursor_cb(
        c->userdata, c->video_w, c->video_h,
        mc->position.x, mc->position.y,
        has_bitmap, bw, bh, mc->hotspot.x, mc->hotspot.y,
        bgra, bgra_len
    );
}

static void on_pw_process(void *userdata) {
    stream_pw_capture *c = (stream_pw_capture *)userdata;
    if (c->closing) return;

    uint64_t t0 = monotonic_us();
    struct pw_buffer *latest = NULL;
    struct pw_buffer *b = NULL;
    while ((b = pw_stream_dequeue_buffer(c->stream)) != NULL) {
        if (latest) pw_stream_queue_buffer(c->stream, latest);
        latest = b;
    }
    if (!latest) return;

    struct spa_buffer *buf = latest->buffer;
    handle_cursor_meta(c, buf);

    if (c->frame_cb && buf->n_datas > 0 && c->video_w > 0 && c->video_h > 0) {
        struct spa_data *d = &buf->datas[0];
        if (d->data && d->chunk && d->chunk->size > 0 && !(d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED)) {
            uint32_t stride = d->chunk->stride > 0 ? (uint32_t)d->chunk->stride : (c->video_w * 4);
            size_t need = (size_t)stride * c->video_h;
            if (d->chunk->offset + need <= d->maxsize) {
                const uint8_t *px = (const uint8_t *)d->data + d->chunk->offset;
                uint32_t out_stride = stride;
                if (c->video_info.format == SPA_VIDEO_FORMAT_RGBx ||
                    c->video_info.format == SPA_VIDEO_FORMAT_RGBA) {
                    size_t tight = (size_t)c->video_w * c->video_h * 4;
                    if (c->swap_cap < tight) {
                        uint8_t *nb = (uint8_t *)realloc(c->swap_buf, tight);
                        if (nb) { c->swap_buf = nb; c->swap_cap = tight; }
                    }
                    if (c->swap_cap >= tight) {
                        rgba_to_bgra(px, c->swap_buf, c->video_w, c->video_h, stride);
                        px = c->swap_buf;
                        out_stride = c->video_w * 4;
                    }
                }
                c->frame_cb(c->userdata, px, c->video_w, c->video_h, out_stride, monotonic_us() - t0);
            }
        }
    }

    pw_stream_queue_buffer(c->stream, latest);
}

static const struct pw_stream_events g_pw_events = {
    PW_VERSION_STREAM_EVENTS,
    .param_changed = on_pw_param_changed,
    .process = on_pw_process,
};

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
) {
    pthread_once(&g_pw_once, init_pw_once);
    stream_pw_capture *c = (stream_pw_capture *)calloc(1, sizeof(stream_pw_capture));
    if (!c) {
        if (pw_remote_fd >= 0) close(pw_remote_fd);
        set_err(err_buf, err_len, "out of memory");
        return NULL;
    }
    c->ext_cursor = ext_cursor ? 1 : 0;
    c->target_fps = target_fps > 0 ? target_fps : 60;
    c->frame_cb = frame_cb;
    c->cursor_cb = cursor_cb;
    c->userdata = userdata;

    c->loop = pw_thread_loop_new("stream-pw-cap", NULL);
    if (!c->loop) {
        if (pw_remote_fd >= 0) close(pw_remote_fd);
        stream_pw_capture_close(c);
        set_err(err_buf, err_len, "pw_thread_loop_new failed");
        return NULL;
    }
    c->ctx = pw_context_new(pw_thread_loop_get_loop(c->loop), NULL, 0);
    if (!c->ctx) {
        if (pw_remote_fd >= 0) close(pw_remote_fd);
        stream_pw_capture_close(c);
        set_err(err_buf, err_len, "pw_context_new failed");
        return NULL;
    }
    if (pw_remote_fd >= 0) {
        c->core = pw_context_connect_fd(c->ctx, pw_remote_fd, NULL, 0);
    } else {
        c->core = pw_context_connect(c->ctx, NULL, 0);
    }
    if (!c->core) {
        stream_pw_capture_close(c);
        set_err(err_buf, err_len, "pw_context_connect failed");
        return NULL;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Video",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, "Screen",
        NULL
    );
    c->stream = pw_stream_new(c->core, "stream-host-video", props);
    if (!c->stream) {
        stream_pw_capture_close(c);
        set_err(err_buf, err_len, "pw_stream_new failed");
        return NULL;
    }
    pw_stream_add_listener(c->stream, &c->listener, &g_pw_events, c);

    uint8_t pod_buf[1024];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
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
            &SPA_FRACTION(c->target_fps, 1)
        )
    );

    enum pw_stream_flags flags = (enum pw_stream_flags)(
        PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS
    );
    int r = pw_stream_connect(c->stream, PW_DIRECTION_INPUT, pw_node_id, flags, params, 1);
    if (r < 0) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "pw_stream_connect(node=%u) failed: %s", pw_node_id, strerror(-r));
        }
        stream_pw_capture_close(c);
        return NULL;
    }
    if (pw_thread_loop_start(c->loop) < 0) {
        stream_pw_capture_close(c);
        set_err(err_buf, err_len, "pw_thread_loop_start failed");
        return NULL;
    }
    return c;
}

void stream_pw_capture_dimensions(const stream_pw_capture *c, uint32_t *out_w, uint32_t *out_h) {
    if (out_w) *out_w = c ? c->video_w : 0;
    if (out_h) *out_h = c ? c->video_h : 0;
}

void stream_pw_capture_close(stream_pw_capture *c) {
    if (!c) return;
    c->closing = 1;
    if (c->loop) pw_thread_loop_stop(c->loop);
    if (c->stream) {
        pw_stream_disconnect(c->stream);
        pw_stream_destroy(c->stream);
        c->stream = NULL;
    }
    if (c->core) {
        pw_core_disconnect(c->core);
        c->core = NULL;
    }
    if (c->ctx) {
        pw_context_destroy(c->ctx);
        c->ctx = NULL;
    }
    if (c->loop) {
        pw_thread_loop_destroy(c->loop);
        c->loop = NULL;
    }
    free(c->swap_buf);
    free(c->cursor_swap_buf);
    free(c);
}
