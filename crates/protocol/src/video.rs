//! Splitting encoded frames into datagrams and putting them back together
//! (TZ §5.2). FEC comes in M5; for now a frame with a missing packet is lost.

use std::collections::BTreeMap;

use crate::{Media, MonitorId, Timestamp, VideoPacket};

/// HEVC access unit delimiter NAL (type 35). Written after each frame when
/// streaming raw Annex B through a pipe: a parser only knows a frame ended
/// when the next start code arrives.
pub const HEVC_AUD: &[u8] = &[0, 0, 0, 1, 0x46, 0x01, 0x50];

/// Upper bound of `Media::Video` overhead besides the payload (postcard
/// varints; checked by a test).
pub const VIDEO_HEADER_MAX: usize = 32;

/// True if the Annex B access unit contains an HEVC IDR slice (NAL 19/20).
/// The encoder's own key flag isn't trusted (it may sit on a header-only
/// packet); the bitstream is.
pub fn hevc_is_idr(annex_b: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 && annex_b[i + 2] == 1 {
            let nal_type = (annex_b[i + 3] >> 1) & 0x3f;
            if nal_type == 19 || nal_type == 20 {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Splits one encoded frame into `Media::Video` messages whose serialized
/// size fits `max_datagram`.
pub fn packetize(
    monitor_id: MonitorId,
    frame_id: u32,
    timestamp: Timestamp,
    key: bool,
    data: &[u8],
    max_datagram: usize,
) -> Vec<Media> {
    let chunk = max_datagram.saturating_sub(VIDEO_HEADER_MAX).max(1);
    let chunks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(chunk).collect()
    };
    let data_count = chunks.len() as u16;
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, payload)| {
            Media::Video(VideoPacket {
                monitor_id,
                frame_id,
                packet_idx: i as u16,
                data_count,
                fec_count: 0,
                key,
                timestamp,
                payload: payload.to_vec(),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub frame_id: u32,
    pub timestamp: Timestamp,
    pub key: bool,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reassembled {
    /// Complete frame, in order and decodable.
    Frame(Frame),
    /// Frames were lost; the decoder needs an IDR before anything else is
    /// usable. Ask the server (`RecoveryRequest`); later P-frames are
    /// dropped until a key frame arrives.
    NeedKeyFrame { lost_frames: u32 },
}

struct Partial {
    timestamp: Timestamp,
    key: bool,
    parts: Vec<Option<Vec<u8>>>,
    received: u16,
}

/// Per-monitor reassembly. Frames are delivered strictly in order; a gap
/// (a frame that can't be completed because a newer one finished) means
/// loss → resync on the next key frame.
pub struct Reassembler {
    partial: BTreeMap<u32, Partial>,
    /// Last frame handed out (or skipped).
    last_delivered: Option<u32>,
    waiting_for_key: bool,
}

impl Default for Reassembler {
    fn default() -> Self {
        // Until the first key frame nothing is decodable.
        Self {
            partial: BTreeMap::new(),
            last_delivered: None,
            waiting_for_key: true,
        }
    }
}

/// How many incomplete frames may be in flight before the oldest is
/// declared lost (reordering tolerance).
const MAX_PENDING: usize = 3;

impl Reassembler {
    pub fn push(&mut self, p: VideoPacket) -> Vec<Reassembled> {
        let mut out = Vec::new();
        if self.last_delivered.is_some_and(|last| p.frame_id <= last) {
            return out; // late duplicate or already skipped
        }
        let entry = self.partial.entry(p.frame_id).or_insert_with(|| Partial {
            timestamp: p.timestamp,
            key: p.key,
            parts: vec![None; p.data_count as usize],
            received: 0,
        });
        if let Some(slot) = entry.parts.get_mut(p.packet_idx as usize)
            && slot.is_none()
        {
            *slot = Some(p.payload);
            entry.received += 1;
        }

        // Deliver complete frames from the front; declare the front lost if
        // too many newer frames are pending or a newer key frame is complete.
        while let Some((&id, front)) = self.partial.iter().next() {
            let complete = front.received as usize == front.parts.len();
            if complete {
                let f = self.partial.remove(&id).unwrap();
                let gap = self.last_delivered.map_or(0, |last| id - last - 1);
                self.last_delivered = Some(id);
                if gap > 0 {
                    self.waiting_for_key = true;
                    out.push(Reassembled::NeedKeyFrame { lost_frames: gap });
                }
                if f.key {
                    self.waiting_for_key = false;
                }
                if !self.waiting_for_key {
                    out.push(Reassembled::Frame(Frame {
                        frame_id: id,
                        timestamp: f.timestamp,
                        key: f.key,
                        data: f.parts.into_iter().flatten().flatten().collect(),
                    }));
                }
                continue;
            }
            let newer_key_done = self
                .partial
                .values()
                .skip(1)
                .any(|f| f.key && f.received as usize == f.parts.len());
            if self.partial.len() > MAX_PENDING || newer_key_done {
                self.partial.remove(&id);
                // The gap is reported when the next frame is delivered.
                continue;
            }
            break;
        }
        out
    }

    /// True until a key frame has been received after a loss (or at start).
    pub fn waiting_for_key(&self) -> bool {
        self.waiting_for_key
    }

    /// The consumer dropped a delivered frame (e.g. its queue was full):
    /// later P-frames are undecodable, so wait for the next key frame.
    pub fn resync(&mut self) {
        self.waiting_for_key = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode, encode};

    fn frame_packets(frame_id: u32, key: bool, len: usize) -> Vec<VideoPacket> {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        packetize(
            MonitorId(0),
            frame_id,
            frame_id as u64 * 1000,
            key,
            &data,
            1200,
        )
        .into_iter()
        .map(|m| match m {
            Media::Video(v) => v,
            _ => unreachable!(),
        })
        .collect()
    }

    fn frames(out: Vec<Reassembled>) -> Vec<u32> {
        out.into_iter()
            .filter_map(|r| match r {
                Reassembled::Frame(f) => Some(f.frame_id),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn header_fits_bound() {
        let m = packetize(MonitorId(2), u32::MAX, u64::MAX, true, &[0u8; 5000], 1200);
        for msg in &m {
            assert!(encode(msg).unwrap().len() <= 1200);
        }
        assert_eq!(decode::<Media>(&encode(&m[0]).unwrap()).unwrap(), m[0]);
    }

    #[test]
    fn detects_idr() {
        let idr = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x26, 1, 0xaf]; // VPS, IDR_W_RADL
        let p = [0, 0, 0, 1, 0x02, 1, 0xd0]; // TRAIL_R
        assert!(hevc_is_idr(&idr));
        assert!(!hevc_is_idr(&p));
    }

    #[test]
    fn in_order_and_reordered() {
        let mut r = Reassembler::default();
        let mut got = Vec::new();
        let mut f0 = frame_packets(0, true, 3000);
        f0.reverse(); // reordered packets
        for p in f0 {
            got.extend(frames(r.push(p)));
        }
        for p in frame_packets(1, false, 100) {
            got.extend(frames(r.push(p)));
        }
        assert_eq!(got, vec![0, 1]);
    }

    #[test]
    fn data_survives() {
        let mut r = Reassembler::default();
        let pk = frame_packets(0, true, 5000);
        let mut out = Vec::new();
        for p in pk {
            out.extend(r.push(p));
        }
        let Reassembled::Frame(f) = &out[0] else {
            panic!()
        };
        assert_eq!(f.data.len(), 5000);
        assert_eq!(f.data[4999], (4999 % 251) as u8);
    }

    #[test]
    fn loss_waits_for_key() {
        let mut r = Reassembler::default();
        let mut events = Vec::new();
        for p in frame_packets(0, true, 100) {
            events.extend(r.push(p));
        }
        // frame 1 loses one packet
        let mut f1 = frame_packets(1, false, 3000);
        f1.remove(1);
        for p in f1 {
            events.extend(r.push(p));
        }
        for id in 2..=5 {
            for p in frame_packets(id, false, 100) {
                events.extend(r.push(p));
            }
        }
        for p in frame_packets(6, true, 100) {
            events.extend(r.push(p));
        }
        for p in frame_packets(7, false, 100) {
            events.extend(r.push(p));
        }
        let delivered: Vec<u32> = frames(events.clone());
        assert_eq!(delivered, vec![0, 6, 7]);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Reassembled::NeedKeyFrame { .. }))
        );
        assert!(!r.waiting_for_key());
    }

    #[test]
    fn starts_waiting_for_key() {
        let mut r = Reassembler::default();
        assert!(
            frames(
                frame_packets(5, false, 100)
                    .into_iter()
                    .flat_map(|p| r.push(p))
                    .collect()
            )
            .is_empty()
        );
        assert_eq!(
            frames(
                frame_packets(6, true, 100)
                    .into_iter()
                    .flat_map(|p| r.push(p))
                    .collect()
            ),
            vec![6]
        );
    }
}
