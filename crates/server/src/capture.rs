//! Output capture via `ext-image-copy-capture-v1` (TZ §4.5).
//!
//! Compositor-independent. Frames land in DMA-BUFs allocated with GBM on the
//! device the compositor asks for (zero-copy to the encoder), or in SHM for
//! debugging. The cursor is not painted into frames (TZ §4.6).

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{
    self, ExtImageCopyCaptureFrameV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{
    self, ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{
    self, ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1;

const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    DmaBuf,
    Shm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Buffer requirements announced by the session (`done` event).
#[derive(Debug, Default, Clone)]
pub struct Constraints {
    pub width: u32,
    pub height: u32,
    pub shm_formats: Vec<wl_shm::Format>,
    pub dmabuf_device: Option<u64>,
    /// DRM fourcc → allowed modifiers.
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
}

#[derive(Debug, Clone)]
pub struct FrameInfo {
    pub damage: Vec<Rect>,
    /// Compositor's presentation time, CLOCK_MONOTONIC.
    pub presented: Option<Duration>,
    /// CLOCK_MONOTONIC when we received `ready`.
    pub ready: Duration,
}

pub struct Capturer {
    queue: EventQueue<State>,
    state: State,
    session: ExtImageCopyCaptureSessionV1,
    /// Two buffers: the compositor fills one while the encoder reads the
    /// other, so capture and encode overlap instead of adding up.
    buffers: Vec<Buffer>,
    /// Buffer holding the last completed frame.
    current: usize,
    /// Capture in flight: frame object and its buffer.
    pending: Option<(ExtImageCopyCaptureFrameV1, usize)>,
}

/// Capture buffers per session.
const BUFFERS: usize = 2;

/// The capture DMA-BUF as an encoder needs to import it.
#[derive(Debug, Clone, Copy)]
pub struct DmaBufDesc<'a> {
    /// One fd for the whole buffer object; all planes live in it.
    pub fd: BorrowedFd<'a>,
    pub size: usize,
    pub drm_format: u32,
    pub modifier: u64,
    pub width: u32,
    pub height: u32,
    /// (offset, pitch) per plane (AMD DCC adds a metadata plane).
    pub planes: [(u32, u32); 4],
    pub plane_count: usize,
}

enum Buffer {
    DmaBuf {
        bo: gbm::BufferObject<()>,
        _device: gbm::Device<std::fs::File>,
        wl: WlBuffer,
        device_path: PathBuf,
        fd: OwnedFd,
        size: usize,
    },
    Shm {
        map: Mmap,
        stride: u32,
        wl: WlBuffer,
    },
}

impl Buffer {
    fn wl(&self) -> &WlBuffer {
        match self {
            Buffer::DmaBuf { wl, .. } | Buffer::Shm { wl, .. } => wl,
        }
    }
}

impl Drop for Capturer {
    /// A capture may still be in flight (`begin` without `finish`): cancel
    /// it and let the compositor see that before the buffers are freed.
    fn drop(&mut self) {
        if let Some((frame, _)) = self.pending.take() {
            frame.destroy();
            let _ = self.queue.roundtrip(&mut self.state);
        }
    }
}

impl Capturer {
    /// Opens a capture session for the output named `output` (e.g. `DP-1`).
    pub fn new(output: &str, kind: BufferKind) -> Result<Self> {
        let conn = Connection::connect_to_env().context("connect to Wayland")?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let qh = queue.handle();

        let mut state = State::default();
        // wl_output v4 has the `name` event.
        for g in globals.contents().clone_list() {
            if g.interface == "wl_output" && g.version >= 4 {
                let idx = state.outputs.len();
                let o: WlOutput = globals.registry().bind(g.name, 4, &qh, idx);
                state.outputs.push((o, None));
            }
        }
        let src_mgr: ExtOutputImageCaptureSourceManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .context("compositor lacks ext_output_image_capture_source_manager_v1")?;
        let copy_mgr: ExtImageCopyCaptureManagerV1 = globals
            .bind(&qh, 1..=1, ())
            .context("compositor lacks ext_image_copy_capture_manager_v1")?;
        let shm: WlShm = globals.bind(&qh, 1..=1, ())?;
        let dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 3..=4, ()).ok();
        queue.roundtrip(&mut state)?;

        let wl_output = state
            .outputs
            .iter()
            .find(|(_, n)| n.as_deref() == Some(output))
            .map(|(o, _)| o.clone())
            .with_context(|| {
                let names: Vec<_> = state
                    .outputs
                    .iter()
                    .filter_map(|(_, n)| n.clone())
                    .collect();
                format!("no output {output}; have {names:?}")
            })?;

        let source: ExtImageCaptureSourceV1 = src_mgr.create_source(&wl_output, &qh, ());
        let session = copy_mgr.create_session(
            &source,
            ext_image_copy_capture_manager_v1::Options::empty(),
            &qh,
            (),
        );
        while !state.session_done {
            if state.stopped {
                bail!("capture session stopped before it started");
            }
            queue.blocking_dispatch(&mut state)?;
        }

        let c = state.constraints.clone();
        let mut buffers = Vec::with_capacity(BUFFERS);
        for _ in 0..BUFFERS {
            buffers.push(match kind {
                BufferKind::DmaBuf => {
                    let dmabuf = dmabuf
                        .as_ref()
                        .context("compositor lacks zwp_linux_dmabuf_v1")?;
                    alloc_dmabuf(&c, dmabuf, &qh)?
                }
                BufferKind::Shm => alloc_shm(&c, &shm, &qh)?,
            });
        }
        queue.roundtrip(&mut state)?;

        Ok(Self {
            queue,
            state,
            session,
            buffers,
            current: 0,
            pending: None,
        })
    }

    pub fn constraints(&self) -> &Constraints {
        &self.state.constraints
    }

    /// Render node the DMA-BUF was allocated on (`None` for SHM).
    pub fn device_path(&self) -> Option<&Path> {
        match &self.buffers[0] {
            Buffer::DmaBuf { device_path, .. } => Some(device_path),
            Buffer::Shm { .. } => None,
        }
    }

    /// The last completed frame's buffer (`None` for SHM). Stays valid
    /// while the next capture (`begin`) fills the other buffer.
    pub fn dmabuf(&self) -> Option<DmaBufDesc<'_>> {
        let Buffer::DmaBuf { bo, fd, size, .. } = &self.buffers[self.current] else {
            return None;
        };
        let plane_count = bo.plane_count() as usize;
        let mut planes = [(0, 0); 4];
        for (i, p) in planes.iter_mut().enumerate().take(plane_count) {
            *p = (bo.offset(i as i32), bo.stride_for_plane(i as i32));
        }
        Some(DmaBufDesc {
            fd: fd.as_fd(),
            size: *size,
            drm_format: bo.format() as u32,
            modifier: u64::from(bo.modifier()),
            width: bo.width(),
            height: bo.height(),
            planes,
            plane_count,
        })
    }

    pub fn describe_buffer(&self) -> String {
        match &self.buffers[0] {
            Buffer::DmaBuf {
                bo, device_path, ..
            } => format!(
                "dmabuf {}x{} {:?} modifier {:#x} planes {} on {}",
                bo.width(),
                bo.height(),
                bo.format(),
                u64::from(bo.modifier()),
                bo.plane_count(),
                device_path.display()
            ),
            Buffer::Shm { stride, .. } => format!("shm XRGB8888 stride {stride}"),
        }
    }

    /// Starts capturing the next frame into the free buffer (no-op if a
    /// capture is already in flight). Returns immediately.
    pub fn begin(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let idx = (self.current + 1) % self.buffers.len();
        let qh = self.queue.handle();
        let frame = self.session.create_frame(&qh, ());
        frame.attach_buffer(self.buffers[idx].wl());
        // Always the whole buffer: with two buffers alternating, each one
        // misses the other's changes, so partial damage could leave stale
        // regions. Copying the full frame on the GPU is cheap.
        let c = &self.state.constraints;
        frame.damage_buffer(0, 0, c.width as i32, c.height as i32);
        self.state.frame = FrameState::default();
        frame.capture();
        let _ = self.queue.flush();
        self.pending = Some((frame, idx));
    }

    /// Blocks until the in-flight capture (started by `begin`, or now) is
    /// done; its buffer becomes `current`. A static screen means this waits.
    pub fn finish(&mut self) -> Result<FrameInfo> {
        self.begin();
        let (frame, idx) = self.pending.take().expect("begin() sets pending");
        let result = loop {
            if self.state.frame.ready {
                break Ok(());
            }
            if let Some(reason) = self.state.frame.failed {
                break Err(anyhow::anyhow!("frame failed: {reason:?}"));
            }
            if let Err(e) = self.queue.blocking_dispatch(&mut self.state) {
                break Err(e.into());
            }
        };
        frame.destroy();
        result?;
        self.current = idx;
        let f = std::mem::take(&mut self.state.frame);
        Ok(FrameInfo {
            damage: f.damage,
            presented: f.presented,
            ready: monotonic_now(),
        })
    }

    /// `begin` + `finish`: one frame, no overlap (debug tools).
    pub fn capture(&mut self) -> Result<FrameInfo> {
        self.finish()
    }

    /// Writes the current buffer as a binary PPM (for eyeballing).
    pub fn dump_ppm(&self, path: &Path) -> Result<()> {
        let c = &self.state.constraints;
        let (w, h) = (c.width as usize, c.height as usize);
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        let mut push_rows = |data: &[u8], stride: usize| {
            for y in 0..h {
                for px in data[y * stride..y * stride + w * 4].as_chunks::<4>().0 {
                    out.extend_from_slice(&[px[2], px[1], px[0]]); // XRGB LE = B,G,R,X
                }
            }
        };
        match &self.buffers[self.current] {
            Buffer::Shm { map, stride, .. } => push_rows(map.as_slice(), *stride as usize),
            Buffer::DmaBuf { bo, .. } => {
                // gbm_bo_map detiles via a GPU blit on Mesa; fine for debugging.
                bo.map(0, 0, c.width, c.height, |m| {
                    push_rows(m.buffer(), m.stride() as usize)
                })?;
            }
        }
        std::fs::write(path, out).with_context(|| format!("write {}", path.display()))
    }
}

fn alloc_shm(c: &Constraints, shm: &WlShm, qh: &QueueHandle<State>) -> Result<Buffer> {
    if !c.shm_formats.contains(&wl_shm::Format::Xrgb8888) {
        bail!("XRGB8888 SHM not offered: {:?}", c.shm_formats);
    }
    let stride = c.width * 4;
    let size = (stride * c.height) as usize;
    let fd = rustix::fs::memfd_create("hw-capture", rustix::fs::MemfdFlags::CLOEXEC)?;
    rustix::fs::ftruncate(&fd, size as u64)?;
    let map = Mmap::new(&fd, size)?;
    let pool: WlShmPool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
    let wl = pool.create_buffer(
        0,
        c.width as i32,
        c.height as i32,
        stride as i32,
        wl_shm::Format::Xrgb8888,
        qh,
        (),
    );
    pool.destroy();
    Ok(Buffer::Shm { map, stride, wl })
}

fn alloc_dmabuf(
    c: &Constraints,
    dmabuf: &ZwpLinuxDmabufV1,
    qh: &QueueHandle<State>,
) -> Result<Buffer> {
    let dev = c
        .dmabuf_device
        .context("session announced no DMA-BUF device")?;
    let device_path = render_node_for(dev)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&device_path)
        .with_context(|| format!("open {}", device_path.display()))?;
    let device = gbm::Device::new(file)?;

    let (format, modifiers) = [DRM_FORMAT_XRGB8888, DRM_FORMAT_ARGB8888]
        .iter()
        .find_map(|f| c.dmabuf_formats.iter().find(|(ff, _)| ff == f))
        .or(c.dmabuf_formats.first())
        .context("session announced no DMA-BUF formats")?;
    let gbm_format = gbm::Format::try_from(*format)
        .map_err(|_| anyhow::anyhow!("unknown fourcc {format:#x}"))?;

    let bo = device
        .create_buffer_object_with_modifiers2::<()>(
            c.width,
            c.height,
            gbm_format,
            modifiers.iter().map(|&m| gbm::Modifier::from(m)),
            gbm::BufferObjectFlags::RENDERING,
        )
        .context("gbm allocation")?;

    let params: ZwpLinuxBufferParamsV1 = dmabuf.create_params(qh, ());
    let modifier = u64::from(bo.modifier());
    for plane in 0..bo.plane_count() as i32 {
        let fd: OwnedFd = bo.fd_for_plane(plane)?;
        params.add(
            fd.as_fd(),
            plane as u32,
            bo.offset(plane),
            bo.stride_for_plane(plane),
            (modifier >> 32) as u32,
            modifier as u32,
        );
    }
    let wl = params.create_immed(
        c.width as i32,
        c.height as i32,
        *format,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        (),
    );
    params.destroy();

    let fd = bo.fd()?;
    let size = rustix::fs::seek(&fd, rustix::fs::SeekFrom::End(0))? as usize;
    Ok(Buffer::DmaBuf {
        bo,
        _device: device,
        wl,
        device_path,
        fd,
        size,
    })
}

/// Maps a `dev_t` (primary or render node) to its render node path.
fn render_node_for(dev: u64) -> Result<PathBuf> {
    for entry in std::fs::read_dir("/dev/dri")? {
        let path = entry?.path();
        let Ok(st) = rustix::fs::stat(&path) else {
            continue;
        };
        if st.st_rdev != dev {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("renderD") {
            return Ok(path);
        }
        // Primary node: find its sibling render node in sysfs.
        let sys = PathBuf::from(format!("/sys/class/drm/{name}/device/drm"));
        for e in std::fs::read_dir(&sys).with_context(|| format!("read {}", sys.display()))? {
            let n = e?.file_name().to_string_lossy().into_owned();
            if n.starts_with("renderD") {
                return Ok(PathBuf::from("/dev/dri").join(n));
            }
        }
        bail!("no render node for {}", path.display());
    }
    bail!("no DRM device with dev_t {dev:#x}")
}

pub fn monotonic_now() -> Duration {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

struct Mmap {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

impl Mmap {
    fn new(fd: &OwnedFd, len: usize) -> Result<Self> {
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        // SAFETY: fresh shared mapping of a memfd we own, sized by ftruncate.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                fd,
                0,
            )?
        };
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: valid for `len` bytes while `self` lives.
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

impl Drop for Mmap {
    fn drop(&mut self) {
        // SAFETY: unmapping exactly what `new` mapped.
        let _ = unsafe { rustix::mm::munmap(self.ptr, self.len) };
    }
}

#[derive(Default)]
struct State {
    outputs: Vec<(WlOutput, Option<String>)>,
    constraints: Constraints,
    session_done: bool,
    stopped: bool,
    frame: FrameState,
}

#[derive(Default)]
struct FrameState {
    damage: Vec<Rect>,
    presented: Option<Duration>,
    ready: bool,
    failed: Option<WEnum<ext_image_copy_capture_frame_v1::FailureReason>>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event {
            state.outputs[*idx].1 = Some(name);
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let c = &mut state.constraints;
        match event {
            Event::BufferSize { width, height } => (c.width, c.height) = (width, height),
            Event::ShmFormat {
                format: WEnum::Value(f),
            } => c.shm_formats.push(f),
            Event::DmabufDevice { device } => {
                c.dmabuf_device = device.try_into().ok().map(u64::from_ne_bytes);
            }
            Event::DmabufFormat { format, modifiers } => {
                let mods = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| u64::from_ne_bytes(*b))
                    .collect();
                c.dmabuf_formats.push((format, mods));
            }
            Event::Done => state.session_done = true,
            Event::Stopped => state.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let f = &mut state.frame;
        match event {
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push(Rect {
                x,
                y,
                width,
                height,
            }),
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = ((tv_sec_hi as u64) << 32) | tv_sec_lo as u64;
                f.presented = Some(Duration::new(secs, tv_nsec));
            }
            Event::Ready => f.ready = true,
            Event::Failed { reason } => f.failed = Some(reason),
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
