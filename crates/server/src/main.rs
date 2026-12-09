// Most of the backend is wired up in M0/M4; until then it is exercised by `probe` and tests.
#[allow(dead_code)]
mod backend;
mod capture;
mod cleanup;
mod discovery;
mod encode;
mod keepalive;
mod keyboard;
mod mic;
mod pairing;
mod physical;
mod pipeline;
mod rate;
mod serve;
mod sound;
mod state;
mod textroute;
mod vkbd;
mod vptr;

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
        Some("view") => view_cmd(std::env::args().skip(2).collect()),
        Some("serve") => serve_cmd(std::env::args().skip(2).collect()),
        Some("token") => {
            println!("{}", pairing::load_or_create()?.0);
            // stderr: stdout stays just the token, for scripts
            let fp = pairing::identity()?.fingerprint();
            eprintln!(
                "certificate fingerprint {}",
                headset_workspaces_transport::fingerprint_hex(&fp)
            );
            Ok(())
        }
        _ => {
            eprintln!(
                "usage:\n  headset-workspaces-server probe\n  \
                 headset-workspaces-server capture <output> [--frames N] [--shm] [--dump FILE.ppm]\n  \
                 headset-workspaces-server encode <output> [--frames N] [--fps N] [--bitrate KBPS] [--rc cbr|vbr|qvbr] [--quality Q] [--out FILE.hevc] [--dump LAST.ppm]\n  \
                 headset-workspaces-server view [--mode WxH@FPS] [--bitrate KBPS]   (HEVC to stdout; pipe into mpv)\n  \
                 headset-workspaces-server serve [--listen ADDR:PORT] [--mode WxH@FPS] [--bitrate KBPS] [--quality Q] [--scale S] [--max-monitors N] [--keep-physical]\n  \
                 headset-workspaces-server token   (print the pairing token clients must send)"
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
    let mut rc = encode::RateControl::Qvbr;
    let (mut quality, mut dump) = (Some(DEFAULT_QVBR_QUALITY), None);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--frames" => frames = it.next().context("--frames N")?.parse()?,
            "--fps" => fps = it.next().context("--fps N")?.parse()?,
            "--bitrate" => kbps = it.next().context("--bitrate KBPS")?.parse()?,
            "--rc" => rc = encode::RateControl::parse(&it.next().context("--rc cbr|vbr|qvbr")?)?,
            "--quality" => quality = Some(it.next().context("--quality 1-51")?.parse()?),
            "--dump" => {
                dump = Some(std::path::PathBuf::from(
                    it.next().context("--dump FILE.ppm")?,
                ))
            }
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
            target_kbps: None,
            quality,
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
    if let Some(path) = &dump {
        cap.dump_ppm(path)?; // source of the last encoded frame, for PSNR
        println!("dumped last source frame to {}", path.display());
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

fn parse_mode(s: &str) -> Result<backend::Mode> {
    let (size, rate) = s.split_once('@').context("mode is WxH@FPS")?;
    let (w, h) = size.split_once('x').context("mode is WxH@FPS")?;
    Ok(backend::Mode {
        width: w.parse()?,
        height: h.parse()?,
        refresh_mhz: rate.parse::<u32>()? * 1000,
    })
}

/// QVBR quality picked in M0 (TZ §4.7): text stays sharp, static screen ≈ 0.
const DEFAULT_QVBR_QUALITY: u32 = 25;

/// M0 end-to-end: headless monitor → capture → HEVC on stdout.
/// `server view | ffplay -fflags nobuffer -flags low_delay -framedrop -f hevc -`
///
/// Stopping removes the monitor right away (even on a static screen): that
/// makes the blocked capture fail, so the loop ends and prints stats.
fn view_cmd(args: Vec<String>) -> Result<()> {
    use backend::Position;
    use capture::{BufferKind, Capturer};
    use encode::{EncoderConfig, RateControl, VaapiEncoder};
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let mut it = args.into_iter();
    let (mut mode, mut kbps) = (parse_mode("1920x1080@60")?, 20_000u32);
    let (mut rc, mut target, mut quality) = (RateControl::Qvbr, None, Some(DEFAULT_QVBR_QUALITY));
    let (mut seconds, mut periodic_idr) = (None, true);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--mode" => mode = parse_mode(&it.next().context("--mode WxH@FPS")?)?,
            "--bitrate" => kbps = it.next().context("--bitrate KBPS")?.parse()?,
            "--rc" => rc = RateControl::parse(&it.next().context("--rc cbr|vbr|qvbr")?)?,
            "--target" => target = Some(it.next().context("--target KBPS")?.parse()?),
            "--quality" => quality = Some(it.next().context("--quality 1-51")?.parse()?),
            "--seconds" => {
                seconds = Some(Duration::from_secs_f64(
                    it.next().context("--seconds N")?.parse()?,
                ))
            }
            "--no-idr" => periodic_idr = false,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    let fps = mode.refresh_mhz / 1000;

    let stop = Arc::new(AtomicBool::new(false));
    let request_stop = {
        let stop = stop.clone();
        move || {
            stop.store(true, Ordering::SeqCst);
            cleanup::remove_all();
        }
    };
    ctrlc::set_handler(request_stop.clone())?;
    // ffplay closed → POLLERR on our end of the pipe, even with no frames to write.
    {
        let (stop, request_stop) = (stop.clone(), request_stop.clone());
        std::thread::spawn(move || {
            use rustix::event::{PollFd, PollFlags, Timespec, poll};
            let stdout = std::io::stdout();
            let timeout = Timespec {
                tv_sec: 0,
                tv_nsec: 200_000_000,
            };
            while !stop.load(Ordering::SeqCst) {
                let mut fds = [PollFd::new(&stdout, PollFlags::empty())];
                if poll(&mut fds, Some(&timeout)).is_ok()
                    && fds[0].revents().intersects(PollFlags::ERR | PollFlags::HUP)
                {
                    eprintln!("output pipe closed");
                    request_stop();
                }
            }
        });
    }

    let mut backend = HyprlandBackend::connect()?;
    // Directly right of the rightmost output, so the cursor can cross over.
    let right = backend
        .outputs()?
        .iter()
        .filter(|o| o.enabled)
        .map(|o| o.position.x + o.logical_size().0)
        .max()
        .unwrap_or(0);
    let name = backend.create_virtual_output(mode, Position { x: right, y: 0 }, 1.0)?;
    eprintln!(
        "created {} {}x{}@{fps} at {right},0",
        name.0, mode.width, mode.height
    );
    cleanup::track(&name);

    let result = (|| -> Result<()> {
        let _keepalive = keepalive::KeepAlive::start(&name.0)?;
        let mut cap = Capturer::new(&name.0, BufferKind::DmaBuf)?;
        let device = cap.device_path().context("no DMA-BUF device")?.to_owned();
        let (w, h) = (cap.constraints().width, cap.constraints().height);
        let mut enc = VaapiEncoder::new(
            &device,
            EncoderConfig {
                width: w,
                height: h,
                fps,
                bitrate_kbps: kbps,
                rate_control: rc,
                target_kbps: target,
                quality,
            },
        )?;
        eprintln!(
            "streaming {w}x{h} HEVC {rc:?} peak {kbps} kbps target {target:?} quality {quality:?}; close the player or Ctrl-C to stop"
        );

        let mut out = std::io::stdout().lock();
        let (mut intervals, mut enc_ms, mut bytes, mut frames) =
            (Vec::new(), Vec::new(), 0usize, 0u32);
        let (mut p_sizes, mut key_sizes) = (Vec::new(), Vec::new());
        let mut last = None;
        // Debug viewer only: periodic IDR so ffplay can (re)join at any time.
        let mut last_idr: Option<Instant> = None;
        let start = Instant::now();
        while !stop.load(Ordering::SeqCst) && seconds.is_none_or(|d| start.elapsed() < d) {
            let f = match cap.capture() {
                Ok(f) => f,
                Err(_) if stop.load(Ordering::SeqCst) => break, // output removed on purpose
                Err(e) => return Err(e),
            };
            if let Some(prev) = last.replace(f.ready) {
                intervals.push((f.ready - prev).as_secs_f64() * 1e3);
            }
            let force_idr =
                last_idr.is_none_or(|t| periodic_idr && t.elapsed() >= Duration::from_secs(2));
            let t0 = Instant::now();
            let packets = enc.encode(
                &cap.dmabuf().context("no dmabuf")?,
                f.ready.as_micros() as i64,
                force_idr,
            )?;
            enc_ms.push(t0.elapsed().as_secs_f64() * 1e3);
            frames += 1;
            for p in packets {
                if p.key {
                    last_idr = Some(Instant::now());
                    key_sizes.push(p.data.len() as f64 / 1024.0);
                } else {
                    p_sizes.push(p.data.len() as f64 / 1024.0);
                }
                bytes += p.data.len();
                // A raw Annex B parser only knows a frame ended when the next
                // start code arrives; on a quiet screen that's seconds later.
                // An AUD right after the frame closes it immediately.
                if out
                    .write_all(&p.data)
                    .and_then(|_| out.write_all(headset_workspaces_protocol::video::HEVC_AUD))
                    .and_then(|_| out.flush())
                    .is_err()
                {
                    request_stop();
                    break;
                }
            }
        }
        let secs = start.elapsed().as_secs_f64();
        eprintln!(
            "{frames} frames in {secs:.1}s, avg {:.2} Mbit/s",
            bytes as f64 * 8.0 / secs / 1e6
        );
        eprintln!("frame interval ms: {}", summary(&mut intervals));
        eprintln!("encode call ms: {}", summary(&mut enc_ms));
        let half = p_sizes.len() / 2;
        let steady_kib: f64 = p_sizes[half..].iter().sum();
        let steady_secs = secs / 2.0;
        eprintln!(
            "steady (2nd half): {:.2} Mbit/s, P-frame KiB: {}",
            steady_kib * 1024.0 * 8.0 / steady_secs / 1e6,
            summary(&mut p_sizes[half..].to_vec())
        );
        eprintln!("P-frame KiB (all): {}", summary(&mut p_sizes));
        eprintln!("key-frame KiB: {}", summary(&mut key_sizes));
        Ok(())
    })();
    stop.store(true, Ordering::SeqCst);
    cleanup::remove_all();
    result
}

/// Waits until a live Hyprland and its Wayland socket are there, and puts
/// `HYPRLAND_INSTANCE_SIGNATURE` / `WAYLAND_DISPLAY` into our environment —
/// a systemd user service gets neither, or stale ones from an earlier
/// session. Returns the instance signature. Must run before any other
/// thread starts (it sets environment variables).
fn wait_for_session() -> Result<String> {
    use backend::hyprland::HyprlandBackend;
    let runtime = std::path::PathBuf::from(
        std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?,
    );
    let mut said = false;
    loop {
        // The given instance if it answers, else the newest one that does.
        let given = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")
            .and_then(|_| HyprlandBackend::connect().ok())
            .filter(|h| h.alive());
        let hyprland = match given {
            Some(h) => Ok(h),
            None => HyprlandBackend::discover(),
        };
        let found = hyprland.as_ref().ok().and_then(|h| {
            let sig = h.instance_signature()?.to_owned();
            // Its own socket (lock file), else the given one, else the newest.
            let socket = h
                .wayland_display()
                .filter(|s| runtime.join(s).exists())
                .or_else(|| wayland_socket(&runtime))?;
            Some((sig, socket))
        });
        if let Some((sig, socket)) = found {
            for (var, value) in [
                ("HYPRLAND_INSTANCE_SIGNATURE", &sig),
                ("WAYLAND_DISPLAY", &socket),
            ] {
                if std::env::var(var).ok().as_ref() != Some(value) {
                    if std::env::var_os(var).is_some() {
                        tracing::info!("{var}: the given value is stale, using {value}");
                    }
                    // SAFETY: no other thread exists yet (see above).
                    unsafe { std::env::set_var(var, value) };
                }
            }
            tracing::info!("Hyprland {sig} on {socket}");
            return Ok(sig);
        }
        if !said {
            match &hyprland {
                Err(e) => tracing::info!("waiting for Hyprland: {e:#}"),
                Ok(_) => tracing::info!("waiting for Hyprland's Wayland socket"),
            }
            said = true;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// `$WAYLAND_DISPLAY` if its socket exists, else the newest `wayland-N`
/// socket in the runtime directory.
fn wayland_socket(runtime: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::FileTypeExt;
    if let Some(name) = std::env::var_os("WAYLAND_DISPLAY")
        && runtime.join(&name).exists()
    {
        return Some(name.to_string_lossy().into_owned());
    }
    std::fs::read_dir(runtime)
        .ok()?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("wayland-")
                && !name.ends_with(".lock")
                && e.file_type().is_ok_and(|t| t.is_socket())
        })
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
}

/// Resolves when that Hyprland instance stops answering (twice in a row,
/// 5 s apart): the server then exits with an error, and as a service is
/// restarted onto the new instance.
async fn hyprland_gone() {
    let mut misses = 0;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        let alive = tokio::task::spawn_blocking(|| {
            backend::hyprland::HyprlandBackend::connect().is_ok_and(|h| h.alive())
        })
        .await
        .unwrap_or(false);
        misses = if alive { 0 } else { misses + 1 };
        if misses >= 2 {
            return;
        }
    }
}

/// M1: QUIC server; a client gets one VR monitor while connected.
fn serve_cmd(args: Vec<String>) -> Result<()> {
    let mut it = args.into_iter();
    let mut listen: std::net::SocketAddr =
        format!("0.0.0.0:{}", headset_workspaces_protocol::DEFAULT_PORT).parse()?;
    let mut cfg = serve::ServeConfig {
        monitor: serve::MonitorDefaults {
            mode: parse_mode("1920x1080@60")?,
            scale: 1.0,
            peak_kbps: 20_000,
            quality: DEFAULT_QVBR_QUALITY,
        },
        max_monitors: 3,
        // Physical monitors go dark while a headset is connected (TZ §4.2).
        disable_physical: true,
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--listen" => listen = it.next().context("--listen ADDR:PORT")?.parse()?,
            "--mode" => cfg.monitor.mode = parse_mode(&it.next().context("--mode WxH@FPS")?)?,
            "--bitrate" => cfg.monitor.peak_kbps = it.next().context("--bitrate KBPS")?.parse()?,
            "--quality" => cfg.monitor.quality = it.next().context("--quality Q")?.parse()?,
            "--scale" => cfg.monitor.scale = it.next().context("--scale S")?.parse()?,
            "--max-monitors" => {
                cfg.max_monitors = it.next().context("--max-monitors N")?.parse()?
            }
            "--keep-physical" => cfg.disable_physical = false,
            other => anyhow::bail!("unknown argument {other}"),
        }
    }
    // As a systemd user service we may start before Hyprland and without
    // its environment: wait for it and find it ourselves.
    let instance = wait_for_session()?;
    // Never leave a stray monitor behind (TZ §4.2) — nor one a killed
    // earlier run left.
    cleanup::recover_leftovers();
    mic::remove_leftovers();
    ctrlc::set_handler(|| {
        cleanup::remove_all();
        std::process::exit(130);
    })?;
    let (token, token_path) = pairing::load_or_create()?;
    tracing::info!(
        "clients need the pairing token from {} (`headset-workspaces-server token`)",
        token_path.display()
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(async {
        tokio::select! {
            r = serve::serve(listen, cfg, token) => r,
            () = hyprland_gone() => {
                Err(anyhow::anyhow!("Hyprland {instance} went away"))
            }
        }
    });
    cleanup::remove_all();
    result
}
