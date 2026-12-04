#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct sh_encoder sh_encoder;

enum sh_backend {
    SH_BACKEND_VAAPI = 0,
    SH_BACKEND_NVENC = 1,
    SH_BACKEND_SOFTWARE = 2,
};

enum sh_codec {
    SH_CODEC_H264 = 1,
    SH_CODEC_HEVC = 2,
};

typedef struct sh_encoder_config {
    int backend;          // enum sh_backend
    int codec;            // enum sh_codec
    int src_width;
    int src_height;
    int out_width;
    int out_height;
    int fps;
    int bitrate_kbps;
} sh_encoder_config;

typedef struct sh_encoded_packet {
    const uint8_t *data;
    size_t size;
    int is_key;
    uint64_t encode_us;
} sh_encoded_packet;

// Quick probe whether a hardware backend can initialize on this machine.
// Returns 1 if available, 0 otherwise.
int sh_encoder_probe_backend(int backend, int codec);

// Open a persistent in-process encoder session. Returns NULL on error (writes err_buf).
sh_encoder *sh_encoder_open(const sh_encoder_config *cfg, char *err_buf, size_t err_len);

// Encode one BGRA/BGR0 (X11 32-bit ZPixmap) frame.
// - `force_idr != 0` injects an IDR keyframe in-place on this exact frame (0 ms, no restart).
// - Returns 1 if a complete Annex-B access unit was produced in `out`, 0 if buffered, <0 on error.
// - `out->data` remains valid until the next `sh_encoder_encode_bgra` or `sh_encoder_close` call.
int sh_encoder_encode_bgra(
    sh_encoder *enc,
    const uint8_t *bgra,
    int stride,
    int force_idr,
    sh_encoded_packet *out,
    char *err_buf,
    size_t err_len
);

// Dynamically adjust target bitrate (in kbps) while running.
// NVENC applies live via nvEncReconfigureEncoder with zero restart; VA-API/software reconfigures cleanly.
// Returns 0 on success, <0 on error.
int sh_encoder_set_bitrate(sh_encoder *enc, int bitrate_kbps, char *err_buf, size_t err_len);

// Return actual active backend (enum sh_backend).
int sh_encoder_active_backend(const sh_encoder *enc);

void sh_encoder_close(sh_encoder *enc);

#ifdef __cplusplus
}
#endif
