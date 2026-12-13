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
    pub(crate) source: [f32; 2],
    pub(crate) origin: [f32; 2],
    pub(crate) viewport: [f32; 4],
    pub(crate) icons: BTreeMap<String, [f32; 4]>,
    target: Option<String>,
    kind: Pour,
    pending: Option<Pending>,
}

impl Logo {
    pub(crate) fn react(&mut self, reaction: Reaction) {
        self.signal.revision = self.signal.revision.wrapping_add(1);
        self.signal.reaction = reaction;
    }

    pub(crate) fn click(&mut self, candidates: &[(String, bool)]) {
        self.clicks = if self.last_click.is_some_and(|last| self.clock - last < 0.65) {
            self.clicks.saturating_add(1)
        } else {
            1
        };
        self.last_click = Some(self.clock);
        if self.clicks >= 5 {
            self.clicks = 0;
            self.pending = None;
            self.kind = Pour::EasterEgg;
            self.target = candidates
                .iter()
                .filter(|(key, _)| self.visible_icon(key).is_some())
                .min_by_key(|(_, running)| !running)
                .map(|(key, _)| key.clone());
            self.spill_until = self.target.as_ref().map(|_| self.clock + 5.0);
            self.react(Reaction::Overflow);
        } else {
            self.react(Reaction::Touch);
        }
    }

    pub(crate) fn spilling(&self) -> bool {
        self.spill_until.is_some()
    }

    pub(crate) fn active(&self) -> bool {
        self.spilling() || self.pending.is_some()
    }

    pub(crate) fn due(&self) -> Option<f64> {
        self.spill_until
            .or_else(|| self.pending.as_ref().map(|p| p.until))
            .map(|until| until.min(self.clock + 1.0 / 60.0))
    }

    pub(crate) fn tick(&mut self, clock: f64) -> bool {
        self.clock = clock;
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| clock >= pending.until)
        {
            self.pending = None;
        }
        if self.spill_until.is_some_and(|until| clock >= until) {
            self.spill_until = None;
            self.target = None;
            return true;
        }
        self.spilling()
    }

    fn visible_icon(&self, key: &str) -> Option<[f32; 2]> {
        let [x, y, w, h] = *self.icons.get(key)?;
        let [left, top, width, height] = self.viewport;
        (x >= left && y >= top && x + w <= left + width && y + h <= top + height)
            .then_some([x + w / 2.0, y + h / 2.0])
    }

    pub(crate) fn spill(&self) -> Option<Spill> {
        let target = self.visible_icon(self.target.as_deref()?)?;
        let remaining = self.spill_until? - self.clock;
        let duration = f64::from(self.kind.duration());
        let age = std::time::Duration::from_secs_f64((duration - remaining).clamp(0.0, duration))
            .as_secs_f32();
        Some(Spill {
            source: self.source,
            target,
            age,
            kind: self.kind,
        })
    }

    pub(crate) fn fire(&self, key: &str) -> Option<Fire> {
        let spill = self.spill()?;
        let flight = self.kind.flight();
        (self.target.as_deref() == Some(key) && spill.age >= flight).then_some(Fire {
            age: spill.age - flight,
            kind: self.kind,
        })
    }

    pub(crate) fn form_launched(&mut self, playbook: String) {
        self.pending = Some(Pending {
            playbook,
            after: self.clock + 0.2,
            until: self.clock + 3.0,
        });
    }

    pub(crate) fn retain(&mut self, keys: &BTreeSet<String>) -> bool {
        self.icons.retain(|key, _| keys.contains(key));
        if let Some(pending) = &self.pending
            && self.clock >= pending.after
            && keys.contains(&pending.playbook)
            && self.visible_icon(&pending.playbook).is_some()
        {
            self.target = Some(pending.playbook.clone());
            self.kind = Pour::Launch;
            self.spill_until = Some(self.clock + f64::from(self.kind.duration()));
            self.pending = None;
            return true;
        }
        if self.target.as_ref().is_some_and(|key| !keys.contains(key)) {
            self.target = None;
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
        self.spill_until = None;
        self.target = None;
        self.icons.clear();
        self.pending = None;
        self.connected = None;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum Pour {
    #[default]
    EasterEgg,
    Launch,
}

impl Pour {
    pub(crate) fn duration(self) -> f32 {
        match self {
            Self::EasterEgg => 5.0,
            Self::Launch => 2.6,
        }
    }

    pub(crate) fn flight(self) -> f32 {
        match self {
            Self::EasterEgg => FLIGHT,
            Self::Launch => 0.85,
        }
    }

    pub(crate) fn strength(self) -> f32 {
        match self {
            Self::EasterEgg => 1.0,
            Self::Launch => 0.7,
        }
    }

    pub(crate) fn drops(self) -> u16 {
        match self {
            Self::EasterEgg => 12,
            Self::Launch => 4,
        }
    }
}

struct Pending {
    playbook: String,
    after: f64,
    until: f64,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Fire {
    pub(crate) age: f32,
    pub(crate) kind: Pour,
}

pub(crate) const FLIGHT: f32 = 1.15;

pub(crate) struct Spill {
    pub(crate) source: [f32; 2],
    pub(crate) target: [f32; 2],
    pub(crate) age: f32,
    pub(crate) kind: Pour,
}

impl Spill {
    pub(crate) fn drop(&self, delay: f32) -> Option<[f32; 2]> {
        let t = (self.age - delay) / self.kind.flight();
        if !(0.0..=1.0).contains(&t) {
            return None;
        }
        let [sx, sy] = self.source;
        let [tx, ty] = self.target;
        Some([sx + (tx - sx) * t, sy + (ty - sy) * t * t])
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
        let mut logo = Logo {
            viewport: [0.0, 0.0, 300.0, 600.0],
            ..Logo::default()
        };
        logo.icons.insert("row".into(), [200.0, 200.0, 12.0, 12.0]);
        let candidates = [("row".into(), true)];
        for i in 0..4 {
            logo.tick(f64::from(i) * 0.15);
            logo.click(&candidates);
            assert!(!logo.spilling());
        }
        logo.tick(0.6);
        logo.click(&candidates);
        assert!(logo.spilling());
        assert_eq!(logo.signal.reaction, Reaction::Overflow);
        assert!(logo.due().is_some_and(|due| due < 0.62));
        assert!(logo.tick(5.6));
        assert!(!logo.spilling());
        assert_eq!(logo.due(), None);
        logo.tick(10.0);
        logo.click(&candidates);
        assert!(!logo.spilling());
    }
    #[test]
    fn lava_lands_on_a_visible_running_icon_before_it_ignites() {
        let mut logo = Logo {
            viewport: [0.0, 100.0, 300.0, 300.0],
            source: [110.0, 20.0],
            ..Logo::default()
        };
        logo.icons.insert("done".into(), [260.0, 120.0, 12.0, 12.0]);
        logo.icons
            .insert("offscreen".into(), [260.0, 420.0, 12.0, 12.0]);
        logo.icons
            .insert("running".into(), [260.0, 200.0, 12.0, 12.0]);
        let candidates = [
            ("done".into(), false),
            ("offscreen".into(), true),
            ("running".into(), true),
        ];
        for _ in 0..5 {
            logo.click(&candidates);
        }
        assert_eq!(logo.target.as_deref(), Some("running"));
        logo.tick(f64::from(crate::logo::FLIGHT) - 0.01);
        assert_eq!(logo.fire("running"), None);
        logo.tick(f64::from(crate::logo::FLIGHT));
        assert_eq!(logo.spill().unwrap().drop(0.0), Some([266.0, 206.0]));
        assert_eq!(logo.fire("running").map(|fire| fire.age), Some(0.0));
        assert_eq!(logo.fire("done"), None);
        logo.icons
            .insert("running".into(), [280.0, 240.0, 12.0, 12.0]);
        assert_eq!(logo.spill().unwrap().target, [286.0, 246.0]);
        logo.icons
            .insert("running".into(), [280.0, 440.0, 12.0, 12.0]);
        assert!(logo.spill().is_none());
        assert_eq!(logo.fire("running"), None);
        assert!(logo.retain(&["done".into()].into_iter().collect()));
        assert!(!logo.spilling());
    }

    #[test]
    fn the_easter_egg_uses_a_visible_finished_row_when_nothing_is_running() {
        let mut logo = Logo {
            viewport: [0.0, 100.0, 300.0, 300.0],
            ..Logo::default()
        };
        logo.icons.insert("done".into(), [260.0, 120.0, 12.0, 12.0]);
        let candidates = [("done".into(), false)];
        for _ in 0..5 {
            logo.click(&candidates);
        }
        assert_eq!(logo.target.as_deref(), Some("done"));
        logo.tick(2.0);
        assert!(logo.fire("done").is_some());
        logo.tick(5.0);
        assert!(logo.fire("done").is_none());
        assert!(logo.spill().is_none());
        for _ in 0..5 {
            logo.click(&[]);
        }
        assert!(!logo.spilling());
    }
    #[test]
    fn a_form_launch_waits_for_its_own_visible_icon_then_pours_once() {
        let mut logo = Logo {
            viewport: [0.0, 100.0, 300.0, 300.0],
            ..Logo::default()
        };
        let keys = ["new".into(), "old".into()].into_iter().collect();
        logo.icons.insert("old".into(), [260.0, 120.0, 12.0, 12.0]);
        logo.form_launched("new".into());
        logo.tick(0.1);
        logo.retain(&keys);
        assert!(!logo.spilling());
        logo.tick(0.4);
        logo.retain(&keys);
        assert!(!logo.spilling(), "must not ignite a different playbook");
        logo.icons.insert("new".into(), [260.0, 160.0, 12.0, 12.0]);
        logo.retain(&keys);
        assert!(logo.spilling());
        assert_eq!(logo.target.as_deref(), Some("new"));
        let spill = logo.spill().unwrap();
        assert_eq!(spill.kind, crate::logo::Pour::Launch);
        assert!(spill.age.abs() < 0.0001);
        assert!(logo.fire("new").is_none());
        logo.tick(1.3);
        assert!(logo.fire("new").is_some());
        logo.tick(3.1);
        logo.retain(&keys);
        assert!(
            !logo.active(),
            "a repeated snapshot must not replay the pour"
        );
    }

    #[test]
    fn an_offscreen_launch_expires_without_a_late_or_wrong_row_ignition() {
        let mut logo = Logo {
            viewport: [0.0, 100.0, 300.0, 300.0],
            ..Logo::default()
        };
        let keys = ["new".into()].into_iter().collect();
        logo.icons.insert("new".into(), [260.0, 500.0, 12.0, 12.0]);
        logo.form_launched("new".into());
        logo.tick(1.0);
        logo.retain(&keys);
        assert!(logo.active());
        assert!(!logo.spilling());
        logo.tick(3.0);
        logo.icons.insert("new".into(), [260.0, 120.0, 12.0, 12.0]);
        logo.retain(&keys);
        assert!(!logo.active());
        assert!(logo.spill().is_none());
        logo.form_launched("new".into());
        logo.reset_remote();
        assert!(!logo.active());
    }
}
