use std::sync::Arc;

use crate::library::TagEditor;
use crate::library::overview::{Overview, TagSave, TagsSaved};
use crate::{App, Page};

impl App {
    pub fn favorite_keys(&self) -> Option<&std::collections::BTreeSet<String>> {
        let crate::live::LiveView::Ready { identity, .. } = &*self.remote.live else {
            return None;
        };
        self.settings.favorites(crate::library::FavoriteScope {
            profile: &self.remote.target.name,
            user: &identity.user,
        })
    }

    pub fn can_favorite(&self) -> bool {
        self.settings.unreadable.is_none()
            && matches!(&*self.remote.live, crate::live::LiveView::Ready { identity, .. } if !identity.user.is_empty())
    }

    pub fn toggle_playbook_favorite(&mut self, key: &str) {
        if !self
            .remote
            .catalog
            .entries()
            .any(|entry| entry.key() == key)
        {
            return;
        }
        let crate::live::LiveView::Ready { identity, .. } = &*self.remote.live else {
            return;
        };
        self.settings.toggle_favorite(
            crate::library::FavoriteScope {
                profile: &self.remote.target.name,
                user: &identity.user,
            },
            key,
        );
    }

    pub fn open_playbook_overview(&mut self, key: &str) {
        if self.remote.library.selected.as_deref() != Some(key) {
            self.run.draft_note = None;
            self.remote.library.versions_expanded = false;
            self.remote.library.timeline.reset();
            self.remote.library.remote_setup_expanded = false;
            self.remote.library.remote_setup_copied = None;
        }
        self.page = Page::Playbooks;
        self.remote.library.selected = Some(key.to_string());
        let Some(entry) = self
            .remote
            .catalog
            .entries()
            .find(|e| e.key() == key)
            .cloned()
        else {
            self.remote.library.pending_open = (self.remote.catalog.registered.is_none()
                || self.remote.catalog.drafts.is_none())
            .then(|| key.to_string());
            return;
        };
        let library = &mut self.remote.library;
        library.pending_open = None;
        library.selected = Some(key.to_string());
        library.request += 1;
        library.overview = None;
        library.tag_editor = None;
        self.page = Page::Playbooks;
        let timeline =
            (library.versions_expanded && entry.target().branch().is_some()).then(|| {
                let branch = library.timeline.branch.clone();
                library.timeline.load(&entry.id, &branch)
            });
        self.remote.live_client.overview(entry, library.request);
        if let Some(request) = timeline {
            self.remote.live_client.timeline(request);
        }
    }

    pub fn toggle_draft_versions(&mut self) {
        self.remote.library.versions_expanded = !self.remote.library.versions_expanded;
        if self.remote.library.versions_expanded && self.remote.library.timeline.history.is_none() {
            self.refresh_timeline();
        }
    }

    pub fn refresh_timeline(&mut self) {
        let Some(overview) = self.remote.library.overview.as_ref() else {
            return;
        };
        let branch = self.remote.library.timeline.branch.clone();
        let request = self
            .remote
            .library
            .timeline
            .load(overview.target.id(), &branch);
        self.remote.live_client.timeline(request);
    }

    pub fn pick_timeline_commit(&mut self, oid: &str) {
        if let Some(request) = self.remote.library.timeline.select(oid) {
            self.remote.live_client.timeline(request);
        }
    }

    pub fn edit_playbook_tags(&mut self) {
        let Some(entry) = self
            .remote
            .catalog
            .entries()
            .find(|e| Some(e.key()) == self.remote.library.selected)
        else {
            return;
        };
        let Some(tags) = entry.tags.as_ref().filter(|_| entry.editable) else {
            return;
        };
        self.remote.library.tag_input = rune::TextEdit::new(tags.join(", "));
        self.remote.library.tag_editor = Some(TagEditor {
            expected: tags.clone(),
            ..TagEditor::default()
        });
    }

    pub fn save_playbook_tags(&mut self) {
        let Some(entry) = self
            .remote
            .catalog
            .entries()
            .find(|e| Some(e.key()) == self.remote.library.selected && e.editable)
        else {
            return;
        };
        let Some(editor) = &mut self.remote.library.tag_editor else {
            return;
        };
        if editor.pending {
            return;
        }
        let tags = if self.remote.library.tag_input.text.trim().is_empty() {
            Vec::new()
        } else {
            self.remote
                .library
                .tag_input
                .text
                .split(',')
                .map(|s| s.trim().to_string())
                .collect()
        };
        self.remote.library.tag_request += 1;
        editor.pending = true;
        editor.error = None;
        self.remote.live_client.save_tags(TagSave {
            request: self.remote.library.tag_request,
            target: entry.target(),
            tags,
            expected: editor.expected.clone(),
        });
    }

    pub(crate) fn answer_overview(
        &mut self,
        overview: Option<Arc<Overview>>,
        saved: Option<TagsSaved>,
    ) {
        let library = &mut self.remote.library;
        if let Some(overview) = overview.filter(|o| o.request == library.request) {
            library.overview = Some(overview);
        }
        let Some(saved) = saved.filter(|s| {
            s.request == library.tag_request
                && self.remote.catalog.entries().any(|entry| {
                    entry.target() == s.target && Some(entry.key()) == library.selected
                })
        }) else {
            return;
        };
        let Some(editor) = &mut library.tag_editor else {
            return;
        };
        if !editor.pending {
            return;
        }
        editor.pending = false;
        match saved.result {
            Ok(tags) => {
                let catalog = Arc::make_mut(&mut self.remote.catalog);
                let loaded = match saved.target {
                    crate::live::Target::Playbook(_) => &mut catalog.registered,
                    crate::live::Target::Draft(_) | crate::live::Target::DraftBranch { .. } => {
                        &mut catalog.drafts
                    }
                };
                if let Some(Ok(entries)) = loaded
                    && let Some(entry) = entries.iter_mut().find(|e| e.target() == saved.target)
                {
                    entry.tags = Some(tags);
                }
                library.tag_editor = None;
            }
            Err(error) => editor.error = Some(error),
        }
    }
}
