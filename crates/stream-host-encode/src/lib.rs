//! Safe Rust wrapper around the in-process libavcodec + libswscale native encoder
//! (`native/libav_encoder.c`), providing multi-GPU VA-API discovery, AMD/Intel rate-control
//! compatibility, NVENC live bitrate reconfiguration, and transport-agnostic rate/FEC control.

pub mod bitrate;

pub use bitrate::{BitrateController, FecController, FecMode};

use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEncoder {
    Vaapi,
    Nvenc,
    Software,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncoderPreference {
    Auto,
    Vaapi,
    Nvenc,
    Software,
}

impl EncoderPreference {
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::Nvenc => "nvenc",
            Self::Software => "software",
        }
    }

    /// Resolves the concrete encoder backend for a specific negotiated codec (1 = H.264, 2 = HEVC).
    pub fn resolve_for_codec(self, codec: u16, render_device: Option<&str>) -> VideoEncoder {
        match self {
            Self::Vaapi => VideoEncoder::Vaapi,
            Self::Nvenc => VideoEncoder::Nvenc,
            Self::Software => VideoEncoder::Software,
            Self::Auto => VideoEncoder::auto_detect_for_codec(codec, render_device),
        }
    }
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

    pub fn auto_detect_for_codec(codec: u16, render_device: Option<&str>) -> Self {
        let has_dri = render_device
            .map(|p| Path::new(p).exists())
            .unwrap_or_else(|| !enumerate_render_devices().is_empty());
        if has_dri && probe_backend_on_device(Self::Vaapi, codec, render_device) {
            return Self::Vaapi;
        }
        if Path::new("/dev/nvidia0").exists() && probe_backend_on_device(Self::Nvenc, codec, None) {
            return Self::Nvenc;
        }
        Self::Software
    }

    pub fn auto_detect() -> Self {
        Self::auto_detect_for_codec(1, None)
    }
}

/// Enumerates DRM render nodes (`/dev/dri/renderD128`..`renderD135`) present on this host.
pub fn enumerate_render_devices() -> Vec<String> {
    let mut out = Vec::new();
    for idx in 128..=135 {
        let p = format!("/dev/dri/renderD{idx}");
        if Path::new(&p).exists() {
            out.push(p);
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct RenderDeviceProbe {
    pub path: String,
    pub vaapi_h264: bool,
    pub vaapi_hevc: bool,
}

#[derive(Clone, Debug)]
pub struct EncoderProbeReport {
    pub render_devices: Vec<RenderDeviceProbe>,
    pub nvenc_h264: bool,
    pub nvenc_hevc: bool,
    pub software_h264: bool,
    pub software_hevc: bool,
}

pub fn probe_capabilities(explicit_render: Option<&str>) -> EncoderProbeReport {
    let devices: Vec<String> = match explicit_render {
        Some(p) if !p.is_empty() => vec![p.to_owned()],
        _ => enumerate_render_devices(),
    };
    let render_devices = devices
        .into_iter()
        .map(|path| RenderDeviceProbe {
            vaapi_h264: probe_backend_on_device(VideoEncoder::Vaapi, 1, Some(&path)),
            vaapi_hevc: probe_backend_on_device(VideoEncoder::Vaapi, 2, Some(&path)),
            path,
        })
        .collect();
    let has_nvidia = Path::new("/dev/nvidia0").exists();
    EncoderProbeReport {
        render_devices,
        nvenc_h264: has_nvidia && probe_backend_on_device(VideoEncoder::Nvenc, 1, None),
        nvenc_hevc: has_nvidia && probe_backend_on_device(VideoEncoder::Nvenc, 2, None),
        software_h264: probe_backend_on_device(VideoEncoder::Software, 1, None),
        software_hevc: probe_backend_on_device(VideoEncoder::Software, 2, None),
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
    pub struct StreamEnc {
        _opaque: [u8; 0],
    }

    #[repr(C)]
    pub struct StreamEncConfig {
        pub backend: i32,
        pub codec: i32,
        pub src_width: i32,
        pub src_height: i32,
        pub out_width: i32,
        pub out_height: i32,
        pub fps: i32,
        pub bitrate_kbps: i32,
        pub render_device: *const c_char,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct StreamEncPacket {
        pub data: *const u8,
        pub size: usize,
        pub is_key: i32,
        pub encode_us: u64,
    }

    unsafe extern "C" {
        pub fn stream_enc_probe_device(
            backend: i32,
            codec: i32,
            render_device: *const c_char,
        ) -> i32;
        pub fn stream_enc_open(
            cfg: *const StreamEncConfig,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> *mut StreamEnc;
        pub fn stream_enc_encode_bgra(
            enc: *mut StreamEnc,
            bgra: *const u8,
            stride: i32,
            force_idr: i32,
            out: *mut StreamEncPacket,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> i32;
        pub fn stream_enc_set_bitrate(
            enc: *mut StreamEnc,
            bitrate_kbps: i32,
            err_buf: *mut c_char,
            err_len: usize,
        ) -> i32;
        pub fn stream_enc_active_backend(enc: *const StreamEnc) -> i32;
        pub fn stream_enc_close(enc: *mut StreamEnc);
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

pub fn probe_backend_on_device(
    backend: VideoEncoder,
    codec: u16,
    render_device: Option<&str>,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        let c_dev = render_device.and_then(|s| std::ffi::CString::new(s).ok());
        let ptr = c_dev.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        unsafe { ffi::stream_enc_probe_device(backend_to_c(backend), i32::from(codec), ptr) != 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (backend, codec, render_device);
        false
    }
}

pub fn probe_backend(backend: VideoEncoder, codec: u16) -> bool {
    probe_backend_on_device(backend, codec, None)
}

pub struct InProcessEncoder {
    #[cfg(target_os = "linux")]
    raw: *mut ffi::StreamEnc,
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
        render_device: Option<&str>,
    ) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            let c_dev = render_device.and_then(|s| std::ffi::CString::new(s).ok());
            let cfg = ffi::StreamEncConfig {
                backend: backend_to_c(backend),
                codec: i32::from(codec),
                src_width: src_width as i32,
                src_height: src_height as i32,
                out_width: i32::from(out_width),
                out_height: i32::from(out_height),
                fps: fps as i32,
                bitrate_kbps: bitrate_kbps as i32,
                render_device: c_dev.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            };
            let mut err = [0 as std::ffi::c_char; 256];
            let raw = unsafe { ffi::stream_enc_open(&cfg, err.as_mut_ptr(), err.len()) };
            if raw.is_null() {
                return Err(c_err_to_string(&err));
            }
            Ok(Self { raw })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (
                codec,
                src_width,
                src_height,
                out_width,
                out_height,
                fps,
                bitrate_kbps,
                render_device,
            );
            Ok(Self { backend })
        }
    }

    pub fn active_backend(&self) -> VideoEncoder {
        #[cfg(target_os = "linux")]
        unsafe {
            backend_from_c(ffi::stream_enc_active_backend(self.raw))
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
                ffi::stream_enc_set_bitrate(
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
            let mut pkt = ffi::StreamEncPacket::default();
            let mut err = [0 as std::ffi::c_char; 256];
            let rc = unsafe {
                ffi::stream_enc_encode_bgra(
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
            unsafe { ffi::stream_enc_close(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}
