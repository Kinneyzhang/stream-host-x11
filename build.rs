use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(has_wayland)");
    println!("cargo:rerun-if-changed=native/libav_encoder.c");
    println!("cargo:rerun-if-changed=native/libav_encoder.h");
    println!("cargo:rerun-if-changed=native/wayland_backend.c");
    println!("cargo:rerun-if-changed=native/wayland_backend.h");

    // Only build the native C bridges on Linux targets;
    // macOS builds use stubs so `cargo test` works cross-platform cleanly.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj_path = out_dir.join("libav_encoder.o");
    let lib_path = out_dir.join("liblibav_encoder.a");

    let cflags = pkg_config(&["--cflags", "libavcodec", "libavutil", "libswscale"]);
    let libs = pkg_config(&["--libs", "libavcodec", "libavutil", "libswscale"]);

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_owned());
    let mut compile = Command::new(&cc);
    compile
        .args(["-O3", "-fPIC", "-Wall", "-Wextra", "-Wno-unused-parameter", "-c", "native/libav_encoder.c", "-o"])
        .arg(&obj_path)
        .args(&cflags);
    let st = compile.status().expect("failed to invoke C compiler");
    assert!(st.success(), "compiling native/libav_encoder.c failed");

    let st = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("failed to invoke ar");
    assert!(st.success(), "archiving liblibav_encoder.a failed");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=libav_encoder");
    println!("cargo:rustc-link-lib=pthread");
    for tok in libs {
        if let Some(dir) = tok.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        } else if let Some(lib) = tok.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        }
    }

    // Optional universal Wayland backend (PipeWire + libei + D-Bus).
    // Automatically enabled on Linux systems with libpipewire-0.3-dev, libei-dev, and libdbus-1-dev;
    // X11-only hosts (e.g. Debian 12 minimal) skip cleanly without extra dependencies.
    if let (Some(wl_cflags), Some(wl_libs)) = (
        pkg_config_optional(&["--cflags", "libpipewire-0.3", "libei-1.0", "dbus-1"]),
        pkg_config_optional(&["--libs", "libpipewire-0.3", "libei-1.0", "dbus-1"]),
    ) {
        let wl_obj = out_dir.join("wayland_backend.o");
        let wl_lib = out_dir.join("libwayland_backend.a");
        let mut wl_compile = Command::new(&cc);
        wl_compile
            .args([
                "-O3",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Wno-unused-parameter",
                "-Wno-missing-field-initializers",
                "-c",
                "native/wayland_backend.c",
                "-o",
            ])
            .arg(&wl_obj)
            .args(&wl_cflags);
        let st = wl_compile.status().expect("failed to invoke C compiler for wayland_backend");
        assert!(st.success(), "compiling native/wayland_backend.c failed");

        let st = Command::new("ar")
            .args(["rcs"])
            .arg(&wl_lib)
            .arg(&wl_obj)
            .status()
            .expect("failed to invoke ar for libwayland_backend.a");
        assert!(st.success(), "archiving libwayland_backend.a failed");

        println!("cargo:rustc-cfg=has_wayland");
        println!("cargo:rustc-link-lib=static=wayland_backend");
        for tok in wl_libs {
            if let Some(dir) = tok.strip_prefix("-L") {
                println!("cargo:rustc-link-search=native={dir}");
            } else if let Some(lib) = tok.strip_prefix("-l") {
                println!("cargo:rustc-link-lib={lib}");
            }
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

fn pkg_config(args: &[&str]) -> Vec<String> {
    let out = Command::new("pkg-config")
        .args(args)
        .output()
        .expect("pkg-config not found; install pkg-config, libavcodec-dev, libavutil-dev, libswscale-dev");
    assert!(
        out.status.success(),
        "pkg-config {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}
