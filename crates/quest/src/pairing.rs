//! Finding servers on the LAN and pairing with one from the panel: a
//! worker thread runs the search / the pairing exchange, the panel shows
//! where it stands and sends the PIN the user typed.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use headset_workspaces_transport::pair::{Found, PairStep, Paired, discover, pair};
use log::{info, warn};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// Shown to the server (desktop notification, devices list).
const DEVICE: &str = "Quest 3";

/// What the panel shows while searching / pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairView {
    Searching,
    Found(Vec<Found>),
    Connecting(String),
    /// Server name, attempts left, code to compare.
    EnterPin {
        name: String,
        attempts: u8,
        code: String,
    },
    Failed(String),
}

#[derive(Default)]
pub struct Pairing {
    view: Arc<Mutex<Option<PairView>>>,
    pins: Option<UnboundedSender<String>>,
    done_rx: Option<Receiver<(Paired, Found)>>,
}

impl Pairing {
    pub fn view(&self) -> Option<PairView> {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(view: &Mutex<Option<PairView>>, v: Option<PairView>) {
        *view.lock().unwrap_or_else(|e| e.into_inner()) = v;
    }

    /// Looks for servers (2 s); the result replaces the view.
    pub fn search(&mut self) {
        self.cancel();
        Self::set(&self.view, Some(PairView::Searching));
        let view = self.view.clone();
        let _ = std::thread::Builder::new()
            .name("discovery".into())
            .spawn(move || {
                let v = match discover(Duration::from_secs(2)) {
                    Ok(found) => {
                        info!("discovery: {} server(s)", found.len());
                        PairView::Found(found)
                    }
                    Err(e) => PairView::Failed(format!("поиск: {e:#}")),
                };
                // Unless cancelled meanwhile.
                let mut cur = view.lock().unwrap_or_else(|e| e.into_inner());
                if *cur == Some(PairView::Searching) {
                    *cur = Some(v);
                }
            });
    }

    /// Starts pairing with a server found by `search`.
    pub fn pair(&mut self, found: Found) {
        self.cancel();
        let (pin_tx, mut pin_rx) = unbounded_channel();
        let (done_tx, done_rx): (Sender<(Paired, Found)>, _) = channel();
        self.pins = Some(pin_tx);
        self.done_rx = Some(done_rx);
        Self::set(&self.view, Some(PairView::Connecting(found.name.clone())));
        let view = self.view.clone();
        let _ = std::thread::Builder::new()
            .name("pairing".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => return warn!("pairing: tokio: {e}"),
                };
                let name = found.name.clone();
                let result = rt.block_on(pair(
                    found.addr,
                    Some(found.fingerprint),
                    DEVICE,
                    &mut pin_rx,
                    |step| {
                        let v = match step {
                            PairStep::Connecting => PairView::Connecting(name.clone()),
                            PairStep::EnterPin { attempts, code } => PairView::EnterPin {
                                name: name.clone(),
                                attempts,
                                code,
                            },
                        };
                        Self::set(&view, Some(v));
                    },
                ));
                match result {
                    Ok(paired) => {
                        Self::set(&view, None);
                        let _ = done_tx.send((paired, found));
                    }
                    Err(e) => {
                        warn!("pairing with {name}: {e:#}");
                        // A cancel (pins dropped) closes the view itself.
                        let mut cur = view.lock().unwrap_or_else(|e| e.into_inner());
                        if cur.is_some() {
                            *cur = Some(PairView::Failed(format!("{e:#}")));
                        }
                    }
                }
            });
    }

    pub fn submit_pin(&self, pin: String) {
        if let Some(tx) = &self.pins {
            let _ = tx.send(pin);
        }
    }

    /// Closes the pairing view (an exchange in progress is abandoned).
    pub fn cancel(&mut self) {
        self.pins = None;
        Self::set(&self.view, None);
    }

    /// A pairing that just succeeded.
    pub fn take_paired(&mut self) -> Option<(Paired, Found)> {
        self.done_rx.as_ref()?.try_recv().ok()
    }
}
