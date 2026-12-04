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
    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_owned());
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
            .expect("failed to invoke C compiler");
        assert!(st.success(), "compiling {src} failed");
        objs.push(obj);
    }

    let lib_path = out_dir.join("libsh_wayland.a");
    let st = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .args(&objs)
        .status()
        .expect("failed to invoke ar");
    assert!(st.success(), "archiving libsh_wayland.a failed");

    println!("cargo:rustc-cfg=has_wayland");
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=sh_wayland");
    println!("cargo:rustc-link-lib=pthread");
    for tok in libs {
        if let Some(dir) = tok.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = tok.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }
}

fn pkg_config_optional(args: &[&str]) -> Option<Vec<String>> {
    let out = Command::new("pkg-config").args(args).output().ok()?;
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
