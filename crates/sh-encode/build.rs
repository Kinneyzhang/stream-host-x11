use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=native/libav_encoder.c");
    println!("cargo:rerun-if-changed=native/libav_encoder.h");

    // Only compile native libavcodec bridge on Linux targets; non-Linux builds compile clean stubs.
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj_path = out_dir.join("libav_encoder.o");
    let lib_path = out_dir.join("liblibav_encoder.a");

    let cflags = pkg_config(&["--cflags", "libavcodec", "libavutil", "libswscale"]);
    let libs = pkg_config(&["--libs", "libavcodec", "libavutil", "libswscale"]);

    let cc = env::var("CC").unwrap_or_else(|_| "cc".to_owned());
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
        .expect("failed to invoke C compiler");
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
