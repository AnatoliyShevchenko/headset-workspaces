//! Debug desktop client (TZ §9, M1).
//!
//! `headset-workspaces-desktop HOST[:PORT] [--token T] | mpv --profile=low-latency --untimed --demuxer-lavf-format=hevc -`
//!
//! Writes the HEVC stream (Annex B + AUD per frame) to stdout; the network
//! side is `transport::client`. Stats go to stderr.

use std::io::Write;

use anyhow::{Context, Result, bail};
use headset_workspaces_protocol::video::HEVC_AUD;
use headset_workspaces_protocol::{Capabilities, Codec, MonitorId};
use headset_workspaces_transport::client::{ClientConfig, Delivery, resolve, run_client};
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    const USAGE: &str = "usage: headset-workspaces-desktop HOST[:PORT] [--token TOKEN] [--pin FINGERPRINT] [--sound] [--economy] | mpv --profile=low-latency --untimed --demuxer-lavf-format=hevc -\n\
        (token: `headset-workspaces-server token` on the server, or env HW_TOKEN;\n\
        --pin: the server certificate fingerprint to require (`headset-workspaces-server token`\n\
        prints it; without it any certificate is accepted and its fingerprint logged);\n\
        --sound: ask for the desktop sound, which is then discarded — for testing;\n\
        --economy: the headset's economy stream (4 Mbit/s, 30 fps, reliable))";
    // Discovery and pairing (no stream).
    match std::env::args().nth(1).as_deref() {
        Some("--discover") => return discover_cmd(),
        Some("--pair") => {
            let host = std::env::args()
                .nth(2)
                .context("usage: headset-workspaces-desktop --pair HOST[:PORT]")?;
            return pair_cmd(&host);
        }
        _ => {}
    }
    let mut args = std::env::args().skip(1);
    let (mut target, mut token) = (None, std::env::var("HW_TOKEN").ok());
    let mut sound = false;
    let mut economy = false;
    let mut pin = headset_workspaces_transport::Pin::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--token" => token = Some(args.next().context(USAGE)?),
            "--sound" => sound = true,
            "--economy" => economy = true,
            "--pin" => {
                let s = args.next().context(USAGE)?;
                pin.expected = Some(
                    headset_workspaces_transport::parse_fingerprint(&s)
                        .context("--pin: 32 bytes in hex, colons optional")?,
                );
            }
            _ if target.is_none() => target = Some(a),
            _ => bail!("{USAGE}"),
        }
    }
    let cfg = ClientConfig {
        server: resolve(&target.context(USAGE)?)?,
        token: token.context("no pairing token (--token or HW_TOKEN)")?,
        capabilities: Capabilities {
            decoders: vec![Codec::Hevc],
            // Accept a full set (the server restores the saved one); only VR-1 is shown.
            max_monitors: 3,
            audio: false,
            mic: false,
            max_kbps: if economy { 4000 } else { 0 },
            max_refresh_mhz: if economy { 30_000 } else { 0 },
            reliable_video: economy,
        },
        stats: None,
        pin: pin.clone(),
        text_focus: None,
    };

    // stdout writes happen on a plain thread so a slow player never blocks
    // the network loop.
    let (out_tx, out_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(8);
    let writer = std::thread::spawn(move || -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        for frame in out_rx {
            out.write_all(&frame)?;
            out.write_all(HEVC_AUD)?;
            out.flush()?;
        }
        Ok(())
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // The debug client never sends commands of its own.
    let (commands, mut outgoing) = tokio::sync::mpsc::unbounded_channel();
    if sound {
        let _ = commands.send(headset_workspaces_protocol::Control::Audio { on: true });
    }
    let result = rt.block_on(run_client(
        cfg,
        &mut outgoing,
        None,
        |_| {},
        |_| {},
        |monitor, f| {
            // One window: only VR-1 goes to the player.
            if monitor != MonitorId(0) {
                return Delivery::Accepted;
            }
            match out_tx.try_send(f.data) {
                Ok(()) => Delivery::Accepted,
                Err(std::sync::mpsc::TrySendError::Full(_)) => Delivery::Busy,
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => Delivery::Closed,
            }
        },
    ));
    drop(out_tx);
    let _ = writer.join();
    if pin.expected.is_none()
        && let Some(fp) = pin.seen()
    {
        tracing::info!(
            "server certificate {} (not pinned: pass --pin to require it)",
            headset_workspaces_transport::fingerprint_hex(&fp)
        );
    }
    result
}

/// `--discover`: servers on the LAN.
fn discover_cmd() -> Result<()> {
    use headset_workspaces_transport::{fingerprint_code, pair::discover};
    let found = discover(std::time::Duration::from_secs(2))?;
    if found.is_empty() {
        println!(
            "no servers answered (UDP {} open on them?)",
            headset_workspaces_protocol::DISCOVERY_PORT
        );
    }
    for f in found {
        println!(
            "{}\t{}\tcode {}{}",
            f.name,
            f.addr,
            fingerprint_code(&f.fingerprint),
            if f.compatible {
                ""
            } else {
                "\t(other protocol version)"
            }
        );
    }
    Ok(())
}

/// `--pair HOST`: pairs like the headset does, the PIN typed here.
fn pair_cmd(host: &str) -> Result<()> {
    use headset_workspaces_transport::{
        client::resolve,
        fingerprint_hex,
        pair::{PairStep, pair},
    };
    use std::io::BufRead;
    let addr = resolve(host)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let (pin_tx, mut pin_rx) = tokio::sync::mpsc::unbounded_channel();
    let paired = rt.block_on(pair(addr, None, "desktop client", &mut pin_rx, |step| {
        if let PairStep::EnterPin { attempts, code } = step {
            eprint!(
                "server code {code}; PIN from the desktop notification ({attempts} attempt(s)): "
            );
            let mut line = String::new();
            let _ = std::io::stdin().lock().read_line(&mut line);
            let _ = pin_tx.send(line.trim().to_owned());
        }
    }))?;
    println!("paired with {}", paired.name);
    println!("token {}", paired.token);
    println!("addresses {}", paired.addresses.join(", "));
    println!("fingerprint {}", fingerprint_hex(&paired.fingerprint));
    Ok(())
}
