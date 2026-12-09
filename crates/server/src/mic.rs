//! The headset microphone as a desktop microphone (TZ M7): a PipeWire
//! source fed through a FIFO (`module-pipe-source` of pipewire-pulse),
//! the default source while it exists. Created when the client turns the
//! microphone on, removed when it turns it off or goes away.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::{AudioCodec, AudioPacket};

/// PipeWire node name; also how leftovers of a killed server are found.
pub const SOURCE_NAME: &str = "headset_workspaces_mic";
/// Bytes per 10 ms of s16 mono 48 kHz.
const CHUNK_BYTES: usize = 960;
/// Pipe capacity: what may queue up before we drop (≈ 85 ms). Keeps the
/// delay from growing when the headset's clock runs a bit fast.
const PIPE_BYTES: usize = 8192;
/// Fill at most this many lost chunks with silence (keeps timing).
const MAX_FILL: u32 = 5;

pub struct VirtualMic {
    module: u32,
    fifo: PathBuf,
    pipe: std::fs::File,
    /// Default source before ours, to give it back.
    previous_default: Option<String>,
    next_seq: Option<u32>,
    dropped: u64,
    decoder: opus::Decoder,
}

pub(crate) fn pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .context("run pactl")?;
    if !out.status.success() {
        bail!(
            "pactl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

impl VirtualMic {
    pub fn create() -> Result<Self> {
        let fifo = make_fifo("mic")?;

        let previous_default = pactl(&["get-default-source"])
            .ok()
            .filter(|s| !s.is_empty() && s != SOURCE_NAME);
        let module: u32 = pactl(&[
            "load-module",
            "module-pipe-source",
            &format!("source_name={SOURCE_NAME}"),
            &format!("file={}", fifo.display()),
            "format=s16le",
            "rate=48000",
            "channels=1",
            // the whole value quoted, or pipewire-pulse splits it at spaces
            "source_properties=\"device.description='Headset Workspaces Mic'\"",
        ])?
        .parse()
        .context("module index from pactl")?;
        // Read+write: never blocks on open and never fails for want of a
        // reader; non-blocking writes, so a stalled reader means drops.
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&fifo);
        let pipe = match pipe {
            Ok(p) => p,
            Err(e) => {
                let _ = pactl(&["unload-module", &module.to_string()]);
                let _ = std::fs::remove_file(&fifo);
                return Err(e).context("open the mic FIFO");
            }
        };
        let _ = rustix::pipe::fcntl_setpipe_size(&pipe, PIPE_BYTES);
        if let Err(e) = pactl(&["set-default-source", SOURCE_NAME]) {
            tracing::warn!("making the headset mic the default: {e:#}");
        }
        if let Some(prev) = &previous_default {
            crate::cleanup::track_audio_default("source", SOURCE_NAME, prev.clone());
        }
        tracing::info!("headset microphone on ({SOURCE_NAME}, module {module})");
        Ok(Self {
            module,
            fifo,
            pipe,
            previous_default,
            next_seq: None,
            dropped: 0,
            decoder: opus::Decoder::new(48_000, opus::Channels::Mono)?,
        })
    }

    pub fn push(&mut self, p: &AudioPacket) {
        if p.codec != AudioCodec::Opus {
            tracing::debug!("mic: unsupported codec {:?}", p.codec);
            return;
        }
        if let Some(next) = self.next_seq {
            let gap = p.seq.wrapping_sub(next);
            if gap > u32::MAX / 2 {
                return; // late duplicate / reordered: already past it
            }
            // Lost packets: Opus conceals them (better than silence).
            for _ in 0..gap.min(MAX_FILL) {
                self.decode(&[]);
            }
        }
        self.next_seq = Some(p.seq.wrapping_add(1));
        self.decode(&p.data);
    }

    /// One packet (empty: conceal a lost one) → PCM into the pipe.
    fn decode(&mut self, packet: &[u8]) {
        let mut pcm = [0i16; CHUNK_BYTES / 2];
        let n = match self.decoder.decode(packet, &mut pcm, false) {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!("mic: opus: {e}");
                return;
            }
        };
        let bytes: Vec<u8> = pcm[..n].iter().flat_map(|s| s.to_le_bytes()).collect();
        self.write(&bytes);
    }

    fn write(&mut self, data: &[u8]) {
        match self.pipe.write(data) {
            Ok(n) if n == data.len() => {}
            Ok(_) | Err(_) => {
                self.dropped += 1;
                if self.dropped.is_power_of_two() {
                    tracing::debug!("mic: {} chunk(s) dropped (pipe full)", self.dropped);
                }
            }
        }
    }
}

impl Drop for VirtualMic {
    fn drop(&mut self) {
        crate::cleanup::untrack_audio_default(SOURCE_NAME);
        // Default back first, while ours still exists to compare with.
        if let Some(prev) = &self.previous_default
            && pactl(&["get-default-source"]).is_ok_and(|d| d == SOURCE_NAME)
            && let Err(e) = pactl(&["set-default-source", prev])
        {
            tracing::warn!("restoring default source {prev}: {e:#}");
        }
        match pactl(&["unload-module", &self.module.to_string()]) {
            Ok(_) => tracing::info!("headset microphone off"),
            Err(e) => tracing::warn!("removing the headset mic: {e:#}"),
        }
        let _ = std::fs::remove_file(&self.fifo);
    }
}

/// Removes the headset microphone and sound output a killed server left
/// behind (their PipeWire names start with `headset_workspaces_`).
pub fn remove_leftovers() {
    let Ok(list) = pactl(&["list", "short", "modules"]) else {
        return;
    };
    for line in list.lines().filter(|l| l.contains("headset_workspaces_")) {
        if let Some(id) = line.split_whitespace().next() {
            tracing::info!("removing a leftover headset mic / output (module {id})");
            let _ = pactl(&["unload-module", id]);
        }
    }
}

/// A FIFO in `$XDG_RUNTIME_DIR/headset-workspaces/` (replaced if present).
pub(crate) fn make_fifo(name: &str) -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("XDG_RUNTIME_DIR is not set")?
        .join("headset-workspaces");
    std::fs::create_dir_all(&dir)?;
    let fifo = dir.join(format!("{name}-{}", std::process::id()));
    let _ = std::fs::remove_file(&fifo);
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .with_context(|| format!("mkfifo {}", fifo.display()))?;
    Ok(fifo)
}
