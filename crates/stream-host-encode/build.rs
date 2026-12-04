use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=native/libav_encoder.c");
    println!("cargo:rerun-if-changed=native/libav_encoder.h");
    println!("cargo:rerun-if-env-changed=CC");
    println!("cargo:rerun-if-env-changed=AR");
    println!("cargo:rerun-if-env-changed=TARGET_CC");
    println!("cargo:rerun-if-env-changed=TARGET_AR");
    println!("cargo:rerun-if-env-changed=PKG_CONFIG");

    // Only compile native libavcodec bridge on Linux targets; non-Linux builds compile clean stubs.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj_path = out_dir.join("libav_encoder.o");
    let lib_path = out_dir.join("liblibav_encoder.a");

    let cflags = pkg_config(&["--cflags", "libavcodec", "libavutil", "libswscale"]);
    let libs = pkg_config(&["--libs", "libavcodec", "libavutil", "libswscale"]);

    let cc = resolve_tool("CC", "cc", "gcc");
    let ar = resolve_tool("AR", "ar", "ar");

    let st = Command::new(&cc)
        .args([
            "-O3",
            "-fPIC",
            "-Wall",
            "-Wextra",
            "-Wno-unused-parameter",
            "-c",
            "native/libav_encoder.c",
            "-o",
        ])
        .arg(&obj_path)
        .args(&cflags)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke C compiler '{cc}': {e}"));
    assert!(st.success(), "compiling native/libav_encoder.c failed");

    let st = Command::new(&ar)
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .unwrap_or_else(|e| panic!("failed to invoke archiver '{ar}': {e}"));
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

fn pkg_config(args: &[&str]) -> Vec<String> {
    let bin = env::var("PKG_CONFIG")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "pkg-config".to_owned());
    let out = Command::new(&bin)
        .args(args)
        .output()
        .expect("pkg-config not found; install pkg-config, libavcodec-dev, libavutil-dev, libswscale-dev");
    assert!(
        out.status.success(),
        "{bin} {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}
