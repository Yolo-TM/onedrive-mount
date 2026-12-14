use std::future::Future;
use std::sync::Arc;

use onedrive_rc_core::config::PinConfig;

use crate::app::App;
use crate::notify::Notifier;
use crate::pins::Trigger;

/// Runs one sync cycle for a pin.
///
/// A trait only so tests can substitute a sync that takes as long as they
/// choose; production always uses [`crate::bisync_syncer::BisyncSyncer`].
pub trait PinSyncer: Send + 'static {
    fn sync(
        &self,
        app: &Arc<App>,
        notifier: &mut Notifier,
        remote: &str,
        pin: &PinConfig,
        trigger: Trigger,
    ) -> impl Future<Output = ()> + Send;
}
