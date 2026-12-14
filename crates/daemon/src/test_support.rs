//! Helpers shared by unit tests across modules.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use onedrive_rc_core::VERSION;
use onedrive_rc_core::config::{Config, PinConfig};
use onedrive_rc_core::paths::Paths;
use onedrive_rc_core::state::Store;
use tokio::sync::mpsc;

use crate::app::{App, Control};
use crate::notify;
use crate::pin_syncer::PinSyncer;
use crate::pins::Trigger;
use crate::sdnotify::Notifier;

/// A pin sync that takes as long as the test chooses and counts how often it
/// started and ended.
#[derive(Clone)]
pub struct FakeSyncer {
    duration: Duration,
    started: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

impl FakeSyncer {
    pub fn new(duration: Duration) -> Self {
        Self {
            duration,
            started: Arc::default(),
            finished: Arc::default(),
        }
    }

    pub fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    pub fn finished(&self) -> usize {
        self.finished.load(Ordering::SeqCst)
    }
}

impl PinSyncer for FakeSyncer {
    async fn sync(
        &self,
        _: &Arc<App>,
        _: &mut notify::Notifier,
        _: &str,
        _: &PinConfig,
        _: Trigger,
    ) {
        self.started.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(self.duration).await;
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}

pub fn test_app(home: &Path, config: Config) -> (Arc<App>, mpsc::Receiver<Control>) {
    let paths = Paths::rooted(home);
    let store = Store::open(&paths.state_db()).unwrap();
    store
        .daemon_started(std::process::id(), VERSION, chrono::Utc::now())
        .unwrap();
    let (reload_tx, _reload_rx) = mpsc::channel(1);
    let (control_tx, control_rx) = mpsc::channel(1);
    (
        Arc::new(App::new(
            paths,
            store,
            config,
            None,
            Notifier::from_env(),
            reload_tx,
            control_tx,
        )),
        control_rx,
    )
}
