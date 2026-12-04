#define _GNU_SOURCE
#include "dbus_common.h"

#include <pthread.h>
#include <stdio.h>
#include <time.h>

static pthread_once_t g_dbus_once = PTHREAD_ONCE_INIT;
static void init_dbus_once(void) { dbus_threads_init_default(); }

uint64_t stream_dbus_monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000ULL + (uint64_t)ts.tv_nsec / 1000ULL;
}

void stream_dbus_set_err(char *buf, size_t len, const char *msg) {
    if (buf && len > 0) snprintf(buf, len, "%s", msg ? msg : "unknown error");
}

DBusConnection *stream_dbus_open_private(char *err_buf, size_t err_len) {
    pthread_once(&g_dbus_once, init_dbus_once);
    DBusError err;
    dbus_error_init(&err);
    DBusConnection *bus = dbus_bus_get_private(DBUS_BUS_SESSION, &err);
    if (!bus || dbus_error_is_set(&err)) {
        if (err_buf && err_len > 0) {
            snprintf(err_buf, err_len, "D-Bus session connect failed: %s",
                     dbus_error_is_set(&err) ? err.message : "unknown");
        }
        dbus_error_free(&err);
        if (bus) {
            dbus_connection_close(bus);
            dbus_connection_unref(bus);
        }
        return NULL;
    }
    dbus_connection_set_exit_on_disconnect(bus, FALSE);
    return bus;
}

void stream_dbus_close_private(DBusConnection *bus) {
    if (!bus) return;
    dbus_connection_close(bus);
    dbus_connection_unref(bus);
}

int stream_dbus_name_has_owner(DBusConnection *bus, const char *name) {
    DBusError err;
    dbus_error_init(&err);
    dbus_bool_t has = dbus_bus_name_has_owner(bus, name, &err);
    if (dbus_error_is_set(&err)) {
        dbus_error_free(&err);
        return 0;
    }
    return has ? 1 : 0;
}

void stream_dbus_append_dict_string(DBusMessageIter *dict, const char *key, const char *val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "s", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_STRING, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

void stream_dbus_append_dict_uint32(DBusMessageIter *dict, const char *key, dbus_uint32_t val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "u", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_UINT32, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}

void stream_dbus_append_dict_bool(DBusMessageIter *dict, const char *key, dbus_bool_t val) {
    DBusMessageIter entry, var;
    dbus_message_iter_open_container(dict, DBUS_TYPE_DICT_ENTRY, NULL, &entry);
    dbus_message_iter_append_basic(&entry, DBUS_TYPE_STRING, &key);
    dbus_message_iter_open_container(&entry, DBUS_TYPE_VARIANT, "b", &var);
    dbus_message_iter_append_basic(&var, DBUS_TYPE_BOOLEAN, &val);
    dbus_message_iter_close_container(&entry, &var);
    dbus_message_iter_close_container(dict, &entry);
}
