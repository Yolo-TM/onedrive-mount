use crate::pins::Trigger;

/// Work the main loop hands to the pin worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinCommand {
    /// Sync every enabled pin.
    SyncAll(Trigger),
    /// Sync one pin by name, on the user's request.
    SyncPin(String),
    /// Replay queued offline writes: every remote, or just the named one.
    ReplayOutbox(Option<String>),
    /// The config changed; rebuild the file watchers.
    ReloadPins,
}
