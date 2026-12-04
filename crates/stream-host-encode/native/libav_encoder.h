#ifndef STREAM_HOST_LIBAV_ENCODER_H
#define STREAM_HOST_LIBAV_ENCODER_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct stream_enc stream_enc;

typedef enum stream_enc_backend {
    STREAM_ENC_BACKEND_VAAPI = 0,
    STREAM_ENC_BACKEND_NVENC = 1,
    STREAM_ENC_BACKEND_SOFTWARE = 2,
} stream_enc_backend;

typedef enum stream_enc_codec {
    STREAM_ENC_CODEC_H264 = 1,
    STREAM_ENC_CODEC_HEVC = 2,
} stream_enc_codec;

typedef struct stream_enc_config {
    int backend;
    int codec;
    int src_width;
    int src_height;
    int out_width;
    int out_height;
    int fps;
    int bitrate_kbps;
    const char *render_device; // Optional VA-API render node (NULL = auto-enumerate /dev/dri/renderD*)
} stream_enc_config;

typedef struct stream_enc_packet {
    const uint8_t *data; // Owned by stream_enc; valid until next encode/close call
    size_t size;
    int is_key;
    uint64_t encode_us;
} stream_enc_packet;

// Returns 1 if the requested backend + codec can initialize on `render_device` (NULL = auto).
int stream_enc_probe_device(int backend, int codec, const char *render_device);

// Returns 1 if the requested backend + codec can initialize on this host, else 0.
int stream_enc_probe_backend(int backend, int codec);

// Opens an encoder instance. On hardware backend failure, falls back to software automatically.
stream_enc *stream_enc_open(const stream_enc_config *cfg, char *err_buf, size_t err_len);

// Converts one BGRA/BGR0 frame (BGRX in memory) to NV12/YUV420P and encodes one access unit.
// Returns 1 if a packet was written to `out`, 0 if EAGAIN, or <0 on error.
int stream_enc_encode_bgra(
    stream_enc *enc,
    const uint8_t *bgra,
    int stride,
    int force_idr,
    stream_enc_packet *out,
    char *err_buf,
    size_t err_len
);

// Updates target bitrate cleanly (in-place for NVENC, fast context reopen for VA-API/software).
int stream_enc_set_bitrate(stream_enc *enc, int bitrate_kbps, char *err_buf, size_t err_len);

// Returns the active stream_enc_backend (may be STREAM_ENC_BACKEND_SOFTWARE after fallback).
int stream_enc_active_backend(const stream_enc *enc);

void stream_enc_close(stream_enc *enc);

#ifdef __cplusplus
}
#endif

#endif // STREAM_HOST_LIBAV_ENCODER_H
