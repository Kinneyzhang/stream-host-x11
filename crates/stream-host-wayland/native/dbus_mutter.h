#pragma once
#include "dbus_common.h"

int stream_mutter_query_displays(DBusConnection *bus, stream_wl_display_info *out, int max_out);

int stream_mutter_open_session(
    DBusConnection *bus,
    const char *connector,
    int ext_cursor,
    char *rd_path_out,
    size_t rd_path_len,
    uint32_t *pw_node_out,
    int *eis_fd_out,
    char *err_buf,
    size_t err_len
);

void stream_mutter_stop_session(DBusConnection *bus, const char *rd_path);
