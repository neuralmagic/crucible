//! Back and forward through the places the window showed: which backend, what was selected, and
//! which page.

mod address;
#[cfg(target_arch = "wasm32")]
pub mod browser;

use crate::{App, Backend, Page, Selection};

/// How many places back are kept.
const KEPT: usize = 100;

/// One place the window showed.
#[derive(Clone, Debug, PartialEq)]
pub struct Place {
    pub backend: Backend,
    pub selection: Option<Selection>,
    pub page: Page,
    pub detail: Option<Detail>,
    pub task: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Detail {
    Overview(String),
    Cluster(String),
    Decision(String),
    Secret(String),
    Team(String),
    Provider(String),
    Webhook(String),
    Issue(String),
}

#[derive(Clone)]
struct Entry {
    #[cfg(any(test, target_arch = "wasm32"))]
    id: u32,
    place: Place,
}

#[derive(Default)]
pub struct History {
    back: Vec<Entry>,
    forward: Vec<Entry>,
    at: Option<Entry>,
    #[cfg(any(test, target_arch = "wasm32"))]
    next: u32,
}

impl History {
    pub fn clear(&mut self) {
        self.back.clear();
        self.forward.clear();
        self.at = None;
    }

    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }
    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn saw(&mut self, now: Place) -> bool {
        if self.at.as_ref().is_some_and(|entry| entry.place == now) {
            return false;
        }
        if self.back.is_empty()
            && self.forward.is_empty()
            && let Some(at) = &mut self.at
            && at.place.page == Page::Runs
            && at.place.selection.is_none()
            && now.page == Page::Runs
            && at.place.backend == now.backend
        {
            at.place = now;
            return true;
        }
        let entry = Entry {
            #[cfg(any(test, target_arch = "wasm32"))]
            id: self.next,
            place: now,
        };
        #[cfg(any(test, target_arch = "wasm32"))]
        {
            self.next = self.next.wrapping_add(1);
        }
        if let Some(at) = self.at.replace(entry) {
            self.back.push(at);
            let over = self.back.len().saturating_sub(KEPT);
            self.back.drain(..over);
        }
        self.forward.clear();
        true
    }

    pub fn back(&mut self) -> Option<Place> {
        let to = self.back.pop()?;
        if let Some(at) = self.at.replace(to.clone()) {
            self.forward.push(at);
        }
        Some(to.place)
    }

    pub fn forward(&mut self) -> Option<Place> {
        let to = self.forward.pop()?;
        if let Some(at) = self.at.replace(to.clone()) {
            self.back.push(at);
        }
        Some(to.place)
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn id(&self) -> Option<u32> {
        self.at.as_ref().map(|entry| entry.id)
    }

    #[cfg(any(test, target_arch = "wasm32"))]
    pub fn seek(&mut self, id: Option<u32>, place: Place) {
        if let Some(id) = id {
            if self.at.as_ref().is_some_and(|entry| entry.id == id) {
                return;
            }
            if self.back.iter().any(|entry| entry.id == id) {
                while self.id() != Some(id) {
                    self.back();
                }
                return;
            }
            if self.forward.iter().any(|entry| entry.id == id) {
                while self.id() != Some(id) {
                    self.forward();
                }
                return;
            }
        }
        self.clear();
        self.saw(place);
    }
}

impl App {
    pub fn place(&self) -> Place {
        Place {
            task: (self.page == Page::Runs
                && matches!(
                    self.selection,
                    Some(Selection::Live {
                        launch: Some(_),
                        ..
                    })
                ))
            .then(|| self.run.expanded.clone())
            .flatten(),
            backend: self.backend,
            selection: (self.page == Page::Runs)
                .then(|| self.selection.clone())
                .flatten(),
            page: self.page,
            detail: match self.page {
                Page::Playbooks => self.remote.library.selected.clone().map(Detail::Overview),
                Page::Clusters => self.kueue_focus.clone().map(Detail::Cluster),
                Page::Decisions => self.remote.desk.decision.clone().map(Detail::Decision),
                Page::Secrets => self.remote.desk.secret.clone().map(Detail::Secret),
                Page::Teams => self.remote.desk.team.clone().map(Detail::Team),
                Page::Providers => self.remote.desk.provider.clone().map(Detail::Provider),
                Page::Triggers => self.remote.desk.webhook.clone().map(Detail::Webhook),
                Page::Issues => self.remote.desk.issue.clone().map(Detail::Issue),
                _ => None,
            },
        }
    }

    /// Go back (`-1`) or forward (`1`) a place.
    pub fn go(&mut self, by: i32) {
        #[cfg(target_arch = "wasm32")]
        if let Some(browser) = &mut self.browser_navigation {
            browser.go(by);
            return;
        }
        self.history.saw(self.place());
        let to = if by < 0 {
            self.history.back()
        } else {
            self.history.forward()
        };
        if let Some(to) = to {
            self.restore_place(to);
        }
    }

    pub(crate) fn restore_place(&mut self, to: Place) {
        self.artifacts.expanded = None;
        self.terminal_expanded = false;
        self.backend = to.backend;
        if to.page == Page::Runs {
            match to.selection {
                Some(selection) => self.select(selection),
                None => {
                    self.forget_run_view();
                    self.selection = None;
                }
            }
        }
        if let Some(task) = to.task {
            self.run.expanded = Some(task);
            self.show_pane(crate::workspace::PaneKind::Tasks);
        } else if to.page == Page::Runs {
            self.run.expanded = None;
        }
        self.page = to.page;
        self.cluster_spotlight.clear_transient();
        self.remote.desk.armed = None;
        match to.page {
            Page::Playbooks => {
                self.remote.library.selected = None;
                self.remote.library.pending_open = None;
            }
            Page::Clusters => self.kueue_focus = None,
            Page::Decisions => self.remote.desk.decision = None,
            Page::Secrets => self.remote.desk.secret = None,
            Page::Teams => self.remote.desk.team = None,
            Page::Providers => self.remote.desk.provider = None,
            Page::Triggers => self.remote.desk.webhook = None,
            Page::Issues => self.remote.desk.issue = None,
            _ => {}
        }
        match to.detail {
            Some(Detail::Overview(key)) => self.open_playbook_overview(&key),
            Some(Detail::Cluster(context)) => self.kueue_focus = Some(context),
            Some(Detail::Decision(id)) => self.remote.desk.pick_decision(&id),
            Some(Detail::Secret(id)) => self.remote.desk.pick_secret(&id),
            Some(Detail::Team(id)) => self.remote.desk.pick_team(&id),
            Some(Detail::Provider(id)) => {
                self.remote.desk.provider_form = None;
                self.remote.desk.provider = Some(id);
            }
            Some(Detail::Webhook(id)) => self.remote.desk.webhook = Some(id),
            Some(Detail::Issue(id)) => self.remote.desk.issue = Some(id),
            None => {}
        }
        self.sync_live();
    }
}

#[cfg(test)]
mod tests {
    use crate::history::{History, Place};
    use crate::{Backend, Page, Selection};

    fn at(page: Page, playbook: Option<&str>) -> Place {
        Place {
            backend: Backend::Controller,
            selection: playbook.map(Selection::playbook),
            page,
            detail: None,
            task: None,
        }
    }

    #[test]
    fn back_and_forward_walk_the_places_and_a_new_one_ends_forward() {
        let mut h = History::default();
        h.saw(at(Page::Runs, Some("a")));
        h.saw(at(Page::Runs, Some("a")));
        h.saw(at(Page::Runs, Some("b")));
        h.saw(at(Page::Triggers, Some("b")));
        assert_eq!(h.back(), Some(at(Page::Runs, Some("b"))));
        assert_eq!(h.back(), Some(at(Page::Runs, Some("a"))));
        assert_eq!(h.back(), None, "nothing before the first");
        assert_eq!(h.forward(), Some(at(Page::Runs, Some("b"))));
        h.saw(at(Page::Runs, Some("b")));
        assert_eq!(h.forward(), Some(at(Page::Triggers, Some("b"))));
        h.back();
        h.saw(at(Page::Secrets, None));
        assert_eq!(h.forward(), None, "a new place ends forward");
        assert_eq!(h.back(), Some(at(Page::Runs, Some("b"))));
    }

    #[test]
    fn only_so_many_places_are_kept() {
        let mut h = History::default();
        for i in 0..150 {
            h.saw(at(Page::Runs, Some(&format!("p{i}"))));
        }
        let mut steps = 0;
        while h.back().is_some() {
            steps += 1;
        }
        assert_eq!(steps, 100);
    }
    #[test]
    fn browser_history_restores_the_exact_visit_when_addresses_repeat() {
        let mut history = History::default();
        history.saw(at(Page::Playbooks, None));
        let first = history.id();
        history.saw(at(Page::Clusters, None));
        history.saw(at(Page::Playbooks, None));
        let last = history.id();
        history.seek(first, at(Page::Playbooks, None));
        assert!(!history.can_back());
        assert!(history.can_forward());
        history.seek(last, at(Page::Playbooks, None));
        assert!(history.can_back());
        assert!(!history.can_forward());
        history.seek(None, at(Page::Settings, None));
        assert!(!history.can_back());
        assert!(!history.can_forward());
    }

    #[test]
    fn the_initial_data_load_does_not_create_a_spurious_back_destination() {
        let mut history = History::default();
        history.saw(at(Page::Runs, None));
        let first = history.id();
        history.saw(at(Page::Runs, Some("first")));
        assert_eq!(history.id(), first);
        assert!(!history.can_back());
        history.saw(at(Page::Runs, Some("second")));
        assert!(history.can_back());
    }

    #[test]
    fn history_keeps_cluster_and_overview_drill_downs_separate_from_their_lists() {
        let list = Place::page(Page::Clusters);
        let cluster = Place::detail(crate::history::Detail::Cluster("pirate".into()));
        let overview = Place::detail(crate::history::Detail::Overview("draft:triage".into()));
        let mut history = History::default();
        history.saw(list.clone());
        history.saw(cluster.clone());
        history.saw(overview.clone());
        assert_eq!(history.back(), Some(cluster));
        assert_eq!(history.back(), Some(list));
        history.forward();
        assert_eq!(history.forward(), Some(overview));
    }
}
