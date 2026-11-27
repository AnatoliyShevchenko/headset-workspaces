// Most of the backend is wired up in M0/M4; until then it is exercised by `probe` and tests.
#[allow(dead_code)]
mod backend;

use anyhow::Result;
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
        _ => {
            eprintln!("usage: headset-workspaces-server probe");
            std::process::exit(2);
        }
    }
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
