use crate::kueue::GpuNode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    context: String,
    node: String,
}

impl Target {
    pub(crate) fn new(context: &str, node: &GpuNode) -> Self {
        Self {
            context: context.to_string(),
            node: node.name.clone(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Spotlight {
    hovered: Option<Target>,
    focused: Option<Target>,
    pinned: Option<Target>,
    pub(crate) revision: u64,
}

impl Spotlight {
    fn active(&self) -> Option<&Target> {
        self.hovered
            .as_ref()
            .or(self.focused.as_ref())
            .or(self.pinned.as_ref())
    }

    pub(crate) fn hover(&mut self, target: &Target, on: bool) {
        let before = self.active().cloned();
        if on {
            self.hovered = Some(target.clone());
        } else if self.hovered.as_ref() == Some(target) {
            self.hovered = None;
        }
        self.changed(before);
    }

    pub(crate) fn focus(&mut self, target: &Target, on: bool) {
        let before = self.active().cloned();
        if on {
            self.focused = Some(target.clone());
        } else if self.focused.as_ref() == Some(target) {
            self.focused = None;
        }
        self.changed(before);
    }

    pub(crate) fn pin(&mut self, target: &Target, on: bool) {
        let before = self.active().cloned();
        if on {
            self.pinned = Some(target.clone());
        } else if self.pinned.as_ref() == Some(target) {
            self.pinned = None;
        }
        self.changed(before);
    }

    pub(crate) fn clear_transient(&mut self) {
        let before = self.active().cloned();
        self.hovered = None;
        self.focused = None;
        self.changed(before);
    }

    fn changed(&mut self, before: Option<Target>) {
        if before.as_ref() != self.active() {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    pub(crate) fn node<'a>(&self, context: &str, nodes: &'a [GpuNode]) -> Option<&'a GpuNode> {
        [
            self.hovered.as_ref(),
            self.focused.as_ref(),
            self.pinned.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter(|target| target.context == context)
        .find_map(|target| nodes.iter().find(|node| node.name == target.node))
    }
}

#[cfg(test)]
mod tests {
    use crate::kueue::spotlight::{Spotlight, Target};

    fn target(context: &str, node: &str) -> Target {
        Target {
            context: context.to_string(),
            node: node.to_string(),
        }
    }

    #[test]
    fn leaving_a_hover_restores_keyboard_focus_then_the_selected_node() {
        let mut spotlight = Spotlight::default();
        let selected = target("pirate", "a100-01");
        let focused = target("pirate", "a100-02");
        let hovered = target("pirate", "a100-03");
        spotlight.pin(&selected, true);
        spotlight.focus(&focused, true);
        spotlight.hover(&hovered, true);
        assert_eq!(spotlight.active(), Some(&hovered));
        spotlight.hover(&hovered, false);
        assert_eq!(spotlight.active(), Some(&focused));
        spotlight.focus(&focused, false);
        assert_eq!(spotlight.active(), Some(&selected));
        spotlight.pin(&selected, false);
        assert_eq!(spotlight.active(), None);
    }

    #[test]
    fn a_delayed_leave_does_not_clear_a_newer_hover() {
        let mut spotlight = Spotlight::default();
        let old = target("pirate", "node");
        let new = target("waldorf", "node");
        spotlight.hover(&old, true);
        spotlight.hover(&new, true);
        let revision = spotlight.revision;
        spotlight.hover(&old, false);
        assert_eq!(spotlight.active(), Some(&new));
        assert_eq!(spotlight.revision, revision);
        spotlight.hover(&new, true);
        assert_eq!(
            spotlight.revision, revision,
            "a stationary hover does not replay its trace"
        );
    }

    #[test]
    fn leaving_a_view_clears_transient_focus_and_keeps_selection() {
        let mut spotlight = Spotlight::default();
        let selected = target("pirate", "a100-01");
        let hovered = target("waldorf", "g12241a");
        spotlight.pin(&selected, true);
        spotlight.hover(&hovered, true);
        spotlight.clear_transient();
        assert_eq!(spotlight.active(), Some(&selected));
    }
}
