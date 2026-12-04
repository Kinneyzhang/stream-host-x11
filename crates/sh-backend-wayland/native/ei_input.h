#pragma once
#include <stddef.h>
#include <stdint.h>

// Standalone reusable libei-1.0 sender input injector.
// Works with ANY compositor/portal providing an EIS file descriptor (GNOME, KDE, Hyprland, Sway, niri).

typedef struct sh_ei_input sh_ei_input;

// Takes ownership of `eis_fd` (even on error) and performs initial seat/device negotiation.
sh_ei_input *sh_ei_input_open(int eis_fd, char *err_buf, size_t err_len);

void sh_ei_input_pointer_abs(sh_ei_input *ei, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h);
void sh_ei_input_button(sh_ei_input *ei, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h, uint8_t proto_btn, int pressed);
void sh_ei_input_scroll(sh_ei_input *ei, int has_pos, uint16_t norm_x, uint16_t norm_y, uint32_t fallback_w, uint32_t fallback_h, int16_t v120, int16_t h120);
void sh_ei_input_key(sh_ei_input *ei, uint32_t evdev_code, int pressed);
void sh_ei_input_release_all(sh_ei_input *ei);
void sh_ei_input_close(sh_ei_input *ei);
