#pragma once
#include "dbus_common.h"

int sh_portal_open_session(
    DBusConnection *bus,
    const char *token_path,
    int ext_cursor,
    char *sess_path_out,
    size_t sess_path_len,
    uint32_t *pw_node_out,
    int *pw_fd_out,
    int *eis_fd_out,
    char *err_buf,
    size_t err_len
);

void sh_portal_close_session(DBusConnection *bus, const char *sess_path);
