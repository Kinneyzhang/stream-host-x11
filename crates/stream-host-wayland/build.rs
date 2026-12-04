use std::env;
use std::path::PathBuf;
use std::process::Command;

const C_SOURCES: &[&str] = &[
    "native/pw_capture.c",
    "native/ei_input.c",
    "native/dbus_common.c",
    "native/dbus_mutter.c",
    "native/dbus_portal.c",
    "native/wayland_session.c",
];

const C_HEADERS: &[&str] = &[
    "native/pw_capture.h",
    "native/ei_input.h",
    "native/dbus_common.h",
    "native/dbus_mutter.h",
    "native/dbus_portal.h",
    "native/wayland_session.h",
];

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_wayland)");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rerun-if-env-changed=TARGET_CC");
    println!("cargo:rerun-if-env-changed=TARGET_AR");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG");
    for f in C_SOURCES.iter().chain(C_HEADERS.iter()) {
        println!("cargo:rerun-if-changed={f}");
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let (Some(cflags), Some(libs)) = (
        pkg_config_optional(&["--cflags", "libpipewire-0.3", "libei-1.0", "dbus-1"]),
        pkg_config_optional(&["--libs", "libpipewire-0.3", "libei-1.0", "dbus-1"]),
    ) else {
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let cc = resolve_tool("CC", "cc", "gcc");
    let ar = resolve_tool("AR", "ar", "ar");
    let mut objs = Vec::with_capacity(C_SOURCES.len());

    for src in C_SOURCES {
        let stem = PathBuf::from(src)
            .file_stem()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let obj = out_dir.join(format!("{stem}.o"));
        let st = Command::new(&cc)
            .args([
                "-O3",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Wno-unused-parameter",
                "-Wno-missing-field-initializers",
                "-c",
                src,
                "-o",
            ])
            .arg(&obj)
            .args(&cflags)
            .status()
            .unwrap_or_else(|e| panic!("failed to invoke C compiler '{cc}': {e}"));
        assert!(st.success(), "compiling {src} failed");
        objs.push(obj);
    }

    let lib_path = out_dir.join("libstream_host_wayland.a");
    let st = Command::new(&ar)
        .args(["rcs"])
        .arg(&lib_path)
        .args(&objs)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke archiver '{ar}': {e}"));
    assert!(st.success(), "archiving libstream_host_wayland.a failed");

    println!("cargo:rustc-cfg=has_wayland");
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=stream_host_wayland");
    println!("cargo:rustc-link-lib=pthread");
    for tok in libs {
        if let Some(dir) = tok.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = tok.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}

fn resolve_tool(env_name: &str, native_default: &str, cross_suffix: &str) -> String {
    let target = env::var("TARGET").unwrap_or_default();
    let host = env::var("HOST").unwrap_or_default();
    let target_key = target.replace('-', "_");

    for key in [
        format!("{env_name}_{target_key}"),
        format!("{env_name}_{target}"),
        format!("TARGET_{env_name}"),
    ] {
        if let Ok(v) = env::var(&key) {
            if !v.trim().is_empty() {
                return v;
            }
        }
    }
    if !target.is_empty() && !host.is_empty() && target != host {
        if let Some(gnu) = cross_prefix(&target) {
            let candidate = format!("{gnu}-{cross_suffix}");
            if Command::new(&candidate).arg("--version").output().is_ok() {
                return candidate;
            }
        }
    }
    env::var(env_name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| native_default.to_owned())
}

fn cross_prefix(target: &str) -> Option<&'static str> {
    if target.starts_with("aarch64-") {
        Some("aarch64-linux-gnu")
    } else if target.starts_with("riscv64") {
        Some("riscv64-linux-gnu")
    } else if target.starts_with("x86_64-") {
        Some("x86_64-linux-gnu")
    } else if target.starts_with("armv7-") {
        Some("arm-linux-gnueabihf")
    } else {
        None
    }
}

fn pkg_config_optional(args: &[&str]) -> Option<Vec<String>> {
    let bin = env::var("PKG_CONFIG")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "pkg-config".to_owned());
    let out = Command::new(&bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
    )
}
