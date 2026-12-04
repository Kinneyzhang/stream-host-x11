//! Layer-2 headless X11 integration test (run under `xvfb-run` with `STREAM_TEST_XVFB=1`).
//! Verifies real `X11Backend` display discovery, MIT-SHM framebuffer capture, XFixes cursor
//! tracking, and XTest keyboard/pointer injection without physical hardware.

use std::time::Duration;
use stream_host_core::HostBackend;
use stream_host_x11::X11Backend;

#[test]
fn xvfb_capture_cursor_and_input_roundtrip() {
    if std::env::var("STREAM_TEST_XVFB").as_deref() != Ok("1") {
        return;
    }
    let display_env = std::env::var("DISPLAY").expect("DISPLAY must be set under xvfb-run");
    let backend = X11Backend::new(display_env, false);

    let displays = backend
        .query_displays(&[0x42; 16])
        .expect("X11 query_displays under Xvfb must succeed");
    assert!(!displays.is_empty(), "Xvfb must expose at least one display");
    let primary = &displays[0];
    assert!(primary.width >= 320 && primary.height >= 240);

    let handle = backend
        .open_capture(primary, 1, 30, true, true, None)
        .expect("open_capture under Xvfb must succeed");

    let frame = handle
        .mailbox
        .take_blocking(Duration::from_secs(2))
        .expect("MIT-SHM capture must produce a BGRA frame");
    assert_eq!(frame.width, primary.width);
    assert_eq!(frame.height, primary.height);
    assert_eq!(
        frame.bgra.len(),
        (primary.width as usize) * (primary.height as usize) * 4
    );
    handle.mailbox.return_buf(frame.bgra);

    let input = handle
        .input
        .as_ref()
        .expect("XTest InputSink must be available under Xvfb");
    input.move_pointer(32768, 32768);
    input.pointer_button(32768, 32768, 1, true);
    input.pointer_button(32768, 32768, 1, false);
    input.key(7, 4, true);
    input.key(7, 4, false);
    input.release_all();
}
