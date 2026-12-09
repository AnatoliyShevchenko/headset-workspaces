//! Log to logcat and to a file next to the config, so what happened before a
//! drop or a crash survives logcat's small ring buffer and reboots:
//! `/sdcard/Android/data/dev.headsetworkspaces.quest/files/logs/session.log`
//! (`adb pull` works without root). The last few launches are kept
//! (`session.log.1`, …); each file is capped.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{Log, Metadata, Record};

/// Launches kept: session.log plus this many older ones.
const KEEP: usize = 3;
/// Per file; past it the rest of the launch goes to logcat only.
const MAX_BYTES: u64 = 8 << 20; // ≈ 7 h at the usual ~4 lines/s

struct Tee {
    logcat: android_logger::AndroidLogger,
    file: Mutex<Option<(File, u64)>>,
}

impl Log for Tee {
    fn enabled(&self, m: &Metadata) -> bool {
        self.logcat.enabled(m)
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        self.logcat.log(r);
        let mut slot = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let Some((file, written)) = slot.as_mut() else {
            return;
        };
        let line = format!("{} {:5} {}: {}\n", stamp(), r.level(), r.target(), r.args());
        if *written + line.len() as u64 > MAX_BYTES {
            let _ = file.write_all(b"... log size limit reached, rest in logcat only\n");
            *slot = None;
            return;
        }
        if file.write_all(line.as_bytes()).is_ok() {
            *written += line.len() as u64;
        }
    }

    fn flush(&self) {
        if let Some((f, _)) = self.file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = f.flush();
        }
    }
}

/// Installs the logger: logcat right away, the file once `dir` is known.
pub fn init(dir: Option<&Path>) {
    let config = android_logger::Config::default()
        .with_tag("headset-ws")
        .with_max_level(log::LevelFilter::Debug);
    let file = dir.and_then(open);
    let tee = Tee {
        logcat: android_logger::AndroidLogger::new(config),
        file: Mutex::new(file.map(|f| (f, 0))),
    };
    if log::set_boxed_logger(Box::new(tee)).is_ok() {
        log::set_max_level(log::LevelFilter::Debug);
    }
    // Panics go to the file too (the default hook only prints to stderr,
    // which Android drops).
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("PANIC: {info}");
        log::logger().flush();
        default(info);
    }));
}

/// Rotates the old logs and opens a fresh one; None if anything fails
/// (logging must never stop the app).
fn open(dir: &Path) -> Option<File> {
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).ok()?;
    let name = |i: usize| {
        if i == 0 {
            logs.join("session.log")
        } else {
            logs.join(format!("session.log.{i}"))
        }
    };
    for i in (0..KEEP).rev() {
        let _ = std::fs::rename(name(i), name(i + 1));
    }
    File::create(name(0)).ok()
}

/// UTC wall clock, `HH:MM:SS.mmm` — matches the server's log times.
fn stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let s = now.as_secs() % 86_400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        now.subsec_millis()
    )
}
