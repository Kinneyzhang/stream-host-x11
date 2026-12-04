#pragma once
#include <dbus/dbus.h>
#include <stddef.h>
#include <stdint.h>

typedef struct sh_wl_display_info {
    char name[64];
    uint32_t width;
    uint32_t height;
    uint32_t refresh_num;
    uint32_t refresh_den;
    int32_t origin_x;
    int32_t origin_y;
    int primary;
} sh_wl_display_info;

uint64_t sh_dbus_monotonic_us(void);
void sh_dbus_set_err(char *buf, size_t len, const char *msg);
DBusConnection *sh_dbus_open_private(char *err_buf, size_t err_len);
void sh_dbus_close_private(DBusConnection *bus);
int sh_dbus_name_has_owner(DBusConnection *bus, const char *name);
void sh_dbus_append_dict_string(DBusMessageIter *dict, const char *key, const char *val);
void sh_dbus_append_dict_uint32(DBusMessageIter *dict, const char *key, dbus_uint32_t val);
