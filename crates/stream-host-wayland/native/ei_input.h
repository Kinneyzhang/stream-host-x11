#pragma once
#include <stddef.h>
#include <stdint.h>

// Standalone reusable libei-1.0 sender input injector (pointer, button, scroll, keyboard, multi-touch).
// Works with any compositor/portal providing an EIS file descriptor (GNOME, KDE, Hyprland, Sway, niri).

typedef struct stream_ei_input stream_ei_input;

// Takes ownership of `eis_fd` (even on error) and performs initial seat/device negotiation.
stream_ei_input *stream_ei_input_open(int eis_fd, char *err_buf, size_t err_len);

// Hints which EI region should be selected for multi-monitor setups (mapping_id or origin/size match).
void stream_ei_input_set_target_region(
    stream_ei_input *ei,
    const char *mapping_id,
    int32_t origin_x,
    int32_t origin_y,
    uint32_t width,
    uint32_t height
);

void stream_ei_input_pointer_abs(stream_ei_input *ei, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h);
void stream_ei_input_button(stream_ei_input *ei, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h, uint8_t proto_btn, int pressed);
void stream_ei_input_scroll(stream_ei_input *ei, int has_pos, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h, int16_t v120, int16_t h120);
void stream_ei_input_key(stream_ei_input *ei, uint32_t evdev_code, int pressed);
// phase: 0 = down, 1 = move, 2 = up, 3 = cancel
void stream_ei_input_touch(stream_ei_input *ei, uint32_t contact_id, int phase, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h);
void stream_ei_input_release_all(stream_ei_input *ei);
void stream_ei_input_close(stream_ei_input *ei);
