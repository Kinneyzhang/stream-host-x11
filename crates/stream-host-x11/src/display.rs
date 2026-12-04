//! XRandR display discovery and dynamic CVT reduced-blanking mode switching.

use stream_host_core::{DisplayInfo, stable_display_id};
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrExt;
use x11rb::rust_connection::RustConnection;

pub fn query_displays(display_name: &str, host_id: &[u8; 16]) -> Result<Vec<DisplayInfo>, String> {
    let (conn, screen_num) = RustConnection::connect(Some(display_name))
        .map_err(|e| format!("X11 connect {display_name}: {e}"))?;
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;

    let res = conn
        .randr_get_screen_resources(root)
        .map_err(|e| format!("randr_get_screen_resources: {e}"))?
        .reply()
        .map_err(|e| format!("randr_get_screen_resources reply: {e}"))?;

    let primary_output = conn
        .randr_get_output_primary(root)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| r.output)
        .unwrap_or(0);

    let mut displays = Vec::new();
    for &output in &res.outputs {
        let Ok(info_cookie) = conn.randr_get_output_info(output, res.config_timestamp) else {
            continue;
        };
        let Ok(info) = info_cookie.reply() else {
            continue;
        };
        if info.crtc == 0 {
            continue;
        }
        let Ok(crtc_cookie) = conn.randr_get_crtc_info(info.crtc, res.config_timestamp) else {
            continue;
        };
        let Ok(crtc) = crtc_cookie.reply() else {
            continue;
        };
        if crtc.width == 0 || crtc.height == 0 {
            continue;
        }
        let name = String::from_utf8_lossy(&info.name).into_owned();
        let (refresh_num, refresh_den) = res
            .modes
            .iter()
            .find(|m| m.id == crtc.mode)
            .map(|m| {
                let total = u64::from(m.htotal) * u64::from(m.vtotal);
                if total > 0 && m.dot_clock > 0 {
                    let mhz = (u64::from(m.dot_clock) * 1000 / total).clamp(10_000, 240_000) as u32;
                    let g = gcd(mhz, 1000);
                    (mhz / g, 1000 / g)
                } else {
                    (60, 1)
                }
            })
            .unwrap_or((60, 1));

        displays.push(DisplayInfo {
            id: stable_display_id(host_id, &name),
            name,
            width: u32::from(crtc.width),
            height: u32::from(crtc.height),
            refresh_num,
            refresh_den,
            origin_x: i32::from(crtc.x),
            origin_y: i32::from(crtc.y),
            primary: output == primary_output,
        });
    }

    if displays.is_empty() {
        displays.push(DisplayInfo {
            id: stable_display_id(host_id, "X11-0"),
            name: "X11-0".into(),
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            refresh_num: 60,
            refresh_den: 1,
            origin_x: 0,
            origin_y: 0,
            primary: true,
        });
    }

    displays.sort_by_key(|d| d.id);
    Ok(displays)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Switches an XRandR output to `width x height`, generating a CVT reduced-blanking modeline if needed.
pub fn set_output_mode(display_env: &str, output_name: &str, width: u32, height: u32) -> bool {
    let mode = format!("{width}x{height}");
    if run_xrandr(display_env, &["--output", output_name, "--mode", &mode]) {
        return true;
    }

    let cvt_out = std::process::Command::new("cvt")
        .args(["-r", &width.to_string(), &height.to_string(), "60"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| {
            std::process::Command::new("cvt")
                .args([&width.to_string(), &height.to_string(), "60"])
                .output()
                .ok()
                .filter(|o| o.status.success())
        });
    let Some(cvt_out) = cvt_out else {
        return false;
    };
    let stdout = String::from_utf8_lossy(&cvt_out.stdout);
    let Some(line) = stdout.lines().find(|l| l.trim_start().starts_with("Modeline")) else {
        return false;
    };
    let tokens: Vec<String> = line
        .split_whitespace()
        .skip(1)
        .map(|t| t.trim_matches('"').to_owned())
        .collect();
    if tokens.len() < 10 {
        return false;
    }
    let custom_name = format!("stream_{width}x{height}");
    let mut newmode_args: Vec<&str> = Vec::with_capacity(tokens.len() + 1);
    newmode_args.push("--newmode");
    newmode_args.push(&custom_name);
    for t in &tokens[1..] {
        newmode_args.push(t.as_str());
    }
    let _ = run_xrandr(display_env, &newmode_args);
    let _ = run_xrandr(display_env, &["--addmode", output_name, &custom_name]);
    run_xrandr(display_env, &["--output", output_name, "--mode", &custom_name])
}

fn run_xrandr(display_env: &str, args: &[&str]) -> bool {
    std::process::Command::new("xrandr")
        .env("DISPLAY", display_env)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
