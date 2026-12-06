#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayAction {
    ToggleDesktop,
    StartSession,
    RestartSession,
    StopSession,
    StopAndTerminateDistro,
    RunEnvironmentWizard,
    OpenConfig,
    OpenLogs,
    ToggleAutostart,
    Exit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrayIcon {
    Idle,
    Starting,
    Running,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayMenu {
    pub status: String,
    pub icon: TrayIcon,
    pub items: Vec<TrayMenuItem>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrayMenuItem {
    Action {
        label: String,
        action: TrayAction,
        enabled: bool,
        checked: Option<bool>,
    },
    Separator,
}

#[cfg(any(windows, test))]
#[derive(Debug, Default)]
pub(crate) struct TrayRegistration {
    epoch: Option<u64>,
}

#[cfg(any(windows, test))]
impl TrayRegistration {
    pub(crate) fn epoch(&self) -> Option<u64> {
        self.epoch
    }

    pub(crate) fn ensure<E>(
        &mut self,
        shell_gen: u64,
        add: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        if self.epoch.is_some_and(|epoch| shell_gen <= epoch) {
            return Ok(false);
        }
        add()?;
        self.epoch = Some(shell_gen);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_readds_once_per_shell_epoch() {
        let mut registration = TrayRegistration::default();
        let mut additions = Vec::new();
        for epoch in [0, 0, 1, 0, 1, 2] {
            registration
                .ensure(epoch, || {
                    additions.push(epoch);
                    Ok::<_, std::io::Error>(())
                })
                .unwrap();
        }
        assert_eq!(additions, [0, 1, 2]);
        assert!(
            registration
                .ensure(3, || Err(std::io::Error::other("shell restarting")))
                .is_err()
        );
        assert_eq!(registration.epoch(), Some(2));
        assert!(
            registration
                .ensure(3, || Ok::<_, std::io::Error>(()))
                .unwrap()
        );
    }
}
