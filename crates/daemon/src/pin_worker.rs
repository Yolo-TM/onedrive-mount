//! The task that runs pin syncs and outbox replays.
//!
//! A sync with a dead network can run for minutes inside rclone bisync. Run on
//! the mount loop it starved lifecycle events: `Suspending` sat in the queue,
//! the FUSE mounts stayed up, logind's inhibitor timed out and suspend froze
//! user space with clients stuck inside the mount. Everything that can take
//! that long therefore lives here, and the mount loop only sends commands.
//!
//! A cycle that has started always runs to the end; pausing only stops new ones
//! from starting (see [`WorkGate`]).

use std::sync::Arc;
use std::time::Duration;

use onedrive_rc_core::config::{Config, PinConfig};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::app::App;
use crate::notify::{self, Notifier};
use crate::outbox;
use crate::pin_command::PinCommand;
use crate::pin_syncer::PinSyncer;
use crate::pin_worker_handle::PinWorkerHandle;
use crate::pins::{self, Scheduler, Trigger};
use crate::pinwatch;
use crate::work_gate::WorkGate;

/// How often the pin scheduler is examined. Fine-grained relative to the pin
/// intervals so a debounced local change is acted on promptly rather than
/// waiting out the reconcile tick.
const PIN_TICK: Duration = Duration::from_secs(2);

const COMMAND_QUEUE: usize = 16;

pub struct PinWorker<S: PinSyncer> {
    app: Arc<App>,
    syncer: S,
    notifier: Notifier,
    scheduler: Scheduler,
    gate: watch::Receiver<WorkGate>,
}

impl<S: PinSyncer> PinWorker<S> {
    /// Start the worker. It stops after `shutdown` fires, once any sync in
    /// progress has finished.
    pub fn spawn(app: Arc<App>, syncer: S, mut shutdown: watch::Receiver<bool>) -> PinWorkerHandle {
        let (command_tx, mut commands) = mpsc::channel(COMMAND_QUEUE);
        let (gate_tx, gate) = watch::channel(WorkGate::default());

        let task = tokio::spawn(async move {
            // Unit tests drive this loop for real; they must not reach the
            // desktop.
            let notifier = if cfg!(test) {
                Notifier::disabled()
            } else {
                Notifier::connect().await
            };
            let mut worker = Self {
                app,
                syncer,
                notifier,
                scheduler: Scheduler::default(),
                gate,
            };
            worker.run(&mut commands, &mut shutdown).await;
        });

        PinWorkerHandle::new(command_tx, gate_tx, task)
    }

    async fn run(
        &mut self,
        commands: &mut mpsc::Receiver<PinCommand>,
        shutdown: &mut watch::Receiver<bool>,
    ) {
        // Watch the pinned directories so a save syncs in seconds rather than
        // at the next interval. Kept alive for as long as we run.
        let (mut pin_changes, mut _watchers) = pinwatch::watch(&self.app.config(), &self.app.paths);

        let mut pin_tick = tokio::time::interval(PIN_TICK);
        pin_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut reassert = tokio::time::interval(notify::REASSERT_INTERVAL);
        reassert.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }

                Some(command) = commands.recv() => match command {
                    PinCommand::ReloadPins => {
                        // The watched set follows the config, so rebuild it.
                        let config = self.app.config();
                        (pin_changes, _watchers) = pinwatch::watch(&config, &self.app.paths);
                        let names: Vec<String> = config
                            .enabled_remotes()
                            .flat_map(|r| r.pins.iter().map(|p| p.name.clone()))
                            .collect();
                        self.scheduler.retain(&names);
                        debug!(pins = names.len(), "pin watchers rebuilt");
                    }
                    other => self.handle(other).await,
                },

                _ = pin_tick.tick() => self.tick().await,

                Some(pin_name) = pin_changes.recv() => {
                    debug!(pin = %pin_name, "local change noticed");
                    self.scheduler.note_change(&pin_name, tokio::time::Instant::now());
                }

                _ = reassert.tick() => {
                    // The conflict is still open, so say so again. This is what
                    // makes the alert persist rather than fire once.
                    pins::reassert(&self.app, &mut self.notifier).await;
                }
            }
        }
        debug!("pin worker stopped");
    }

    async fn handle(&mut self, command: PinCommand) {
        match command {
            PinCommand::SyncAll(trigger) => self.sync_all(trigger).await,
            PinCommand::SyncPin(name) => {
                let config = self.app.config();
                match find_pin(&config, &name) {
                    Some((remote, pin)) => self.sync_one(&remote, &pin, Trigger::Manual).await,
                    None => debug!(pin = %name, "no matching pin to sync"),
                }
            }
            PinCommand::ReplayOutbox(only) => self.replay_outbox(only.as_deref()).await,
            PinCommand::ReloadPins => {}
        }
    }

    async fn tick(&mut self) {
        if !self.gate.borrow().is_open() {
            return;
        }
        let config = self.app.config();
        let now = tokio::time::Instant::now();

        // Debounced local changes first: they are the most recent intent, and
        // a sync covers the interval anyway.
        for name in self.scheduler.debounced(now) {
            if let Some((remote, pin)) = find_pin(&config, &name) {
                self.sync_one(&remote, &pin, Trigger::LocalChange).await;
            }
        }

        for (remote, name) in self.scheduler.due(&config, now) {
            match find_pin(&config, &name) {
                Some((remote, pin)) => self.sync_one(&remote, &pin, Trigger::Interval).await,
                None => debug!(remote = %remote, pin = %name, "pin vanished before its turn"),
            }
        }

        // Withdraw notifications whose conflict the user has dealt with.
        pins::resolve_finished(&self.app, &mut self.notifier).await;
    }

    async fn sync_all(&mut self, trigger: Trigger) {
        let config = self.app.config();
        for remote in config.enabled_remotes() {
            for pin in remote.pins.iter().filter(|p| p.enabled) {
                self.sync_one(&remote.name, pin, trigger).await;
            }
        }
    }

    /// The only place a cycle starts, so the suspend check cannot be skipped.
    async fn sync_one(&mut self, remote: &str, pin: &PinConfig, trigger: Trigger) {
        if self.gate.borrow().suspended {
            debug!(pin = %pin.name, "suspended; not starting a sync");
            return;
        }
        self.syncer
            .sync(&self.app, &mut self.notifier, remote, pin, trigger)
            .await;
        self.scheduler
            .mark_run(&pin.name, tokio::time::Instant::now());
    }

    /// Replay queued offline writes: every enabled remote on reconnect, or just
    /// `only` when asked for by name (`onedrive-rc outbox retry`).
    async fn replay_outbox(&mut self, only: Option<&str>) {
        let config = self.app.config();
        let paths = self.app.paths.clone();

        for remote in config
            .enabled_remotes()
            .filter(|r| only.is_none_or(|name| name == r.name))
        {
            if self.gate.borrow().suspended {
                debug!("suspended; not replaying the outbox");
                return;
            }
            match outbox::replay(
                &self.app,
                &mut self.notifier,
                remote,
                &paths,
                chrono::Utc::now(),
            )
            .await
            {
                Ok(stats) if stats.uploaded > 0 || stats.conflicted > 0 || stats.failed > 0 => {
                    info!(
                        remote = %remote.name,
                        uploaded = stats.uploaded,
                        conflicted = stats.conflicted,
                        failed = stats.failed,
                        "outbox replay finished"
                    );
                }
                Ok(_) => {}
                Err(e) => warn!(remote = %remote.name, error = %e, "outbox replay failed"),
            }
        }
    }
}

/// Find a pin and its remote by name.
fn find_pin(config: &Config, name: &str) -> Option<(String, PinConfig)> {
    config.enabled_remotes().find_map(|remote| {
        remote
            .pins
            .iter()
            .find(|p| p.enabled && p.name == name)
            .map(|p| (remote.name.clone(), p.clone()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeSyncer, test_app};

    struct Fixture {
        handle: PinWorkerHandle,
        syncer: FakeSyncer,
        _dir: tempfile::TempDir,
        _shutdown: watch::Sender<bool>,
    }

    fn fixture(sync_duration: Duration) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let config: Config = toml::from_str(
            r#"
            [[remote]]
            name = "od"
            mount_point = "~/OneDrive"

            [[remote.pin]]
            name = "keepass"
            remote_path = "Keepass"
            local_path = "~/keepass"
            "#,
        )
        .unwrap();
        let (app, _control_rx) = test_app(dir.path(), config);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let syncer = FakeSyncer::new(sync_duration);
        Fixture {
            handle: PinWorker::spawn(app, syncer.clone(), shutdown_rx),
            syncer,
            _dir: dir,
            _shutdown: shutdown_tx,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn no_sync_starts_while_suspended() {
        let f = fixture(Duration::from_secs(1));
        f.handle.set_suspended(true);

        f.handle.send(PinCommand::SyncAll(Trigger::Resume));
        f.handle.send(PinCommand::SyncPin("keepass".into()));
        // Several scheduler ticks: the never-synced pin is due on every one.
        tokio::time::sleep(PIN_TICK * 5).await;

        assert_eq!(f.syncer.started(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn syncing_resumes_once_the_gate_reopens() {
        let f = fixture(Duration::from_secs(1));
        f.handle.set_suspended(true);
        tokio::time::sleep(PIN_TICK * 2).await;

        f.handle.set_suspended(false);
        tokio::time::sleep(PIN_TICK * 2).await;

        assert!(f.syncer.started() >= 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_sync_finishes_even_if_the_machine_suspends() {
        let f = fixture(Duration::from_secs(120));
        f.handle.send(PinCommand::SyncAll(Trigger::Manual));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(f.syncer.started(), 1);

        f.handle.set_suspended(true);
        tokio::time::sleep(Duration::from_secs(200)).await;

        assert_eq!(f.syncer.finished(), 1);
        assert_eq!(f.syncer.started(), 1, "and no second one");
    }
}
