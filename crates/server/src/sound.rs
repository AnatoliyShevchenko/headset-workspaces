//! Desktop sound in the headset (TZ M6): a PipeWire sink fed into a FIFO
//! (`module-pipe-sink` of pipewire-pulse), the default sink while it
//! exists; a thread reads the FIFO and sends 5 ms stereo chunks as
//! datagrams. Created when the client turns sound on, removed when it turns
//! it off or goes away (sound goes back to the previous default).

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use headset_workspaces_protocol::{AudioCodec, AudioPacket, Media};
use std::os::unix::fs::OpenOptionsExt;

use headset_workspaces_transport::MediaChannel;

use crate::mic::{make_fifo, pactl};

pub const SINK_NAME: &str = "headset_workspaces_out";
/// 10 ms of s16 stereo at 48 kHz: one Opus packet.
const CHUNK_BYTES: usize = 1920;
/// Desktop sound (music too): stereo, near-transparent.
const OPUS_BITRATE: i32 = 128_000;
/// What PipeWire may write ahead of us (≈ 21 ms): keeps its side short.
const PIPE_BYTES: usize = 4096;

pub struct VirtualOutput {
    module: u32,
    fifo: PathBuf,
    previous_default: Option<String>,
    stop: Arc<AtomicBool>,
    /// Our own write end, to wake the reader up when stopping.
    waker: std::fs::File,
    reader: Option<JoinHandle<()>>,
}

impl VirtualOutput {
    pub fn create(media: MediaChannel) -> Result<Self> {
        let fifo = make_fifo("out")?;
        // Opened read+write before the module: never blocks, never sees EOF.
        let pipe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .context("open the sound FIFO")?;
        let _ = rustix::pipe::fcntl_setpipe_size(&pipe, PIPE_BYTES);
        // Own non-blocking handle: if the reader is gone and PipeWire has
        // filled the pipe, the wake-up write must not hang the teardown.
        let waker = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&fifo)
            .context("open the sound FIFO")?;
        let previous_default = pactl(&["get-default-sink"])
            .ok()
            .filter(|s| !s.is_empty() && s != SINK_NAME);
        let module: u32 = pactl(&[
            "load-module",
            "module-pipe-sink",
            &format!("sink_name={SINK_NAME}"),
            &format!("file={}", fifo.display()),
            "format=s16le",
            "rate=48000",
            "channels=2",
            // the whole value quoted, or pipewire-pulse splits it at spaces
            "sink_properties=\"device.description='Headset Workspaces'\"",
        ])?
        .parse()
        .context("module index from pactl")?;
        if let Err(e) = pactl(&["set-default-sink", SINK_NAME]) {
            tracing::warn!("making the headset the default output: {e:#}");
        }
        if let Some(prev) = &previous_default {
            crate::cleanup::track_audio_default("sink", SINK_NAME, prev.clone());
        }
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("sound".into())
                .spawn(move || read_loop(pipe, &media, &stop))?
        };
        tracing::info!("sound to the headset on ({SINK_NAME}, module {module})");
        Ok(Self {
            module,
            fifo,
            previous_default,
            stop,
            waker,
            reader: Some(reader),
        })
    }
}

fn read_loop(mut pipe: std::fs::File, media: &MediaChannel, stop: &AtomicBool) {
    let start = std::time::Instant::now();
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut seq = 0u32;
    // Low delay (CELT only): no extra lookahead for speech modes.
    let encoder = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay)
        .and_then(|mut e| e.set_bitrate(opus::Bitrate::Bits(OPUS_BITRATE)).map(|()| e));
    let mut encoder = match encoder {
        Ok(e) => e,
        Err(e) => return tracing::warn!("sound: opus encoder: {e}"),
    };
    let mut packet = [0u8; 1500];
    while !stop.load(Ordering::SeqCst) {
        if pipe.read_exact(&mut buf).is_err() || stop.load(Ordering::SeqCst) {
            break;
        }
        let pcm: Vec<i16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let n = match encoder.encode(&pcm, &mut packet) {
            Ok(n) => n,
            Err(e) => {
                tracing::debug!("sound: opus: {e}");
                continue;
            }
        };
        let packet = AudioPacket {
            seq,
            timestamp: start.elapsed().as_micros() as u64,
            codec: AudioCodec::Opus,
            data: packet[..n].to_vec(),
        };
        seq = seq.wrapping_add(1);
        if media.send(&Media::Audio(packet)).is_err() {
            break; // connection gone
        }
    }
}

impl Drop for VirtualOutput {
    fn drop(&mut self) {
        crate::cleanup::untrack_audio_default(SINK_NAME);
        if let Some(prev) = &self.previous_default
            && pactl(&["get-default-sink"]).is_ok_and(|d| d == SINK_NAME)
            && let Err(e) = pactl(&["set-default-sink", prev])
        {
            tracing::warn!("restoring default output {prev}: {e:#}");
        }
        match pactl(&["unload-module", &self.module.to_string()]) {
            Ok(_) => tracing::info!("sound to the headset off"),
            Err(e) => tracing::warn!("removing the headset output: {e:#}"),
        }
        // The reader may sit in read(): feed it one chunk so it sees `stop`.
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.waker.write_all(&[0u8; CHUNK_BYTES]);
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        let _ = std::fs::remove_file(&self.fifo);
    }
}
