pub mod overview;

use rune::TextEdit;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Registered,
    Drafts,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Name,
    Updated,
}

pub struct FavoriteScope<'a> {
    pub profile: &'a str,
    pub user: &'a str,
}

#[derive(Default)]
pub struct Library {
    pub query: TextEdit,
    pub filter: Filter,
    pub sort: Sort,
    pub owner: Option<String>,
    pub selected: Option<String>,
    pub pending_open: Option<String>,
    pub tag: Option<String>,
    pub favorites_only: bool,
    pub request: u64,
    pub tag_request: u64,
    pub overview: Option<Arc<overview::Overview>>,
    pub tag_editor: Option<TagEditor>,
    pub tag_input: TextEdit,
    pub versions_expanded: bool,
    pub remote_setup_expanded: bool,
    pub remote_setup: crate::draft_versions::RemoteSetup,
    pub remote_setup_copied: Option<String>,
    pub timeline: crate::draft_timeline::Timeline,
}

#[derive(Default)]
pub struct TagEditor {
    pub expected: Vec<String>,
    pub pending: bool,
    pub error: Option<String>,
}

#[derive(Clone, Default, PartialEq)]
pub struct Catalog {
    pub registered: Option<Result<Vec<Entry>, String>>,
    pub drafts: Option<Result<Vec<Entry>, String>>,
}

impl Catalog {
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        [&self.registered, &self.drafts]
            .into_iter()
            .filter_map(|loaded| loaded.as_ref()?.as_ref().ok())
            .flatten()
    }

    pub fn filtered(&self, library: &Library, favorites: Option<&BTreeSet<String>>) -> Vec<&Entry> {
        let words: Vec<String> = library
            .query
            .text
            .split_whitespace()
            .map(str::to_lowercase)
            .collect();
        let mut entries: Vec<_> = self
            .entries()
            .filter(|entry| {
                (!library.favorites_only
                    || favorites.is_some_and(|saved| saved.contains(&entry.key())))
                    && (library.filter == Filter::All || library.filter == entry.kind.filter())
                    && library
                        .owner
                        .as_ref()
                        .is_none_or(|owner| owner == &entry.owner)
                    && library.tag.as_ref().is_none_or(|tag| {
                        entry.tags.as_ref().is_some_and(|tags| tags.contains(tag))
                    })
                    && words.iter().all(|word| entry.search_text().contains(word))
            })
            .collect();
        entries.sort_by(|a, b| {
            let by_name = || a.id.cmp(&b.id).then_with(|| a.key().cmp(&b.key()));
            match library.sort {
                Sort::Name => by_name(),
                Sort::Updated => b.updated.cmp(&a.updated).then_with(by_name),
            }
        });
        entries
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    pub description: String,
    pub owner: String,
    pub source: String,
    pub updated: String,
    pub kind: Kind,
    pub launchable: bool,
    pub editable: bool,
    pub blueprint: bool,
    pub tags: Option<Vec<String>>,
    pub revision: String,
    pub created: String,
    pub relations: Relations,
    pub public: bool,
    pub dispatch: Option<Dispatch>,
    pub variant: Option<String>,
}

impl Entry {
    pub fn key(&self) -> String {
        format!(
            "{}:{}",
            if self.kind.filter() == Filter::Drafts {
                "draft"
            } else {
                "registered"
            },
            self.id
        )
    }

    fn search_text(&self) -> String {
        format!(
            "{} {} {} {} {}",
            self.id,
            self.description,
            self.owner,
            self.source,
            self.tags
                .as_ref()
                .map(|tags| tags.join(" "))
                .unwrap_or_default()
        )
        .to_lowercase()
    }

    pub fn target(&self) -> crate::live::Target {
        match self.kind {
            Kind::Registered => crate::live::Target::Playbook(self.id.clone()),
            Kind::Draft { .. } => crate::live::Target::Draft(self.id.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Registered,
    Draft {
        version: i64,
        compiles: bool,
        retired: bool,
        diagnostics: i64,
    },
}

impl Kind {
    pub fn filter(&self) -> Filter {
        match self {
            Self::Registered => Filter::Registered,
            Self::Draft { .. } => Filter::Drafts,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Registered => "Registered",
            Self::Draft { retired: true, .. } => "Retired draft",
            Self::Draft { .. } => "Draft",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Relations {
    pub source_draft: Option<String>,
    pub origin_playbook: Option<String>,
    pub published_playbook: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Dispatch {
    pub dispatchable: bool,
    pub refusal: Option<String>,
}

#[derive(Deserialize)]
struct Origin {
    playbook: Option<String>,
    repo: Option<String>,
    path: Option<String>,
    rev: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Launch,
    Update,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(crate) struct Registered {
    #[serde(flatten)]
    pub book: crux::dto::Playbook,
    #[serde(default)]
    owner: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    actions: Vec<Permission>,
    #[serde(default)]
    blueprint: bool,
    tags: Option<Vec<String>>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    public: bool,
    dispatch: Option<Dispatch>,
    variant: Option<String>,
}

impl From<Registered> for Entry {
    fn from(value: Registered) -> Self {
        let mut relations = Relations::default();
        let source = match value.book.source {
            crux::dto::PlaybookSource::Git { repo, path, .. } => {
                if path.is_empty() {
                    repo
                } else {
                    format!("{repo}/{path}")
                }
            }
            crux::dto::PlaybookSource::Draft { draft, version } => {
                relations.source_draft = Some(draft.clone());
                format!("Draft {draft} · v{version}")
            }
        };
        Self {
            id: value.book.id,
            description: value.book.description,
            owner: value.owner,
            source,
            updated: value.updated_at,
            kind: Kind::Registered,
            launchable: value
                .actions
                .iter()
                .any(|p| matches!(p, Permission::Launch)),
            editable: value
                .actions
                .iter()
                .any(|p| matches!(p, Permission::Update)),
            blueprint: value.blueprint,
            tags: value.tags,
            revision: value.book.rev,
            created: value.created_at,
            relations,
            public: value.public,
            dispatch: value.dispatch,
            variant: value.variant,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct Draft {
    #[serde(flatten)]
    pub draft: crux::dto::PlaybookDraft,
    #[serde(default)]
    diagnostics: i64,
    #[serde(default)]
    actions: Vec<Permission>,
    tags: Option<Vec<String>>,
    origin: Option<Origin>,
    published_playbook: Option<String>,
    #[serde(default)]
    created_at: String,
}

impl From<Draft> for Entry {
    fn from(value: Draft) -> Self {
        let retired = value.draft.retired_at.is_some();
        let source = value
            .origin
            .as_ref()
            .and_then(|origin| {
                origin.repo.as_ref().map(|repo| {
                    match origin.path.as_deref().filter(|path| !path.is_empty()) {
                        Some(path) => format!("{repo}/{path}"),
                        None => repo.clone(),
                    }
                })
            })
            .unwrap_or_default();
        let revision = value
            .origin
            .as_ref()
            .and_then(|origin| origin.rev.clone())
            .unwrap_or_default();
        let relations = Relations {
            origin_playbook: value.origin.and_then(|origin| origin.playbook),
            published_playbook: value.published_playbook,
            ..Relations::default()
        };
        Self {
            id: value.draft.id,
            description: value.draft.description,
            owner: value.draft.owner,
            source,
            updated: value.draft.updated_at,
            kind: Kind::Draft {
                version: value.draft.latest_version,
                compiles: value.draft.compiles,
                retired,
                diagnostics: value.diagnostics,
            },
            launchable: !retired
                && value.draft.compiles
                && value
                    .actions
                    .iter()
                    .any(|p| matches!(p, Permission::Launch)),
            editable: !retired
                && value
                    .actions
                    .iter()
                    .any(|p| matches!(p, Permission::Update)),
            blueprint: false,
            tags: value.tags,
            revision,
            created: value.created_at,
            relations,
            public: false,
            dispatch: None,
            variant: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::library::{Catalog, Draft, Entry, Filter, Library, Registered, Sort};
    use rune::TextEdit;
    use serde_json::json;

    fn registered() -> Entry {
        serde_json::from_value::<Registered>(json!({
            "id": "triage", "description": "Review incoming issues", "owner": "team:platform",
            "source": {"kind": "git", "repo": "org/packs", "path": "triage"},
            "updated_at": "2026-12-01T12:00:00Z", "actions": ["read", "launch"]
        }))
        .unwrap()
        .into()
    }

    fn draft() -> Entry {
        serde_json::from_value::<Draft>(json!({
            "id": "shared-review", "description": "Review a release", "owner": "user:someone-else",
            "latest_version": 4, "compiles": true, "actions": ["read"],
            "updated_at": "2026-12-10T12:00:00Z"
        }))
        .unwrap()
        .into()
    }

    #[test]
    fn includes_shared_drafts_and_playbooks_without_runs() {
        let catalog = Catalog {
            registered: Some(Ok(vec![registered()])),
            drafts: Some(Ok(vec![draft()])),
        };
        assert_eq!(catalog.filtered(&Library::default(), None).len(), 2);
    }

    #[test]
    fn searches_all_words_across_descriptions_owners_and_sources() {
        let catalog = Catalog {
            registered: Some(Ok(vec![registered()])),
            drafts: Some(Ok(vec![draft()])),
        };
        let library = Library {
            query: TextEdit::new(" REVIEW platform org/PACKS "),
            ..Library::default()
        };
        assert_eq!(
            catalog
                .filtered(&library, None)
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["triage"]
        );
    }

    #[test]
    fn combines_type_and_owner_filters_and_sorts_by_update() {
        let catalog = Catalog {
            registered: Some(Ok(vec![registered()])),
            drafts: Some(Ok(vec![draft()])),
        };
        let mut library = Library {
            sort: Sort::Updated,
            ..Library::default()
        };
        assert_eq!(catalog.filtered(&library, None)[0].id, "shared-review");
        library.filter = Filter::Drafts;
        library.owner = Some("team:platform".into());
        assert!(catalog.filtered(&library, None).is_empty());
    }

    #[test]
    fn absent_permissions_never_offer_a_launch_and_retired_drafts_stay_visible() {
        let entry: Entry = serde_json::from_value::<Draft>(json!({
            "id": "retired", "compiles": true, "retired_at": "2026-12-01T12:00:00Z", "actions": ["launch", "update"]
        })).unwrap().into();
        assert!(!entry.launchable);
        assert!(!entry.editable);
        assert_eq!(entry.kind.label(), "Retired draft");
        assert!(!draft().launchable);
        assert!(registered().launchable);
    }

    #[test]
    fn one_failed_listing_does_not_hide_the_other_catalog() {
        let catalog = Catalog {
            registered: Some(Err("unavailable".into())),
            drafts: Some(Ok(vec![draft()])),
        };
        assert_eq!(catalog.filtered(&Library::default(), None).len(), 1);
    }
    #[test]
    fn tags_search_and_filter_across_registered_playbooks_and_drafts() {
        let mut book = registered();
        book.tags = Some(vec!["gpu".into(), "validation".into()]);
        let mut draft = draft();
        draft.tags = Some(vec!["gpu".into()]);
        let catalog = Catalog {
            registered: Some(Ok(vec![book])),
            drafts: Some(Ok(vec![draft])),
        };
        let mut library = Library {
            tag: Some("gpu".into()),
            ..Library::default()
        };
        assert_eq!(catalog.filtered(&library, None).len(), 2);
        library.query = TextEdit::new("VALIDATION");
        assert_eq!(catalog.filtered(&library, None)[0].id, "triage");
        library.filter = Filter::Drafts;
        assert!(catalog.filtered(&library, None).is_empty());
        assert!(registered().tags.is_none());
    }
    #[test]
    fn favorites_intersect_readable_entries_and_other_library_filters() {
        let book = registered();
        let draft = draft();
        let saved = std::collections::BTreeSet::from([
            book.key(),
            draft.key(),
            "registered:inaccessible".into(),
        ]);
        let catalog = Catalog {
            registered: Some(Ok(vec![book])),
            drafts: Some(Ok(vec![draft])),
        };
        let mut library = Library {
            favorites_only: true,
            ..Library::default()
        };
        assert_eq!(catalog.filtered(&library, Some(&saved)).len(), 2);
        assert!(catalog.filtered(&library, None).is_empty());
        library.filter = Filter::Drafts;
        assert_eq!(
            catalog.filtered(&library, Some(&saved))[0].id,
            "shared-review"
        );
        library.query = TextEdit::new("missing");
        assert!(catalog.filtered(&library, Some(&saved)).is_empty());
        library.query = TextEdit::new("");
        library.owner = Some("team:platform".into());
        assert!(catalog.filtered(&library, Some(&saved)).is_empty());
    }
}
