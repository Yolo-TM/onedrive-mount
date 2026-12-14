/// Whether background remote work may start.
///
/// Shared with the pin worker through a `watch` channel rather than as queued
/// commands: the worker is usually busy inside a sync and would only read a
/// queued "pause" after that sync ended, which is exactly too late for suspend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkGate {
    pub suspended: bool,
    pub online: bool,
}

impl WorkGate {
    /// Scheduled work needs a network and a machine that is awake.
    pub const fn is_open(self) -> bool {
        !self.suspended && self.online
    }
}

impl Default for WorkGate {
    /// Online until NetworkManager says otherwise, so a machine without it
    /// still syncs.
    fn default() -> Self {
        Self {
            suspended: false,
            online: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_needs_both_an_awake_machine_and_a_network() {
        assert!(WorkGate::default().is_open());
        assert!(
            !WorkGate {
                suspended: true,
                ..WorkGate::default()
            }
            .is_open()
        );
        assert!(
            !WorkGate {
                online: false,
                ..WorkGate::default()
            }
            .is_open()
        );
    }
}
