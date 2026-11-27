// Most of the backend is wired up in M0/M4; until then it is exercised by `probe` and tests.
#[allow(dead_code)]
mod backend;
mod capture;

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
        _ => {
            eprintln!(
                "usage:\n  headset-workspaces-server probe\n  \
                 headset-workspaces-server capture <output> [--frames N] [--shm] [--dump FILE.ppm]"
            );
            std::process::exit(2);
        }
    }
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
