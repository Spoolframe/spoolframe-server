//! What confines the media tools here (`media.sandbox`), recorded once as
//! the server starts: the setting, Landlock and seccomp as found, the
//! self-test, the subtitle decoder's check and the server's own seccomp
//! filter. The admin sees it on the Server page, in `status` and on
//! `/metrics`; what the log said at start, kept.

use spoolframe_admin_api as api;
use spoolframe_media::harden;
use spoolframe_media::sandbox::{Confinement, LandlockAbsent, Mode, NotShown};

/// A confinement check's outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Passed,
    /// What got through, or what went wrong.
    Failed(String),
    /// The check could not run to its end: nothing shown either way.
    Unverified(String),
    /// Nothing confined to check, or not needed yet.
    NotRun,
}

impl Check {
    /// A check's result: what it showed, or what got through.
    pub fn of(shown: &Result<String, String>) -> Self {
        match shown {
            Ok(_) => Self::Passed,
            Err(reason) => Self::Failed(reason.clone()),
        }
    }

    /// The self-test's result ([`Tool::check_confined`]).
    ///
    /// [`Tool::check_confined`]: spoolframe_media::sandbox::Tool::check_confined
    pub fn of_self_test(shown: &Result<String, NotShown>) -> Self {
        match shown {
            Ok(_) => Self::Passed,
            Err(NotShown::GotThrough(reason)) => Self::Failed(reason.clone()),
            Err(NotShown::CouldNotVerify(reason)) => Self::Unverified(reason.clone()),
        }
    }

    fn report(&self) -> api::SandboxCheck {
        match self {
            Self::Passed => api::SandboxCheck::Passed,
            Self::Failed(reason) => api::SandboxCheck::Failed {
                reason: reason.clone(),
            },
            Self::Unverified(reason) => api::SandboxCheck::Unverified {
                reason: reason.clone(),
            },
            Self::NotRun => api::SandboxCheck::NotRun,
        }
    }
}

/// The media sandbox as the server started with it.
#[derive(Debug, Clone)]
pub struct SandboxState {
    confinement: Confinement,
    self_test: Check,
    decoder_check: Check,
    server_filter: harden::Filter,
}

impl SandboxState {
    /// What [`spoolframe_media::sandbox::Sandbox::new`] found and what
    /// [`harden::harden`] did, no check run yet.
    pub fn new(confinement: Confinement, server_filter: harden::Filter) -> Self {
        Self {
            confinement,
            self_test: Check::NotRun,
            decoder_check: Check::NotRun,
            server_filter,
        }
    }

    /// The confined ffprobe's check.
    pub fn with_self_test(mut self, check: Check) -> Self {
        self.self_test = check;
        self
    }

    /// The subtitle decoder's check, run at start.
    pub fn with_decoder_check(mut self, check: Check) -> Self {
        self.decoder_check = check;
        self
    }

    /// Landlock's ABI, as found at start: runs are made with it.
    fn landlock_found(&self) -> Option<i32> {
        self.confinement.landlock.as_ref()?.as_ref().ok().copied()
    }

    /// Landlock's ABI, once the self-test showed it confines: found is
    /// not enough. A child that cannot apply it does not start, and one
    /// that reached the state directory was not confined by it.
    fn landlock(&self) -> Option<i32> {
        self.landlock_found()
            .filter(|_| self.self_test == Check::Passed)
    }

    fn seccomp(&self) -> bool {
        matches!(self.confinement.seccomp, Some(Ok(())))
    }

    /// What confines the tools. Never `full` without a passed self-test.
    pub fn level(&self) -> api::SandboxLevel {
        api::SandboxLevel::of(self.landlock().is_some(), self.seccomp())
    }

    /// `media.sandbox` as the server started with it.
    pub fn setting(&self) -> api::SandboxSetting {
        match self.confinement.mode {
            Mode::Required => api::SandboxSetting::Required,
            Mode::Auto => api::SandboxSetting::Auto,
            Mode::Off => api::SandboxSetting::Off,
        }
    }

    /// The Landlock ABI runs are confined with, if they are shown to be.
    pub fn landlock_abi(&self) -> Option<u32> {
        self.landlock().and_then(|abi| u32::try_from(abi).ok())
    }

    /// As the admin API says it. `later`: the decoder's check as it ended
    /// since the start, for one the start skipped (`subtitles.ocr` was
    /// `never`); `None` while it has not.
    pub fn report(&self, later: Option<Result<String, String>>) -> api::MediaSandbox {
        let abi = |abi: i32| u32::try_from(abi).unwrap_or(0);
        let landlock = match &self.confinement.landlock {
            None => api::LandlockStatus::NotAsked,
            Some(Ok(on)) => api::LandlockStatus::On { abi: abi(*on) },
            Some(Err(LandlockAbsent::NotInKernel)) => api::LandlockStatus::NotInKernel,
            Some(Err(LandlockAbsent::NotEnabled)) => api::LandlockStatus::NotEnabled,
            Some(Err(LandlockAbsent::Refused(reason))) => api::LandlockStatus::Refused {
                reason: reason.clone(),
            },
            Some(Err(LandlockAbsent::TooOld(old))) => {
                api::LandlockStatus::TooOld { abi: abi(*old) }
            }
            Some(Err(LandlockAbsent::Failed(reason))) => api::LandlockStatus::Failed {
                reason: reason.clone(),
            },
        };
        let seccomp = match &self.confinement.seccomp {
            None => api::SeccompStatus::NotAsked,
            Some(Ok(())) => api::SeccompStatus::On,
            Some(Err(reason)) => api::SeccompStatus::Unavailable {
                reason: reason.clone(),
            },
        };
        let decoder_check = match (&self.decoder_check, later) {
            (Check::NotRun, Some(shown)) => Check::of(&shown),
            (check, _) => check.clone(),
        };
        // Without Landlock the decoder's check only decodes: it shows the
        // decoder runs, not that it is confined (decode::check).
        let decoder_check = match decoder_check.report() {
            api::SandboxCheck::Passed if self.landlock_found().is_none() => {
                api::SandboxCheck::RanUnconfined
            }
            report => report,
        };
        api::MediaSandbox {
            setting: self.setting(),
            level: self.level(),
            landlock,
            seccomp,
            self_test: self.self_test.report(),
            decoder_check,
            server_filter: match &self.server_filter {
                harden::Filter::Loaded => api::ServerFilter::Loaded,
                harden::Filter::Kept => api::ServerFilter::Kept,
                harden::Filter::Unavailable(reason) => api::ServerFilter::Unavailable {
                    reason: reason.clone(),
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(
        mode: Mode,
        landlock: Option<Result<i32, LandlockAbsent>>,
        seccomp: Option<Result<(), String>>,
    ) -> SandboxState {
        SandboxState::new(
            Confinement {
                mode,
                landlock,
                seccomp,
            },
            harden::Filter::Loaded,
        )
    }

    #[test]
    fn landlock_and_seccomp_are_full() {
        let state = state(Mode::Required, Some(Ok(6)), Some(Ok(())))
            .with_self_test(Check::Passed)
            .with_decoder_check(Check::Passed);
        assert_eq!(
            state.report(None),
            api::MediaSandbox {
                setting: api::SandboxSetting::Required,
                level: api::SandboxLevel::Full,
                landlock: api::LandlockStatus::On { abi: 6 },
                seccomp: api::SeccompStatus::On,
                self_test: api::SandboxCheck::Passed,
                decoder_check: api::SandboxCheck::Passed,
                server_filter: api::ServerFilter::Loaded,
            }
        );
        assert_eq!(state.landlock_abi(), Some(6));
    }

    #[test]
    fn auto_without_landlock_is_seccomp_only_and_says_why() {
        let state = state(
            Mode::Auto,
            Some(Err(LandlockAbsent::NotEnabled)),
            Some(Ok(())),
        );
        let report = state.report(None);
        assert_eq!(report.level, api::SandboxLevel::SeccompOnly);
        assert_eq!(report.landlock, api::LandlockStatus::NotEnabled);
        assert_eq!(report.self_test, api::SandboxCheck::NotRun);
        assert_eq!(state.landlock_abi(), None);
    }

    #[test]
    fn off_asks_for_nothing() {
        let report = state(Mode::Off, None, None).report(None);
        assert_eq!(report.setting, api::SandboxSetting::Off);
        assert_eq!(report.level, api::SandboxLevel::Off);
        assert_eq!(report.landlock, api::LandlockStatus::NotAsked);
        assert_eq!(report.seccomp, api::SeccompStatus::NotAsked);
    }

    #[test]
    fn a_decoder_check_run_later_is_reported_once_it_ends() {
        let state = state(Mode::Auto, Some(Ok(6)), Some(Ok(())));
        assert_eq!(state.report(None).decoder_check, api::SandboxCheck::NotRun);
        assert_eq!(
            state.report(Some(Err("wrote it".into()))).decoder_check,
            api::SandboxCheck::Failed {
                reason: "wrote it".into()
            }
        );
    }

    /// Landlock found, but the child could not apply it (or seccomp): the
    /// self-test's ffprobe did not start. Not full: Landlock is not
    /// counted, and the ABI is not reported as confining.
    #[test]
    fn landlock_found_but_not_applied_is_not_full() {
        let state = state(Mode::Auto, Some(Ok(6)), Some(Ok(()))).with_self_test(Check::Unverified(
            "cannot run ffprobe: Operation not permitted (os error 1)".into(),
        ));
        assert_eq!(state.level(), api::SandboxLevel::SeccompOnly);
        assert_eq!(state.landlock_abi(), None);
        let report = state.report(None);
        assert_eq!(report.landlock, api::LandlockStatus::On { abi: 6 });
        assert_eq!(
            report.self_test,
            api::SandboxCheck::Unverified {
                reason: "cannot run ffprobe: Operation not permitted (os error 1)".into()
            }
        );
    }

    #[test]
    fn landlock_that_let_the_self_test_through_is_not_full() {
        let state = state(Mode::Auto, Some(Ok(6)), Some(Ok(())))
            .with_self_test(Check::Failed("ffprobe could read the state".into()));
        assert_eq!(state.level(), api::SandboxLevel::SeccompOnly);
    }

    #[test]
    fn a_decoder_check_passed_without_landlock_ran_unconfined() {
        let now = state(
            Mode::Auto,
            Some(Err(LandlockAbsent::NotInKernel)),
            Some(Ok(())),
        )
        .with_decoder_check(Check::Passed);
        assert_eq!(
            now.report(None).decoder_check,
            api::SandboxCheck::RanUnconfined
        );
        // So is one run later.
        let later = state(Mode::Off, None, None);
        assert_eq!(
            later.report(Some(Ok("runs".into()))).decoder_check,
            api::SandboxCheck::RanUnconfined
        );
    }

    #[test]
    fn a_self_test_whose_tool_did_not_start_is_unverified() {
        assert_eq!(
            Check::of_self_test(&Err(NotShown::CouldNotVerify("did not end".into()))),
            Check::Unverified("did not end".into())
        );
        assert_eq!(
            Check::of_self_test(&Err(NotShown::GotThrough("read it".into()))),
            Check::Failed("read it".into())
        );
    }

    #[test]
    fn a_server_without_its_own_filter_says_why() {
        let state = SandboxState::new(
            Confinement {
                mode: Mode::Auto,
                landlock: Some(Ok(6)),
                seccomp: Some(Err("no filter for riscv32".into())),
            },
            harden::Filter::Unavailable("no filter for riscv32".into()),
        )
        .with_self_test(Check::Passed);
        let report = state.report(None);
        assert_eq!(report.level, api::SandboxLevel::LandlockOnly);
        assert_eq!(
            report.server_filter,
            api::ServerFilter::Unavailable {
                reason: "no filter for riscv32".into()
            }
        );
    }
}
