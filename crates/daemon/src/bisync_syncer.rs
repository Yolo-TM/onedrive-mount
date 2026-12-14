use std::sync::Arc;

use onedrive_rc_core::config::PinConfig;

use crate::app::App;
use crate::notify::Notifier;
use crate::pin_syncer::PinSyncer;
use crate::pins::{self, Trigger};

/// The real thing: snapshot, then rclone bisync.
pub struct BisyncSyncer;

impl PinSyncer for BisyncSyncer {
    async fn sync(
        &self,
        app: &Arc<App>,
        notifier: &mut Notifier,
        remote: &str,
        pin: &PinConfig,
        trigger: Trigger,
    ) {
        pins::cycle(app, notifier, remote, pin, trigger).await;
    }
}
