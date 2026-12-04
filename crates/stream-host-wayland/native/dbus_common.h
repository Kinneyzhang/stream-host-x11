#pragma once
#include <dbus/dbus.h>
#include <stddef.h>
#include <stdint.h>

typedef struct stream_wl_display_info {
    char name[64];
    uint32_t width;
    uint32_t height;
    uint32_t refresh_num;
    uint32_t refresh_den;
    int32_t origin_x;
    int32_t origin_y;
    int primary;
} stream_wl_display_info;

typedef struct stream_wl_probe_info {
    int dbus_ok;
    int mutter_ready;
    int portal_ready;
} stream_wl_probe_info;

uint64_t stream_dbus_monotonic_us(void);
void stream_dbus_set_err(char *buf, size_t len, const char *msg);
DBusConnection *stream_dbus_open_private(char *err_buf, size_t err_len);
void stream_dbus_close_private(DBusConnection *bus);
int stream_dbus_name_has_owner(DBusConnection *bus, const char *name);
void stream_dbus_append_dict_string(DBusMessageIter *dict, const char *key, const char *val);
void stream_dbus_append_dict_uint32(DBusMessageIter *dict, const char *key, dbus_uint32_t val);
void stream_dbus_append_dict_bool(DBusMessageIter *dict, const char *key, dbus_bool_t val);
