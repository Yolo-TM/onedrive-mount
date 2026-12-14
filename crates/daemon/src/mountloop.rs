//! The task that owns the mount supervisor.
//!
//! Separated from the main daemon loop on purpose. The supervisor holds process
//! handles and must stay on one task; the main loop must never block on
//! anything mount-related, since a hung FUSE mount freezing the event loop is
//! exactly the old daemon's finding 2. The two communicate only through
//! channels and an `RwLock`ed status snapshot.
//!
//! This task is also where lifecycle events land, because every one of them
//! (suspend, resume, network, lock) ultimately means "do something to the
//! mounts".
//!
//! Nothing here may run for long. Syncs and outbox replays live on the pin
//! worker (`pin_worker.rs`); this loop only sends it commands. Otherwise a sync
//! stuck on a dead network delays `Suspending` past logind's inhibitor window.

use std::sync::Arc;
use std::time::Duration;

use onedrive_rc_core::ipc::NetworkState;
use onedrive_rc_core::state::DaemonState;
use onedrive_rc_core::{Code, log as corelog};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::app::{App, Control};
use crate::bisync_syncer::BisyncSyncer;
use crate::lifecycle::{self, Event};
use crate::mount::Supervisor;
use crate::pin_command::PinCommand;
use crate::pin_worker::PinWorker;
use crate::pin_worker_handle::PinWorkerHandle;
use crate::pins::Trigger;

/// How often the supervisor reconciles: checks children, probes liveness, and
/// starts anything that should be running.
///
/// 15s is what the old daemon used, and the interval was never the problem —
/// the problem was that the probe could block forever and that a dead mount had
/// nobody responsible for restarting it. Both are fixed in `mount.rs`.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);

/// After resuming, wait this long before touching anything. The network stack
/// needs a moment, and probing into a half-restored interface just produces
/// noise and a spurious restart.
const RESUME_SETTLE: Duration = Duration::from_secs(3);

/// How often to check whether any remote's index is due for a full crawl.
/// Coarse on purpose — crawl intervals are measured in hours — this is just
/// how promptly a newly-elapsed interval is noticed.
const INDEX_CHECK_INTERVAL: Duration = Duration::from_secs(600);

pub async fn run(
    app: Arc<App>,
    control_rx: mpsc::Receiver<Control>,
    shutdown: watch::Receiver<bool>,
) {
    let lifecycle_rx = lifecycle::subscribe().await;
    let supervisor = Supervisor::new(app.paths.clone());
    let pins = PinWorker::spawn(Arc::clone(&app), BisyncSyncer, shutdown.clone());

    drive(app, control_rx, shutdown, lifecycle_rx, supervisor, &pins).await;

    // A sync that is mid-flight is allowed to finish rather than being killed
    // halfway through a bisync.
    pins.finish().await;
}

/// The loop itself, with its inputs injected so tests can drive it.
async fn drive(
    app: Arc<App>,
    mut control_rx: mpsc::Receiver<Control>,
    mut shutdown: watch::Receiver<bool>,
    mut lifecycle_rx: mpsc::Receiver<Event>,
    mut supervisor: Supervisor,
    pins: &PinWorkerHandle,
) {
    let mut reconcile = tokio::time::interval(RECONCILE_INTERVAL);
    reconcile.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut index_tick = tokio::time::interval(INDEX_CHECK_INTERVAL);
    index_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Hold a sleep inhibitor so logind gives us a window before suspending.
    // Optional: without it we simply get no warning, and the resume path
    // re-probes everything anyway.
    let system_bus = zbus::Connection::system().await.ok();
    let mut inhibitor = match &system_bus {
        Some(conn) => lifecycle::inhibit_sleep(conn).await,
        None => None,
    };

    // `Unknown` until NetworkManager tells us otherwise. Treated as online so a
    // machine without NM still works.
    let mut online = true;
    let mut suspended = false;
    // Set on resume: nothing judges the mounts before this moment.
    let mut settle_until: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            // Lifecycle first: when a tick and `Suspending` are both ready, the
            // mounts must be released before anything else gets a turn.
            biased;

            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }

            Some(first) = lifecycle_rx.recv() => {
                let mut backlog = vec![first];
                while let Ok(event) = lifecycle_rx.try_recv() {
                    backlog.push(event);
                }
                for event in lifecycle::coalesce(backlog) {
                    match event {
                    Event::Suspending => {
                        suspended = true;
                        settle_until = None;
                        pins.set_suspended(true);
                        app.notifier().watchdog_suspend();
                        app.set_daemon_state(DaemonState::Suspending);
                        // Checkpoint only. A sync here would not fit inside
                        // logind's delay window, and being killed halfway
                        // through one is worse than not starting it.
                        if let Err(e) = app.with_store(|s| s.heartbeat(chrono::Utc::now())) {
                            debug!(error = %e, "could not checkpoint before suspend");
                        }
                        app.event(corelog::Level::Info, None, "lifecycle", "suspending");

                        // Detach the FUSE mounts: a mount that is frozen or
                        // hung on the network blocks its clients where the
                        // freezer cannot reach them, and suspend then fails
                        // and retries for minutes.
                        supervisor.release_for_suspend(lifecycle::INHIBIT_BUDGET).await;
                        for remote in &app.config().remotes {
                            app.set_mount_status(&remote.name, supervisor.status(&remote.name));
                        }
                        // Done: let logind suspend now instead of waiting out
                        // its delay. A new one is taken on resume.
                        inhibitor = None;
                    }

                    Event::Resumed => {
                        suspended = false;
                        pins.set_suspended(false);
                        app.notifier().watchdog_resume();
                        info!("resumed; re-checking mounts");
                        app.event(corelog::Level::Info, None, "lifecycle", "resumed from suspend");

                        if inhibitor.is_none()
                            && let Some(conn) = &system_bus
                        {
                            inhibitor = lifecycle::inhibit_sleep(conn).await;
                        }

                        // Let the network settle before judging anything,
                        // without blocking the loop while it does.
                        settle_until = Some(tokio::time::Instant::now() + RESUME_SETTLE);
                    }

                    Event::NetworkOnline => {
                        if !online {
                            info!("network is up");
                            app.event(corelog::Level::Info, None, "lifecycle", "network is up");
                        }
                        online = true;
                        pins.set_online(true);
                        app.set_network(NetworkState::Online);
                        if !suspended {
                            reconcile_now(&app, &mut supervisor).await;
                            supervisor.refresh_all().await;
                            pins.send(PinCommand::SyncAll(Trigger::Reconnect));
                            pins.send(PinCommand::ReplayOutbox(None));
                        }
                    }

                    Event::NetworkOffline => {
                        if online {
                            info!(
                                code = Code::Offline.as_str(),
                                "network is down; pausing remote work"
                            );
                            app.event(
                                corelog::Level::Info,
                                Some(Code::Offline),
                                "lifecycle",
                                "network is down; remote work deferred",
                            );
                        }
                        online = false;
                        pins.set_online(false);
                        app.set_network(NetworkState::Offline);
                        // The mount is deliberately left up: reads of cached
                        // files keep working, and tearing it down would make
                        // the directory vanish from under the user.
                    }

                    Event::ScreenLocked => {
                        // The best available signal for "the user has finished",
                        // which makes it a good moment to push a database they
                        // just edited.
                        if !suspended && online {
                            pins.send(PinCommand::SyncAll(Trigger::ScreenLock));
                        }
                    }

                    Event::ScreenUnlocked => debug!("screen unlocked"),
                    }
                }
            }

            _ = wait_until(settle_until) => {
                settle_until = None;
                // A mount that survived the suspend still has stale
                // directory listings; dir_cache_time is 3 days.
                reconcile_now(&app, &mut supervisor).await;
                supervisor.refresh_all().await;
                if online {
                    pins.send(PinCommand::SyncAll(Trigger::Resume));
                }
            }

            _ = reconcile.tick() => {
                if suspended || settle_until.is_some() {
                    debug!("suspended or settling; not touching mounts");
                    continue;
                }
                if !online {
                    // Mounting with no network just burns retries on DNS
                    // failures, which is most of what filled the old log.
                    debug!("offline; deferring mount work");
                    continue;
                }
                reconcile_now(&app, &mut supervisor).await;
            }

            Some(control) = control_rx.recv() => {
                match control {
                    Control::SyncPins { pin } => pins.send(match pin {
                        Some(name) => PinCommand::SyncPin(name),
                        None => PinCommand::SyncAll(Trigger::Manual),
                    }),

                    Control::ReloadPins => pins.send(PinCommand::ReloadPins),

                    Control::Remount { remote } => {
                        let config = app.config();
                        for name in remotes_or_all(&config, remote) {
                            supervisor.force_remount(&name).await;
                            app.set_mount_status(&name, supervisor.status(&name));
                        }
                        // Bring them straight back up rather than waiting for
                        // the next tick — the user asked for this.
                        reconcile_now(&app, &mut supervisor).await;
                    }

                    Control::Mount { remote } => {
                        let config = app.config();
                        for name in remotes_or_all(&config, remote) {
                            supervisor.mount_now(&name);
                        }
                        reconcile_now(&app, &mut supervisor).await;
                    }

                    Control::Unmount { remote } => {
                        let config = app.config();
                        for name in remotes_or_all(&config, remote) {
                            supervisor.unmount_now(&name).await;
                            app.set_mount_status(&name, supervisor.status(&name));
                        }
                    }

                    // A crawl takes minutes. Run inline it would hold this loop,
                    // so a remount, an unmount or the suspend handler would
                    // wait behind it.
                    Control::IndexRefresh => spawn_crawl(&app),

                    Control::OutboxRetry { remote } => pins.send(PinCommand::ReplayOutbox(remote)),
                }
            }

            _ = index_tick.tick() => {
                if !suspended && online {
                    let app = Arc::clone(&app);
                    tokio::spawn(async move { crawl_due_remotes(&app).await });
                }
            }
        }
    }

    info!("stopping mounts");
    supervisor.stop_all().await;
    for remote in app.config().remotes.iter() {
        app.set_mount_status(&remote.name, supervisor.status(&remote.name));
    }
    debug!("mount supervisor stopped");
}

/// Completes at `deadline`, or never when there is none.
async fn wait_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Reconcile once and publish the result where `status` can read it.
async fn reconcile_now(app: &Arc<App>, supervisor: &mut Supervisor) {
    let config = app.config();
    supervisor
        .reconcile(&config.remotes, config.daemon.rclone_log_level)
        .await;

    let names: Vec<String> = config.remotes.iter().map(|r| r.name.clone()).collect();
    for name in &names {
        app.set_mount_status(name, supervisor.status(name));
    }
    app.retain_mount_status(&names);

    // Keep the daemon state honest, so `systemctl status` and `onedrive-rc
    // status` agree about whether anything is wrong.
    let state = if config.remotes.is_empty() {
        DaemonState::Starting
    } else if supervisor.any_unhealthy() {
        DaemonState::Degraded
    } else {
        DaemonState::Online
    };
    app.set_daemon_state(state);

    // Surface a mount failure as an event, so it shows up in the TUI and in
    // `onedrive-rc log` rather than only in the status snapshot.
    for name in &names {
        let status = supervisor.status(name);
        if let Some(error) = &status.error {
            warn!(
                remote = %name,
                subject = %format!("mount/{name}"),
                code = status.code.map(|c| c.as_str()).unwrap_or(""),
                "{error}"
            );
        }
    }
}

/// Crawl every enabled remote, unconditionally. What `onedrive-rc index
/// refresh` asks for.
async fn crawl_all(app: &Arc<App>) {
    // One crawl at a time: a second request while one runs would only repeat
    // the same minutes of listing against OneDrive's rate limit.
    if !app.begin_crawl() {
        debug!("a crawl is already running; skipping");
        return;
    }
    let config = app.config();
    for remote in config.enabled_remotes() {
        crawl_one(app, remote).await;
    }
    app.end_crawl();
}

/// Crawl in the background so the supervisor loop stays responsive.
fn spawn_crawl(app: &Arc<App>) {
    let app = Arc::clone(app);
    tokio::spawn(async move { crawl_all(&app).await });
}

/// The named remote, or every enabled one when none is named.
fn remotes_or_all(
    config: &onedrive_rc_core::config::Config,
    remote: Option<String>,
) -> Vec<String> {
    match remote {
        Some(name) => vec![name],
        None => config.enabled_remotes().map(|r| r.name.clone()).collect(),
    }
}

/// Crawl only the remotes whose `full_crawl_interval` has actually elapsed.
///
/// Staleness is judged against one shared `last_full_crawl` timestamp rather
/// than one per remote — the same simplification `App::status_report` already
/// makes for the same reason: a single-remote setup is the common case, and a
/// per-remote clock is more bookkeeping than today's index actually needs.
async fn crawl_due_remotes(app: &Arc<App>) {
    let config = app.config();
    let Some(shortest) = config
        .enabled_remotes()
        .map(|r| r.index.full_crawl_interval.as_secs())
        .min()
    else {
        return;
    };

    let last_crawl = app
        .with_store(|s| s.index_stats())
        .ok()
        .and_then(|i| i.last_crawl);
    let due = match last_crawl {
        None => true,
        Some(last) => (chrono::Utc::now() - last).num_seconds() > shortest as i64,
    };
    if due {
        crawl_all(app).await;
    }
}

async fn crawl_one(app: &Arc<App>, remote: &onedrive_rc_core::config::RemoteConfig) {
    let subject = format!("index/{}", remote.name);
    match crate::index::crawl_remote(remote, &app.paths).await {
        Ok(nodes) => {
            let result = app.with_store(|s| crate::index::apply_crawl(s, &remote.name, &nodes));
            match result {
                Ok(stats) => {
                    debug!(remote = %remote.name, ?stats, "index crawl complete");
                    app.event(
                        corelog::Level::Info,
                        None,
                        &subject,
                        &format!(
                            "crawl complete: {} files, {} dirs, {} removed",
                            stats.files, stats.dirs, stats.removed
                        ),
                    );
                }
                Err(e) => warn!(remote = %remote.name, error = %e, "could not apply the crawl"),
            }
        }
        Err(e) => {
            let msg = format!("{e:#}");
            warn!(remote = %remote.name, subject = %subject, "{msg}");
            app.event(corelog::Level::Warn, Some(Code::Internal), &subject, &msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::test_support::{FakeSyncer, test_app};
    use onedrive_rc_core::config::Config;

    #[test]
    fn resume_settles_before_judging_a_mount() {
        // Shorter than the probe timeout, so a resume cannot be mistaken for a
        // hang, but long enough for an interface to come back.
        assert!(RESUME_SETTLE < Duration::from_secs(10));
        assert!(RESUME_SETTLE >= Duration::from_secs(1));
    }

    #[tokio::test]
    async fn reconciling_an_empty_config_reports_starting() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _rx) = test_app(dir.path(), Config::default());
        let mut supervisor = Supervisor::new(app.paths.clone());

        reconcile_now(&app, &mut supervisor).await;

        let daemon = app.with_store(|s| s.daemon()).unwrap().unwrap();
        assert_eq!(daemon.state, DaemonState::Starting);
    }

    /// A configured remote that is not mounted must read as degraded, not
    /// online — that honesty is what makes `status` worth trusting.
    #[tokio::test]
    async fn an_unmounted_remote_marks_the_daemon_degraded() {
        let dir = tempfile::tempdir().unwrap();
        let config: Config = toml::from_str(
            r#"
            [[remote]]
            name = "od"
            mount_point = "~/OneDrive"
            "#,
        )
        .unwrap();
        let (app, _rx) = test_app(dir.path(), config);
        let mut supervisor = Supervisor::new(app.paths.clone());

        // `rclone` will fail for a remote that does not exist in rclone.conf,
        // which is the point: the failure has to be visible.
        reconcile_now(&app, &mut supervisor).await;

        let report = app.status_report().unwrap();
        assert_eq!(report.remotes.len(), 1);
        assert_ne!(
            report.remotes[0].state,
            onedrive_rc_core::ipc::MountState::Mounted,
            "a remote that cannot mount must not claim to be mounted"
        );
    }

    #[tokio::test]
    async fn the_loop_stops_when_told_to() {
        let dir = tempfile::tempdir().unwrap();
        let (app, control_rx) = test_app(dir.path(), Config::default());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = tokio::spawn(run(app, control_rx, shutdown_rx));
        // Give it a moment to reach its select!, then ask it to stop.
        tokio::time::sleep(Duration::from_millis(200)).await;
        shutdown_tx.send(true).unwrap();

        let stopped = tokio::time::timeout(Duration::from_secs(30), handle).await;
        assert!(stopped.is_ok(), "the mount loop must shut down promptly");
    }

    // -- suspend and resume ---------------------------------------------------

    /// A running loop with one fake "mount" (a `sleep` process) and a pin sync
    /// that is still in flight.
    struct Suspendable {
        lifecycle_tx: mpsc::Sender<Event>,
        pins: Arc<PinWorkerHandle>,
        syncer: FakeSyncer,
        mount_pid: u32,
        loop_task: tokio::task::JoinHandle<()>,
        _dir: tempfile::TempDir,
        _shutdown: watch::Sender<bool>,
    }

    impl Suspendable {
        /// `queued` events are in the channel before the loop first looks.
        async fn start(sync_duration: Duration, queued: &[Event]) -> Self {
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
            let (app, control_rx) = test_app(dir.path(), config);
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let (lifecycle_tx, lifecycle_rx) = mpsc::channel(32);
            for event in queued {
                lifecycle_tx.send(*event).await.unwrap();
            }

            let child = tokio::process::Command::new("sleep")
                .arg("60")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let mount_pid = child.id().unwrap();
            let mut supervisor = Supervisor::new(app.paths.clone());
            supervisor.adopt_for_test("od", child, dir.path().join("mnt"));

            let syncer = FakeSyncer::new(sync_duration);
            let pins = Arc::new(PinWorker::spawn(
                Arc::clone(&app),
                syncer.clone(),
                shutdown_rx.clone(),
            ));
            let loop_task = {
                let pins = Arc::clone(&pins);
                tokio::spawn(async move {
                    drive(
                        app,
                        control_rx,
                        shutdown_rx,
                        lifecycle_rx,
                        supervisor,
                        &pins,
                    )
                    .await;
                })
            };
            Self {
                lifecycle_tx,
                pins,
                syncer,
                mount_pid,
                loop_task,
                _dir: dir,
                _shutdown: shutdown_tx,
            }
        }

        fn mount_is_running(&self) -> bool {
            std::path::Path::new(&format!("/proc/{}", self.mount_pid)).exists()
        }

        async fn wait_for(&self, what: &str, condition: impl Fn(&Self) -> bool, limit: Duration) {
            let began = Instant::now();
            while !condition(self) {
                assert!(began.elapsed() < limit, "timed out waiting for {what}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    impl Drop for Suspendable {
        fn drop(&mut self) {
            self.loop_task.abort();
        }
    }

    #[tokio::test]
    async fn suspending_releases_the_mounts_in_time_while_a_sync_is_running() {
        let t = Suspendable::start(Duration::from_secs(30), &[]).await;
        t.wait_for(
            "the first sync to start",
            |t| t.syncer.started() == 1,
            Duration::from_secs(5),
        )
        .await;
        assert!(t.mount_is_running());

        let began = Instant::now();
        t.lifecycle_tx.send(Event::Suspending).await.unwrap();
        t.wait_for(
            "the mount to be released",
            |t| !t.mount_is_running(),
            lifecycle::INHIBIT_BUDGET,
        )
        .await;

        assert!(began.elapsed() < lifecycle::INHIBIT_BUDGET);
        assert_eq!(
            t.syncer.finished(),
            0,
            "the sync is left to finish by itself"
        );
    }

    #[tokio::test]
    async fn no_sync_starts_between_suspending_and_resumed() {
        let t = Suspendable::start(Duration::from_millis(10), &[]).await;
        t.wait_for(
            "the first sync to finish",
            |t| t.syncer.finished() == 1,
            Duration::from_secs(5),
        )
        .await;

        t.lifecycle_tx.send(Event::Suspending).await.unwrap();
        t.wait_for(
            "the mount to be released",
            |t| !t.mount_is_running(),
            lifecycle::INHIBIT_BUDGET,
        )
        .await;

        t.pins.send(PinCommand::SyncAll(Trigger::ScreenLock));
        t.pins.send(PinCommand::SyncPin("keepass".into()));
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert_eq!(t.syncer.started(), 1);
        assert!(t.pins.gate().suspended);
    }

    #[tokio::test]
    async fn a_stale_suspending_followed_by_resumed_does_not_tear_the_mounts_down() {
        // Both are already queued, as when the loop was too busy to read
        // `Suspending` before the machine woke up again.
        let t = Suspendable::start(
            Duration::from_millis(10),
            &[Event::Suspending, Event::Resumed],
        )
        .await;

        // Short of RESUME_SETTLE, so nothing has reconciled yet either.
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert!(t.mount_is_running(), "the mount must not be flapped");
        assert!(!t.pins.gate().suspended);
        assert!(t.syncer.started() >= 1, "and work carries on");
    }

    // -- index crawling ------------------------------------------------------

    /// An app configured with a real local `alias` remote — the same trick
    /// the safety matrix uses: no credentials or network needed, same code
    /// paths as OneDrive. The rclone.conf is written after construction,
    /// against the `Paths` the app itself derived from `home`.
    fn app_with_alias_remote(
        home: &std::path::Path,
        remote_dir: &std::path::Path,
    ) -> (Arc<App>, mpsc::Receiver<Control>) {
        let config: Config = toml::from_str(&format!(
            r#"
            [[remote]]
            name = "stand-in"
            mount_point = "{home}/OneDrive"
            "#,
            home = home.display(),
        ))
        .unwrap();
        let (app, control_rx) = test_app(home, config);

        std::fs::create_dir_all(app.paths.rclone_config().parent().unwrap()).unwrap();
        std::fs::write(
            app.paths.rclone_config(),
            format!(
                "[stand-in]\ntype = alias\nremote = {}\n",
                remote_dir.display()
            ),
        )
        .unwrap();

        (app, control_rx)
    }

    #[tokio::test]
    async fn crawl_all_populates_the_index_for_every_enabled_remote() {
        let dir = tempfile::tempdir().unwrap();
        let remote_dir = dir.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();
        std::fs::write(remote_dir.join("notes.txt"), "hi").unwrap();

        let (app, _control_rx) = app_with_alias_remote(&dir.path().join("home"), &remote_dir);

        crawl_all(&app).await;

        let stats = app.with_store(|s| s.index_stats()).unwrap();
        assert_eq!(stats.files, 1);
        assert!(stats.last_crawl.is_some());
    }

    #[tokio::test]
    async fn a_never_crawled_remote_is_always_due() {
        let dir = tempfile::tempdir().unwrap();
        let remote_dir = dir.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();

        let (app, _control_rx) = app_with_alias_remote(&dir.path().join("home"), &remote_dir);

        crawl_due_remotes(&app).await;
        assert!(
            app.with_store(|s| s.index_stats())
                .unwrap()
                .last_crawl
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_recently_crawled_remote_is_not_crawled_again() {
        let dir = tempfile::tempdir().unwrap();
        let remote_dir = dir.path().join("remote");
        std::fs::create_dir_all(&remote_dir).unwrap();
        std::fs::write(remote_dir.join("notes.txt"), "hi").unwrap();

        let (app, _control_rx) = app_with_alias_remote(&dir.path().join("home"), &remote_dir);

        crawl_all(&app).await;
        let first = app.with_store(|s| s.index_stats()).unwrap().last_crawl;

        // A deletion that a second crawl would notice, if one ran.
        std::fs::remove_file(remote_dir.join("notes.txt")).unwrap();
        crawl_due_remotes(&app).await;

        let stats = app.with_store(|s| s.index_stats()).unwrap();
        assert_eq!(stats.last_crawl, first, "the interval has not elapsed yet");
        assert_eq!(stats.files, 1, "so the stale entry must still be there");
    }
}
