use std::collections::VecDeque;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::config::{LifecycleConfig, StartupMode};
use crate::rpc::ExitReason;

const RESTART_WINDOW: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY_SECS: u64 = 30;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LifecycleState {
    #[default]
    Initializing,
    ReadyIdle,
    DetachedManual,
    StartingSession,
    PreflightBlocked,
    WaitingWindow,
    RunningActive,
    RunningBackground,
    Recovering,
    ErrorOverlay,
    Stopping,
    Exited,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LifecycleEvent {
    Initialized,
    EnterRequested,
    ManualStartRequested,
    PreflightFailed,
    PreflightRetry,
    PreflightCancelled,
    CompositorSpawned,
    WindowReady { linux_desktop_active: bool },
    LinuxDesktopEntered,
    LinuxDesktopLeft,
    CompositorExited,
    SessionLoggedOut,
    HeartbeatTimedOut,
    DisplayReset,
    RetryDue,
    ManualRetry,
    StopRequested,
    ExitRequested,
    CleanupFinished,
}

impl From<ExitReason> for LifecycleEvent {
    fn from(reason: ExitReason) -> Self {
        match reason {
            ExitReason::Logout => Self::SessionLoggedOut,
            ExitReason::Bootstrap
            | ExitReason::Kwin
            | ExitReason::Xwayland
            | ExitReason::Plasma => Self::CompositorExited,
        }
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum TransitionError {
    #[error("event {event:?} is invalid in state {state:?}")]
    Invalid {
        state: LifecycleState,
        event: LifecycleEvent,
    },
    #[error("automatic retry is due at {0:?}")]
    RetryNotDue(Instant),
}

#[derive(Debug, Default)]
pub struct StateMachine {
    state: LifecycleState,
    config: LifecycleConfig,
    automatic_restarts: VecDeque<Instant>,
    retry_at: Option<Instant>,
    recovery_cleanup_finished: bool,
    exit_after_stop: bool,
}

impl StateMachine {
    pub fn new(config: LifecycleConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn state(&self) -> LifecycleState {
        self.state
    }

    /// The recovery deadline. It stays available while cleanup is pending.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    /// Supply monotonically increasing timestamps from the coordinator's clock.
    pub fn apply(
        &mut self,
        event: LifecycleEvent,
        now: Instant,
    ) -> Result<LifecycleState, TransitionError> {
        use LifecycleEvent as Event;
        use LifecycleState as State;

        let next = match (self.state, event) {
            (State::Initializing, Event::Initialized) => match self.config.startup_mode {
                StartupMode::LazyOnSwitch => State::ReadyIdle,
                StartupMode::EagerOnBoot => State::StartingSession,
                StartupMode::Manual => State::DetachedManual,
            },
            (State::ReadyIdle, Event::EnterRequested | Event::LinuxDesktopEntered)
            | (State::ReadyIdle | State::DetachedManual, Event::ManualStartRequested)
            | (State::PreflightBlocked, Event::PreflightRetry) => State::StartingSession,
            (State::StartingSession, Event::PreflightFailed) => State::PreflightBlocked,
            (State::PreflightBlocked, Event::PreflightCancelled) => self.idle_state(),
            (State::StartingSession, Event::CompositorSpawned) => State::WaitingWindow,
            (
                State::WaitingWindow,
                Event::WindowReady {
                    linux_desktop_active: true,
                },
            )
            | (State::RunningBackground, Event::LinuxDesktopEntered) => State::RunningActive,
            (
                State::WaitingWindow,
                Event::WindowReady {
                    linux_desktop_active: false,
                },
            )
            | (State::RunningActive, Event::LinuxDesktopLeft) => {
                if self.config.keep_alive_in_background {
                    State::RunningBackground
                } else {
                    State::Stopping
                }
            }
            (
                State::StartingSession
                | State::WaitingWindow
                | State::RunningActive
                | State::RunningBackground,
                Event::CompositorExited | Event::HeartbeatTimedOut,
            )
            | (State::RunningActive | State::RunningBackground, Event::DisplayReset) => {
                self.schedule_recovery(now);
                State::Recovering
            }
            (
                State::StartingSession
                | State::WaitingWindow
                | State::RunningActive
                | State::RunningBackground
                | State::Recovering,
                Event::SessionLoggedOut,
            ) => State::Stopping,
            (State::Recovering, Event::CleanupFinished) => {
                self.recovery_cleanup_finished = true;
                if self.retry_at.is_some_and(|deadline| now >= deadline) {
                    self.retry(now)?
                } else {
                    State::Recovering
                }
            }
            (State::Recovering, Event::RetryDue) => self.retry(now)?,
            (State::ErrorOverlay, Event::ManualRetry) => {
                self.automatic_restarts.clear();
                State::StartingSession
            }
            (
                State::StartingSession
                | State::PreflightBlocked
                | State::WaitingWindow
                | State::RunningActive
                | State::RunningBackground
                | State::Recovering
                | State::ErrorOverlay,
                Event::StopRequested,
            ) => State::Stopping,
            (state, Event::ExitRequested) if state != State::Exited => {
                self.exit_after_stop = true;
                State::Stopping
            }
            (State::Stopping, Event::CleanupFinished) => {
                if self.exit_after_stop {
                    State::Exited
                } else {
                    self.idle_state()
                }
            }
            (state, event) => return Err(TransitionError::Invalid { state, event }),
        };
        if next != State::Recovering {
            self.retry_at = None;
            self.recovery_cleanup_finished = false;
        }
        // Explicit stops reset the retry history. Normal logout preserves the
        // existing history without recording another crash or retry.
        if next == State::Stopping && event != Event::SessionLoggedOut {
            self.automatic_restarts.clear();
        }
        self.state = next;
        Ok(next)
    }

    fn idle_state(&self) -> LifecycleState {
        match self.config.startup_mode {
            StartupMode::Manual => LifecycleState::DetachedManual,
            StartupMode::LazyOnSwitch | StartupMode::EagerOnBoot => LifecycleState::ReadyIdle,
        }
    }

    fn prune_restarts(&mut self, now: Instant) {
        while self
            .automatic_restarts
            .front()
            .is_some_and(|last| now.saturating_duration_since(*last) >= RESTART_WINDOW)
        {
            self.automatic_restarts.pop_front();
        }
    }

    fn may_restart(&self) -> bool {
        self.config.auto_restart_on_crash
            && self.automatic_restarts.len() < self.config.max_restarts_per_minute as usize
    }

    fn schedule_recovery(&mut self, now: Instant) {
        self.recovery_cleanup_finished = false;
        self.prune_restarts(now);
        let delay = if self.may_restart() {
            let exponent = self.automatic_restarts.len().min(5) as u32;
            Duration::from_secs((1_u64 << exponent).min(MAX_RETRY_DELAY_SECS))
        } else {
            Duration::ZERO
        };
        self.retry_at = Some(now + delay);
    }

    fn retry(&mut self, now: Instant) -> Result<LifecycleState, TransitionError> {
        if let Some(deadline) = self.retry_at
            && now < deadline
        {
            return Err(TransitionError::RetryNotDue(deadline));
        }
        if !self.recovery_cleanup_finished {
            return Ok(LifecycleState::Recovering);
        }
        self.prune_restarts(now);
        if self.may_restart() {
            self.automatic_restarts.push_back(now);
            Ok(LifecycleState::StartingSession)
        } else {
            Ok(LifecycleState::ErrorOverlay)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LifecycleEvent as Event, LifecycleState as State, *};

    #[test]
    fn startup_modes() {
        let now = Instant::now();
        for (startup_mode, expected) in [
            (StartupMode::LazyOnSwitch, State::ReadyIdle),
            (StartupMode::EagerOnBoot, State::StartingSession),
            (StartupMode::Manual, State::DetachedManual),
        ] {
            let mut machine = StateMachine::new(LifecycleConfig {
                startup_mode,
                ..LifecycleConfig::default()
            });
            assert_eq!(machine.state(), State::Initializing);
            assert_eq!(machine.apply(Event::Initialized, now), Ok(expected));
            if startup_mode == StartupMode::Manual {
                assert!(machine.apply(Event::LinuxDesktopEntered, now).is_err());
                assert_eq!(
                    machine.apply(Event::ManualStartRequested, now),
                    Ok(State::StartingSession)
                );
            }
        }
    }

    #[test]
    fn lazy_session_preflight_capture_focus_stop_and_exit() {
        let now = Instant::now();
        let mut machine = StateMachine::default();
        for (event, expected) in [
            (Event::Initialized, State::ReadyIdle),
            (Event::LinuxDesktopEntered, State::StartingSession),
            (Event::PreflightFailed, State::PreflightBlocked),
            (Event::PreflightCancelled, State::ReadyIdle),
            (Event::EnterRequested, State::StartingSession),
            (Event::PreflightFailed, State::PreflightBlocked),
            (Event::PreflightRetry, State::StartingSession),
            (Event::CompositorSpawned, State::WaitingWindow),
            (
                Event::WindowReady {
                    linux_desktop_active: false,
                },
                State::RunningBackground,
            ),
            (Event::LinuxDesktopEntered, State::RunningActive),
            (Event::LinuxDesktopLeft, State::RunningBackground),
            (Event::StopRequested, State::Stopping),
            (Event::CleanupFinished, State::ReadyIdle),
            (Event::ExitRequested, State::Stopping),
            (Event::CleanupFinished, State::Exited),
        ] {
            assert_eq!(machine.apply(event, now), Ok(expected), "{event:?}");
        }
        assert!(machine.apply(Event::Initialized, now).is_err());
    }

    fn eager_running(machine: &mut StateMachine, now: Instant) {
        assert_eq!(
            machine.apply(Event::Initialized, now),
            Ok(State::StartingSession)
        );
        assert_eq!(
            machine.apply(Event::CompositorSpawned, now),
            Ok(State::WaitingWindow)
        );
        assert_eq!(
            machine.apply(
                Event::WindowReady {
                    linux_desktop_active: true
                },
                now
            ),
            Ok(State::RunningActive)
        );
    }

    #[test]
    fn recovery_respects_backoff_and_cap_and_allows_manual_retry() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut machine = StateMachine::new(LifecycleConfig {
            startup_mode: StartupMode::EagerOnBoot,
            ..LifecycleConfig::default()
        });
        eager_running(&mut machine, start);
        assert_eq!(
            machine.apply(Event::DisplayReset, start),
            Ok(State::Recovering)
        );
        assert_eq!(machine.retry_at(), Some(at(1)));
        assert_eq!(
            machine.apply(Event::CleanupFinished, start),
            Ok(State::Recovering)
        );
        assert_eq!(
            machine.apply(Event::RetryDue, start),
            Err(TransitionError::RetryNotDue(at(1)))
        );
        assert_eq!(
            machine.apply(Event::RetryDue, at(1)),
            Ok(State::StartingSession)
        );
        assert_eq!(
            machine.apply(Event::HeartbeatTimedOut, at(2)),
            Ok(State::Recovering)
        );
        assert_eq!(machine.retry_at(), Some(at(4)));
        assert_eq!(
            machine.apply(Event::CleanupFinished, at(2)),
            Ok(State::Recovering)
        );
        assert_eq!(
            machine.apply(Event::RetryDue, at(4)),
            Ok(State::StartingSession)
        );
        assert_eq!(
            machine.apply(Event::CompositorExited, at(5)),
            Ok(State::Recovering)
        );
        assert_eq!(
            machine.apply(Event::CleanupFinished, at(5)),
            Ok(State::ErrorOverlay)
        );
        assert_eq!(
            machine.apply(Event::ManualRetry, at(6)),
            Ok(State::StartingSession)
        );
        assert_eq!(
            machine.apply(Event::CompositorExited, at(7)),
            Ok(State::Recovering)
        );
        assert_eq!(machine.retry_at(), Some(at(8)));
    }

    #[test]
    fn retries_expire_after_sixty_seconds() {
        let start = Instant::now();
        let mut machine = StateMachine::new(LifecycleConfig {
            startup_mode: StartupMode::EagerOnBoot,
            max_restarts_per_minute: 1,
            ..LifecycleConfig::default()
        });
        eager_running(&mut machine, start);
        assert_eq!(
            machine.apply(Event::CompositorExited, start),
            Ok(State::Recovering)
        );
        assert_eq!(
            machine.apply(Event::CleanupFinished, start),
            Ok(State::Recovering)
        );
        assert_eq!(
            machine.apply(Event::RetryDue, start + Duration::from_secs(1)),
            Ok(State::StartingSession)
        );
        let later = start + Duration::from_secs(61);
        assert_eq!(
            machine.apply(Event::CompositorExited, later),
            Ok(State::Recovering)
        );
        assert_eq!(machine.retry_at(), Some(later + Duration::from_secs(1)));
    }

    #[test]
    fn disabled_auto_restart_and_no_background_keep_alive() {
        let now = Instant::now();
        let config = LifecycleConfig {
            startup_mode: StartupMode::EagerOnBoot,
            auto_restart_on_crash: false,
            keep_alive_in_background: false,
            ..LifecycleConfig::default()
        };
        let mut machine = StateMachine::new(config);
        eager_running(&mut machine, now);
        assert_eq!(
            machine.apply(Event::LinuxDesktopLeft, now),
            Ok(State::Stopping)
        );
        let mut machine = StateMachine::new(config);
        eager_running(&mut machine, now);
        assert_eq!(
            machine.apply(Event::HeartbeatTimedOut, now),
            Ok(State::Recovering)
        );
        assert_eq!(machine.apply(Event::RetryDue, now), Ok(State::Recovering));
        assert_eq!(
            machine.apply(Event::CleanupFinished, now),
            Ok(State::ErrorOverlay)
        );
    }
}
