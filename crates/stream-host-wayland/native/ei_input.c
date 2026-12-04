#define _GNU_SOURCE
#include "ei_input.h"

#include <libei-1.0/libei.h>

#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#ifndef BTN_LEFT
#define BTN_LEFT 0x110
#define BTN_RIGHT 0x111
#define BTN_MIDDLE 0x112
#define BTN_SIDE 0x113
#define BTN_EXTRA 0x114
#endif

#define MAX_HELD_KEYS 32
#define MAX_HELD_BUTTONS 8
#define MAX_TOUCH_SLOTS 16

typedef struct active_touch {
    uint32_t contact_id;
    struct ei_touch *handle;
} active_touch;

static uint64_t monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

struct stream_ei_input {
    pthread_mutex_t mu;
    struct ei *ei;
    struct ei_seat *seat;
    struct ei_device *ptr_dev;
    struct ei_device *btn_dev;
    struct ei_device *scroll_dev;
    struct ei_device *kbd_dev;
    struct ei_device *touch_dev;
    uint32_t seq;

    char target_mapping_id[128];
    int has_target_rect;
    int32_t target_x, target_y;
    uint32_t target_w, target_h;

    double reg_x, reg_y, reg_w, reg_h;
    int has_region;
    uint32_t held_keys[MAX_HELD_KEYS];
    int n_held_keys;
    uint32_t held_buttons[MAX_HELD_BUTTONS];
    int n_held_buttons;
    active_touch touches[MAX_TOUCH_SLOTS];
    int n_touches;
};

static void update_region(stream_ei_input *s, struct ei_device *dev) {
    if (!dev) return;
    struct ei_region *best = NULL;
    int best_score = -1;

    for (size_t idx = 0; ; idx++) {
        struct ei_region *reg = ei_device_get_region(dev, idx);
        if (!reg) break;
        uint32_t w = ei_region_get_width(reg);
        uint32_t h = ei_region_get_height(reg);
        if (w == 0 || h == 0) continue;

        int score = 1;
        const char *mid = ei_region_get_mapping_id(reg);
        if (s->target_mapping_id[0] && mid && strcmp(mid, s->target_mapping_id) == 0) {
            score = 100;
        } else if (s->has_target_rect) {
            int32_t rx = (int32_t)ei_region_get_x(reg);
            int32_t ry = (int32_t)ei_region_get_y(reg);
            if (rx == s->target_x && ry == s->target_y && w == s->target_w && h == s->target_h) {
                score = 80;
            } else if (rx == s->target_x && ry == s->target_y) {
                score = 60;
            } else if (w == s->target_w && h == s->target_h) {
                score = 40;
            }
        }
        if (score > best_score) {
            best = reg;
            best_score = score;
        }
    }

    if (best) {
        s->reg_x = (double)ei_region_get_x(best);
        s->reg_y = (double)ei_region_get_y(best);
        s->reg_w = (double)ei_region_get_width(best);
        s->reg_h = (double)ei_region_get_height(best);
        s->has_region = 1;
    }
}

static void drain_events_locked(stream_ei_input *s) {
    if (!s->ei) return;
    ei_dispatch(s->ei);
    struct ei_event *ev = NULL;
    while ((ev = ei_get_event(s->ei)) != NULL) {
        switch (ei_event_get_type(ev)) {
            case EI_EVENT_SEAT_ADDED: {
                struct ei_seat *seat = ei_event_get_seat(ev);
                if (seat) {
                    if (s->seat) ei_seat_unref(s->seat);
                    s->seat = ei_seat_ref(seat);
                    ei_seat_bind_capabilities(
                        seat,
                        EI_DEVICE_CAP_POINTER_ABSOLUTE,
                        EI_DEVICE_CAP_BUTTON,
                        EI_DEVICE_CAP_SCROLL,
                        EI_DEVICE_CAP_KEYBOARD,
                        EI_DEVICE_CAP_TOUCH,
                        NULL
                    );
                }
                break;
            }
            case EI_EVENT_DEVICE_ADDED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_POINTER_ABSOLUTE)) {
                        if (s->ptr_dev) ei_device_unref(s->ptr_dev);
                        s->ptr_dev = ei_device_ref(dev);
                        update_region(s, dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_BUTTON)) {
                        if (s->btn_dev) ei_device_unref(s->btn_dev);
                        s->btn_dev = ei_device_ref(dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_SCROLL)) {
                        if (s->scroll_dev) ei_device_unref(s->scroll_dev);
                        s->scroll_dev = ei_device_ref(dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_KEYBOARD)) {
                        if (s->kbd_dev) ei_device_unref(s->kbd_dev);
                        s->kbd_dev = ei_device_ref(dev);
                    }
                    if (ei_device_has_capability(dev, EI_DEVICE_CAP_TOUCH)) {
                        if (s->touch_dev) ei_device_unref(s->touch_dev);
                        s->touch_dev = ei_device_ref(dev);
                        if (!s->has_region) update_region(s, dev);
                    }
                }
                break;
            }
            case EI_EVENT_DEVICE_RESUMED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    s->seq++;
                    ei_device_start_emulating(dev, s->seq);
                    if (dev == s->ptr_dev || (dev == s->touch_dev && !s->ptr_dev)) {
                        update_region(s, dev);
                    }
                }
                break;
            }
            case EI_EVENT_DEVICE_REMOVED: {
                struct ei_device *dev = ei_event_get_device(ev);
                if (dev) {
                    if (dev == s->ptr_dev) { ei_device_unref(s->ptr_dev); s->ptr_dev = NULL; }
                    if (dev == s->btn_dev) { ei_device_unref(s->btn_dev); s->btn_dev = NULL; }
                    if (dev == s->scroll_dev) { ei_device_unref(s->scroll_dev); s->scroll_dev = NULL; }
                    if (dev == s->kbd_dev) { ei_device_unref(s->kbd_dev); s->kbd_dev = NULL; }
                    if (dev == s->touch_dev) { ei_device_unref(s->touch_dev); s->touch_dev = NULL; }
                }
                break;
            }
            default:
                break;
        }
        ei_event_unref(ev);
    }
}

stream_ei_input *stream_ei_input_open(int eis_fd, char *err_buf, size_t err_len) {
    stream_ei_input *s = (stream_ei_input *)calloc(1, sizeof(stream_ei_input));
    if (!s) {
        close(eis_fd);
        if (err_buf && err_len > 0) snprintf(err_buf, err_len, "out of memory");
        return NULL;
    }
    pthread_mutex_init(&s->mu, NULL);
    s->ei = ei_new_sender(NULL);
    if (!s->ei) {
        close(eis_fd);
        pthread_mutex_destroy(&s->mu);
        free(s);
        if (err_buf && err_len > 0) snprintf(err_buf, err_len, "ei_new_sender failed");
        return NULL;
    }
    ei_configure_name(s->ei, "stream-host-linux");
    int r = ei_setup_backend_fd(s->ei, eis_fd);
    if (r != 0) {
        close(eis_fd);
        ei_unref(s->ei);
        pthread_mutex_destroy(&s->mu);
        free(s);
        if (err_buf && err_len > 0) snprintf(err_buf, err_len, "ei_setup_backend_fd failed: %s", strerror(-r));
        return NULL;
    }

    uint64_t deadline = monotonic_us() + 1500000ULL;
    while (monotonic_us() < deadline) {
        drain_events_locked(s);
        if (s->ptr_dev && s->kbd_dev && s->seq > 0) break;
        struct pollfd pfd = { .fd = ei_get_fd(s->ei), .events = POLLIN };
        int pr = poll(&pfd, 1, 25);
        if (pr < 0 && errno != EINTR) break;
    }
    drain_events_locked(s);
    fprintf(
        stderr,
        "wayland libei ready: ptr=%d btn=%d scroll=%d kbd=%d touch=%d seq=%u region=%s(%.0fx%.0f)\n",
        s->ptr_dev != NULL, s->btn_dev != NULL, s->scroll_dev != NULL,
        s->kbd_dev != NULL, s->touch_dev != NULL,
        s->seq, s->has_region ? "yes" : "fallback",
        s->has_region ? s->reg_w : 0.0, s->has_region ? s->reg_h : 0.0
    );
    return s;
}

void stream_ei_input_set_target_region(
    stream_ei_input *s,
    const char *mapping_id,
    int32_t origin_x,
    int32_t origin_y,
    uint32_t width,
    uint32_t height
) {
    if (!s) return;
    pthread_mutex_lock(&s->mu);
    if (mapping_id && mapping_id[0]) {
        snprintf(s->target_mapping_id, sizeof(s->target_mapping_id), "%s", mapping_id);
    } else {
        s->target_mapping_id[0] = '\0';
    }
    if (width > 0 && height > 0) {
        s->has_target_rect = 1;
        s->target_x = origin_x;
        s->target_y = origin_y;
        s->target_w = width;
        s->target_h = height;
    }
    if (s->ptr_dev) update_region(s, s->ptr_dev);
    else if (s->touch_dev) update_region(s, s->touch_dev);
    pthread_mutex_unlock(&s->mu);
}

static void map_point(stream_ei_input *s, uint16_t nx, uint16_t ny, uint32_t fw, uint32_t fh, double *ox, double *oy) {
    double rx = s->has_region ? s->reg_x : 0.0;
    double ry = s->has_region ? s->reg_y : 0.0;
    double rw = s->has_region ? s->reg_w : (fw > 0 ? (double)fw : 1920.0);
    double rh = s->has_region ? s->reg_h : (fh > 0 ? (double)fh : 1080.0);
    *ox = rx + ((double)nx / 65535.0) * (rw > 1.0 ? rw - 1.0 : 0.0);
    *oy = ry + ((double)ny / 65535.0) * (rh > 1.0 ? rh - 1.0 : 0.0);
}

static uint32_t proto_btn_to_evdev(uint8_t b) {
    switch (b) {
        case 1: return BTN_LEFT;
        case 2: return BTN_MIDDLE;
        case 3: return BTN_RIGHT;
        case 4: return BTN_SIDE;
        case 5: return BTN_EXTRA;
        default: return 0;
    }
}

static int held_contains(const uint32_t *arr, int n, uint32_t code) {
    for (int i = 0; i < n; i++) if (arr[i] == code) return 1;
    return 0;
}

static void held_add(uint32_t *arr, int *n, int cap, uint32_t code) {
    if (!held_contains(arr, *n, code) && *n < cap) arr[(*n)++] = code;
}

static int held_remove(uint32_t *arr, int *n, uint32_t code) {
    for (int i = 0; i < *n; i++) {
        if (arr[i] == code) { arr[i] = arr[--(*n)]; return 1; }
    }
    return 0;
}

void stream_ei_input_pointer_abs(stream_ei_input *s, uint16_t norm_x, uint16_t norm_y, uint32_t fw, uint32_t fh) {
    if (!s) return;
    pthread_mutex_lock(&s->mu);
    drain_events_locked(s);
    if (s->ei && s->ptr_dev) {
        double x, y;
        map_point(s, norm_x, norm_y, fw, fh, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        ei_device_frame(s->ptr_dev, ei_now(s->ei));
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_button(
    stream_ei_input *s, uint16_t norm_x, uint16_t norm_y,
    uint32_t fw, uint32_t fh, uint8_t proto_btn, int pressed
) {
    if (!s) return;
    uint32_t code = proto_btn_to_evdev(proto_btn);
    if (code == 0) return;

    pthread_mutex_lock(&s->mu);
    drain_events_locked(s);
    if (s->ei && s->ptr_dev) {
        double x, y;
        map_point(s, norm_x, norm_y, fw, fh, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        if (s->btn_dev && s->btn_dev != s->ptr_dev) ei_device_frame(s->ptr_dev, ei_now(s->ei));
    }
    if (s->ei && s->btn_dev) {
        int emit = 0;
        if (pressed) {
            if (!held_contains(s->held_buttons, s->n_held_buttons, code)) {
                held_add(s->held_buttons, &s->n_held_buttons, MAX_HELD_BUTTONS, code);
                emit = 1;
            }
        } else if (held_remove(s->held_buttons, &s->n_held_buttons, code)) {
            emit = 1;
        }
        if (emit) {
            ei_device_button_button(s->btn_dev, code, pressed ? true : false);
            ei_device_frame(s->btn_dev, ei_now(s->ei));
        }
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_scroll(
    stream_ei_input *s, int has_pos, uint16_t norm_x, uint16_t norm_y,
    uint32_t fw, uint32_t fh, int16_t v120, int16_t h120
) {
    if (!s) return;
    pthread_mutex_lock(&s->mu);
    drain_events_locked(s);
    if (has_pos && s->ei && s->ptr_dev) {
        double x, y;
        map_point(s, norm_x, norm_y, fw, fh, &x, &y);
        ei_device_pointer_motion_absolute(s->ptr_dev, x, y);
        if (s->scroll_dev && s->scroll_dev != s->ptr_dev) ei_device_frame(s->ptr_dev, ei_now(s->ei));
    }
    if (s->ei && s->scroll_dev && (v120 != 0 || h120 != 0)) {
        ei_device_scroll_discrete(s->scroll_dev, (int32_t)h120, -(int32_t)v120);
        ei_device_frame(s->scroll_dev, ei_now(s->ei));
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_key(stream_ei_input *s, uint32_t evdev_code, int pressed) {
    if (!s || evdev_code == 0) return;
    pthread_mutex_lock(&s->mu);
    drain_events_locked(s);
    if (s->ei && s->kbd_dev) {
        int emit = 0;
        if (pressed) {
            if (!held_contains(s->held_keys, s->n_held_keys, evdev_code)) {
                held_add(s->held_keys, &s->n_held_keys, MAX_HELD_KEYS, evdev_code);
                emit = 1;
            }
        } else if (held_remove(s->held_keys, &s->n_held_keys, evdev_code)) {
            emit = 1;
        }
        if (emit) {
            ei_device_keyboard_key(s->kbd_dev, evdev_code, pressed ? true : false);
            ei_device_frame(s->kbd_dev, ei_now(s->ei));
        }
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_touch(
    stream_ei_input *s, uint32_t contact_id, int phase,
    uint16_t norm_x, uint16_t norm_y, uint32_t fw, uint32_t fh
) {
    if (!s) return;
    pthread_mutex_lock(&s->mu);
    drain_events_locked(s);
    if (!s->ei || !s->touch_dev) {
        pthread_mutex_unlock(&s->mu);
        return;
    }

    int slot = -1;
    for (int i = 0; i < s->n_touches; i++) {
        if (s->touches[i].contact_id == contact_id) {
            slot = i;
            break;
        }
    }

    double x, y;
    map_point(s, norm_x, norm_y, fw, fh, &x, &y);

    if (phase == 0) { // Down
        if (slot < 0 && s->n_touches < MAX_TOUCH_SLOTS) {
            struct ei_touch *t = ei_device_touch_new(s->touch_dev);
            if (t) {
                s->touches[s->n_touches].contact_id = contact_id;
                s->touches[s->n_touches].handle = t;
                s->n_touches++;
                ei_touch_down(t, x, y);
                ei_device_frame(s->touch_dev, ei_now(s->ei));
            }
        }
    } else if (phase == 1) { // Move
        if (slot >= 0) {
            ei_touch_motion(s->touches[slot].handle, x, y);
            ei_device_frame(s->touch_dev, ei_now(s->ei));
        }
    } else { // Up (2) or Cancel (3)
        if (slot >= 0) {
            ei_touch_up(s->touches[slot].handle);
            ei_touch_unref(s->touches[slot].handle);
            s->touches[slot] = s->touches[--s->n_touches];
            ei_device_frame(s->touch_dev, ei_now(s->ei));
        }
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_release_all(stream_ei_input *s) {
    if (!s) return;
    pthread_mutex_lock(&s->mu);
    if (s->ei) {
        if (s->kbd_dev && s->n_held_keys > 0) {
            for (int i = 0; i < s->n_held_keys; i++) {
                ei_device_keyboard_key(s->kbd_dev, s->held_keys[i], false);
            }
            ei_device_frame(s->kbd_dev, ei_now(s->ei));
            s->n_held_keys = 0;
        }
        if (s->btn_dev && s->n_held_buttons > 0) {
            for (int i = 0; i < s->n_held_buttons; i++) {
                ei_device_button_button(s->btn_dev, s->held_buttons[i], false);
            }
            ei_device_frame(s->btn_dev, ei_now(s->ei));
            s->n_held_buttons = 0;
        }
        if (s->touch_dev && s->n_touches > 0) {
            for (int i = 0; i < s->n_touches; i++) {
                ei_touch_up(s->touches[i].handle);
                ei_touch_unref(s->touches[i].handle);
            }
            ei_device_frame(s->touch_dev, ei_now(s->ei));
            s->n_touches = 0;
        }
    }
    pthread_mutex_unlock(&s->mu);
}

void stream_ei_input_close(stream_ei_input *s) {
    if (!s) return;
    stream_ei_input_release_all(s);
    pthread_mutex_lock(&s->mu);
    if (s->ptr_dev) { ei_device_unref(s->ptr_dev); s->ptr_dev = NULL; }
    if (s->btn_dev) { ei_device_unref(s->btn_dev); s->btn_dev = NULL; }
    if (s->scroll_dev) { ei_device_unref(s->scroll_dev); s->scroll_dev = NULL; }
    if (s->kbd_dev) { ei_device_unref(s->kbd_dev); s->kbd_dev = NULL; }
    if (s->touch_dev) { ei_device_unref(s->touch_dev); s->touch_dev = NULL; }
    if (s->seat) { ei_seat_unref(s->seat); s->seat = NULL; }
    if (s->ei) { ei_unref(s->ei); s->ei = NULL; }
    pthread_mutex_unlock(&s->mu);
    pthread_mutex_destroy(&s->mu);
    free(s);
}
