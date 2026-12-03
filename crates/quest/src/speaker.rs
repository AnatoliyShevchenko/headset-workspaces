//! Desktop sound in the headset (TZ M6): packets go into a small jitter
//! buffer, an AAudio output stream (48 kHz stereo s16) plays from it.
//!
//! The buffer aims at `TARGET` of audio: after running dry it waits until
//! that much is there again (no stutter of tiny bits); if it grows beyond
//! `MAX` (the desktop's clock runs a bit faster, or a burst after a Wi-Fi
//! stall) it drops back to `TARGET`, so the delay never builds up.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use headset_workspaces_protocol::{AudioCodec, AudioPacket};
use ndk::audio::{
    AudioCallbackResult, AudioContentType, AudioDirection, AudioFormat, AudioPerformanceMode,
    AudioSharingMode, AudioStream, AudioStreamBuilder, AudioUsage,
};

/// Samples (not frames) per millisecond: 48 kHz stereo.
const PER_MS: usize = 96;
const TARGET: usize = 40 * PER_MS;
const MAX: usize = 120 * PER_MS;
/// Lost chunks up to this many samples are filled with silence.
const MAX_FILL: usize = 30 * PER_MS;

type Res<T> = Result<T, String>;

#[derive(Default)]
pub struct Jitter {
    samples: VecDeque<i16>,
    next_seq: Option<u32>,
    /// Ran dry: wait for `TARGET` before playing again.
    priming: bool,
    pub underruns: u64,
    pub dropped: u64,
}

impl Jitter {
    pub fn push(&mut self, p: &AudioPacket) {
        if p.codec != AudioCodec::Pcm16Stereo48k {
            return;
        }
        let chunk = p.data.len() / 2;
        if let Some(next) = self.next_seq {
            let gap = p.seq.wrapping_sub(next);
            if gap > u32::MAX / 2 {
                if next.wrapping_sub(p.seq) <= 100 {
                    return; // late or duplicate
                }
                // far behind: the server started a new stream
            } else {
                let fill = (gap as usize * chunk).min(MAX_FILL);
                self.samples.extend(std::iter::repeat_n(0, fill));
            }
        }
        self.next_seq = Some(p.seq.wrapping_add(1));
        self.samples.extend(
            p.data
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]])),
        );
        if self.samples.len() > MAX {
            let extra = self.samples.len() - TARGET;
            self.samples.drain(..extra);
            self.dropped += 1;
        }
    }

    /// Fills `out`, with silence where there's nothing to play.
    fn pull(&mut self, out: &mut [i16]) {
        if self.priming && self.samples.len() >= TARGET {
            self.priming = false;
        }
        let mut n = 0;
        if !self.priming {
            n = out.len().min(self.samples.len());
            for (o, s) in out[..n].iter_mut().zip(self.samples.drain(..n)) {
                *o = s;
            }
            if n < out.len() {
                self.priming = true;
                self.underruns += 1;
            }
        }
        out[n..].fill(0);
    }

    /// After a reconnect the sequence starts over.
    pub fn reset(&mut self) {
        self.samples.clear();
        self.next_seq = None;
        self.priming = true;
    }
}

pub struct Speaker {
    stream: AudioStream,
}

impl Speaker {
    pub fn start(jitter: Arc<Mutex<Jitter>>) -> Res<Self> {
        jitter.lock().unwrap_or_else(|e| e.into_inner()).reset();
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
                jitter.lock().unwrap_or_else(|e| e.into_inner()).pull(out);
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
        Ok(Self { stream })
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = self.stream.request_stop();
        log::info!("sound off");
    }
}
