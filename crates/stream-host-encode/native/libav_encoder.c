// In-process low-latency hardware & software video encoder built on libavcodec + libswscale.
// Compatible with FFmpeg 5.1, 6.x, and 7.x across x86_64, ARM64, and RISC-V.
// Supports:
// - Intel & AMD VA-API (hevc_vaapi / h264_vaapi): auto render-node discovery + QVBR -> VBR -> CBR fallback.
// - NVIDIA NVENC (hevc_nvenc / h264_nvenc): tight WAN VBV, LAN VBR, live in-place bitrate reconfig.
// - Software (libx264 sliced-threads / libx265 single-frame-thread): adaptive core-count threading.

#define _GNU_SOURCE
#include "libav_encoder.h"

#include <libavcodec/avcodec.h>
#include <libavutil/avutil.h>
#include <libavutil/dict.h>
#include <libavutil/error.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/opt.h>
#include <libswscale/swscale.h>

#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define STREAM_SWS_MAX_THREADS 8

static int default_worker_threads(int min_t, int max_t) {
    long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
    int t = (ncpu > 0) ? (int)(ncpu / 2) : 4;
    if (t < min_t) t = min_t;
    if (t > max_t) t = max_t;
    return t;
}

static uint64_t monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

static void set_err(char *buf, size_t len, const char *msg, int av_err) {
    if (!buf || len == 0) return;
    if (av_err < 0) {
        char avbuf[128];
        av_strerror(av_err, avbuf, sizeof(avbuf));
        snprintf(buf, len, "%s: %s", msg, avbuf);
    } else {
        snprintf(buf, len, "%s", msg);
    }
}

typedef struct sws_pool {
    int count;
    int src_y0[STREAM_SWS_MAX_THREADS];
    int src_h[STREAM_SWS_MAX_THREADS];
    int dst_y0[STREAM_SWS_MAX_THREADS];
    int dst_h[STREAM_SWS_MAX_THREADS];
    struct SwsContext *ctx[STREAM_SWS_MAX_THREADS];
    pthread_t workers[STREAM_SWS_MAX_THREADS - 1];
    pthread_mutex_t mu;
    pthread_cond_t cv_start;
    pthread_cond_t cv_done;
    uint64_t generation;
    int pending;
    int shutdown;
    int is_yuv420p;
    const uint8_t *cur_bgra;
    int cur_stride;
    AVFrame *cur_dst;
} sws_pool;

typedef struct sws_worker_arg {
    sws_pool *pool;
    int idx;
} sws_worker_arg;

static void run_sws_strip(sws_pool *pool, int idx) {
    int sy0 = pool->src_y0[idx];
    int sh = pool->src_h[idx];
    int dy0 = pool->dst_y0[idx];
    if (sh <= 0 || !pool->ctx[idx]) return;
    const uint8_t *src_slices[1] = { pool->cur_bgra + (size_t)sy0 * (size_t)pool->cur_stride };
    int src_strides[1] = { pool->cur_stride };
    uint8_t *dst_slices[4] = { NULL, NULL, NULL, NULL };
    int dst_strides[4] = { 0, 0, 0, 0 };
    dst_slices[0] = pool->cur_dst->data[0] + (size_t)dy0 * (size_t)pool->cur_dst->linesize[0];
    dst_strides[0] = pool->cur_dst->linesize[0];
    dst_slices[1] = pool->cur_dst->data[1] + (size_t)(dy0 / 2) * (size_t)pool->cur_dst->linesize[1];
    dst_strides[1] = pool->cur_dst->linesize[1];
    if (pool->is_yuv420p) {
        dst_slices[2] = pool->cur_dst->data[2] + (size_t)(dy0 / 2) * (size_t)pool->cur_dst->linesize[2];
        dst_strides[2] = pool->cur_dst->linesize[2];
    }
    sws_scale(pool->ctx[idx], src_slices, src_strides, 0, sh, dst_slices, dst_strides);
}

static void *sws_worker_main(void *arg) {
    sws_worker_arg *wa = (sws_worker_arg *)arg;
    sws_pool *pool = wa->pool;
    int idx = wa->idx;
    free(wa);
    uint64_t seen = 0;
    for (;;) {
        pthread_mutex_lock(&pool->mu);
        while (!pool->shutdown && pool->generation == seen) {
            pthread_cond_wait(&pool->cv_start, &pool->mu);
        }
        if (pool->shutdown) {
            pthread_mutex_unlock(&pool->mu);
            break;
        }
        seen = pool->generation;
        pthread_mutex_unlock(&pool->mu);

        run_sws_strip(pool, idx);

        pthread_mutex_lock(&pool->mu);
        pool->pending--;
        if (pool->pending == 0) {
            pthread_cond_signal(&pool->cv_done);
        }
        pthread_mutex_unlock(&pool->mu);
    }
    return NULL;
}

static void sws_pool_destroy(sws_pool *pool) {
    if (!pool) return;
    if (pool->count > 1) {
        pthread_mutex_lock(&pool->mu);
        pool->shutdown = 1;
        pthread_cond_broadcast(&pool->cv_start);
        pthread_mutex_unlock(&pool->mu);
        for (int i = 0; i < pool->count - 1; i++) {
            pthread_join(pool->workers[i], NULL);
        }
        pthread_mutex_destroy(&pool->mu);
        pthread_cond_destroy(&pool->cv_start);
        pthread_cond_destroy(&pool->cv_done);
    }
    for (int i = 0; i < STREAM_SWS_MAX_THREADS; i++) {
        if (pool->ctx[i]) sws_freeContext(pool->ctx[i]);
    }
    free(pool);
}

static sws_pool *sws_pool_create(
    int src_w,
    int src_h,
    int dst_w,
    int dst_h,
    enum AVPixelFormat dst_fmt
) {
    sws_pool *pool = (sws_pool *)calloc(1, sizeof(sws_pool));
    if (!pool) return NULL;
    int nthreads = default_worker_threads(2, STREAM_SWS_MAX_THREADS);
    pool->count = nthreads;
    pool->is_yuv420p = (dst_fmt == AV_PIX_FMT_YUV420P) ? 1 : 0;

    int dst_strip = (dst_h / nthreads) & ~1;
    if (dst_strip < 16 || src_h < nthreads * 16) {
        free(pool);
        return NULL;
    }
    int is_native = (src_w == dst_w && src_h == dst_h);
    int flags = is_native ? SWS_FAST_BILINEAR : SWS_BILINEAR;
    const int *tbl = sws_getCoefficients(SWS_CS_ITU709);
    int cur_dy = 0;
    int cur_sy = 0;
    for (int i = 0; i < nthreads; i++) {
        int dh = (i == nthreads - 1) ? (dst_h - cur_dy) : dst_strip;
        int next_dy = cur_dy + dh;
        int next_sy = (i == nthreads - 1) ? src_h : ((int)(((int64_t)next_dy * src_h) / dst_h) & ~1);
        int sh = next_sy - cur_sy;
        if (sh < 2) {
            pool->count = 0;
            sws_pool_destroy(pool);
            return NULL;
        }
        pool->src_y0[i] = cur_sy;
        pool->src_h[i] = sh;
        pool->dst_y0[i] = cur_dy;
        pool->dst_h[i] = dh;
        pool->ctx[i] = sws_getContext(
            src_w, sh, AV_PIX_FMT_BGR0,
            dst_w, dh, dst_fmt,
            flags, NULL, NULL, NULL
        );
        if (!pool->ctx[i]) {
            pool->count = 0;
            sws_pool_destroy(pool);
            return NULL;
        }
        sws_setColorspaceDetails(pool->ctx[i], tbl, 1, tbl, 0, 0, 1 << 16, 1 << 16);
        cur_dy = next_dy;
        cur_sy = next_sy;
    }

    pthread_mutex_init(&pool->mu, NULL);
    pthread_cond_init(&pool->cv_start, NULL);
    pthread_cond_init(&pool->cv_done, NULL);
    for (int i = 1; i < nthreads; i++) {
        sws_worker_arg *wa = (sws_worker_arg *)malloc(sizeof(sws_worker_arg));
        wa->pool = pool;
        wa->idx = i;
        pthread_create(&pool->workers[i - 1], NULL, sws_worker_main, wa);
    }
    return pool;
}

static void sws_pool_convert(sws_pool *pool, const uint8_t *bgra, int stride, AVFrame *dst) {
    pthread_mutex_lock(&pool->mu);
    pool->cur_bgra = bgra;
    pool->cur_stride = stride;
    pool->cur_dst = dst;
    pool->pending = pool->count - 1;
    pool->generation++;
    pthread_cond_broadcast(&pool->cv_start);
    pthread_mutex_unlock(&pool->mu);

    run_sws_strip(pool, 0);

    pthread_mutex_lock(&pool->mu);
    while (pool->pending > 0) {
        pthread_cond_wait(&pool->cv_done, &pool->mu);
    }
    pthread_mutex_unlock(&pool->mu);
}

struct stream_enc {
    stream_enc_config cfg;
    char render_device[128];
    int active_backend;
    int current_bitrate_kbps;
    int64_t pts;

    AVCodecContext *ctx;
    AVBufferRef *hw_device_ctx;
    AVFrame *sw_frame;
    AVFrame *hw_frame;
    AVPacket *pkt;
    struct SwsContext *sws;
    sws_pool *sws_pool;

    uint8_t *out_buf;
    size_t out_cap;
    uint8_t *vps;
    size_t vps_len;
    uint8_t *sps;
    size_t sps_len;
    uint8_t *pps;
    size_t pps_len;
};

static const char *codec_name_for(int backend, int codec) {
    int is_hevc = (codec == STREAM_ENC_CODEC_HEVC);
    switch (backend) {
        case STREAM_ENC_BACKEND_VAAPI:
            return is_hevc ? "hevc_vaapi" : "h264_vaapi";
        case STREAM_ENC_BACKEND_NVENC:
            return is_hevc ? "hevc_nvenc" : "h264_nvenc";
        default:
            return is_hevc ? "libx265" : "libx264";
    }
}

static int ensure_out_cap(stream_enc *enc, size_t need) {
    if (enc->out_cap >= need) return 0;
    size_t cap = enc->out_cap ? enc->out_cap * 2 : 131072;
    while (cap < need) cap *= 2;
    uint8_t *p = (uint8_t *)realloc(enc->out_buf, cap);
    if (!p) return -1;
    enc->out_buf = p;
    enc->out_cap = cap;
    return 0;
}

static void save_param(uint8_t **dst, size_t *dst_len, const uint8_t *src, size_t len) {
    uint8_t *copy = (uint8_t *)malloc(len);
    if (!copy) return;
    memcpy(copy, src, len);
    free(*dst);
    *dst = copy;
    *dst_len = len;
}

static int scan_and_cache_params(stream_enc *enc, const uint8_t *data, size_t len) {
    int is_hevc = (enc->cfg.codec == STREAM_ENC_CODEC_HEVC);
    int has_sps = 0;
    size_t i = 0;
    while (i + 3 < len) {
        size_t sc_start = 0, sc_len = 0;
        if (data[i] == 0 && data[i + 1] == 0) {
            if (data[i + 2] == 1) {
                sc_start = i;
                sc_len = 3;
            } else if (i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1) {
                sc_start = i;
                sc_len = 4;
            }
        }
        if (sc_len == 0) {
            i++;
            continue;
        }
        size_t payload = sc_start + sc_len;
        size_t next = payload;
        while (next + 3 < len) {
            if (data[next] == 0 && data[next + 1] == 0 &&
                (data[next + 2] == 1 || (data[next + 2] == 0 && data[next + 3] == 1))) {
                break;
            }
            next++;
        }
        if (next + 3 >= len) next = len;
        if (payload < next) {
            size_t nalu_full_len = next - sc_start;
            uint8_t first = data[payload];
            if (is_hevc) {
                uint8_t nt = (first >> 1) & 0x3F;
                if (nt == 32) save_param(&enc->vps, &enc->vps_len, data + sc_start, nalu_full_len);
                else if (nt == 33) {
                    save_param(&enc->sps, &enc->sps_len, data + sc_start, nalu_full_len);
                    has_sps = 1;
                } else if (nt == 34) {
                    save_param(&enc->pps, &enc->pps_len, data + sc_start, nalu_full_len);
                }
            } else {
                uint8_t nt = first & 0x1F;
                if (nt == 7) {
                    save_param(&enc->sps, &enc->sps_len, data + sc_start, nalu_full_len);
                    has_sps = 1;
                } else if (nt == 8) {
                    save_param(&enc->pps, &enc->pps_len, data + sc_start, nalu_full_len);
                }
            }
        }
        i = next;
    }
    return has_sps;
}

static void free_codec_only(stream_enc *enc) {
    if (enc->hw_frame) {
        av_frame_free(&enc->hw_frame);
    }
    if (enc->ctx) {
        avcodec_free_context(&enc->ctx);
    }
}

static int open_vaapi_device(stream_enc *enc, char *err_buf, size_t err_len) {
    if (enc->hw_device_ctx) return 0;

    const char *explicit_dev = enc->render_device[0] ? enc->render_device : getenv("STREAM_VAAPI_DEVICE");
    if (explicit_dev && explicit_dev[0]) {
        int r = av_hwdevice_ctx_create(&enc->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, explicit_dev, NULL, 0);
        if (r < 0) {
            set_err(err_buf, err_len, "av_hwdevice_ctx_create(VAAPI) failed", r);
        }
        return r;
    }

    int last_err = AVERROR(ENODEV);
    for (int idx = 128; idx <= 135; idx++) {
        char path[64];
        snprintf(path, sizeof(path), "/dev/dri/renderD%d", idx);
        if (access(path, R_OK | W_OK) != 0) continue;
        int r = av_hwdevice_ctx_create(&enc->hw_device_ctx, AV_HWDEVICE_TYPE_VAAPI, path, NULL, 0);
        if (r == 0) {
            snprintf(enc->render_device, sizeof(enc->render_device), "%s", path);
            return 0;
        }
        last_err = r;
    }
    set_err(err_buf, err_len, "no usable VA-API device under /dev/dri/renderD*", last_err);
    return last_err;
}

static int init_vaapi_frames(stream_enc *enc, AVCodecContext *ctx, char *err_buf, size_t err_len) {
    int r = open_vaapi_device(enc, err_buf, err_len);
    if (r < 0) return r;

    AVBufferRef *hw_frames_ref = av_hwframe_ctx_alloc(enc->hw_device_ctx);
    if (!hw_frames_ref) {
        set_err(err_buf, err_len, "av_hwframe_ctx_alloc failed", 0);
        return AVERROR(ENOMEM);
    }
    AVHWFramesContext *fc = (AVHWFramesContext *)hw_frames_ref->data;
    fc->format = AV_PIX_FMT_VAAPI;
    fc->sw_format = AV_PIX_FMT_NV12;
    fc->width = enc->cfg.out_width;
    fc->height = enc->cfg.out_height;
    fc->initial_pool_size = 8;

    r = av_hwframe_ctx_init(hw_frames_ref);
    if (r < 0) {
        av_buffer_unref(&hw_frames_ref);
        set_err(err_buf, err_len, "av_hwframe_ctx_init(VAAPI) failed", r);
        return r;
    }
    ctx->hw_frames_ctx = hw_frames_ref;
    ctx->pix_fmt = AV_PIX_FMT_VAAPI;
    return 0;
}

static int64_t nvenc_vbv_buffer_bits(int bitrate_kbps, int fps) {
    int64_t bps = (int64_t)(bitrate_kbps > 250 ? bitrate_kbps : 250) * 1000LL;
    int eff_fps = fps > 0 ? fps : 30;
    if (bitrate_kbps <= 4000) {
        int64_t buf = (bps / eff_fps) * 2;
        if (buf < 140000) buf = 140000;
        if (buf > 320000) buf = 320000;
        return buf;
    }
    int64_t buf = bps / 2;
    if (buf < 350000) buf = 350000;
    return buf;
}

static void populate_common_codec_ctx(stream_enc *enc, AVCodecContext *ctx, int bitrate_kbps) {
    int fps = enc->cfg.fps > 0 ? enc->cfg.fps : 30;
    int64_t bps = (int64_t)(bitrate_kbps > 250 ? bitrate_kbps : 250) * 1000LL;

    ctx->width = enc->cfg.out_width;
    ctx->height = enc->cfg.out_height;
    ctx->time_base = (AVRational){1, fps};
    ctx->framerate = (AVRational){fps, 1};
    ctx->gop_size = fps * 20;
    if (ctx->gop_size < 300) ctx->gop_size = 300;
    if (ctx->gop_size > 1200) ctx->gop_size = 1200;
    ctx->max_b_frames = 0;
    ctx->color_range = AVCOL_RANGE_MPEG;
    ctx->colorspace = AVCOL_SPC_BT709;
    ctx->color_primaries = AVCOL_PRI_BT709;
    ctx->color_trc = AVCOL_TRC_BT709;
    ctx->bit_rate = bps;
    ctx->rc_max_rate = bps;
}

static int open_vaapi_context_with_rc(
    stream_enc *enc,
    const AVCodec *codec,
    int bitrate_kbps,
    const char *rc_mode,
    int use_global_quality,
    AVCodecContext **out_ctx,
    char *err_buf,
    size_t err_len
) {
    AVCodecContext *ctx = avcodec_alloc_context3(codec);
    if (!ctx) {
        set_err(err_buf, err_len, "avcodec_alloc_context3 failed", 0);
        return AVERROR(ENOMEM);
    }
    populate_common_codec_ctx(enc, ctx, bitrate_kbps);
    int r = init_vaapi_frames(enc, ctx, err_buf, err_len);
    if (r < 0) {
        avcodec_free_context(&ctx);
        return r;
    }

    int64_t bps = ctx->bit_rate;
    int64_t buf = (bitrate_kbps <= 4000) ? (bps / 2) : bps;
    if (buf < 400000) buf = 400000;
    ctx->rc_buffer_size = (int)buf;
    if (use_global_quality) {
        ctx->global_quality = (bitrate_kbps <= 2500) ? 22 : (bitrate_kbps <= 6000 ? 20 : 18);
    }

    int is_hevc = (enc->cfg.codec == STREAM_ENC_CODEC_HEVC);
    AVDictionary *opts = NULL;
    if (rc_mode && rc_mode[0]) {
        av_dict_set(&opts, "rc_mode", rc_mode, 0);
    }
    av_dict_set(&opts, "aud", is_hevc ? "0" : "1", 0);

    r = avcodec_open2(ctx, codec, &opts);
    av_dict_free(&opts);
    if (r < 0) {
        set_err(err_buf, err_len, "avcodec_open2(VAAPI) failed", r);
        avcodec_free_context(&ctx);
        return r;
    }
    *out_ctx = ctx;
    return 0;
}

static int open_codec_context(stream_enc *enc, int backend, int bitrate_kbps, char *err_buf, size_t err_len) {
    free_codec_only(enc);

    const char *name = codec_name_for(backend, enc->cfg.codec);
    const AVCodec *codec = avcodec_find_encoder_by_name(name);
    if (!codec) {
        snprintf(err_buf, err_len, "libavcodec encoder '%s' not found", name);
        return AVERROR_ENCODER_NOT_FOUND;
    }

    AVCodecContext *ctx = NULL;
    int is_hevc = (enc->cfg.codec == STREAM_ENC_CODEC_HEVC);
    int fps = enc->cfg.fps > 0 ? enc->cfg.fps : 30;

    if (backend == STREAM_ENC_BACKEND_VAAPI) {
        // Intel iHD supports QVBR; AMD Mesa RadeonSI and legacy Intel i965 often require VBR or CBR.
        static const struct { const char *mode; int q; } modes[] = {
            { "QVBR", 1 },
            { "VBR", 0 },
            { "CBR", 0 },
            { NULL, 0 },
        };
        int r = AVERROR(EINVAL);
        for (size_t i = 0; i < sizeof(modes) / sizeof(modes[0]); i++) {
            r = open_vaapi_context_with_rc(
                enc, codec, bitrate_kbps, modes[i].mode, modes[i].q, &ctx, err_buf, err_len
            );
            if (r == 0) break;
        }
        if (r < 0 || !ctx) return r;
    } else {
        ctx = avcodec_alloc_context3(codec);
        if (!ctx) {
            set_err(err_buf, err_len, "avcodec_alloc_context3 failed", 0);
            return AVERROR(ENOMEM);
        }
        populate_common_codec_ctx(enc, ctx, bitrate_kbps);
        int64_t bps = ctx->bit_rate;
        AVDictionary *opts = NULL;

        if (backend == STREAM_ENC_BACKEND_NVENC) {
            ctx->pix_fmt = AV_PIX_FMT_NV12;
            int64_t buf = nvenc_vbv_buffer_bits(bitrate_kbps, fps);
            ctx->rc_buffer_size = (int)buf;
            ctx->rc_initial_buffer_occupancy = (int)((buf * 3) / 4);

            av_dict_set(&opts, "preset", "p4", 0);
            av_dict_set(&opts, "tune", "ull", 0);
            if (bitrate_kbps <= 4000) {
                av_dict_set(&opts, "rc", "cbr", 0);
                av_dict_set(&opts, "cbr", "1", 0);
                av_dict_set(&opts, "multipass", "qres", 0);
                av_dict_set(&opts, "ldkfs", "2", 0);
            } else {
                av_dict_set(&opts, "rc", "vbr", 0);
                av_dict_set(&opts, "multipass", "disabled", 0);
            }
            av_dict_set(&opts, "rc-lookahead", "0", 0);
            av_dict_set(&opts, "zerolatency", "1", 0);
            av_dict_set(&opts, "delay", "0", 0);
            av_dict_set(&opts, "spatial-aq", "1", 0);
            av_dict_set(&opts, "forced-idr", "1", 0);
            av_dict_set(&opts, "aud", is_hevc ? "0" : "1", 0);
            ctx->qmin = is_hevc ? 16 : 18;
            ctx->qmax = (bitrate_kbps <= 4000) ? 48 : 42;
        } else {
            ctx->pix_fmt = AV_PIX_FMT_YUV420P;
            int64_t buf = (bitrate_kbps <= 4000) ? (bps / 3) : (bps / 2);
            if (buf < 350000) buf = 350000;
            ctx->rc_buffer_size = (int)buf;
            int sw_threads = default_worker_threads(2, 8);

            if (is_hevc) {
                char x265_params[256];
                snprintf(
                    x265_params, sizeof(x265_params),
                    "keyint=%d:min-keyint=30:bframes=0:frame-threads=1:rc-lookahead=0:pools=%d:"
                    "repeat-headers=1:aud=0:log-level=error:vbv-maxrate=%d:vbv-bufsize=%d",
                    ctx->gop_size, sw_threads, bitrate_kbps, (int)(buf / 1000)
                );
                av_dict_set(&opts, "preset", "ultrafast", 0);
                av_dict_set(&opts, "tune", "zerolatency", 0);
                av_dict_set(&opts, "crf", bitrate_kbps <= 2500 ? "22" : "20", 0);
                av_dict_set(&opts, "x265-params", x265_params, 0);
            } else {
                char x264_params[256];
                snprintf(
                    x264_params, sizeof(x264_params),
                    "aud=1:repeat-headers=1:sliced-threads=1:threads=%d:rc-lookahead=0:sync-lookahead=0:"
                    "vbv-init=0.5:aq-mode=2:vbv-maxrate=%d:vbv-bufsize=%d",
                    sw_threads, bitrate_kbps, (int)(buf / 1000)
                );
                av_dict_set(&opts, "preset", "veryfast", 0);
                av_dict_set(&opts, "tune", "zerolatency", 0);
                av_dict_set(&opts, "profile", "high", 0);
                av_dict_set(&opts, "crf", bitrate_kbps <= 2500 ? "20" : "18", 0);
                av_dict_set(&opts, "x264-params", x264_params, 0);
            }
        }

        int r = avcodec_open2(ctx, codec, &opts);
        av_dict_free(&opts);
        if (r < 0) {
            set_err(err_buf, err_len, "avcodec_open2 failed", r);
            avcodec_free_context(&ctx);
            return r;
        }
    }

    if (backend == STREAM_ENC_BACKEND_VAAPI) {
        enc->hw_frame = av_frame_alloc();
        if (!enc->hw_frame) {
            avcodec_free_context(&ctx);
            set_err(err_buf, err_len, "av_frame_alloc(hw) failed", 0);
            return AVERROR(ENOMEM);
        }
        int r = av_hwframe_get_buffer(ctx->hw_frames_ctx, enc->hw_frame, 0);
        if (r < 0) {
            set_err(err_buf, err_len, "av_hwframe_get_buffer failed", r);
            av_frame_free(&enc->hw_frame);
            avcodec_free_context(&ctx);
            return r;
        }
    }

    enc->ctx = ctx;
    enc->active_backend = backend;
    enc->current_bitrate_kbps = bitrate_kbps;
    return 0;
}

static int setup_sw_pipeline(stream_enc *enc, char *err_buf, size_t err_len) {
    enum AVPixelFormat sw_fmt = (enc->active_backend == STREAM_ENC_BACKEND_SOFTWARE)
                                    ? AV_PIX_FMT_YUV420P
                                    : AV_PIX_FMT_NV12;
    if (enc->sw_frame) {
        av_frame_free(&enc->sw_frame);
    }
    enc->sw_frame = av_frame_alloc();
    if (!enc->sw_frame) {
        set_err(err_buf, err_len, "av_frame_alloc(sw) failed", 0);
        return AVERROR(ENOMEM);
    }
    enc->sw_frame->format = sw_fmt;
    enc->sw_frame->width = enc->cfg.out_width;
    enc->sw_frame->height = enc->cfg.out_height;
    enc->sw_frame->color_range = AVCOL_RANGE_MPEG;
    enc->sw_frame->colorspace = AVCOL_SPC_BT709;
    enc->sw_frame->color_primaries = AVCOL_PRI_BT709;
    enc->sw_frame->color_trc = AVCOL_TRC_BT709;

    int r = av_frame_get_buffer(enc->sw_frame, 32);
    if (r < 0) {
        set_err(err_buf, err_len, "av_frame_get_buffer(sw) failed", r);
        return r;
    }

    if (enc->sws) {
        sws_freeContext(enc->sws);
        enc->sws = NULL;
    }
    if (enc->sws_pool) {
        sws_pool_destroy(enc->sws_pool);
        enc->sws_pool = NULL;
    }
    int is_native = (enc->cfg.src_width == enc->cfg.out_width && enc->cfg.src_height == enc->cfg.out_height);
    enc->sws_pool = sws_pool_create(
        enc->cfg.src_width, enc->cfg.src_height,
        enc->cfg.out_width, enc->cfg.out_height,
        sw_fmt
    );
    if (!enc->sws_pool) {
        int sws_flags = is_native ? SWS_FAST_BILINEAR : SWS_BILINEAR;
        enc->sws = sws_getContext(
            enc->cfg.src_width, enc->cfg.src_height, AV_PIX_FMT_BGR0,
            enc->cfg.out_width, enc->cfg.out_height, sw_fmt,
            sws_flags, NULL, NULL, NULL
        );
        if (!enc->sws) {
            set_err(err_buf, err_len, "sws_getContext failed", 0);
            return AVERROR(EINVAL);
        }
        const int *tbl = sws_getCoefficients(SWS_CS_ITU709);
        sws_setColorspaceDetails(enc->sws, tbl, 1, tbl, 0, 0, 1 << 16, 1 << 16);
    }
    return 0;
}

int stream_enc_probe_device(int backend, int codec, const char *render_device) {
    av_log_set_level(AV_LOG_ERROR);
    stream_enc *enc = (stream_enc *)calloc(1, sizeof(stream_enc));
    if (!enc) return 0;
    enc->cfg.backend = backend;
    enc->cfg.codec = codec;
    enc->cfg.src_width = 256;
    enc->cfg.src_height = 256;
    enc->cfg.out_width = 256;
    enc->cfg.out_height = 256;
    enc->cfg.fps = 30;
    enc->cfg.bitrate_kbps = 1000;
    if (render_device && render_device[0]) {
        snprintf(enc->render_device, sizeof(enc->render_device), "%s", render_device);
    }

    char err[128];
    int r = open_codec_context(enc, backend, 1000, err, sizeof(err));
    stream_enc_close(enc);
    return r == 0 ? 1 : 0;
}

int stream_enc_probe_backend(int backend, int codec) {
    return stream_enc_probe_device(backend, codec, NULL);
}

stream_enc *stream_enc_open(const stream_enc_config *cfg, char *err_buf, size_t err_len) {
    av_log_set_level(AV_LOG_ERROR);
    if (!cfg || cfg->src_width <= 0 || cfg->src_height <= 0 || cfg->out_width <= 0 || cfg->out_height <= 0) {
        set_err(err_buf, err_len, "invalid encoder dimensions", 0);
        return NULL;
    }

    stream_enc *enc = (stream_enc *)calloc(1, sizeof(stream_enc));
    if (!enc) {
        set_err(err_buf, err_len, "out of memory", 0);
        return NULL;
    }
    enc->cfg = *cfg;
    enc->cfg.render_device = NULL;
    if (cfg->render_device && cfg->render_device[0]) {
        snprintf(enc->render_device, sizeof(enc->render_device), "%s", cfg->render_device);
    }
    enc->pkt = av_packet_alloc();
    if (!enc->pkt) {
        stream_enc_close(enc);
        set_err(err_buf, err_len, "av_packet_alloc failed", 0);
        return NULL;
    }

    int r = open_codec_context(enc, cfg->backend, cfg->bitrate_kbps, err_buf, err_len);
    if (r < 0 && cfg->backend != STREAM_ENC_BACKEND_SOFTWARE) {
        char fallback_err[256];
        fprintf(stderr, "hardware encoder (%s) failed (%s), falling back to software\n",
                codec_name_for(cfg->backend, cfg->codec), err_buf ? err_buf : "unknown");
        r = open_codec_context(enc, STREAM_ENC_BACKEND_SOFTWARE, cfg->bitrate_kbps, fallback_err, sizeof(fallback_err));
        if (r < 0) {
            set_err(err_buf, err_len, fallback_err, 0);
            stream_enc_close(enc);
            return NULL;
        }
    } else if (r < 0) {
        stream_enc_close(enc);
        return NULL;
    }

    if (setup_sw_pipeline(enc, err_buf, err_len) < 0) {
        stream_enc_close(enc);
        return NULL;
    }
    return enc;
}

int stream_enc_set_bitrate(stream_enc *enc, int bitrate_kbps, char *err_buf, size_t err_len) {
    if (!enc || !enc->ctx) return -1;
    if (bitrate_kbps < 300) bitrate_kbps = 300;
    if (bitrate_kbps > 100000) bitrate_kbps = 100000;
    if (bitrate_kbps == enc->current_bitrate_kbps) return 0;

    int64_t bps = (int64_t)bitrate_kbps * 1000LL;
    if (enc->active_backend == STREAM_ENC_BACKEND_NVENC) {
        int64_t buf = nvenc_vbv_buffer_bits(bitrate_kbps, enc->cfg.fps);
        enc->ctx->bit_rate = bps;
        enc->ctx->rc_max_rate = bps;
        enc->ctx->rc_buffer_size = (int)buf;
        enc->ctx->rc_initial_buffer_occupancy = (int)((buf * 3) / 4);
        enc->current_bitrate_kbps = bitrate_kbps;
        return 0;
    }

    return open_codec_context(enc, enc->active_backend, bitrate_kbps, err_buf, err_len);
}

int stream_enc_active_backend(const stream_enc *enc) {
    return enc ? enc->active_backend : STREAM_ENC_BACKEND_SOFTWARE;
}

int stream_enc_encode_bgra(
    stream_enc *enc,
    const uint8_t *bgra,
    int stride,
    int force_idr,
    stream_enc_packet *out,
    char *err_buf,
    size_t err_len
) {
    if (!enc || !enc->ctx || !bgra || !out) return -1;
    uint64_t t0 = monotonic_us();

    int r = av_frame_make_writable(enc->sw_frame);
    if (r < 0) {
        set_err(err_buf, err_len, "av_frame_make_writable failed", r);
        return r;
    }

    if (enc->sws_pool) {
        sws_pool_convert(enc->sws_pool, bgra, stride, enc->sw_frame);
    } else {
        const uint8_t *src_slices[1] = { bgra };
        int src_strides[1] = { stride };
        sws_scale(
            enc->sws,
            src_slices, src_strides, 0, enc->cfg.src_height,
            enc->sw_frame->data, enc->sw_frame->linesize
        );
    }

    AVFrame *submit = enc->sw_frame;
    if (enc->active_backend == STREAM_ENC_BACKEND_VAAPI) {
        r = av_hwframe_transfer_data(enc->hw_frame, enc->sw_frame, 0);
        if (r < 0) {
            set_err(err_buf, err_len, "av_hwframe_transfer_data(VAAPI) failed", r);
            return r;
        }
        submit = enc->hw_frame;
    }

    submit->pts = enc->pts++;
    if (force_idr) {
        submit->pict_type = AV_PICTURE_TYPE_I;
#ifdef AV_FRAME_FLAG_KEY
        submit->flags |= AV_FRAME_FLAG_KEY;
#endif
    } else {
        submit->pict_type = AV_PICTURE_TYPE_NONE;
#ifdef AV_FRAME_FLAG_KEY
        submit->flags &= ~AV_FRAME_FLAG_KEY;
#endif
    }

    r = avcodec_send_frame(enc->ctx, submit);
    if (r < 0) {
        set_err(err_buf, err_len, "avcodec_send_frame failed", r);
        return r;
    }

    av_packet_unref(enc->pkt);
    r = avcodec_receive_packet(enc->ctx, enc->pkt);
    if (r == AVERROR(EAGAIN)) {
        return 0;
    }
    if (r < 0) {
        set_err(err_buf, err_len, "avcodec_receive_packet failed", r);
        return r;
    }

    int is_key = (enc->pkt->flags & AV_PKT_FLAG_KEY) != 0 ? 1 : 0;
    int has_sps = scan_and_cache_params(enc, enc->pkt->data, (size_t)enc->pkt->size);

    size_t extra = 0;
    if (is_key && !has_sps) {
        if (enc->cfg.codec == STREAM_ENC_CODEC_HEVC) extra += enc->vps_len;
        extra += enc->sps_len + enc->pps_len;
    }
    size_t total = extra + (size_t)enc->pkt->size;
    if (ensure_out_cap(enc, total) < 0) {
        set_err(err_buf, err_len, "out of memory allocating packet buffer", 0);
        return AVERROR(ENOMEM);
    }

    size_t off = 0;
    if (is_key && !has_sps) {
        if (enc->cfg.codec == STREAM_ENC_CODEC_HEVC && enc->vps_len) {
            memcpy(enc->out_buf + off, enc->vps, enc->vps_len);
            off += enc->vps_len;
        }
        if (enc->sps_len) {
            memcpy(enc->out_buf + off, enc->sps, enc->sps_len);
            off += enc->sps_len;
        }
        if (enc->pps_len) {
            memcpy(enc->out_buf + off, enc->pps, enc->pps_len);
            off += enc->pps_len;
        }
    }
    memcpy(enc->out_buf + off, enc->pkt->data, (size_t)enc->pkt->size);

    out->data = enc->out_buf;
    out->size = total;
    out->is_key = is_key;
    out->encode_us = monotonic_us() - t0;
    return 1;
}

void stream_enc_close(stream_enc *enc) {
    if (!enc) return;
    free_codec_only(enc);
    if (enc->hw_device_ctx) av_buffer_unref(&enc->hw_device_ctx);
    if (enc->sw_frame) av_frame_free(&enc->sw_frame);
    if (enc->pkt) av_packet_free(&enc->pkt);
    if (enc->sws) sws_freeContext(enc->sws);
    if (enc->sws_pool) sws_pool_destroy(enc->sws_pool);
    free(enc->out_buf);
    free(enc->vps);
    free(enc->sps);
    free(enc->pps);
    free(enc);
}
