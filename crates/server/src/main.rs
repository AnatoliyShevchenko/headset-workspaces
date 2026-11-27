// Most of the backend is wired up in M0/M4; until then it is exercised by `probe` and tests.
#[allow(dead_code)]
mod backend;
mod capture;
mod encode;

use anyhow::{Context, Result};
use backend::{CompositorBackend, hyprland::HyprlandBackend};
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    match std::env::args().nth(1).as_deref() {
        Some("probe") => probe(),
        Some("capture") => capture_cmd(std::env::args().skip(2).collect()),
        Some("encode") => encode_cmd(std::env::args().skip(2).collect()),
        _ => {
            eprintln!(
                "usage:\n  headset-workspaces-server probe\n  \
                 headset-workspaces-server capture <output> [--frames N] [--shm] [--dump FILE.ppm]\n  \
                 headset-workspaces-server encode <output> [--frames N] [--fps N] [--bitrate KBPS] [--rc cbr|vbr|qvbr] [--out FILE.hevc]"
            );
            std::process::exit(2);
        }
    }
}

/// M0: capture → VAAPI HEVC, report per-frame encode time and sizes.
fn encode_cmd(args: Vec<String>) -> Result<()> {
    use capture::{BufferKind, Capturer};
    use encode::{EncoderConfig, VaapiEncoder};
    use std::io::Write;
    use std::time::Instant;

    let mut it = args.into_iter();
    let output = it.next().context("missing <output>")?;
    let (mut frames, mut fps, mut kbps, mut out_path) = (120u32, 60u32, 20_000u32, None);
    let mut rc = encode::RateControl::Vbr;
    while let Some(a) = it.next() {
        match a.as_str() {
            "--frames" => frames = it.next().context("--frames N")?.parse()?,
            "--fps" => fps = it.next().context("--fps N")?.parse()?,
            "--bitrate" => kbps = it.next().context("--bitrate KBPS")?.parse()?,
            "--rc" => rc = encode::RateControl::parse(&it.next().context("--rc cbr|vbr|qvbr")?)?,
            "--out" => out_path = Some(std::path::PathBuf::from(it.next().context("--out FILE")?)),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    let mut cap = Capturer::new(&output, BufferKind::DmaBuf)?;
    println!("buffer: {}", cap.describe_buffer());
    let device = cap.device_path().context("no DMA-BUF device")?.to_owned();
    let (w, h) = (cap.constraints().width, cap.constraints().height);
    let t = Instant::now();
    let mut enc = VaapiEncoder::new(
        &device,
        EncoderConfig {
            width: w,
            height: h,
            fps,
            bitrate_kbps: kbps,
            rate_control: rc,
        },
    )?;
    println!(
        "encoder: hevc_vaapi {w}x{h}@{fps} {kbps} kbps {rc:?} on {} (init {:.0} ms)",
        device.display(),
        t.elapsed().as_secs_f64() * 1e3
    );

    let mut file = out_path.as_ref().map(std::fs::File::create).transpose()?;
    let (mut enc_ms, mut sizes, mut keys, mut empty) = (Vec::new(), Vec::new(), 0, 0);
    let start = Instant::now();
    for i in 0..frames {
        let f = cap.capture()?;
        let pts = f.ready.as_micros() as i64;
        let t0 = Instant::now();
        let force_idr = i == frames / 2; // exercise on-demand IDR mid-stream
        let packets = enc.encode(&cap.dmabuf().context("no dmabuf")?, pts, force_idr)?;
        enc_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        if packets.is_empty() {
            empty += 1;
        }
        for p in &packets {
            sizes.push(p.data.len() as f64 / 1024.0);
            if p.key {
                keys += 1;
                println!(
                    "frame {i}: key packet {:.1} KiB{}",
                    p.data.len() as f64 / 1024.0,
                    if force_idr { " (forced)" } else { "" }
                );
            }
            if let Some(f) = file.as_mut() {
                f.write_all(&p.data)?;
            }
        }
    }
    let tail = enc.finish()?;
    for p in &tail {
        if let Some(f) = file.as_mut() {
            f.write_all(&p.data)?;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "{frames} frames in {elapsed:.2}s; key packets {keys}; calls without output {empty}; flushed at end {}",
        tail.len()
    );
    println!("encode call ms: {}", summary(&mut enc_ms));
    println!("packet KiB: {}", summary(&mut sizes));
    if let Some(p) = out_path {
        println!("wrote {}", p.display());
    }
    Ok(())
}

/// M0 check: capture N frames from an existing output and report timing.
fn capture_cmd(args: Vec<String>) -> Result<()> {
    use capture::{BufferKind, Capturer};

    let mut it = args.into_iter();
    let output = it.next().context("missing <output>")?;
    let (mut frames, mut kind, mut dump) = (60u32, BufferKind::DmaBuf, None);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--frames" => frames = it.next().context("--frames N")?.parse()?,
            "--shm" => kind = BufferKind::Shm,
            "--dump" => dump = Some(std::path::PathBuf::from(it.next().context("--dump FILE")?)),
            other => anyhow::bail!("unknown argument {other}"),
        }
    }

    let mut cap = Capturer::new(&output, kind)?;
    let c = cap.constraints();
    println!("size: {}x{}", c.width, c.height);
    println!("shm formats: {:?}", c.shm_formats);
    println!(
        "dmabuf device: {:?}",
        c.dmabuf_device
            .map(|d| format!("{}:{}", d >> 8 & 0xfff, d & 0xff))
    );
    for (f, mods) in &c.dmabuf_formats {
        let name = String::from_utf8_lossy(&f.to_le_bytes()).into_owned();
        println!("dmabuf format {name}: {} modifiers", mods.len());
    }
    println!("buffer: {}", cap.describe_buffer());

    let start = std::time::Instant::now();
    let mut last = None;
    let mut intervals = Vec::new();
    let mut lags = Vec::new();
    for i in 0..frames {
        let f = cap.capture()?;
        if let Some(prev) = last.replace(f.ready) {
            intervals.push((f.ready - prev).as_secs_f64() * 1e3);
        }
        if let Some(p) = f.presented {
            lags.push(f.ready.saturating_sub(p).as_secs_f64() * 1e3);
        }
        if frames <= 10 || i < 3 || i + 1 == frames {
            let area: i64 = f
                .damage
                .iter()
                .map(|r| r.width as i64 * r.height as i64)
                .sum();
            let rects: Vec<_> = f
                .damage
                .iter()
                .take(4)
                .map(|r| (r.x, r.y, r.width, r.height))
                .collect();
            println!(
                "frame {i}: damage {} rects, {:.1}% of screen {rects:?}",
                f.damage.len(),
                100.0 * area as f64 / c_area(&cap),
            );
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    println!(
        "{frames} frames in {elapsed:.2}s ({:.1} fps)",
        frames as f64 / elapsed
    );
    println!("interval ms: {}", summary(&mut intervals));
    println!("present→ready ms: {}", summary(&mut lags));

    if let Some(path) = dump {
        cap.dump_ppm(&path)?;
        println!("dumped last frame to {}", path.display());
    }
    Ok(())
}

fn c_area(cap: &capture::Capturer) -> f64 {
    let c = cap.constraints();
    c.width as f64 * c.height as f64
}

fn summary(v: &mut [f64]) -> String {
    if v.is_empty() {
        return "n/a".into();
    }
    v.sort_by(f64::total_cmp);
    let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    format!(
        "min {:.2} p50 {:.2} p95 {:.2} max {:.2}",
        v[0],
        p(0.5),
        p(0.95),
        v[v.len() - 1]
    )
}

/// Read-only: prints what the backend sees.
fn probe() -> Result<()> {
    let backend = HyprlandBackend::connect()?;
    println!("capabilities: {:?}", backend.capabilities());
    println!("outputs:");
    for o in backend.outputs()? {
        println!(
            "  {:<12} {}x{}@{:.2} at {},{} scale {} {}{}",
            o.name.0,
            o.mode.width,
            o.mode.height,
            o.mode.refresh_mhz as f64 / 1000.0,
            o.position.x,
            o.position.y,
            o.scale,
            if o.enabled { "enabled" } else { "disabled" },
            if o.virtual_output { " (virtual)" } else { "" },
        );
    }
    println!("workspaces:");
    let mut ws = backend.workspaces()?;
    ws.sort_by_key(|w| w.id.0);
    for w in ws {
        println!("  {:>3} {:<10} on {}", w.id.0, w.name, w.output.0);
    }
    println!("cursor: {:?}", backend.cursor_position()?);
    Ok(())
}
