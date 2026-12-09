//! Desktop sound in the headset (TZ M6): packets go into a small jitter
//! buffer, an AAudio output stream (48 kHz stereo s16) plays from it.
//!
//! The callback reads a lock-free ring (`rtrb`): nothing on the real-time
//! audio thread waits for the network thread.
//!
//! The buffer aims at `TARGET` of audio: after running dry it waits until
//! that much is there again (no stutter of tiny bits); if it grows beyond
//! `MAX` (the desktop's clock runs a bit faster, or a burst after a Wi-Fi
//! stall) it drops back to `TARGET`, so the delay never builds up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use headset_workspaces_protocol::{AudioCodec, AudioPacket};
use ndk::audio::{
    AudioCallbackResult, AudioContentType, AudioDirection, AudioFormat, AudioPerformanceMode,
    AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage,
};
use rtrb::{Consumer, Producer, RingBuffer};

/// Samples (not frames) per millisecond: 48 kHz stereo.
const PER_MS: usize = 96;
const TARGET: usize = 40 * PER_MS;
const MAX: usize = 120 * PER_MS;
/// Lost chunks up to this many samples are filled with silence.
const MAX_FILL: usize = 30 * PER_MS;
/// Ring capacity: room for a burst well beyond `MAX`.
const CAPACITY: usize = 4 * MAX;

type Res<T> = Result<T, String>;

/// The network side of the buffer: packets in. The audio callback reads
/// the other end of a lock-free ring (no locks on the real-time thread);
/// this mutex is only shared with the main thread starting the speaker.
#[derive(Default)]
pub struct Jitter {
    /// Write end of the current speaker's ring (none while silent).
    producer: Option<Producer<i16>>,
    next_seq: Option<u32>,
    /// Tells the callback to drop what it has (new stream).
    flush: Arc<AtomicBool>,
    pub dropped: u64,
    /// Opus, stereo 48 kHz (made on first packet).
    decoder: Option<opus::Decoder>,
}

impl Jitter {
    pub fn push(&mut self, p: &AudioPacket) {
        if p.codec != AudioCodec::Opus || self.producer.is_none() {
            return;
        }
        let mut lost = 0;
        if let Some(next) = self.next_seq {
            let gap = p.seq.wrapping_sub(next);
            if gap > u32::MAX / 2 {
                if next.wrapping_sub(p.seq) <= 100 {
                    return; // late or duplicate
                }
                // far behind: the server started a new stream
                self.decoder = None;
            } else {
                lost = gap;
            }
        }
        self.next_seq = Some(p.seq.wrapping_add(1));
        if self.decoder.is_none() {
            match opus::Decoder::new(48_000, opus::Channels::Stereo) {
                Ok(d) => self.decoder = Some(d),
                Err(e) => return log::warn!("sound: opus decoder: {e}"),
            }
        }
        // Lost packets (10 ms each): Opus conceals them, up to MAX_FILL.
        let conceal = (lost as usize).min(MAX_FILL / (10 * PER_MS));
        for _ in 0..conceal {
            self.decode(&[]);
        }
        self.decode(&p.data);
    }

    /// One packet (empty: conceal a lost one) into the ring.
    fn decode(&mut self, packet: &[u8]) {
        let (Some(decoder), Some(producer)) = (self.decoder.as_mut(), self.producer.as_mut())
        else {
            return;
        };
        let mut pcm = [0i16; 2 * 2880]; // up to 60 ms stereo
        let frames = match decoder.decode(packet, &mut pcm, false) {
            Ok(n) => n,
            Err(e) => return log::debug!("sound: opus: {e}"),
        };
        for &s in &pcm[..frames * 2] {
            if producer.push(s).is_err() {
                self.dropped += 1; // ring full: the callback catches up
                break;
            }
        }
    }

    /// After a reconnect the sequence starts over and old audio is stale.
    pub fn reset(&mut self) {
        self.next_seq = None;
        self.decoder = None;
        self.flush.store(true, Ordering::Release);
    }
}

/// The audio callback's side.
struct Playback {
    consumer: Consumer<i16>,
    flush: Arc<AtomicBool>,
    /// Ran dry: wait for `TARGET` before playing again (no stutter).
    priming: bool,
}

impl Playback {
    /// Fills `out`, with silence where there's nothing to play.
    fn pull(&mut self, out: &mut [i16]) {
        if self.flush.swap(false, Ordering::Acquire) {
            self.skip(self.consumer.slots());
            self.priming = true;
        }
        let available = self.consumer.slots();
        // Too much queued (desktop clock a bit fast, burst after a stall):
        // drop back to the target so the delay doesn't build up.
        if available > MAX {
            self.skip(available - TARGET);
        }
        if self.priming && self.consumer.slots() >= TARGET {
            self.priming = false;
        }
        let mut n = 0;
        if !self.priming {
            n = out.len().min(self.consumer.slots());
            if let Ok(chunk) = self.consumer.read_chunk(n) {
                let (a, b) = chunk.as_slices();
                out[..a.len()].copy_from_slice(a);
                out[a.len()..n].copy_from_slice(b);
                chunk.commit_all();
            }
            if n < out.len() {
                self.priming = true;
            }
        }
        out[n..].fill(0);
    }

    fn skip(&mut self, n: usize) {
        if let Ok(chunk) = self.consumer.read_chunk(n) {
            chunk.commit_all();
        }
    }
}

pub struct Speaker {
    stream: AudioStream,
    jitter: Arc<Mutex<Jitter>>,
}

impl Speaker {
    pub fn start(jitter: Arc<Mutex<Jitter>>) -> Res<Self> {
        let (producer, consumer) = RingBuffer::new(CAPACITY);
        let flush = {
            let mut j = jitter.lock().unwrap_or_else(|e| e.into_inner());
            j.producer = Some(producer);
            j.next_seq = None;
            j.flush.clone()
        };
        let mut playback = Playback {
            consumer,
            flush,
            priming: true,
        };
        let stream = AudioStreamBuilder::new()
            .map_err(|e| format!("AAudio builder: {e:?}"))?
            .direction(AudioDirection::Output)
            .sample_rate(48_000)
            .channel_count(2)
            .format(AudioFormat::PCM_I16)
            .performance_mode(AudioPerformanceMode::LowLatency)
            .sharing_mode(AudioSharingMode::Shared)
            .usage(AudioUsage::Media)
            .content_type(AudioContentType::Music)
            .data_callback(Box::new(move |_, data, frames| {
                // SAFETY: AAudio wants `frames` stereo i16 frames here.
                let out = unsafe {
                    std::slice::from_raw_parts_mut(data as *mut i16, frames as usize * 2)
                };
                playback.pull(out);
                AudioCallbackResult::Continue
            }))
            .error_callback(Box::new(|_, e| log::warn!("speaker stream error: {e:?}")))
            .open_stream()
            .map_err(|e| format!("open speaker stream: {e:?}"))?;
        stream
            .request_start()
            .map_err(|e| format!("start speaker stream: {e:?}"))?;
        log::info!(
            "sound on: {} Hz, {} ch, burst {} frames",
            stream.sample_rate(),
            stream.channel_count(),
            stream.frames_per_burst()
        );
        Ok(Self { stream, jitter })
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = self.stream.request_stop();
        self.jitter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .producer = None;
        log::info!("sound off");
    }
}
