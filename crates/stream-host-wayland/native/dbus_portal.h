#pragma once
#include "dbus_common.h"

typedef struct stream_portal_stream_info {
    uint32_t pw_node_id;
    int32_t origin_x;
    int32_t origin_y;
    uint32_t width;
    uint32_t height;
    char mapping_id[128];
} stream_portal_stream_info;

int stream_portal_open_session(
    DBusConnection *bus,
    const char *token_path,
    int ext_cursor,
    char *sess_path_out,
    size_t sess_path_len,
    stream_portal_stream_info *stream_out,
    int *pw_fd_out,
    int *eis_fd_out,
    char *err_buf,
    size_t err_len
);

// D-Bus RemoteDesktop fallback input APIs for portals/compositors without ConnectToEIS.
void stream_portal_notify_pointer_abs(
    DBusConnection *bus, const char *sess_path, uint32_t stream_id, double x, double y
);
void stream_portal_notify_button(
    DBusConnection *bus, const char *sess_path, int32_t evdev_btn, uint32_t state
);
void stream_portal_notify_scroll(
    DBusConnection *bus, const char *sess_path, int32_t v120, int32_t h120
);
void stream_portal_notify_key(
    DBusConnection *bus, const char *sess_path, int32_t evdev_code, uint32_t state
);
// phase: 0 = down, 1 = motion, 2/3 = up
void stream_portal_notify_touch(
    DBusConnection *bus, const char *sess_path, uint32_t stream_id, uint32_t slot, int phase, double x, double y
);

void stream_portal_close_session(DBusConnection *bus, const char *sess_path);
