//! Safe Rust wrapper around the in-process libavcodec + libswscale native encoder
//! (`native/libav_encoder.c`), providing 0 ms in-place IDR injection, multi-thread swscale,
//! and live bitrate reconfiguration without subprocess overhead.

pub mod bitrate;

pub use bitrate::BitrateController;

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEncoder {
    Vaapi,
    Nvenc,
    Software,
}

impl VideoEncoder {
    pub fn label(self, codec: u16) -> &'static str {
        let hevc = codec == 2;
        match self {
            Self::Vaapi => if hevc { "hevc_vaapi" } else { "h264_vaapi" },
            Self::Nvenc => if hevc { "hevc_nvenc" } else { "h264_nvenc" },
            Self::Software => if hevc { "libx265" } else { "libx264" },
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Software => "software",
        }
    }

    pub fn auto_detect() -> Self {
        if Path::new("/dev/dri/renderD128").exists() && probe_backend(Self::Vaapi, 1) {
            return Self::Vaapi;
        }
        if Path::new("/dev/nvidia0").exists() && probe_backend(Self::Nvenc, 1) {
            return Self::Nvenc;
        }
        Self::Software
    }
}

pub struct EncodedAccessUnit {
    pub data: Vec<u8>,
    pub is_key: bool,
    pub encode_us: u64,
}

#[cfg(target_os = "linux")]
mod ffi {
    use std::ffi::c_char;

    #[repr(C)]
    pub struct ShEncoder {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    pub struct ShEncoderConfig {
        pub backend: i32,
        pub codec: i32,
        pub src_width: i32,
        pub src_height: i32,
        pub out_width: i32,
        pub out_height: i32,
        pub fps: i32,
        pub bitrate_kbps: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct ShEncodedPacket {
        pub data: *const u8,
        pub size: usize,
        pub is_key: i32,
        pub encode_us: u64,
    }

    unsafe extern "C" {
        pub fn sh_encoder_probe_backend(backend: i32, codec: i32) -> i32;
        pub fn sh_encoder_open(
            cfg: *const ShEncoderConfig,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> *mut ShEncoder;
        pub fn sh_encoder_encode_bgra(
            enc: *mut ShEncoder,
            bgra: *const u8,
            stride: i32,
            force_idr: i32,
            out: *mut ShEncodedPacket,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> i32;
        pub fn sh_encoder_set_bitrate(
            enc: *mut ShEncoder,
            bitrate_kbps: i32,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> i32;
        pub fn sh_encoder_active_backend(enc: *const ShEncoder) -> i32;
        pub fn sh_encoder_close(enc: *mut ShEncoder);
    }
}

#[cfg(target_os = "linux")]
fn backend_to_c(enc: VideoEncoder) -> i32 {
    match enc {
        VideoEncoder::Vaapi => 0,
        VideoEncoder::Nvenc => 1,
        VideoEncoder::Software => 2,
    }
}

#[cfg(target_os = "linux")]
fn backend_from_c(v: i32) -> VideoEncoder {
    match v {
        0 => VideoEncoder::Vaapi,
        1 => VideoEncoder::Nvenc,
        _ => VideoEncoder::Software,
    }
}

#[cfg(target_os = "linux")]
fn c_err_to_string(buf: &[std::ffi::c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn probe_backend(backend: VideoEncoder, codec: u16) -> bool {
    #[cfg(target_os = "linux")]
    unsafe {
        ffi::sh_encoder_probe_backend(backend_to_c(backend), i32::from(codec)) != 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (backend, codec);
        false
    }
}

pub struct InProcessEncoder {
    #[cfg(target_os = "linux")]
    raw: *mut ffi::ShEncoder,
    #[cfg(not(target_os = "linux"))]
    backend: VideoEncoder,
}

unsafe impl Send for InProcessEncoder {}

impl InProcessEncoder {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        backend: VideoEncoder,
        codec: u16,
        src_width: u32,
        src_height: u32,
        out_width: u16,
        out_height: u16,
        fps: u32,
        bitrate_kbps: u32,
    ) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let cfg = ffi::ShEncoderConfig {
                backend: backend_to_c(backend),
                codec: i32::from(codec),
                src_width: src_width as i32,
                src_height: src_height as i32,
                out_width: i32::from(out_width),
                out_height: i32::from(out_height),
                fps: fps as i32,
                bitrate_kbps: bitrate_kbps as i32,
            };
            let mut err = [0 as std::ffi::c_char; 256];
            let raw = unsafe { ffi::sh_encoder_open(&cfg, err.as_mut_ptr(), err.len()) };
            if raw.is_null() {
                return Err(c_err_to_string(&err));
            }
            Ok(Self { raw })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (codec, src_width, src_height, out_width, out_height, fps, bitrate_kbps);
            Ok(Self { backend })
        }
    }

    pub fn active_backend(&self) -> VideoEncoder {
        #[cfg(target_os = "linux")]
        unsafe {
            backend_from_c(ffi::sh_encoder_active_backend(self.raw))
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.backend
        }
    }

    pub fn set_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let mut err = [0 as std::ffi::c_char; 256];
            let rc = unsafe {
                ffi::sh_encoder_set_bitrate(
                    self.raw,
                    bitrate_kbps as i32,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc < 0 {
                return Err(c_err_to_string(&err));
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = bitrate_kbps;
            Ok(())
        }
    }

    pub fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        force_idr: bool,
    ) -> Result<Option<EncodedAccessUnit>, String> {
        #[cfg(target_os = "linux")]
        {
            let mut pkt = ffi::ShEncodedPacket::default();
            let mut err = [0 as std::ffi::c_char; 256];
            let rc = unsafe {
                ffi::sh_encoder_encode_bgra(
                    self.raw,
                    bgra.as_ptr(),
                    stride as i32,
                    if force_idr { 1 } else { 0 },
                    &mut pkt,
                    err.as_mut_ptr(),
                    err.len(),
                )
            };
            if rc < 0 {
                return Err(c_err_to_string(&err));
            }
            if rc == 0 || pkt.data.is_null() || pkt.size == 0 {
                return Ok(None);
            }
            let slice = unsafe { std::slice::from_raw_parts(pkt.data, pkt.size) };
            Ok(Some(EncodedAccessUnit {
                data: slice.to_vec(),
                is_key: pkt.is_key != 0,
                encode_us: pkt.encode_us,
            }))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (bgra, stride, force_idr);
            Err("in-process libavcodec encoder is Linux-only".into())
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for InProcessEncoder {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::sh_encoder_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
