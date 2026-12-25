//! Keeps DWM on the curve the user selected, also when a change fails or DWM
//! is restarted by something else (a crash, a driver update).

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use tracing::info;

/// Changes the app makes by itself, after a failure or after DWM ended,
/// before it waits for the user. Each of them can restart DWM, so a DWM that
/// keeps failing must not be restarted forever.
const MAX_AUTO_ATTEMPTS: u32 = 2;
const RETRY_DELAY: Duration = Duration::from_secs(5);
/// A patched DWM that ran this long did not end because of the patch.
const STABLE_AFTER: Duration = Duration::from_secs(60);

/// The changes that can be made to DWM.
pub trait Dwm {
    /// Patches DWM and returns its PID. DWM is restarted for that, unless
    /// `successor_of` is the PID of a DWM that has just ended by itself.
    fn patch(&mut self, gamma: f32, successor_of: Option<u32>) -> Result<u32>;

    /// Restarts DWM, which removes the patch.
    fn restore(&mut self) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq)]
enum State {
    Original,
    Patched {
        pid: u32,
        since: Instant,
    },
    /// The last change failed, so DWM may or may not be patched.
    Failed(String),
}

pub struct Supervisor<D> {
    dwm: D,
    wanted: Option<f32>,
    state: State,
    attempts: u32,
    retry_at: Option<Instant>,
}

impl<D: Dwm> Supervisor<D> {
    /// DWM is taken to be unpatched, and is not touched yet.
    #[cfg(test)]
    pub fn new(dwm: D) -> Self {
        Self::new_seeded(dwm, None, Instant::now())
    }

    /// Seeds the initial state when a previous run left the current DWM patched.
    pub fn new_seeded(dwm: D, existing_patched_pid: Option<u32>, now: Instant) -> Self {
        Self {
            dwm,
            wanted: None,
            state: match existing_patched_pid {
                Some(pid) => State::Patched { pid, since: now },
                None => State::Original,
            },
            attempts: 0,
            retry_at: None,
        }
    }

    /// Patches DWM to `gamma`, or removes the patch with `None`. DWM is
    /// restarted even if it should be in that state already.
    pub fn set(&mut self, gamma: Option<f32>, now: Instant) -> Result<()> {
        self.wanted = gamma;
        self.attempts = 0;
        self.apply(None, now)
    }

    /// Removes the patch if DWM has, or may have, one. Unlike [`Self::set`]
    /// this does not restart a DWM that the app left as it was.
    pub fn restore_if_changed(&mut self, now: Instant) -> Result<()> {
        if self.state == State::Original {
            return Ok(());
        }
        self.set(None, now)
    }

    /// Has to be called when a DWM ended. If it was the patched one, the DWM
    /// that replaces it is patched.
    pub fn on_exit(&mut self, pid: u32, now: Instant) -> Result<()> {
        // The DWMs that the app restarted itself are no longer the patched one.
        let State::Patched {
            pid: patched,
            since,
        } = self.state
        else {
            return Ok(());
        };
        if patched != pid {
            return Ok(());
        }
        if self.wanted.is_none() {
            self.state = State::Original;
            return Ok(());
        }

        if now.duration_since(since) >= STABLE_AFTER {
            self.attempts = 0;
        }
        if self.attempts >= MAX_AUTO_ATTEMPTS {
            let problem = "DWM keeps stopping after it was patched";
            self.state = State::Failed(problem.into());
            return Err(anyhow!(
                "{problem}, select a mode in the tray menu to try again"
            ));
        }

        self.attempts += 1;
        info!("DWM was restarted by something else, patching it again...");
        self.apply(Some(pid), now)
    }

    /// When [`Self::retry`] should be called, if a change failed.
    pub fn retry_at(&self) -> Option<Instant> {
        self.retry_at
    }

    pub fn retry(&mut self, now: Instant) -> Result<()> {
        if self.retry_at.is_none_or(|at| now < at) {
            return Ok(());
        }

        self.attempts += 1;
        info!("Trying again to change DWM...");
        self.apply(None, now)
    }

    pub fn is_patched(&self) -> bool {
        matches!(self.state, State::Patched { .. })
    }

    /// Why DWM is not in the selected state, if it is not.
    pub fn problem(&self) -> Option<&str> {
        match &self.state {
            State::Failed(problem) => Some(problem),
            _ => None,
        }
    }

    fn apply(&mut self, successor_of: Option<u32>, now: Instant) -> Result<()> {
        self.retry_at = None;

        // A change can take many seconds. The pause before a retry and the
        // age of a patch count from its end.
        let started = Instant::now();
        let result = match self.wanted {
            Some(gamma) => self.dwm.patch(gamma, successor_of).map(Some),
            None => self.dwm.restore().map(|()| None),
        };
        let now = now + started.elapsed();

        match result.map(|patched| match patched {
            Some(pid) => State::Patched { pid, since: now },
            None => State::Original,
        }) {
            Ok(state) => {
                self.state = state;
                Ok(())
            }
            Err(error) => {
                self.state = State::Failed(format!("{error:#}"));
                if self.attempts < MAX_AUTO_ATTEMPTS {
                    self.retry_at = Some(now + RETRY_DELAY);
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Debug, PartialEq)]
    enum Call {
        Patch(f32, Option<u32>),
        Restore,
    }

    /// Hands out PIDs 100, 101, ... and fails as often as `failures` says.
    #[derive(Default)]
    struct Fake {
        calls: Vec<Call>,
        failures: VecDeque<bool>,
        patched: u32,
        /// How long every change takes.
        takes: Duration,
    }

    impl Fake {
        fn result(&mut self) -> Result<()> {
            std::thread::sleep(self.takes);
            match self.failures.pop_front() {
                Some(true) => Err(anyhow!("simulated failure")),
                _ => Ok(()),
            }
        }
    }

    impl Dwm for Fake {
        fn patch(&mut self, gamma: f32, successor_of: Option<u32>) -> Result<u32> {
            self.calls.push(Call::Patch(gamma, successor_of));
            self.result()?;
            self.patched += 1;
            Ok(99 + self.patched)
        }

        fn restore(&mut self) -> Result<()> {
            self.calls.push(Call::Restore);
            self.result()
        }
    }

    fn supervisor(failures: &[bool]) -> (Supervisor<Fake>, Instant) {
        let fake = Fake {
            failures: failures.iter().copied().collect(),
            ..Default::default()
        };
        (Supervisor::new(fake), Instant::now())
    }

    fn calls(supervisor: &mut Supervisor<Fake>) -> Vec<Call> {
        std::mem::take(&mut supervisor.dwm.calls)
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn patches_and_restores_on_request() {
        let (mut dwm, now) = supervisor(&[]);
        assert!(!dwm.is_patched());

        dwm.set(Some(2.2), now).unwrap();
        assert!(dwm.is_patched());
        dwm.set(Some(2.2), now).unwrap();
        dwm.set(None, now).unwrap();
        assert!(!dwm.is_patched() && dwm.problem().is_none());
        assert_eq!(
            calls(&mut dwm),
            [
                Call::Patch(2.2, None),
                Call::Patch(2.2, None),
                Call::Restore
            ]
        );
        assert_eq!(dwm.retry_at(), None);
    }

    #[test]
    fn restores_only_a_dwm_it_changed() {
        let (mut dwm, now) = supervisor(&[false, false, true]);

        // Nothing was patched: DWM is not restarted.
        dwm.restore_if_changed(now).unwrap();
        assert_eq!(calls(&mut dwm), []);

        dwm.set(Some(2.2), now).unwrap();
        dwm.restore_if_changed(now).unwrap();
        assert!(!dwm.is_patched());
        dwm.restore_if_changed(now).unwrap();
        assert_eq!(calls(&mut dwm), [Call::Patch(2.2, None), Call::Restore]);

        // After a failed change DWM may be patched.
        assert!(dwm.set(Some(2.2), now).is_err());
        dwm.restore_if_changed(now).unwrap();
        assert_eq!(calls(&mut dwm), [Call::Patch(2.2, None), Call::Restore]);
        assert!(dwm.problem().is_none() && dwm.retry_at().is_none());
    }

    #[test]
    fn patches_the_successor_of_a_dwm_that_ended() {
        let (mut dwm, now) = supervisor(&[]);
        dwm.set(Some(2.4), now).unwrap();

        dwm.on_exit(100, now + 3600 * SECOND).unwrap();
        assert!(dwm.is_patched());
        assert_eq!(
            calls(&mut dwm),
            [Call::Patch(2.4, None), Call::Patch(2.4, Some(100))]
        );

        // The successor is the patched one now.
        dwm.on_exit(100, now + 3601 * SECOND).unwrap();
        assert_eq!(calls(&mut dwm), []);
    }

    #[test]
    fn ignores_the_end_of_a_dwm_it_restarted_itself() {
        let (mut dwm, now) = supervisor(&[]);
        dwm.set(Some(2.2), now).unwrap();
        dwm.set(Some(2.4), now).unwrap();
        dwm.on_exit(100, now).unwrap();

        dwm.set(None, now).unwrap();
        dwm.on_exit(101, now).unwrap();
        assert_eq!(
            calls(&mut dwm),
            [
                Call::Patch(2.2, None),
                Call::Patch(2.4, None),
                Call::Restore
            ]
        );
    }

    #[test]
    fn stops_when_the_patched_dwm_keeps_ending() {
        let (mut dwm, now) = supervisor(&[]);
        dwm.set(Some(2.2), now).unwrap();

        dwm.on_exit(100, now + SECOND).unwrap();
        dwm.on_exit(101, now + 2 * SECOND).unwrap();
        assert!(dwm.is_patched());

        assert!(dwm.on_exit(102, now + 3 * SECOND).is_err());
        assert!(!dwm.is_patched());
        assert!(dwm.problem().unwrap().contains("keeps stopping"));
        assert_eq!(dwm.retry_at(), None);
        assert_eq!(calls(&mut dwm).len(), 3);

        // The user can still start over.
        dwm.set(Some(2.2), now + 4 * SECOND).unwrap();
        dwm.on_exit(103, now + 5 * SECOND).unwrap();
        assert!(dwm.is_patched());
    }

    #[test]
    fn a_dwm_that_ends_now_and_then_is_always_patched_again() {
        let (mut dwm, mut now) = supervisor(&[]);
        dwm.set(Some(2.2), now).unwrap();

        for pid in 100..110 {
            now += STABLE_AFTER + SECOND;
            dwm.on_exit(pid, now).unwrap();
            assert!(dwm.is_patched());
        }
    }

    #[test]
    fn tries_a_failed_change_again_later() {
        let (mut dwm, now) = supervisor(&[true, true, false]);

        assert!(dwm.set(Some(2.2), now).is_err());
        assert_eq!(dwm.problem(), Some("simulated failure"));
        let at = dwm.retry_at().unwrap();
        assert!((now + RETRY_DELAY..now + RETRY_DELAY + SECOND).contains(&at));

        // Too early: nothing happens.
        dwm.retry(now + SECOND).unwrap();
        assert_eq!(dwm.retry_at(), Some(at));

        assert!(dwm.retry(at).is_err());
        let at = dwm.retry_at().unwrap();
        dwm.retry(at).unwrap();
        assert!(dwm.is_patched() && dwm.problem().is_none());
        assert_eq!(dwm.retry_at(), None);
        assert_eq!(calls(&mut dwm).len(), 3);
    }

    #[test]
    fn a_slow_change_counts_from_its_end() {
        let takes = Duration::from_millis(60);
        let (mut dwm, now) = supervisor(&[true, false]);
        dwm.dwm.takes = takes;

        // The pause before the next try is not used up by the failed one.
        assert!(dwm.set(Some(2.2), now).is_err());
        let at = dwm.retry_at().unwrap();
        assert!(at >= now + takes + RETRY_DELAY);

        // A patch is as old as the time since it was made, so this one, the
        // second try, did not run long enough to start counting anew.
        dwm.retry(at).unwrap();
        dwm.dwm.takes = Duration::ZERO;
        dwm.on_exit(100, at + STABLE_AFTER).unwrap();
        assert!(dwm.on_exit(101, at + STABLE_AFTER).is_err());
    }

    #[test]
    fn gives_up_on_a_change_that_keeps_failing() {
        let (mut dwm, now) = supervisor(&[true; 8]);

        assert!(dwm.set(None, now).is_err());
        while let Some(at) = dwm.retry_at() {
            assert!(dwm.retry(at).is_err());
        }
        assert_eq!(calls(&mut dwm).len(), 1 + MAX_AUTO_ATTEMPTS as usize);
        assert!(dwm.problem().is_some());

        // A new request counts from zero.
        assert!(dwm.set(None, now).is_err());
        assert!(dwm.retry_at().is_some());
    }

    #[test]
    fn a_failed_patch_of_a_successor_is_tried_with_a_restart() {
        let (mut dwm, now) = supervisor(&[false, true, false]);
        dwm.set(Some(2.2), now).unwrap();

        let later = now + 3600 * SECOND;
        assert!(dwm.on_exit(100, later).is_err());
        dwm.retry(dwm.retry_at().unwrap()).unwrap();
        assert!(dwm.is_patched());
        assert_eq!(
            calls(&mut dwm),
            [
                Call::Patch(2.2, None),
                Call::Patch(2.2, Some(100)),
                Call::Patch(2.2, None)
            ]
        );
    }

    #[test]
    fn seeded_patched_dwm_is_restored_on_exit_unless_it_already_restarted() {
        let now = Instant::now();
        let mut dwm = Supervisor::new_seeded(Fake::default(), Some(4242), now);
        assert!(dwm.is_patched());
        dwm.restore_if_changed(now).unwrap();
        assert!(!dwm.is_patched());
        assert_eq!(calls(&mut dwm), [Call::Restore]);

        // If the inherited DWM ended on its own while no patch is wanted,
        // the replacement is already unpatched and must not be killed again.
        let mut dwm = Supervisor::new_seeded(Fake::default(), Some(4242), now);
        dwm.on_exit(4242, now + SECOND).unwrap();
        assert!(!dwm.is_patched());
        dwm.restore_if_changed(now + SECOND).unwrap();
        assert_eq!(calls(&mut dwm), []);
    }
}
