//! The Dock and the tray: a badge counting what waits on the person, the budget a pinned launch
//! has used drawn on the Dock icon, the launches running on the profile in use in the Dock icon's
//! menu, and a tray item listing them with the other profiles'.
//!
//! What they show is worked out from the app's state on every poll and handed to the system only
//! when it changes.

use rune::TrayItem;

use crate::App;
use crate::live::LivePlaybook;

/// What the Dock and the menu bar show.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub badge: u32,
    /// The pinned launch's budget used, in thousandths, so a tiny change does not redraw.
    pub progress: Option<u16>,
    pub title: String,
    pub lines: Vec<TrayItem>,
    /// The Dock icon's menu: the launches running on the profile in use.
    pub dock: Vec<Jump>,
}

/// An entry of the Dock icon's menu.
#[derive(Clone, Debug, PartialEq)]
pub struct Jump {
    pub title: String,
    /// The `crucible-playbooks://` link picking it opens.
    pub link: String,
}

/// A running launch, as the menu lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    pub key: String,
    pub playbook: String,
    pub cost: f64,
    pub cap: f64,
    pub elapsed: i64,
    pub max: Option<i64>,
}

impl Running {
    fn of(launch: &LivePlaybook, now: i64) -> Running {
        Running {
            key: launch.key.clone(),
            playbook: launch.id.clone(),
            cost: launch.cost.unwrap_or_default(),
            cap: launch.cap,
            elapsed: (now - launch.landed).max(0),
            max: crate::form::minutes(&launch.max_time).map(|m| m as i64 * 60),
        }
    }

    /// The share of its budget used: the larger of spend over its cost cap and time over its
    /// time cap, when it has either.
    pub fn budget(&self) -> Option<f64> {
        let spend = (self.cap > 0.0).then(|| self.cost / self.cap);
        let time = self
            .max
            .filter(|max| *max > 0)
            .map(|max| self.elapsed as f64 / max as f64);
        match (spend, time) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
        .map(|used| used.clamp(0.0, 1.0))
    }

    fn line(&self) -> String {
        let mut parts = vec![self.playbook.clone()];
        parts.push(if self.cap > 0.0 {
            format!("${:.2} of ${:.2}", self.cost, self.cap)
        } else {
            format!("${:.2}", self.cost)
        });
        parts.push(match self.max {
            Some(max) => format!("{} of {}", clock(self.elapsed), clock(max)),
            None => clock(self.elapsed),
        });
        if let Some(used) = self.budget() {
            parts.push(format!("{:.0}%", used * 100.0));
        }
        parts.join(" \u{b7} ")
    }
}

fn clock(secs: i64) -> String {
    let minutes = secs / 60;
    if minutes >= 60 {
        format!("{}h{:02}m", minutes / 60, minutes % 60)
    } else {
        format!("{minutes}m")
    }
}

/// The launches running now, newest first.
pub fn running(app: &App) -> Vec<Running> {
    let crate::live::LiveView::Ready { now, launches, .. } = &*app.remote.live else {
        return Vec::new();
    };
    let mut running: Vec<&LivePlaybook> = launches
        .iter()
        .filter(|l| l.verdict() == crate::model::Verdict::Running)
        .collect();
    running.sort_by_key(|l| std::cmp::Reverse(l.landed));
    running.into_iter().map(|l| Running::of(l, *now)).collect()
}

/// What to show for `running` launches on `profile`, with `waiting` decisions and approvals,
/// `pinned` the launch whose budget the Dock shows, and the `others` profiles as last read.
pub fn shown(
    profile: &str,
    running: &[Running],
    waiting: usize,
    pinned: Option<&str>,
    others: &[crate::fleet::Status],
) -> Shown {
    let progress = pinned
        .and_then(|key| running.iter().find(|r| r.key == key))
        .and_then(Running::budget)
        .map(|used| (used * 1000.0).round() as u16);
    let total = running.len() + others.iter().map(|o| o.running.len()).sum::<usize>();
    let title = match total {
        0 => "\u{25c7}".to_string(),
        n => format!("\u{25c6} {n}"),
    };
    let mut lines = vec![label(if running.is_empty() {
        format!("Nothing running on {profile}")
    } else {
        format!("Running on {profile}")
    })];
    lines.extend(
        running
            .iter()
            .map(|r| TrayItem::action(format!("open:{}", r.key), r.line())),
    );
    if !running.is_empty() {
        lines.push(TrayItem::Separator);
        let pins = running.iter().map(|r| {
            TrayItem::check(
                format!("pin:{}", r.key),
                r.playbook.clone(),
                pinned == Some(r.key.as_str()),
            )
        });
        lines.push(TrayItem::submenu(
            "Budget on Dock",
            std::iter::once(TrayItem::check("pin:", "None", progress.is_none())).chain(pins),
        ));
    }
    let elsewhere: Vec<TrayItem> = others
        .iter()
        .filter(|o| !o.running.is_empty())
        .map(|other| {
            TrayItem::submenu(
                format!("Running on {} ({})", other.name, other.running.len()),
                other
                    .running
                    .iter()
                    .map(|r| TrayItem::action(format!("open@{}:{}", other.name, r.key), r.line())),
            )
        })
        .collect();
    if !elsewhere.is_empty() {
        lines.push(TrayItem::Separator);
        lines.extend(elsewhere);
    }
    lines.push(TrayItem::Separator);
    if waiting > 0 {
        lines.push(TrayItem::action(
            "decisions",
            format!("{waiting} waiting on you"),
        ));
    }
    for other in others.iter().filter(|o| o.waiting() > 0) {
        lines.push(TrayItem::action(
            format!("waiting@{}", other.name),
            format!("{} waiting on {}", other.waiting(), other.name),
        ));
    }
    lines.push(TrayItem::action("show", "Open Crucible Playbooks"));
    let badge = waiting
        + others
            .iter()
            .map(crate::fleet::Status::waiting)
            .sum::<usize>();
    let dock = running
        .iter()
        .map(|r| Jump {
            title: r.line(),
            link: crate::link::Link::Launch {
                playbook: r.playbook.clone(),
                key: r.key.clone(),
                task: None,
            }
            .url(),
        })
        .collect();
    Shown {
        badge: u32::try_from(badge).unwrap_or(u32::MAX),
        progress,
        title,
        lines,
        dock,
    }
}

fn label(text: String) -> TrayItem {
    TrayItem::action("", text).enabled(false)
}

/// What a pick from the menu does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    Open(String),
    /// A launch on another profile, by profile and key.
    OpenOn(String, String),
    /// What waits on another profile.
    WaitingOn(String),
    Pin(Option<String>),
    Decisions,
    Show,
}

pub fn pick(id: &str) -> Option<Pick> {
    if let Some(rest) = id.strip_prefix("open@") {
        let (profile, key) = rest.split_once(':')?;
        return Some(Pick::OpenOn(profile.to_string(), key.to_string()));
    }
    if let Some(profile) = id.strip_prefix("waiting@") {
        return Some(Pick::WaitingOn(profile.to_string()));
    }
    if let Some(key) = id.strip_prefix("open:") {
        return Some(Pick::Open(key.to_string()));
    }
    if let Some(key) = id.strip_prefix("pin:") {
        return Some(Pick::Pin((!key.is_empty()).then(|| key.to_string())));
    }
    match id {
        "decisions" => Some(Pick::Decisions),
        "show" => Some(Pick::Show),
        _ => None,
    }
}

impl App {
    /// Hands the Dock and the menu bar what they should show now, when it changed.
    pub fn sync_tray(&mut self) {
        if rune::is_headless() {
            return;
        }
        let running = running(self);
        if let Some(key) = &self.remote.pinned
            && !running.iter().any(|r| &r.key == key)
            && matches!(*self.remote.live, crate::live::LiveView::Ready { .. })
        {
            self.remote.pinned = None;
        }
        let now = shown(
            &self.remote.target.name,
            &running,
            self.waiting() + self.approvals_waiting(),
            self.remote.pinned.as_deref(),
            &self.fleet,
        );
        self.announce_approvals();
        let last = self.tray.as_ref();
        if last.map(|s| s.badge) != Some(now.badge)
            && let Some(window) = &self.window
        {
            window.set_taskbar(
                rune::Taskbar::new().badge(now.badge, format!("{} waiting on you", now.badge)),
            );
        }
        if last.map(|s| s.progress) != Some(now.progress) {
            crate::dock_tile::set_progress(now.progress.map(|p| f64::from(p) / 1000.0));
        }
        if let Some(menu) = &self.menu_bar {
            if last.map(|s| &s.title) != Some(&now.title) {
                menu.set_title(&now.title);
            }
            if last.map(|s| &s.lines) != Some(&now.lines) {
                menu.set_menu(now.lines.clone());
            }
        }
        if last.map(|s| &s.dock) != Some(&now.dock) {
            let items = now
                .dock
                .iter()
                .map(|jump| rune::JumpItem::new(&jump.title, &jump.link))
                .collect();
            rune::set_jump_list(rune::JumpList::new().category("Running", items));
        }
        self.tray = Some(now);
    }

    /// Says when the approvals waiting on a profile grow, once each profile's count is known.
    fn announce_approvals(&mut self) {
        let mut counts: Vec<(String, usize)> = self
            .fleet
            .iter()
            .filter(|o| o.error.is_none())
            .map(|o| (o.name.clone(), o.approvals))
            .collect();
        if matches!(self.remote.admin.approvals, Some(Ok(_))) {
            counts.push((self.remote.target.name.clone(), self.approvals_waiting()));
        }
        for (profile, now) in counts {
            let before = self.approvals_known.insert(profile.clone(), now);
            if let Some(before) = before
                && now > before
                && self.settings.ask
                && let Some(notifier) = &self.notifier
            {
                notifier.post(&crate::notify::Note {
                    id: format!("approvals:{profile}"),
                    title: format!("{profile}: {now} awaiting approval"),
                    body: String::new(),
                    link: String::new(),
                    buttons: crate::notify::Buttons::None,
                });
            }
        }
    }

    /// Does what the menu bar pick `id` asks.
    pub fn picked(&mut self, id: &str) {
        match pick(id) {
            Some(Pick::Open(key)) => {
                if let Some(playbook) = self.remote.live.launch(&key).map(|l| l.id.clone()) {
                    self.follow(&crate::link::Link::Launch {
                        playbook,
                        key,
                        task: None,
                    });
                }
                crate::notify::bring_to_front();
            }
            Some(Pick::OpenOn(profile, key)) => {
                self.switch(crate::Backend::Controller);
                self.use_profile(&profile);
                if let Some(playbook) = key.split(':').nth(1) {
                    self.follow(&crate::link::Link::Launch {
                        playbook: playbook.to_string(),
                        key,
                        task: None,
                    });
                }
                crate::notify::bring_to_front();
            }
            Some(Pick::WaitingOn(profile)) => {
                self.switch(crate::Backend::Controller);
                self.use_profile(&profile);
                self.page = crate::Page::Approvals;
                crate::notify::bring_to_front();
            }
            Some(Pick::Pin(key)) => self.remote.pinned = key,
            Some(Pick::Decisions) => {
                self.page = crate::Page::Decisions;
                crate::notify::bring_to_front();
            }
            Some(Pick::Show) => crate::notify::bring_to_front(),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use rune::TrayItem;

    use crate::tray::{Pick, Running, label, pick, shown};

    fn run(key: &str, cost: f64, cap: f64, elapsed: i64, max: Option<i64>) -> Running {
        Running {
            key: key.into(),
            playbook: format!("pb-{key}"),
            cost,
            cap,
            elapsed,
            max,
        }
    }

    #[test]
    fn the_budget_is_whichever_cap_is_closer() {
        assert_eq!(run("a", 1.0, 4.0, 60, Some(600)).budget(), Some(0.25));
        assert_eq!(run("a", 1.0, 4.0, 540, Some(600)).budget(), Some(0.9));
        assert_eq!(
            run("a", 9.0, 4.0, 0, None).budget(),
            Some(1.0),
            "never past full"
        );
        assert_eq!(
            run("a", 1.0, 0.0, 30, None).budget(),
            None,
            "no cap, no budget"
        );
    }

    #[test]
    fn a_line_says_spend_time_and_budget() {
        assert_eq!(
            run("a", 1.2, 5.0, 750, Some(1800)).line(),
            "pb-a \u{b7} $1.20 of $5.00 \u{b7} 12m of 30m \u{b7} 42%"
        );
        assert_eq!(
            run("a", 0.0, 0.0, 3900, None).line(),
            "pb-a \u{b7} $0.00 \u{b7} 1h05m"
        );
    }

    #[test]
    fn nothing_running_shows_no_progress_and_a_quiet_menu() {
        let s = shown("mpp", &[], 0, Some("gone"), &[]);
        assert_eq!(s.badge, 0);
        assert_eq!(s.progress, None);
        assert_eq!(s.title, "\u{25c7}");
        assert_eq!(
            s.lines,
            [
                label("Nothing running on mpp".into()),
                TrayItem::Separator,
                TrayItem::action("show", "Open Crucible Playbooks"),
            ]
        );
    }

    #[test]
    fn a_pinned_launch_draws_its_budget_and_is_checked() {
        let running = [run("a", 1.0, 4.0, 0, None), run("b", 3.0, 4.0, 0, None)];
        let s = shown("mpp", &running, 2, Some("b"), &[]);
        assert_eq!(s.badge, 2);
        assert_eq!(s.progress, Some(750));
        assert_eq!(s.title, "\u{25c6} 2");
        assert!(
            s.lines.contains(&TrayItem::submenu(
                "Budget on Dock",
                [
                    TrayItem::check("pin:", "None", false),
                    TrayItem::check("pin:a", "pb-a", false),
                    TrayItem::check("pin:b", "pb-b", true),
                ]
            )),
            "the pins nest under one item"
        );
        assert!(
            s.lines
                .contains(&TrayItem::action("decisions", "2 waiting on you"))
        );
        let opens: Vec<&TrayItem> = s
            .lines
            .iter()
            .filter(|l| matches!(l, TrayItem::Action { id, .. } if id.starts_with("open:")))
            .collect();
        assert_eq!(opens.len(), 2);
    }

    #[test]
    fn other_profiles_list_their_runs_and_add_to_the_badge() {
        let others = [
            crate::fleet::Status {
                name: "wdc".into(),
                running: vec![run("w", 1.0, 2.0, 60, None)],
                decisions: 1,
                approvals: 2,
                error: None,
            },
            crate::fleet::Status {
                name: "jump".into(),
                error: Some("not answering".into()),
                ..Default::default()
            },
        ];
        let s = shown("mpp", &[run("a", 0.0, 0.0, 0, None)], 1, None, &others);
        assert_eq!(s.title, "\u{25c6} 2", "running launches on every profile");
        assert_eq!(s.badge, 4);
        assert!(
            s.lines.contains(&TrayItem::submenu(
                "Running on wdc (1)",
                [TrayItem::action(
                    "open@wdc:w",
                    run("w", 1.0, 2.0, 60, None).line()
                )]
            )),
            "another profile's runs nest under it"
        );
        assert!(
            s.lines
                .contains(&TrayItem::action("waiting@wdc", "3 waiting on wdc"))
        );
        assert!(
            !s.lines
                .iter()
                .any(|l| matches!(l, TrayItem::Action { label, .. } | TrayItem::Submenu { label, .. } if label.contains("jump"))),
            "a profile that does not answer lists nothing"
        );
        assert_eq!(
            pick("open@wdc:playbook:x:1"),
            Some(Pick::OpenOn("wdc".into(), "playbook:x:1".into()))
        );
        assert_eq!(pick("waiting@wdc"), Some(Pick::WaitingOn("wdc".into())));
        assert_eq!(
            s.dock.iter().map(|j| j.title.as_str()).collect::<Vec<_>>(),
            [run("a", 0.0, 0.0, 0, None).line()],
            "the Dock menu lists only the profile in use"
        );
    }

    #[test]
    fn the_dock_menu_opens_each_running_launch_by_its_link() {
        let running = [
            Running {
                key: "playbook:fanout:01a1".into(),
                playbook: "fanout".into(),
                cost: 1.2,
                cap: 5.0,
                elapsed: 750,
                max: Some(1800),
            },
            Running {
                key: "playbook:cve triage:01b2".into(),
                playbook: "cve triage".into(),
                cost: 0.0,
                cap: 0.0,
                elapsed: 0,
                max: None,
            },
        ];
        let s = shown("mpp", &running, 0, None, &[]);
        assert_eq!(
            s.dock.iter().map(|j| j.title.clone()).collect::<Vec<_>>(),
            running.iter().map(Running::line).collect::<Vec<_>>()
        );
        for (jump, launch) in s.dock.iter().zip(&running) {
            assert_eq!(
                crate::link::Link::parse(&jump.link),
                Some(crate::link::Link::Launch {
                    playbook: launch.playbook.clone(),
                    key: launch.key.clone(),
                    task: None,
                })
            );
        }
        assert!(shown("mpp", &[], 3, None, &[]).dock.is_empty());
    }

    #[test]
    fn picks_read_back_from_their_ids() {
        assert_eq!(
            pick("open:playbook:x:1"),
            Some(Pick::Open("playbook:x:1".into()))
        );
        assert_eq!(
            pick("pin:playbook:x:1"),
            Some(Pick::Pin(Some("playbook:x:1".into())))
        );
        assert_eq!(pick("pin:"), Some(Pick::Pin(None)));
        assert_eq!(pick("decisions"), Some(Pick::Decisions));
        assert_eq!(pick("show"), Some(Pick::Show));
        assert_eq!(pick("bogus"), None);
    }
}
