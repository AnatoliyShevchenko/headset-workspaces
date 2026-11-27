//! Hardware video encoding (TZ §4.7).
//!
//! `VaapiEncoder`: capture DMA-BUF (BGRx, possibly tiled/DCC) →
//! `hwmap` into VAAPI → `scale_vaapi` to NV12 on the GPU → `hevc_vaapi`.
//! No CPU copies. Low-latency settings: no B-frames, QVBR (quality-defined,
//! capped by the peak bitrate; Mesa's CBR and VBR both fill the target
//! bitrate even on a static screen), one-frame VBV, `async_depth=1`, endless GOP with IDR only on demand
//! (ffmpeg's VAAPI encoders don't expose intra refresh; see TZ §4.7).

use std::ffi::{CStr, CString, c_int, c_void};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::ptr;

use anyhow::{Result, bail};
use ffmpeg_next::ffi as ff;

use crate::capture::DmaBufDesc;

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Peak bitrate; for VBR/QVBR the average is lower on static content.
    pub bitrate_kbps: u32,
    pub rate_control: RateControl,
    /// Average target for VBR/QVBR (defaults to the peak).
    pub target_kbps: Option<u32>,
    /// QVBR quality (1 = best … 51); `None` = driver default.
    pub quality: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateControl {
    Cbr,
    /// Constant QP (`quality` = QP). Fallback where QVBR isn't supported
    /// (Renoir): fixed quality, static frames ≈ 0, but no bitrate cap.
    Cqp,
    Vbr,
    Qvbr,
}

impl RateControl {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.to_ascii_lowercase().as_str() {
            "cbr" => Self::Cbr,
            "cqp" => Self::Cqp,
            "vbr" => Self::Vbr,
            "qvbr" => Self::Qvbr,
            _ => bail!("unknown rate control {s}"),
        })
    }

    fn ffmpeg_name(self) -> &'static CStr {
        match self {
            Self::Cbr => c"CBR",
            Self::Cqp => c"CQP",
            Self::Vbr => c"VBR",
            Self::Qvbr => c"QVBR",
        }
    }
}

#[derive(Debug)]
pub struct EncodedPacket {
    /// HEVC Annex B (start codes), parameter sets in-band on IDR.
    pub data: Vec<u8>,
    /// Capture time (µs, CLOCK_MONOTONIC); goes into `VideoPacket.timestamp` in M1.
    #[allow(dead_code)]
    pub pts_us: i64,
    pub key: bool,
}

/// Low-latency HEVC encoder (trait comes when there's a second implementation).
pub struct VaapiEncoder {
    drm_device: *mut ff::AVBufferRef,
    drm_frames: *mut ff::AVBufferRef,
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    enc: *mut ff::AVCodecContext,
    filtered: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    cfg: EncoderConfig,
}

// SAFETY: all FFmpeg objects are owned exclusively by this struct and only
// touched through `&mut self`; FFmpeg contexts may move between threads.
unsafe impl Send for VaapiEncoder {}

const EAGAIN: c_int = 11; // Linux

fn av_err(ret: c_int) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: buffer and length match.
    unsafe { ff::av_strerror(ret, buf.as_mut_ptr(), buf.len()) };
    // SAFETY: av_strerror always NUL-terminates.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn check(ret: c_int, what: &str) -> Result<c_int> {
    if ret < 0 {
        bail!("{what}: {} ({ret})", av_err(ret));
    }
    Ok(ret)
}

impl VaapiEncoder {
    /// `device` is the render node the capture buffers live on.
    /// Opens the encoder; if the driver lacks QVBR (e.g. Renoir/VCN 2),
    /// falls back to CQP at the same quality level.
    pub fn new(device: &Path, cfg: EncoderConfig) -> Result<Self> {
        match Self::open(device, cfg.clone()) {
            Err(e) if cfg.rate_control == RateControl::Qvbr => {
                tracing::warn!("QVBR unavailable ({e:#}); falling back to CQP");
                Self::open(
                    device,
                    EncoderConfig {
                        rate_control: RateControl::Cqp,
                        ..cfg
                    },
                )
            }
            r => r,
        }
    }

    pub fn rate_control(&self) -> RateControl {
        self.cfg.rate_control
    }

    fn open(device: &Path, cfg: EncoderConfig) -> Result<Self> {
        let mut this = Self {
            drm_device: ptr::null_mut(),
            drm_frames: ptr::null_mut(),
            graph: ptr::null_mut(),
            src: ptr::null_mut(),
            sink: ptr::null_mut(),
            enc: ptr::null_mut(),
            filtered: ptr::null_mut(),
            pkt: ptr::null_mut(),
            cfg,
        };
        // SAFETY: FFI setup; every pointer is checked and owned by `this`,
        // whose Drop frees whatever was created if we bail midway.
        unsafe { this.init(device)? };
        Ok(this)
    }

    unsafe fn init(&mut self, device: &Path) -> Result<()> {
        let (w, h) = (self.cfg.width as c_int, self.cfg.height as c_int);
        let dev = CString::new(device.as_os_str().as_encoded_bytes())?;

        unsafe {
            // DRM device + frames context describing our DMA-BUF frames.
            check(
                ff::av_hwdevice_ctx_create(
                    &mut self.drm_device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
                    dev.as_ptr(),
                    ptr::null_mut(),
                    0,
                ),
                "create DRM device",
            )?;
            self.drm_frames = ff::av_hwframe_ctx_alloc(self.drm_device);
            if self.drm_frames.is_null() {
                bail!("av_hwframe_ctx_alloc failed");
            }
            let fc = (*self.drm_frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
            (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_BGR0;
            (*fc).width = w;
            (*fc).height = h;
            check(ff::av_hwframe_ctx_init(self.drm_frames), "init DRM frames")?;

            // Filter graph: buffer(DRM_PRIME) → hwmap → scale_vaapi → buffersink.
            self.graph = ff::avfilter_graph_alloc();
            if self.graph.is_null() {
                bail!("avfilter_graph_alloc failed");
            }
            // A HW pix_fmt needs hw_frames_ctx before init: alloc → set → init.
            self.src = ff::avfilter_graph_alloc_filter(
                self.graph,
                ff::avfilter_get_by_name(c"buffer".as_ptr()),
                c"in".as_ptr(),
            );
            if self.src.is_null() {
                bail!("alloc buffer source failed");
            }
            let par = ff::av_buffersrc_parameters_alloc();
            (*par).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
            (*par).width = w;
            (*par).height = h;
            (*par).time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            (*par).sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            (*par).hw_frames_ctx = self.drm_frames; // set() takes its own ref
            let ret = ff::av_buffersrc_parameters_set(self.src, par);
            ff::av_free(par as *mut c_void);
            check(ret, "buffersrc parameters")?;
            check(
                ff::avfilter_init_str(self.src, ptr::null()),
                "init buffer source",
            )?;

            check(
                ff::avfilter_graph_create_filter(
                    &mut self.sink,
                    ff::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    self.graph,
                ),
                "create buffer sink",
            )?;

            let mut outputs = ff::avfilter_inout_alloc();
            let mut inputs = ff::avfilter_inout_alloc();
            (*outputs).name = ff::av_strdup(c"in".as_ptr());
            (*outputs).filter_ctx = self.src;
            (*inputs).name = ff::av_strdup(c"out".as_ptr());
            (*inputs).filter_ctx = self.sink;
            let ret = ff::avfilter_graph_parse_ptr(
                self.graph,
                c"hwmap=derive_device=vaapi,scale_vaapi=format=nv12:mode=fast".as_ptr(),
                &mut inputs,
                &mut outputs,
                ptr::null_mut(),
            );
            ff::avfilter_inout_free(&mut inputs);
            ff::avfilter_inout_free(&mut outputs);
            check(ret, "parse filter graph")?;
            check(
                ff::avfilter_graph_config(self.graph, ptr::null_mut()),
                "configure filter graph",
            )?;

            // Encoder on the VAAPI NV12 frames the graph produces.
            let codec = ff::avcodec_find_encoder_by_name(c"hevc_vaapi".as_ptr());
            if codec.is_null() {
                bail!("hevc_vaapi encoder not available in this FFmpeg");
            }
            self.enc = ff::avcodec_alloc_context3(codec);
            let e = &mut *self.enc;
            e.width = w;
            e.height = h;
            e.time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            e.framerate = ff::AVRational {
                num: self.cfg.fps as c_int,
                den: 1,
            };
            e.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            let sink_frames = ff::av_buffersink_get_hw_frames_ctx(self.sink);
            if sink_frames.is_null() {
                bail!("filter graph produced no hw frames context");
            }
            e.hw_frames_ctx = ff::av_buffer_ref(sink_frames);
            e.gop_size = c_int::MAX; // IDR only on demand
            e.max_b_frames = 0;
            let bps = self.cfg.bitrate_kbps as i64 * 1000;
            e.bit_rate = self.cfg.target_kbps.map_or(bps, |t| t as i64 * 1000);
            e.rc_max_rate = bps;
            if let Some(q) = self.cfg.quality {
                e.global_quality = q as c_int;
            }
            e.rc_buffer_size = (bps / self.cfg.fps as i64) as c_int; // ~1 frame VBV
            e.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;

            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            ff::av_dict_set(
                &mut opts,
                c"rc_mode".as_ptr(),
                self.cfg.rate_control.ffmpeg_name().as_ptr(),
                0,
            );
            ff::av_dict_set(&mut opts, c"async_depth".as_ptr(), c"1".as_ptr(), 0);
            if self.cfg.rate_control != RateControl::Cqp {
                // Cap single frames (mainly IDR) so one keyframe doesn't flood
                // Wi-Fi: ~4 frames' worth of the peak bitrate (CQP rejects it).
                let max_frame = CString::new((bps / 8 / self.cfg.fps as i64 * 4).to_string())?;
                ff::av_dict_set(&mut opts, c"max_frame_size".as_ptr(), max_frame.as_ptr(), 0);
            } else {
                let qp = CString::new(self.cfg.quality.unwrap_or(25).to_string())?;
                ff::av_dict_set(&mut opts, c"qp".as_ptr(), qp.as_ptr(), 0);
            }
            let ret = ff::avcodec_open2(self.enc, codec, &mut opts);
            ff::av_dict_free(&mut opts);
            check(ret, "open hevc_vaapi")?;

            self.filtered = ff::av_frame_alloc();
            self.pkt = ff::av_packet_alloc();
            if self.filtered.is_null() || self.pkt.is_null() {
                bail!("allocation failed");
            }
        }
        Ok(())
    }

    /// Encodes one captured frame. With `async_depth=1` and no B-frames the
    /// packet for this frame normally comes back from the same call.
    pub fn encode(
        &mut self,
        buf: &DmaBufDesc,
        pts_us: i64,
        force_idr: bool,
    ) -> Result<Vec<EncodedPacket>> {
        if buf.width != self.cfg.width || buf.height != self.cfg.height {
            bail!(
                "frame {}x{} != encoder {}x{}",
                buf.width,
                buf.height,
                self.cfg.width,
                self.cfg.height
            );
        }
        // SAFETY: the descriptor only references the fd while FFmpeg maps
        // the frame inside this call chain; the capturer keeps the fd open.
        unsafe {
            let frame = self.drm_frame(buf, pts_us)?;
            let mut frame = frame;
            let ret = ff::av_buffersrc_add_frame_flags(self.src, frame, 0);
            ff::av_frame_free(&mut frame);
            check(ret, "push frame into filter graph")?;

            let mut out = Vec::new();
            loop {
                let ret = ff::av_buffersink_get_frame(self.sink, self.filtered);
                if ret == -EAGAIN || ret == ff::AVERROR_EOF {
                    break;
                }
                check(ret, "pull frame from filter graph")?;
                if force_idr {
                    (*self.filtered).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                }
                let ret = ff::avcodec_send_frame(self.enc, self.filtered);
                ff::av_frame_unref(self.filtered);
                check(ret, "send frame to encoder")?;
                self.drain(&mut out)?;
            }
            Ok(out)
        }
    }

    unsafe fn drain(&mut self, out: &mut Vec<EncodedPacket>) -> Result<()> {
        unsafe {
            loop {
                let ret = ff::avcodec_receive_packet(self.enc, self.pkt);
                if ret == -EAGAIN || ret == ff::AVERROR_EOF {
                    return Ok(());
                }
                check(ret, "receive packet")?;
                let p = &*self.pkt;
                out.push(EncodedPacket {
                    data: std::slice::from_raw_parts(p.data, p.size as usize).to_vec(),
                    pts_us: p.pts,
                    key: p.flags & ff::AV_PKT_FLAG_KEY as c_int != 0,
                });
                ff::av_packet_unref(self.pkt);
            }
        }
    }

    /// Wraps the DMA-BUF in an `AV_PIX_FMT_DRM_PRIME` frame.
    unsafe fn drm_frame(&self, buf: &DmaBufDesc, pts_us: i64) -> Result<*mut ff::AVFrame> {
        unsafe {
            let mut desc: Box<ff::AVDRMFrameDescriptor> = Box::new(std::mem::zeroed());
            desc.nb_objects = 1;
            desc.objects[0].fd = buf.fd.as_raw_fd();
            desc.objects[0].size = buf.size;
            desc.objects[0].format_modifier = buf.modifier;
            desc.nb_layers = 1;
            let layer = &mut desc.layers[0];
            layer.format = buf.drm_format;
            layer.nb_planes = buf.plane_count as c_int;
            for (i, &(offset, pitch)) in buf.planes.iter().take(buf.plane_count).enumerate() {
                layer.planes[i].object_index = 0;
                layer.planes[i].offset = offset as isize;
                layer.planes[i].pitch = pitch as isize;
            }

            let frame = ff::av_frame_alloc();
            if frame.is_null() {
                bail!("av_frame_alloc failed");
            }
            let raw = Box::into_raw(desc);
            (*frame).buf[0] = ff::av_buffer_create(
                raw as *mut u8,
                std::mem::size_of::<ff::AVDRMFrameDescriptor>(),
                Some(free_descriptor),
                ptr::null_mut(),
                0,
            );
            if (*frame).buf[0].is_null() {
                drop(Box::from_raw(raw));
                let mut frame = frame;
                ff::av_frame_free(&mut frame);
                bail!("av_buffer_create failed");
            }
            (*frame).data[0] = raw as *mut u8;
            (*frame).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
            (*frame).width = buf.width as c_int;
            (*frame).height = buf.height as c_int;
            (*frame).hw_frames_ctx = ff::av_buffer_ref(self.drm_frames);
            (*frame).pts = pts_us;
            Ok(frame)
        }
    }

    /// Flushes the encoder (end of stream).
    pub fn finish(&mut self) -> Result<Vec<EncodedPacket>> {
        let mut out = Vec::new();
        // SAFETY: NULL frame = flush, then drain.
        unsafe {
            check(
                ff::avcodec_send_frame(self.enc, ptr::null()),
                "flush encoder",
            )?;
            self.drain(&mut out)?;
        }
        Ok(out)
    }
}

unsafe extern "C" fn free_descriptor(_opaque: *mut c_void, data: *mut u8) {
    // SAFETY: `data` is the Box we leaked in `drm_frame`.
    drop(unsafe { Box::from_raw(data as *mut ff::AVDRMFrameDescriptor) });
}

impl Drop for VaapiEncoder {
    fn drop(&mut self) {
        // SAFETY: each free function accepts NULL / already-freed-as-NULL.
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.filtered);
            ff::avcodec_free_context(&mut self.enc);
            ff::avfilter_graph_free(&mut self.graph);
            ff::av_buffer_unref(&mut self.drm_frames);
            ff::av_buffer_unref(&mut self.drm_device);
        }
    }
}
