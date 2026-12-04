#pragma once
#include "dbus_common.h"

int sh_mutter_query_displays(DBusConnection *bus, sh_wl_display_info *out, int max_out);

int sh_mutter_open_session(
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

void sh_mutter_stop_session(DBusConnection *bus, const char *rd_path);
