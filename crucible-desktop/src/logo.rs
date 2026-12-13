use std::collections::{BTreeMap, BTreeSet};

use crate::live::LaunchStatus;
use crate::model::Verdict;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Reaction {
    #[default]
    Touch,
    Launch,
    Success,
    Failure,
    Reconnect,
    Hover,
    Overflow,
}

impl Reaction {
    #[cfg(not(any(feature = "hot", target_arch = "wasm32")))]
    pub(crate) fn shader(self) -> f32 {
        match self {
            Self::Touch => 0.0,
            Self::Launch => 1.0,
            Self::Success => 2.0,
            Self::Failure => 3.0,
            Self::Reconnect => 4.0,
            Self::Hover => 5.0,
            Self::Overflow => 6.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Signal {
    pub(crate) revision: u16,
    pub(crate) reaction: Reaction,
}

#[derive(Default)]
pub(crate) struct Logo {
    pub(crate) signal: Signal,
    remote: BTreeSet<String>,
    local: BTreeMap<String, bool>,
    connected: Option<bool>,
    clock: f64,
    last_click: Option<f64>,
    clicks: u8,
    spill_until: Option<f64>,
}

impl Logo {
    pub(crate) fn react(&mut self, reaction: Reaction) {
        self.signal.revision = self.signal.revision.wrapping_add(1);
        self.signal.reaction = reaction;
    }

    pub(crate) fn click(&mut self) {
        self.clicks = if self.last_click.is_some_and(|last| self.clock - last < 0.65) {
            self.clicks.saturating_add(1)
        } else {
            1
        };
        self.last_click = Some(self.clock);
        if self.clicks >= 5 {
            self.clicks = 0;
            self.spill_until = Some(self.clock + 5.0);
            self.react(Reaction::Overflow);
        } else {
            self.react(Reaction::Touch);
        }
    }

    pub(crate) fn spilling(&self) -> bool {
        self.spill_until.is_some()
    }

    pub(crate) fn due(&self) -> Option<f64> {
        self.spill_until
    }

    pub(crate) fn tick(&mut self, clock: f64) -> bool {
        self.clock = clock;
        if self.spill_until.is_some_and(|until| clock >= until) {
            self.spill_until = None;
            return true;
        }
        false
    }

    pub(crate) fn launched(&mut self, key: String) {
        self.remote.insert(key);
        self.react(Reaction::Launch);
    }

    pub(crate) fn finished(&mut self, key: &str, status: &LaunchStatus) {
        if !status.is_running() && self.remote.remove(key) {
            match status {
                LaunchStatus::Done => self.react(Reaction::Success),
                LaunchStatus::Error => self.react(Reaction::Failure),
                _ => {}
            }
        }
    }

    pub(crate) fn launch_local(&mut self, name: String) {
        self.local.insert(name, false);
        self.react(Reaction::Launch);
    }

    pub(crate) fn local_status(&mut self, name: &str, verdict: Verdict) {
        let Some(ran) = self.local.get_mut(name) else {
            return;
        };
        if verdict == Verdict::Running {
            *ran = true;
        } else if *ran {
            self.local.remove(name);
            match verdict {
                Verdict::Valid => self.react(Reaction::Success),
                Verdict::Invalid | Verdict::Error => self.react(Reaction::Failure),
                _ => {}
            }
        }
    }

    pub(crate) fn connection(&mut self, connected: bool) {
        if connected && self.connected == Some(false) {
            self.react(Reaction::Reconnect);
        }
        if connected || self.connected.is_some() {
            self.connected = Some(connected);
        }
    }

    pub(crate) fn reset_remote(&mut self) {
        self.remote.clear();
        self.connected = None;
    }
}

#[cfg(test)]
mod tests {
    use crate::live::LaunchStatus;
    use crate::logo::{Logo, Reaction};
    use crate::model::Verdict;

    #[test]
    fn only_launches_started_here_react_once_when_they_finish() {
        let mut logo = Logo::default();
        logo.finished("old", &LaunchStatus::Error);
        assert_eq!(logo.signal.revision, 0);
        logo.launched("mine".into());
        logo.finished("mine", &LaunchStatus::Running);
        assert_eq!(logo.signal.reaction, Reaction::Launch);
        logo.finished("mine", &LaunchStatus::Done);
        assert_eq!(logo.signal.reaction, Reaction::Success);
        let signal = logo.signal;
        logo.finished("mine", &LaunchStatus::Done);
        assert_eq!(logo.signal, signal);
        logo.launched("cancel".into());
        logo.finished("cancel", &LaunchStatus::Cancelled);
        assert_eq!(logo.signal.reaction, Reaction::Launch);
    }

    #[test]
    fn local_results_wait_for_the_new_run_and_do_not_replay_old_results() {
        let mut logo = Logo::default();
        logo.launch_local("demo".into());
        logo.local_status("demo", Verdict::Invalid);
        assert_eq!(logo.signal.reaction, Reaction::Launch);
        logo.local_status("demo", Verdict::Running);
        logo.local_status("demo", Verdict::Invalid);
        assert_eq!(logo.signal.reaction, Reaction::Failure);
    }

    #[test]
    fn reconnecting_reacts_once_without_flashing_on_startup_or_profile_switch() {
        let mut logo = Logo::default();
        logo.connection(false);
        logo.connection(true);
        assert_eq!(logo.signal.revision, 0);
        logo.connection(false);
        logo.connection(true);
        assert_eq!(logo.signal.reaction, Reaction::Reconnect);
        let signal = logo.signal;
        logo.connection(true);
        logo.reset_remote();
        logo.connection(true);
        assert_eq!(logo.signal, signal);
    }

    #[test]
    fn five_quick_clicks_spill_once_and_the_spill_expires() {
        let mut logo = Logo::default();
        for i in 0..4 {
            logo.tick(f64::from(i) * 0.15);
            logo.click();
            assert!(!logo.spilling());
        }
        logo.tick(0.6);
        logo.click();
        assert!(logo.spilling());
        assert_eq!(logo.signal.reaction, Reaction::Overflow);
        assert_eq!(logo.due(), Some(5.6));
        assert!(logo.tick(5.6));
        assert!(!logo.spilling());
        assert_eq!(logo.due(), None);
        logo.tick(10.0);
        logo.click();
        assert!(!logo.spilling());
    }
}
