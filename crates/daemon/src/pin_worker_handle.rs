use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tracing::debug;

use crate::pin_command::PinCommand;
use crate::work_gate::WorkGate;

/// The main loop's side of the pin worker.
///
/// Nothing here waits on the worker: it may be minutes into a sync, and the
/// main loop must stay free to release the mounts for suspend.
pub struct PinWorkerHandle {
    commands: mpsc::Sender<PinCommand>,
    gate: watch::Sender<WorkGate>,
    task: JoinHandle<()>,
}

impl PinWorkerHandle {
    pub(crate) fn new(
        commands: mpsc::Sender<PinCommand>,
        gate: watch::Sender<WorkGate>,
        task: JoinHandle<()>,
    ) -> Self {
        Self {
            commands,
            gate,
            task,
        }
    }

    /// Queue work. A full queue means the worker is far behind; the request is
    /// dropped rather than blocking the caller, and the interval will catch up.
    pub fn send(&self, command: PinCommand) {
        if let Err(e) = self.commands.try_send(command) {
            debug!(error = %e, "pin worker queue unavailable; dropping the request");
        }
    }

    pub fn set_suspended(&self, suspended: bool) {
        self.gate.send_modify(|gate| gate.suspended = suspended);
    }

    pub fn set_online(&self, online: bool) {
        self.gate.send_modify(|gate| gate.online = online);
    }

    pub fn gate(&self) -> WorkGate {
        *self.gate.borrow()
    }

    /// Wait for the worker to finish the sync it is in the middle of. It is
    /// never cancelled: killing bisync halfway leaves the two sides diverged.
    pub async fn finish(self) {
        let _ = self.task.await;
    }
}
