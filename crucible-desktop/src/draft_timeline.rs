use crate::draft_versions::{Branch, RemoteDraft};
use crux::dto::{DraftFileDiff, DraftHistoryEntry};
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::net::{Connection, within};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Query {
    History { draft: String },
    Commit { draft: String, commit: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub sequence: u64,
    pub query: Query,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CommitDiff {
    pub commit_oid: String,
    pub parent_oid: Option<String>,
    pub files: Vec<DraftFileDiff>,
}

#[derive(Clone)]
pub enum Data {
    History(Graph),
    Commit(CommitDiff),
}

#[derive(Clone)]
pub struct Response {
    pub request: Request,
    pub result: Result<Data, String>,
}

impl Request {
    pub async fn read(self, connection: &Connection) -> Response {
        let result = match &self.query {
            Query::History { draft } => read_graph(connection, draft).await.map(Data::History),
            Query::Commit { draft, commit } => within(
                "the commit changes",
                connection.client.get(&format!(
                    "/api/playbook-drafts/{}/commits/{}/diff",
                    crux::client::encode(draft),
                    crux::client::encode(commit)
                )),
            )
            .await
            .map(Data::Commit),
        };
        Response {
            request: self,
            result,
        }
    }
}

#[derive(Clone)]
pub struct Graph {
    pub branches: Vec<Branch>,
    pub commits: Vec<DraftHistoryEntry>,
}

async fn read_graph(connection: &Connection, draft: &str) -> Result<Graph, String> {
    let path = format!("/api/playbook-drafts/{}", crux::client::encode(draft));
    let remote: RemoteDraft = within("the draft branches", connection.client.get(&path)).await?;
    let histories: Vec<Vec<DraftHistoryEntry>> =
        futures_util::stream::iter(remote.branches.clone())
            .map(|branch| {
                let path = path.clone();
                async move {
                    within(
                        "the Git timeline",
                        connection.client.get(&format!(
                            "{path}/history?branch={}",
                            crux::client::encode(&branch.name)
                        )),
                    )
                    .await
                }
            })
            .buffered(4)
            .try_collect()
            .await?;
    let mut commits = BTreeMap::new();
    let mut branches = remote.branches.clone();
    for (branch, history) in branches.iter_mut().zip(histories) {
        if let Some(entry) = history.first() {
            if let Some(head) = &entry.commit_oid {
                branch.commit_oid = head.clone();
            }
            branch.compiles = entry.schema_digest.is_some();
            branch.diagnostics = usize::try_from(entry.diagnostics)
                .map_err(|_| "The controller returned an invalid diagnostic count.")?;
        }
        for entry in history {
            if let Some(oid) = &entry.commit_oid {
                commits.insert(oid.clone(), entry);
            }
        }
    }
    Ok(Graph {
        branches,
        commits: commits.into_values().collect(),
    })
}

pub struct Station<'a> {
    pub entry: &'a DraftHistoryEntry,
    pub column: u16,
    pub lane: u16,
}

impl Graph {
    pub fn stations(&self) -> Result<Vec<Station<'_>>, String> {
        let entries: BTreeMap<_, _> = self
            .commits
            .iter()
            .filter_map(|entry| entry.commit_oid.as_deref().map(|oid| (oid, entry)))
            .collect();
        if entries.values().any(|entry| entry.parent_oids.is_none()) {
            return Err("Update the controller to show Git ancestry.".into());
        }
        let mut pending: BTreeSet<_> = entries.keys().copied().collect();
        let mut columns = BTreeMap::<&str, u16>::new();
        let mut out = Vec::new();
        while !pending.is_empty() {
            let ready: Vec<_> = pending
                .iter()
                .copied()
                .filter(|oid| {
                    entries[oid].parent_oids.iter().flatten().all(|parent| {
                        !entries.contains_key(parent.as_str())
                            || columns.contains_key(parent.as_str())
                    })
                })
                .collect();
            if ready.is_empty() {
                return Err("The controller returned cyclic Git ancestry.".into());
            }
            for oid in ready {
                let entry = entries[oid];
                let column = entry
                    .parent_oids
                    .iter()
                    .flatten()
                    .filter_map(|parent| columns.get(parent.as_str()))
                    .max()
                    .copied()
                    .map(|column| {
                        column
                            .checked_add(1)
                            .ok_or("Git history is too long to display.")
                    })
                    .transpose()?
                    .unwrap_or(0);
                columns.insert(oid, column);
                out.push(Station {
                    entry,
                    column,
                    lane: 0,
                });
                pending.remove(oid);
            }
        }
        let mut lanes = BTreeMap::new();
        let mut refs: Vec<_> = self.branches.iter().collect();
        refs.sort_by_key(|branch| (!branch.is_default, &branch.name));
        let mut next_lane = 0_u16;
        let mut heads: Vec<_> = refs
            .iter()
            .map(|branch| branch.commit_oid.as_str())
            .collect();
        let mut remaining: Vec<_> = entries.keys().copied().collect();
        remaining.sort_by_key(|oid| std::cmp::Reverse(columns[oid]));
        heads.extend(remaining);
        for head in heads {
            if lanes.contains_key(head) {
                continue;
            }
            let mut cursor = Some(head);
            while let Some(oid) = cursor {
                let Some(entry) = entries.get(oid) else {
                    break;
                };
                if lanes.contains_key(oid) {
                    break;
                }
                lanes.insert(oid, next_lane);
                cursor = entry
                    .parent_oids
                    .as_ref()
                    .and_then(|parents| parents.first())
                    .map(String::as_str);
            }
            next_lane = next_lane
                .checked_add(1)
                .ok_or("Too many Git branches to display.")?;
        }
        for station in &mut out {
            if let Some(oid) = station.entry.commit_oid.as_deref() {
                station.lane = lanes[oid];
            }
        }
        Ok(out)
    }
}

pub struct Timeline {
    pub draft: Option<String>,
    pub branch: String,
    pub history: Option<Result<Graph, String>>,
    pub selected: Option<String>,
    pub changes: Option<Result<CommitDiff, String>>,
    pub diff: rune_kit::diff::DiffState,
    pending: Option<Request>,
    sequence: u64,
}

impl Default for Timeline {
    fn default() -> Self {
        Self {
            draft: None,
            branch: "main".to_string(),
            history: None,
            selected: None,
            changes: None,
            diff: Default::default(),
            pending: None,
            sequence: 0,
        }
    }
}

impl Timeline {
    pub fn reset(&mut self) {
        self.sequence += 1;
        self.draft = None;
        self.branch = "main".to_string();
        self.history = None;
        self.selected = None;
        self.changes = None;
        self.pending = None;
        self.diff = Default::default();
    }

    fn request(&mut self, query: Query) -> Request {
        self.sequence += 1;
        let request = Request {
            sequence: self.sequence,
            query,
        };
        self.pending = Some(request.clone());
        request
    }

    pub fn load(&mut self, draft: &str, branch: &str) -> Request {
        self.draft = Some(draft.to_string());
        self.branch = branch.to_string();
        self.history = None;
        self.selected = None;
        self.changes = None;
        self.request(Query::History {
            draft: draft.to_string(),
        })
    }

    pub fn select(&mut self, oid: &str) -> Option<Request> {
        if self.selected.as_deref() == Some(oid) {
            self.selected = None;
            self.changes = None;
            self.pending = None;
            return None;
        }
        if !self
            .history
            .as_ref()?
            .as_ref()
            .ok()?
            .commits
            .iter()
            .any(|entry| entry.commit_oid.as_deref() == Some(oid))
        {
            return None;
        }
        let draft = self.draft.clone()?;
        self.selected = Some(oid.to_string());
        self.changes = None;
        self.diff = Default::default();
        Some(self.request(Query::Commit {
            draft,
            commit: oid.to_string(),
        }))
    }

    pub fn accept(&mut self, response: &Response) {
        if self.pending.as_ref() != Some(&response.request) {
            return;
        }
        self.pending = None;
        match (&response.request.query, &response.result) {
            (Query::History { .. }, Ok(Data::History(history))) => {
                self.history = Some(Ok(history.clone()))
            }
            (Query::History { .. }, Err(error)) => self.history = Some(Err(error.clone())),
            (Query::Commit { commit, .. }, Ok(Data::Commit(diff)))
                if commit == &diff.commit_oid =>
            {
                self.diff
                    .set_files(rune_kit::diff::parse(&crate::revisions::patch_files(
                        &diff.files,
                    )));
                self.changes = Some(Ok(diff.clone()));
            }
            (Query::Commit { .. }, Err(error)) => self.changes = Some(Err(error.clone())),
            (Query::Commit { .. }, _) => {
                self.changes = Some(Err(
                    "The controller returned a different commit. Refresh the timeline.".to_string(),
                ))
            }
            (Query::History { .. }, _) => {
                self.history = Some(Err(
                    "The controller returned an unexpected timeline response.".to_string(),
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::draft_timeline::{Data, Graph, Response, Timeline};

    fn history(oid: &str) -> Data {
        Data::History(Graph { branches: Vec::new(), commits: serde_json::from_value(serde_json::json!([
            {"version": 0, "commit_oid": oid, "message": "Update workflow", "created_by": "wren", "created_at": "2026-12-13T12:00:00Z"}
        ])).expect("history") })
    }

    #[test]
    fn a_late_history_reply_cannot_replace_a_refreshed_graph() {
        let mut timeline = Timeline::default();
        let old = timeline.load("hello", "main");
        let current = timeline.load("hello", "feature/reporting");
        timeline.accept(&Response {
            request: old,
            result: Ok(history("old")),
        });
        assert!(timeline.history.is_none());
        timeline.accept(&Response {
            request: current,
            result: Ok(history("current")),
        });
        assert_eq!(
            timeline.history.as_ref().unwrap().as_ref().unwrap().commits[0]
                .commit_oid
                .as_deref(),
            Some("current")
        );
    }

    #[test]
    fn leaving_and_returning_to_a_draft_invalidates_pending_commit_changes() {
        let mut timeline = Timeline::default();
        let initial = timeline.load("hello", "main");
        timeline.accept(&Response {
            request: initial,
            result: Ok(history("one")),
        });
        let pending = timeline.select("one").expect("commit request");
        timeline.reset();
        timeline.load("hello", "main");
        timeline.accept(&Response {
            request: pending,
            result: Err("stale failure".into()),
        });
        assert!(timeline.changes.is_none());
        assert!(timeline.history.is_none());
        assert!(timeline.selected.is_none());
    }

    #[test]
    fn collapsing_a_commit_discards_its_late_reply() {
        let mut timeline = Timeline::default();
        let initial = timeline.load("hello", "main");
        timeline.accept(&Response {
            request: initial,
            result: Ok(history("one")),
        });
        assert!(timeline.select("absent").is_none());
        let pending = timeline.select("one").expect("commit request");
        assert!(timeline.select("one").is_none());
        timeline.accept(&Response {
            request: pending,
            result: Err("stale failure".into()),
        });
        assert!(timeline.changes.is_none());
        assert!(timeline.selected.is_none());
    }

    fn graph(commits: &[(&str, &[&str])], refs: &[(&str, &str)]) -> Graph {
        Graph {
            commits: commits
                .iter()
                .map(|(oid, parents)| {
                    serde_json::from_value(serde_json::json!({
                        "version": 0, "commit_oid": oid, "parent_oids": parents
                    }))
                    .expect("commit")
                })
                .collect(),
            branches: refs
                .iter()
                .map(|(name, oid)| crate::draft_versions::Branch {
                    name: name.to_string(),
                    commit_oid: oid.to_string(),
                    is_default: *name == "main",
                    compiles: true,
                    diagnostics: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn forks_and_merges_keep_the_main_line_and_use_real_parent_columns() {
        let graph = graph(
            &[
                ("merge", &["main", "feature"]),
                ("feature", &["root"]),
                ("root", &[]),
                ("main", &["root"]),
            ],
            &[("main", "merge"), ("feature", "feature")],
        );
        let nodes = graph.stations().expect("layout");
        let at = |oid: &str| {
            nodes
                .iter()
                .find(|node| node.entry.commit_oid.as_deref() == Some(oid))
                .expect("station")
        };
        assert_eq!(
            (at("root").column, at("main").column, at("merge").column),
            (0, 1, 2)
        );
        assert_eq!(
            (at("root").lane, at("main").lane, at("merge").lane),
            (0, 0, 0)
        );
        assert_eq!((at("feature").column, at("feature").lane), (1, 1));
    }

    #[test]
    fn deleted_branch_refs_preserve_the_merged_lane() {
        let graph = graph(
            &[
                ("merge", &["main", "feature"]),
                ("feature", &["root"]),
                ("root", &[]),
                ("main", &["root"]),
            ],
            &[("main", "merge")],
        );
        let nodes = graph.stations().expect("layout");
        assert!(
            nodes
                .iter()
                .any(|node| node.entry.commit_oid.as_deref() == Some("feature") && node.lane == 1)
        );
    }

    #[test]
    fn truncated_history_does_not_invent_missing_parent_nodes() {
        let graph = graph(&[("head", &["absent"])], &[("main", "head")]);
        let nodes = graph.stations().expect("layout");
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].column, 0);
    }

    #[test]
    fn cyclic_ancestry_is_refused() {
        let graph = graph(&[("one", &["two"]), ("two", &["one"])], &[("main", "one")]);
        assert!(graph.stations().is_err());
    }
}
