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
    /// Keyed by extended (wrap-free) frame id.
    partial: BTreeMap<u64, Partial>,
    /// Newest extended id seen; reference for unwrapping 32-bit ids.
    newest: Option<u64>,
    /// Everything at or below this was delivered or given up on; late
    /// packets for it are ignored instead of reopening the frame. Equals
    /// `last_delivered` except after giving a frame up, when it runs ahead.
    /// Extended ids start at 2^32, so 0 filters nothing.
    floor: u64,
    /// Last frame handed out, for counting lost frames.
    last_delivered: Option<u64>,
    waiting_for_key: bool,
}

impl Default for Reassembler {
    fn default() -> Self {
        // Until the first key frame nothing is decodable.
        Self {
            partial: BTreeMap::new(),
            newest: None,
            floor: 0,
            last_delivered: None,
            waiting_for_key: true,
        }
    }
}

/// How many incomplete frames may be in flight before the oldest is
/// declared lost (reordering tolerance).
const MAX_PENDING: usize = 3;

impl Reassembler {
    /// Maps a 32-bit wrapping frame id onto a monotonic u64 (serial-number
    /// arithmetic: ids within ±2^31 of the newest one are ordered correctly).
    fn extend(&mut self, id: u32) -> u64 {
        let ext = match self.newest {
            // Start high enough that slightly older ids don't underflow.
            None => (1u64 << 32) + id as u64,
            Some(n) => (n as i64 + id.wrapping_sub(n as u32) as i32 as i64) as u64,
        };
        if self.newest.is_none_or(|n| ext > n) {
            self.newest = Some(ext);
        }
        ext
    }

    /// Like [`push_with`](Self::push_with), collecting every event and
    /// accepting every frame.
    pub fn push(&mut self, p: VideoPacket) -> Vec<Reassembled> {
        let mut out = Vec::new();
        self.push_with(p, |e| {
            out.push(e);
            true
        });
        out
    }

    /// Feeds one packet and hands complete frames / loss events to `sink` in
    /// order. `sink` returns whether it accepted a `Frame`; a refused frame
    /// (e.g. the player's queue was full) breaks the reference chain exactly
    /// like a network loss, so later P-frames are held back until a key frame.
    pub fn push_with(&mut self, p: VideoPacket, mut sink: impl FnMut(Reassembled) -> bool) {
        let id = self.extend(p.frame_id);
        if id <= self.floor {
            return; // late duplicate, or a frame already given up on
        }
        let entry = self.partial.entry(id).or_insert_with(|| Partial {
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
                self.floor = id;
                if gap > 0 {
                    self.waiting_for_key = true;
                    sink(Reassembled::NeedKeyFrame {
                        lost_frames: gap as u32,
                    });
                }
                if f.key {
                    self.waiting_for_key = false;
                }
                if !self.waiting_for_key {
                    let frame = Frame {
                        frame_id: id as u32,
                        timestamp: f.timestamp,
                        key: f.key,
                        data: f.parts.into_iter().flatten().flatten().collect(),
                    };
                    if !sink(Reassembled::Frame(frame)) {
                        self.waiting_for_key = true;
                    }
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
                self.floor = id;
                // The gap is reported when the next frame is delivered.
                continue;
            }
            break;
        }
    }

    /// True until a key frame has been received after a loss (or at start).
    pub fn waiting_for_key(&self) -> bool {
        self.waiting_for_key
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

    #[test]
    fn straggler_of_dropped_frame_does_not_block() {
        let mut r = Reassembler::default();
        let mut delivered = Vec::new();
        for p in frame_packets(0, true, 100) {
            delivered.extend(frames(r.push(p)));
        }
        // frame 1 loses a packet; frames 2..=5 arrive → frame 1 is given up
        let mut f1 = frame_packets(1, false, 3000);
        let straggler = f1.remove(1);
        for p in f1 {
            delivered.extend(frames(r.push(p)));
        }
        for id in 2..=5 {
            for p in frame_packets(id, false, 100) {
                delivered.extend(frames(r.push(p)));
            }
        }
        // the late packet of frame 1 must be ignored…
        delivered.extend(frames(r.push(straggler)));
        assert!(r.partial.is_empty(), "straggler reopened frame 1");
        // …and the next key frame is delivered right away
        for p in frame_packets(6, true, 100) {
            delivered.extend(frames(r.push(p)));
        }
        assert_eq!(delivered, vec![0, 6]);
    }

    #[test]
    fn frame_id_wraps() {
        let mut r = Reassembler::default();
        let mut delivered = Vec::new();
        for (i, id) in [u32::MAX - 1, u32::MAX, 0, 1].into_iter().enumerate() {
            for p in frame_packets(id, i == 0, 100) {
                delivered.extend(frames(r.push(p)));
            }
        }
        assert_eq!(delivered, vec![u32::MAX - 1, u32::MAX, 0, 1]);
    }

    #[test]
    fn refused_frame_holds_back_until_key() {
        let mut r = Reassembler::default();
        let mut accepted = Vec::new();
        let feed = |r: &mut Reassembler, id: u32, key: bool, accept: bool, acc: &mut Vec<u32>| {
            for p in frame_packets(id, key, 100) {
                r.push_with(p, |e| match e {
                    Reassembled::Frame(f) if accept => {
                        acc.push(f.frame_id);
                        true
                    }
                    Reassembled::Frame(_) => false,
                    _ => true,
                });
            }
        };
        feed(&mut r, 0, true, true, &mut accepted);
        feed(&mut r, 1, false, false, &mut accepted); // consumer refuses
        feed(&mut r, 2, false, true, &mut accepted); // held back
        assert!(r.waiting_for_key());
        feed(&mut r, 3, true, true, &mut accepted); // key frame resyncs
        feed(&mut r, 4, false, true, &mut accepted);
        assert_eq!(accepted, vec![0, 3, 4]);
        assert!(!r.waiting_for_key());
    }
}
