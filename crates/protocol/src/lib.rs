//! Wire protocol of headset-workspaces (TZ §5).
//!
//! Messages are split by channel: [`Control`] goes over the reliable ordered
//! stream, [`Media`] over unreliable datagrams. Both are serialized with
//! `postcard`.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub mod video;

/// Bumped on every incompatible change; checked in the handshake.
pub const PROTOCOL_VERSION: u32 = 16;

/// QUIC ALPN identifier.
/// Carries the protocol version, so a mismatched peer fails the TLS
/// handshake instead of misparsing messages (keep in sync, see test).
pub const ALPN: &[u8] = b"headset-workspaces/16";

/// Default server UDP port.
pub const DEFAULT_PORT: u16 = 47800;

/// UDP port where servers answer discovery probes (plain datagrams: the
/// QUIC socket doesn't hand foreign packets out).
pub const DISCOVERY_PORT: u16 = 47801;

/// Discovery datagrams (postcard), outside QUIC: the client broadcasts a
/// `Probe` on the LAN, every server answers with an `Announce`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Discovery {
    Probe {
        /// Echoed back, to match answers to this search.
        nonce: u64,
    },
    Announce {
        nonce: u64,
        protocol_version: u32,
        /// Host name, e.g. `desktop`.
        name: String,
        /// QUIC port.
        port: u16,
        /// SHA-256 of the server certificate (checked when connecting).
        fingerprint: [u8; 32],
    },
}

/// Server-side identifier of a VR monitor slot (`VR-1` … `VR-N`, TZ §4.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MonitorId(pub u8);

/// Microseconds on the server's monotonic clock.
pub type Timestamp = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub decoders: Vec<Codec>,
    pub max_monitors: u8,
    pub audio: bool,
    pub mic: bool,
    /// Bitrate ceiling per monitor the client's network can take, kbit/s;
    /// 0 = no limit (economy mode over a slow link, TZ §6).
    pub max_kbps: u32,
    /// Refresh ceiling, millihertz; 0 = no limit.
    pub max_refresh_mhz: u32,
    /// Send video as whole frames on a reliable stream instead of
    /// datagrams: for lossy relayed links, where a lost packet of a big
    /// keyframe would otherwise stall the picture.
    pub reliable_video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: MonitorId,
    /// Human-readable slot name, e.g. `VR-1`.
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Refresh rate in millihertz (60 Hz = 60_000).
    pub refresh_mhz: u32,
    /// Compositor scale ×1000 (1.333 → 1333).
    pub scale_milli: u32,
    /// Position in the Hyprland layout, logical pixels.
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamConfig {
    pub monitor_id: MonitorId,
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// Reliable, ordered channel (both directions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Hello {
        protocol_version: u32,
        /// Pairing token from the server's config (see `server token`);
        /// without it the server creates no monitor.
        token: String,
        capabilities: Capabilities,
    },
    Welcome {
        protocol_version: u32,
        server_time: Timestamp,
    },

    /// Client → server, instead of `Hello`: pair this device. The server
    /// shows a PIN (and the certificate code) on the desktop and answers
    /// `PairChallenge`; the client sends `PairPin`; on success `Paired`,
    /// otherwise `Reject`. The connection then ends; the client connects
    /// again with its new token.
    Pair {
        protocol_version: u32,
        /// Shown on the desktop and kept with the token, e.g. `Quest 3`.
        device: String,
    },
    /// Server → client: a PIN is on the desktop screen now.
    PairChallenge {
        /// Attempts allowed.
        attempts: u8,
    },
    PairPin {
        pin: String,
    },
    /// Server → client: this device's own token, and how to reach the
    /// server (all its addresses: LAN, Tailscale…).
    Paired {
        name: String,
        token: String,
        addresses: Vec<String>,
    },
    /// Server → client: wrong PIN, `attempts` left.
    PairRetry {
        attempts: u8,
    },
    /// Sent instead of `Welcome` when the handshake fails.
    Reject {
        reason: String,
    },

    Ping {
        seq: u32,
        client_time: Timestamp,
    },
    Pong {
        seq: u32,
        client_time: Timestamp,
        server_time: Timestamp,
    },

    Layout {
        monitors: Vec<MonitorInfo>,
    },
    /// Client → server: one more VR monitor (up to the smaller of both
    /// sides' limits); the server answers with a new `Layout`.
    AddMonitor {
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_milli: u32,
    },
    /// Client → server: remove a VR monitor (not VR-1); Hyprland moves its
    /// workspaces to the remaining monitors.
    RemoveMonitor {
        id: MonitorId,
    },
    /// Client → server: move a VR monitor one place left / right among the
    /// others (arc and compositor layout); the server answers with a new
    /// `Layout`.
    MoveMonitor {
        id: MonitorId,
        left: bool,
    },
    StreamConfig(StreamConfig),

    /// Ask the encoder for an intra-refresh wave (not a full keyframe).
    RecoveryRequest {
        monitor_id: MonitorId,
    },
    /// Monitor the user is looking at; others may drop fps.
    FocusHint {
        monitor_id: Option<MonitorId>,
    },
    /// Client → server: headset microphone on / off. On: the server
    /// creates a virtual microphone (and makes it the default source)
    /// fed by `Media::Mic`; off: removes it.
    Mic {
        on: bool,
    },
    /// Client → server: desktop sound to the headset on / off. On: the
    /// server creates a virtual output (the default sink) and streams what
    /// is played to it as `Media::Audio`; off: removes it.
    Audio {
        on: bool,
    },
    /// Client → server: text typed on the headset's system keyboard, to be
    /// typed into the focused window (layout-independent).
    Text(Vec<TextOp>),
    /// Client → server: the controller ray, or a mouse on the headset.
    Pointer(PointerEvent),
    /// Client → server: a key of a physical keyboard on the headset,
    /// Linux key code (`KEY_*`, as `getevent` / evdev).
    Key {
        code: u32,
        pressed: bool,
    },
    /// Server → client: the video bitrate ceiling per monitor now in
    /// force (adapted to the link from `Media::Stats`).
    RateLimit {
        kbps: u32,
    },
    /// Client app lost or regained XR focus (TZ §7.5).
    ClientFocus {
        focused: bool,
    },

    /// Client → server: change a monitor's mode in place (the monitor and
    /// its workspaces stay; the server answers with a new `Layout`).
    SetMode {
        monitor_id: MonitorId,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        scale_milli: u32,
    },

    CursorShape {
        id: u32,
        width: u32,
        height: u32,
        hotspot_x: u32,
        hotspot_y: u32,
        rgba: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PointerEvent {
    /// Absolute position on a VR monitor, 0…1 from its top left.
    Move {
        monitor: MonitorId,
        x: f32,
        y: f32,
    },
    /// Relative motion (a mouse on the headset), pixels.
    Relative {
        dx: f32,
        dy: f32,
    },
    Button {
        button: MouseButton,
        pressed: bool,
    },
    /// Smooth scrolling, pixels, positive = down.
    Scroll {
        pixels: f32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// One step of typing on the desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextOp {
    /// Type these characters (any script, emoji; `\n` = Enter).
    Type(String),
    /// Delete this many characters before the cursor (BackSpace).
    Backspace(u32),
    /// … after the cursor (Delete).
    Delete(u32),
    Key(TextKey),
    /// The word being composed (underlined in the headset keyboard); each
    /// one replaces the previous, empty clears it. The server types it at
    /// once and corrects it as it changes.
    Preedit(String),
    /// The composed word is final: this text replaces the preedit.
    Commit(String),
    /// This committed text just before the cursor goes (a correction).
    Erase(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextKey {
    Enter,
    Tab,
    Escape,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

/// Unreliable datagrams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Media {
    Video(VideoPacket),
    CursorPos {
        monitor_id: MonitorId,
        x: i32,
        y: i32,
        shape_id: u32,
        timestamp: Timestamp,
    },
    /// Server → client: desktop sound.
    Audio(AudioPacket),
    /// Client → server: the headset microphone (while `Control::Mic` is on).
    Mic(AudioPacket),
    Stats(Stats),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    /// Signed 16-bit little-endian PCM, 48 kHz, mono.
    Pcm16Mono48k,
    /// Signed 16-bit little-endian PCM, 48 kHz, stereo interleaved.
    Pcm16Stereo48k,
    /// One Opus packet (10 ms), 48 kHz; mono for the microphone, stereo
    /// for desktop sound.
    Opus,
}

/// One chunk of audio (5–10 ms, fits a datagram).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPacket {
    /// Consecutive per stream: gaps are losses.
    pub seq: u32,
    /// Capture time, sender's clock, µs.
    pub timestamp: Timestamp,
    pub codec: AudioCodec,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoPacket {
    pub monitor_id: MonitorId,
    pub frame_id: u32,
    pub packet_idx: u16,
    /// Data packets in the frame (FEC packets not included).
    pub data_count: u16,
    /// FEC parity packets in the frame.
    pub fec_count: u16,
    /// Frame decodes on its own (IDR); the client can resync on it.
    pub key: bool,
    pub timestamp: Timestamp,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    /// Frames lost, parts per million of frames, over the report window.
    pub loss_ppm: u32,
    pub rtt_us: u32,
    /// How much later than at best frames arrive (average over the window
    /// minus the minimum of the last seconds), µs: a queue building up
    /// somewhere on the path.
    pub queue_delay_us: u32,
    /// Frames received in the window.
    pub frames: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("serialization: {0}")]
    Postcard(#[from] postcard::Error),
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, Error> {
    Ok(postcard::to_allocvec(msg)?)
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, Error> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_roundtrip() {
        let msg = Control::Hello {
            protocol_version: PROTOCOL_VERSION,
            token: "0123456789abcdef".into(),
            capabilities: Capabilities {
                decoders: vec![Codec::Hevc, Codec::H264],
                max_monitors: 3,
                audio: false,
                mic: false,
                max_kbps: 4000,
                max_refresh_mhz: 30_000,
                reliable_video: true,
            },
        };
        assert_eq!(decode::<Control>(&encode(&msg).unwrap()).unwrap(), msg);
    }

    #[test]
    fn video_packet_overhead_is_small() {
        let payload = vec![0u8; 1200];
        let msg = Media::Video(VideoPacket {
            monitor_id: MonitorId(0),
            frame_id: 123_456,
            packet_idx: 7,
            data_count: 40,
            fec_count: 4,
            key: false,
            timestamp: 1_700_000_000_000,
            payload: payload.clone(),
        });
        let bytes = encode(&msg).unwrap();
        assert!(
            bytes.len() - payload.len() < 24,
            "header is {} bytes",
            bytes.len() - payload.len()
        );
        assert_eq!(decode::<Media>(&bytes).unwrap(), msg);
    }

    #[test]
    fn alpn_matches_protocol_version() {
        assert_eq!(
            ALPN,
            format!("headset-workspaces/{PROTOCOL_VERSION}").as_bytes()
        );
    }
}
