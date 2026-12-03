//! QUIC transport (TZ §5.1): one reliable ordered bidirectional stream for
//! `Control` messages (u32 length prefix + postcard) and unreliable
//! datagrams for `Media`.
//!
//! Security: the server uses a fresh self-signed certificate and the client
//! does not verify it yet (LAN debugging). TODO: pin the certificate
//! fingerprint on first connect (TOFU).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use headset_workspaces_protocol::{ALPN, Control, Media, decode, encode};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};

pub mod client;

/// Heartbeat: a silent peer is declared gone after this (TZ §4.2).
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(5);
const KEEP_ALIVE: Duration = Duration::from_secs(1);
/// Control messages are small; anything bigger is a bug or an attack.
const MAX_CONTROL_LEN: usize = 4 << 20;

fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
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

pub struct Server {
    endpoint: quinn::Endpoint,
}

impl Server {
    pub fn bind(addr: SocketAddr) -> Result<Self> {
        let cert = rcgen::generate_simple_self_signed(vec!["headset-workspaces".into()])?;
        let cert_der = CertificateDer::from(cert.cert.der().to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()));

        let mut tls = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key)?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut config =
            quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        config.transport_config(transport_config());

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
pub async fn connect(server: SocketAddr) -> Result<Session> {
    let mut tls = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCert(crypto_provider())))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport_config());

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
}

impl ControlReceiver {
    /// `Ok(None)` when the peer closed the stream cleanly.
    pub async fn recv(&mut self) -> Result<Option<Control>> {
        let mut len = [0u8; 4];
        match self.recv.read_exact(&mut len).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_CONTROL_LEN {
            bail!("control message too large: {len} bytes");
        }
        let mut body = vec![0u8; len];
        self.recv.read_exact(&mut body).await?;
        Ok(Some(decode(&body)?))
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

/// Accepts any server certificate (see module docs).
#[derive(Debug)]
struct AcceptAnyCert(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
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
            &self.0.signature_verification_algorithms,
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
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use headset_workspaces_protocol::{MonitorId, video::packetize};

    #[tokio::test]
    async fn control_and_datagrams_roundtrip() {
        let server = Server::bind("127.0.0.1:0".parse().unwrap()).unwrap();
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

        let c = connect(addr).await.unwrap();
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
}
