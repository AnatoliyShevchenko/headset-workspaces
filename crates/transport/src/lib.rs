//! QUIC transport (TZ §5.1): one reliable ordered bidirectional stream for
//! `Control` messages (u32 length prefix + postcard) and unreliable
//! datagrams for `Media` — or, on slow lossy links (economy mode), one
//! reliable unidirectional stream of whole frames, like RDP: late but never
//! lost, so no keyframe storms.
//!
//! Security: the server keeps one self-signed certificate ([`Identity`],
//! stored by the server); the client pins its SHA-256 fingerprint on first
//! connect (trust on first use, [`Pin`]) and from then on refuses any other
//! — before the pairing token is sent.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use headset_workspaces_protocol::{ALPN, Control, Media, decode, encode};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};

pub mod client;
pub mod pair;

/// Heartbeat: a silent peer is declared gone after this (TZ §4.2).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Control messages are small; anything bigger is a bug or an attack.
const MAX_CONTROL_LEN: usize = 4 << 20;
/// A whole encoded frame on the reliable media stream.
const MAX_FRAME_LEN: usize = 16 << 20;
/// Client's receive window: on the reliable media stream, at most this much
/// is in flight, which bounds the latency a slow link can pile up (~0.5 s
/// at 4 Mbit/s) while still allowing ~4 Mbit/s at 0.5 s RTT.
const CLIENT_STREAM_WINDOW: u32 = 256 << 10;

fn transport_config(client: bool) -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    if client {
        t.stream_receive_window(CLIENT_STREAM_WINDOW.into());
    }
    t.keep_alive_interval(Some(KEEP_ALIVE));
    t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().expect("valid timeout")));
    // Room for a few IDR frames (~500 KiB each) in flight.
    t.datagram_receive_buffer_size(Some(8 << 20));
    t.datagram_send_buffer_size(8 << 20);
    Arc::new(t)
}

fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// SHA-256 of a certificate (DER).
pub type Fingerprint = [u8; 32];

pub fn fingerprint(der: &[u8]) -> Fingerprint {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref().try_into().expect("SHA-256 is 32 bytes")
}

/// `ab:cd:…`, 32 bytes.
pub fn fingerprint_hex(fp: &Fingerprint) -> String {
    fp.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A short code from the fingerprint (`FA-55`), to compare by eye on
/// both ends when pairing.
pub fn fingerprint_code(fp: &Fingerprint) -> String {
    format!("{:02X}-{:02X}", fp[0], fp[1])
}

/// Inverse of [`fingerprint_hex`] (colons optional).
pub fn parse_fingerprint(s: &str) -> Option<Fingerprint> {
    let hex: String = s.chars().filter(|c| *c != ':').collect();
    if hex.len() != 64 {
        return None;
    }
    let mut fp = [0u8; 32];
    for (i, b) in fp.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(fp)
}

/// The server's certificate and key (DER), kept across restarts so clients
/// can pin it.
pub struct Identity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Result<Self> {
        let cert = rcgen::generate_simple_self_signed(vec!["headset-workspaces".into()])?;
        Ok(Self {
            cert_der: cert.cert.der().to_vec(),
            key_der: cert.signing_key.serialize_der(),
        })
    }

    pub fn fingerprint(&self) -> Fingerprint {
        fingerprint(&self.cert_der)
    }
}

/// What the client trusts: the pinned fingerprint (none yet: trust on
/// first use), and the fingerprint the server actually showed.
#[derive(Clone, Default)]
pub struct Pin {
    pub expected: Option<Fingerprint>,
    pub seen: Arc<Mutex<Option<Fingerprint>>>,
}

impl Pin {
    pub fn seen(&self) -> Option<Fingerprint> {
        *self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The server showed a different certificate than pinned.
    pub fn mismatch(&self) -> Option<Fingerprint> {
        self.seen()
            .filter(|s| self.expected.is_some_and(|e| e != *s))
    }
}

pub struct Server {
    endpoint: quinn::Endpoint,
}

impl Server {
    pub fn bind(addr: SocketAddr, identity: &Identity) -> Result<Self> {
        let cert_der = CertificateDer::from(identity.cert_der.clone());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));

        let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport_config(transport_config(false));

        let endpoint =
            quinn::Endpoint::server(config, addr).with_context(|| format!("bind {addr}"))?;
        Ok(Self { endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    /// Waits for a client and its control stream.
    pub async fn accept(&self) -> Result<Session> {
        loop {
            let incoming = self.endpoint.accept().await.context("endpoint closed")?;
            let remote = incoming.remote_address();
            match async {
                let conn = incoming.await?;
                let (send, recv) = conn.accept_bi().await?;
                anyhow::Ok(Session {
                    conn,
                    control: ControlStream { send, recv },
                })
            }
            .await
            {
                Ok(s) => return Ok(s),
                Err(e) => tracing::warn!("handshake with {remote} failed: {e:#}"),
            }
        }
    }
}

/// Connects to a server and opens the control stream.
pub async fn connect(server: SocketAddr, pin: &Pin) -> Result<Session> {
    let verifier = PinnedCert {
        provider: crypto_provider(),
        pin: pin.clone(),
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport_config(true));

    let bind: SocketAddr = if server.is_ipv6() {
        "[::]:0".parse()?
    } else {
        "0.0.0.0:0".parse()?
    };
    let mut endpoint = quinn::Endpoint::client(bind)?;
    endpoint.set_default_client_config(config);
    let conn = endpoint
        .connect(server, "headset-workspaces")?
        .await
        .with_context(|| format!("connect to {server}"))?;
    let (send, recv) = conn.open_bi().await?;
    Ok(Session {
        conn,
        control: ControlStream { send, recv },
    })
}

pub struct Session {
    conn: quinn::Connection,
    control: ControlStream,
}

impl Session {
    pub fn remote_address(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    /// Splits into a cloneable media handle and the control stream halves.
    pub fn split(self) -> (MediaChannel, ControlSender, ControlReceiver) {
        (
            MediaChannel {
                conn: self.conn.clone(),
            },
            ControlSender {
                send: self.control.send,
                conn: self.conn,
            },
            ControlReceiver {
                recv: self.control.recv,
                buf: Vec::new(),
            },
        )
    }
}

struct ControlStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

pub struct ControlSender {
    send: quinn::SendStream,
    conn: quinn::Connection,
}

impl ControlSender {
    pub async fn send(&mut self, msg: &Control) -> Result<()> {
        let body = encode(msg)?;
        self.send
            .write_all(&(body.len() as u32).to_le_bytes())
            .await?;
        self.send.write_all(&body).await?;
        Ok(())
    }

    /// Ends our side of the control stream and waits (briefly) until the
    /// peer has read everything, so a final `Reject` actually arrives.
    pub async fn finish(&mut self) {
        if self.send.finish().is_ok() {
            let _ = tokio::time::timeout(Duration::from_secs(1), self.send.stopped()).await;
        }
    }

    pub fn close(&self, reason: &str) {
        self.conn.close(0u32.into(), reason.as_bytes());
    }
}

pub struct ControlReceiver {
    recv: quinn::RecvStream,
    /// Bytes read but not yet a whole message: kept across calls, so a
    /// `recv` dropped half way (a `select!` branch losing) loses nothing.
    buf: Vec<u8>,
}

impl ControlReceiver {
    /// `Ok(None)` when the peer closed the stream cleanly.
    ///
    /// Cancel-safe: only `RecvStream::read` is awaited (cancel-safe itself),
    /// and whatever it returned is in `buf` before the next await.
    pub async fn recv(&mut self) -> Result<Option<Control>> {
        loop {
            if self.buf.len() >= 4 {
                let len = u32::from_le_bytes(self.buf[..4].try_into().expect("4 bytes")) as usize;
                if len > MAX_CONTROL_LEN {
                    bail!("control message too large: {len} bytes");
                }
                if self.buf.len() >= 4 + len {
                    let msg = decode(&self.buf[4..4 + len])?;
                    self.buf.drain(..4 + len);
                    return Ok(Some(msg));
                }
            }
            let mut chunk = [0u8; 16 * 1024];
            match self.recv.read(&mut chunk).await? {
                Some(n) => self.buf.extend_from_slice(&chunk[..n]),
                None if self.buf.is_empty() => return Ok(None),
                None => bail!("control stream ended inside a message"),
            }
        }
    }
}

#[derive(Clone)]
pub struct MediaChannel {
    conn: quinn::Connection,
}

impl MediaChannel {
    /// Largest serialized `Media` that fits one datagram (path MTU based).
    pub fn max_datagram(&self) -> usize {
        self.conn.max_datagram_size().unwrap_or(1200)
    }

    /// Unreliable; drops (returns Ok) if the datagram can't be queued.
    pub fn send(&self, msg: &Media) -> Result<()> {
        let bytes = Bytes::from(encode(msg)?);
        match self.conn.send_datagram(bytes) {
            Ok(()) => Ok(()),
            Err(quinn::SendDatagramError::TooLarge) => bail!("datagram too large"),
            Err(quinn::SendDatagramError::ConnectionLost(e)) => Err(e.into()),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn recv(&self) -> Result<Media> {
        let bytes = self.conn.read_datagram().await?;
        Ok(decode(&bytes)?)
    }

    /// Server: opens the reliable media stream (economy mode).
    pub async fn open_reliable(&self) -> Result<ReliableSender> {
        Ok(ReliableSender {
            send: self.conn.open_uni().await?,
        })
    }

    /// Client: waits for the server's reliable media stream.
    pub async fn accept_reliable(&self) -> Result<ReliableReceiver> {
        Ok(ReliableReceiver {
            recv: self.conn.accept_uni().await?,
        })
    }

    pub fn rtt(&self) -> Duration {
        self.conn.rtt()
    }

    /// Resolves when the connection is gone: `Ok` if the peer (or we)
    /// closed it, `Err` on timeout / loss.
    pub async fn closed(&self) -> Result<()> {
        match self.conn.closed().await {
            quinn::ConnectionError::ApplicationClosed(_)
            | quinn::ConnectionError::LocallyClosed => Ok(()),
            e => Err(e.into()),
        }
    }

    pub fn stats(&self) -> quinn::ConnectionStats {
        self.conn.stats()
    }
}

/// Self-signed certificates checked by fingerprint, not by a CA.
#[derive(Debug)]
struct PinnedCert {
    provider: Arc<rustls::crypto::CryptoProvider>,
    pin: Pin,
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pin")
            .field("expected", &self.expected.map(|e| fingerprint_hex(&e)))
            .finish()
    }
}

impl rustls::client::danger::ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity);
        *self.pin.seen.lock().unwrap_or_else(|e| e.into_inner()) = Some(fp);
        match self.pin.expected {
            Some(e) if e != fp => Err(rustls::Error::General(format!(
                "server certificate changed (now {})",
                fingerprint_hex(&fp)
            ))),
            _ => Ok(rustls::client::danger::ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Whole `Media` messages over a reliable stream; `send` waits while the
/// link (flow control) is full, which is what paces the encoder.
pub struct ReliableSender {
    send: quinn::SendStream,
}

impl ReliableSender {
    pub async fn send(&mut self, msg: &Media) -> Result<()> {
        let body = encode(msg)?;
        self.send
            .write_all(&(body.len() as u32).to_le_bytes())
            .await?;
        self.send.write_all(&body).await?;
        Ok(())
    }
}

pub struct ReliableReceiver {
    recv: quinn::RecvStream,
}

impl ReliableReceiver {
    /// `Ok(None)` when the server closed the stream.
    pub async fn recv(&mut self) -> Result<Option<Media>> {
        let mut len = [0u8; 4];
        match self.recv.read_exact(&mut len).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_FRAME_LEN {
            bail!("media message too large: {len} bytes");
        }
        let mut body = vec![0u8; len];
        self.recv.read_exact(&mut body).await?;
        Ok(Some(decode(&body)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use headset_workspaces_protocol::{MonitorId, video::packetize};

    #[tokio::test]
    async fn reliable_frames_bigger_than_the_window() {
        let server = Server::bind(
            "127.0.0.1:0".parse().unwrap(),
            &Identity::generate().unwrap(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let s = server.accept().await.unwrap();
            let (media, _tx, mut rx) = s.split();
            let mut out = media.open_reliable().await.unwrap();
            // 3 frames, each bigger than the client's stream window
            for id in 0..3 {
                for m in packetize(
                    MonitorId(0),
                    id,
                    0,
                    id == 0,
                    &[id as u8; 600_000],
                    usize::MAX,
                ) {
                    out.send(&m).await.unwrap();
                }
            }
            // until the client closes (its Ping arrives first)
            while let Ok(Some(_)) = rx.recv().await {}
        });

        let c = connect(addr, &Pin::default()).await.unwrap();
        let (media, mut tx, _rx) = c.split();
        // a stream only shows up at the peer once something is written
        tx.send(&Control::Ping {
            seq: 1,
            client_time: 0,
        })
        .await
        .unwrap();
        let mut stream = media.accept_reliable().await.unwrap();
        for id in 0..3u32 {
            let Some(Media::Video(p)) = stream.recv().await.unwrap() else {
                panic!("expected video");
            };
            assert_eq!(
                (p.frame_id, p.data_count, p.payload.len()),
                (id, 1, 600_000)
            );
            assert!(p.payload.iter().all(|&b| b == id as u8));
        }
        tx.close("done");
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn control_and_datagrams_roundtrip() {
        let server = Server::bind(
            "127.0.0.1:0".parse().unwrap(),
            &Identity::generate().unwrap(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let s = server.accept().await.unwrap();
            let (media, mut tx, mut rx) = s.split();
            let hello = rx.recv().await.unwrap().unwrap();
            tx.send(&Control::Reject {
                reason: format!("{hello:?}"),
            })
            .await
            .unwrap();
            for m in packetize(
                MonitorId(0),
                1,
                0,
                true,
                &[7u8; 10_000],
                media.max_datagram(),
            ) {
                media.send(&m).unwrap();
            }
            // keep the connection alive until the client is done
            let _ = rx.recv().await;
        });

        let c = connect(addr, &Pin::default()).await.unwrap();
        let (media, mut tx, mut rx) = c.split();
        tx.send(&Control::Ping {
            seq: 1,
            client_time: 5,
        })
        .await
        .unwrap();
        let reply = rx.recv().await.unwrap().unwrap();
        assert!(matches!(reply, Control::Reject { .. }));
        let mut r = headset_workspaces_protocol::video::Reassembler::default();
        let frame = loop {
            let Media::Video(p) = media.recv().await.unwrap() else {
                continue;
            };
            if let Some(headset_workspaces_protocol::video::Reassembled::Frame(f)) = r.push(p).pop()
            {
                break f;
            }
        };
        assert_eq!(frame.data.len(), 10_000);
        tx.close("done");
        srv.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pinned_certificate() {
        let id = Identity::generate().unwrap();
        let fp = id.fingerprint();
        assert_eq!(parse_fingerprint(&fingerprint_hex(&fp)), Some(fp));
        let server = Server::bind("127.0.0.1:0".parse().unwrap(), &id).unwrap();
        let addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            // accept() fails only once the endpoint is closed: stop then
            // (ignoring it spun at 100 % CPU after the test, forever).
            while server.accept().await.is_ok() {}
        });

        // first use: anything goes, and we learn the fingerprint
        let pin = Pin::default();
        let _ = connect(addr, &pin).await;
        assert_eq!(pin.seen(), Some(fp));

        // pinned and matching: fine
        let ok = Pin {
            expected: Some(fp),
            ..Default::default()
        };
        assert!(connect(addr, &ok).await.is_ok());

        // pinned to something else: refused, and the mismatch is known
        let other = Pin {
            expected: Some([7; 32]),
            ..Default::default()
        };
        let err = connect(addr, &other).await.err().expect("must fail");
        assert!(
            format!("{err:#}").contains("certificate changed"),
            "{err:#}"
        );
        assert_eq!(other.mismatch(), Some(fp));
    }

    /// A message arriving in pieces while `recv` keeps getting cancelled
    /// (as in a `select!` with a busy timer) must still come out whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn control_recv_is_cancel_safe() {
        let server = Server::bind(
            "127.0.0.1:0".parse().unwrap(),
            &Identity::generate().unwrap(),
        )
        .unwrap();
        let addr = server.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let s = server.accept().await.unwrap();
            let (_media, mut tx, mut rx) = s.split();
            let _hello = rx.recv().await.unwrap().unwrap();
            // one message, its bytes trickling in
            let body = encode(&Control::Reject {
                reason: "x".repeat(5000),
            })
            .unwrap();
            let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
            bytes.extend_from_slice(&body);
            for piece in bytes.chunks(700) {
                tx.send.write_all(piece).await.unwrap();
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            while let Ok(Some(_)) = rx.recv().await {}
        });

        let c = connect(addr, &Pin::default()).await.unwrap();
        let (_media, mut tx, mut rx) = c.split();
        tx.send(&Control::Ping {
            seq: 1,
            client_time: 0,
        })
        .await
        .unwrap();
        let msg = loop {
            tokio::select! {
                m = rx.recv() => break m.unwrap().unwrap(),
                () = tokio::time::sleep(Duration::from_millis(2)) => {}
            }
        };
        assert!(matches!(msg, Control::Reject { reason } if reason.len() == 5000));
        tx.close("done");
        srv.await.unwrap();
    }
}
