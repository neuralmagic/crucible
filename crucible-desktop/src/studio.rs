//! Fixing a pack and running it again from the tracker: a draft's working copy beside the run
//! that showed the problem, and a rerun of that run that reuses what already passed.

use crux::dto::RerunPreview;
use serde_json::{Map, Value};

use crate::live::{self, Target};
use crate::{App, PackSource};

/// A launch form's request to rerun a finished run from some of its tasks.
#[derive(Clone, Debug, PartialEq)]
pub struct Rerun {
    pub run: String,
    /// The tasks to dispatch again; empty reruns what did not pass.
    pub from: Vec<String>,
    /// The parent launch's params, sent unchanged.
    pub params: Value,
    pub preview: Option<Result<RerunPreview, String>>,
    /// Only a preview newer than this answers the form.
    asked: u64,
}

impl Rerun {
    /// Why the rerun cannot be sent yet.
    pub fn blocked(&self) -> Option<String> {
        match &self.preview {
            None => Some("Still reading what the rerun would reuse".to_string()),
            Some(Err(error)) => Some(error.clone()),
            Some(Ok(preview)) if !preview.changed.is_empty() => Some(format!(
                "Changed since the run: {}",
                preview.changed.join(", ")
            )),
            Some(Ok(_)) => None,
        }
    }
}

/// The body of a launch: a draft's params go as strings, and a rerun names its parent.
pub fn launch_body(
    target: &Target,
    params: Value,
    max_cost: f64,
    max_time: &str,
    max_queue: Option<&str>,
    digest: Option<&str>,
    rerun: Option<&Rerun>,
) -> Value {
    let params = match (target, params) {
        (Target::Draft(_) | Target::DraftBranch { .. }, Value::Object(object)) => Value::Object(
            object
                .into_iter()
                .map(|(name, value)| {
                    let text = match value {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    (name, Value::String(text))
                })
                .collect::<Map<_, _>>(),
        ),
        (_, params) => params,
    };
    let mut body = serde_json::json!({
        "params": params,
        "max_cost": max_cost,
        "max_time": max_time,
    });
    if let Some(max_queue) = max_queue {
        body["max_queue"] = Value::String(max_queue.to_string());
    }
    if let Some(digest) = digest.filter(|_| target.branch().is_some()) {
        body["schema_digest"] = Value::String(digest.to_string());
    }
    if let Some(branch) = target.branch() {
        body["branch"] = Value::String(branch.to_string());
    }
    if let Some(rerun) = rerun {
        body["rerun"] = serde_json::json!({ "of": rerun.run, "from": rerun.from });
    }
    body
}

/// The draft id a user's edits of registered playbook `playbook` go to.
pub fn draft_id(playbook: &str, user: &str) -> String {
    let user: String = user
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let user = user.trim_matches('-');
    if user.is_empty() {
        format!("{playbook}-draft")
    } else {
        format!("{playbook}-{user}")
    }
}

impl App {
    pub(crate) fn user(&self) -> Option<&str> {
        match &*self.remote.live {
            live::LiveView::Ready { identity, .. } if !identity.user.is_empty() => {
                Some(&identity.user)
            }
            _ => None,
        }
    }

    /// Whether the shown launch ran a draft's save.
    fn draft_run(&self) -> bool {
        self.selected_detail()
            .and_then(|detail| detail.launch.as_ref())
            .is_some_and(|record| record.launch.draft_version.is_some())
    }

    /// The draft the shown run's pack is edited in, and the registered playbook a new one
    /// starts from: the draft itself for a draft run, else the user's own draft of the playbook.
    pub fn draft_target(&self) -> Option<(String, Option<String>)> {
        if self.page == crate::Page::Playbooks
            && let Some(entry) = self
                .remote
                .catalog
                .entries()
                .find(|entry| Some(entry.key()) == self.remote.library.selected)
            && matches!(entry.kind, crate::library::Kind::Draft { .. })
        {
            return Some((entry.id.clone(), None));
        }
        let Some(launch) = self.selected_live() else {
            return self.selected_draft().map(|draft| (draft.id.clone(), None));
        };
        if self.draft_run() {
            return Some((launch.id.clone(), None));
        }
        if !self.remote.registered.iter().any(|id| id == &launch.id) {
            return None;
        }
        Some((draft_id(&launch.id, self.user()?), Some(launch.id.clone())))
    }

    /// Whether the Pack tab shows the working copy rather than the run's own pack.
    pub fn showing_working(&self) -> bool {
        self.remote.working_pack.is_some()
            && match self.run.pack_source {
                Some(source) => source == PackSource::Working,
                None => self.draft_run() || self.selected_draft().is_some(),
            }
    }

    /// Keep the working copy in step with the shown run and with what its watcher last read.
    pub fn refresh_working(&mut self) -> bool {
        let mut changed = false;
        if let Ok(mut pending) = self.commit_msg_pending.lock()
            && let Some(result) = pending.take()
        {
            match result {
                Ok(msg) => {
                    self.run.draft_commit_msg = rune::TextEdit::new(&msg);
                    self.run.draft_note = None;
                }
                Err(error) => {
                    self.run.draft_note = Some(Err(error));
                }
            }
            changed = true;
        }
        let draft = self.draft_target().map(|(draft, _)| draft);
        if self.remote.working_sent != draft {
            self.remote.working_watch.watch(draft.as_deref());
            self.remote.working_sent = draft;
            self.remote.working = None;
            self.remote.working_pack = None;
            self.remote.working_preview = None;
            self.remote.working_edited = false;
            changed = true;
        }
        let Some((version, copy)) = self.remote.working_watch.take(self.remote.working_seen) else {
            return changed;
        };
        self.remote.working_seen = version;
        match copy {
            Some(copy) if Some(&copy.working.draft) == self.remote.working_sent.as_ref() => {
                self.remote.working = Some(copy.working.clone());
                self.remote.working_pack = Some(copy.pack.clone());
                self.remote.working_preview = Some(copy.preview.clone());
                self.remote.working_edited = copy.edited;
            }
            Some(_) => return changed,
            None => {
                self.remote.working = None;
                self.remote.working_pack = None;
                self.remote.working_preview = None;
                self.remote.working_edited = false;
            }
        }
        true
    }

    /// Keep working copies in the folder typed in Settings from now on.
    pub fn set_drafts_dir(&mut self) {
        let typed = self.drafts_dir.text.clone();
        self.drafts_error = self.settings.set_drafts_dir(&typed).err();
        if self.drafts_error.is_none() {
            self.remote
                .set_drafts(&self.net, self.settings.drafts_root(), self.waker.as_ref());
        }
    }

    /// Pull the shown run's draft into its working copy, creating the draft when it is new.
    pub fn pull_draft(&mut self) {
        let Some((draft, template)) = self.draft_target() else {
            return;
        };
        self.remote.draft_busy = true;
        self.run.draft_note = None;
        self.remote.draft_after = self.remote.replies;
        self.remote.live_client.pull(&draft, template.as_deref());
    }

    pub fn edit_commit_msg_in_editor(&mut self) {
        let Some(working) = self.remote.working.as_ref() else {
            return;
        };
        let initial = self.run.draft_commit_msg.text.clone();
        let dir = working.dir.clone();
        let commit_editor_command = self.settings.commit_editor_command.clone();
        let editor_custom = self.settings.editor_custom;
        let editor_command = self.settings.editor_command.clone();
        let editor = self.settings.editor;
        let slot = std::sync::Arc::clone(&self.commit_msg_pending);
        std::thread::spawn(move || {
            let result = crate::editor::edit_commit_message(
                &initial,
                &dir,
                &commit_editor_command,
                editor_custom,
                &editor_command,
                editor,
            );
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(result);
            }
        });
    }

    /// Save the working copy as its draft's next version.
    pub fn save_draft(&mut self) {
        let Some(working) = self.remote.working.clone() else {
            return;
        };
        let message = {
            let trimmed = self.run.draft_commit_msg.text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        };
        self.remote.draft_busy = true;
        self.run.draft_note = None;
        self.remote.draft_after = self.remote.replies;
        self.remote.live_client.save(working, message);
    }

    pub fn show_pack(&mut self, source: PackSource) {
        self.run.pack_source = Some(source);
        self.run.pack_file = None;
    }

    /// Launch the working copy's draft.
    pub fn launch_working(&mut self) {
        if let Some(working) = &self.remote.working {
            if working.branch.as_deref() == Some("detached") {
                self.run.draft_note = Some(Err(
                    "Choose a branch in your working copy before launching it.".to_string(),
                ));
                return;
            }
            let target = match working.branch.as_deref() {
                Some(branch) => Target::DraftBranch {
                    id: working.draft.clone(),
                    branch: branch.to_string(),
                },
                _ => Target::Draft(working.draft.clone()),
            };
            self.open_launcher(target);
        }
    }

    pub(crate) fn answer_draft(&mut self, synced: Option<live::Synced>) {
        let Some(synced) =
            synced.filter(|s| self.remote.draft_busy && s.seq > self.remote.draft_after)
        else {
            return;
        };
        self.remote.replies = self.remote.replies.max(synced.seq);
        self.remote.draft_busy = false;
        match synced.result {
            Ok((working, note)) => {
                self.remote.working = Some(working);
                self.remote.working_watch.reread();
                self.run.pack_source = Some(PackSource::Working);
                self.run.pack_file = None;
                self.run.draft_note = note.map(Ok);
                self.run.draft_commit_msg = rune::TextEdit::new("");
                self.reread_history();
                if self.page == crate::Page::Playbooks
                    && let Some(key) = self.remote.library.selected.clone()
                {
                    self.open_playbook_overview(&key);
                }
            }
            Err(error) => self.run.draft_note = Some(Err(error)),
        }
    }

    /// What a launch form for `playbook` starts: the registered playbook, the draft the shown
    /// run came from, or the shown draft once it compiles.
    pub fn launch_target(&self, playbook: &str) -> Option<Target> {
        if self.remote.registered.iter().any(|id| id == playbook) {
            return Some(Target::Playbook(playbook.to_string()));
        }
        if let Some(draft) = self.selected_draft() {
            return (draft.id == playbook && draft.compiles)
                .then(|| Target::Draft(playbook.to_string()));
        }
        let shown = self.selected_live()?;
        (shown.id == playbook && self.draft_run()).then(|| Target::Draft(playbook.to_string()))
    }

    /// The shown run, when it has finished and can be rerun: what a rerun starts, its run id,
    /// and the params it was launched with.
    pub fn rerunnable(&self) -> Option<(Target, String, Value)> {
        let launch = self.selected_live()?;
        if launch.status.is_running() {
            return None;
        }
        let record = self.selected_detail()?.launch.as_ref()?;
        let run = record.runs.first()?.run_id.clone();
        let target = match record.launch.draft_version {
            Some(_) => match record.launch.draft_ref.as_deref() {
                Some(branch) => Target::DraftBranch {
                    id: launch.id.clone(),
                    branch: branch.to_string(),
                },
                None => Target::Draft(launch.id.clone()),
            },
            None if self.remote.registered.iter().any(|id| id == &launch.id) => {
                Target::Playbook(launch.id.clone())
            }
            None => return None,
        };
        Some((target, run, record.launch.params.clone()))
    }

    /// Open a launch form that reruns the shown run from `from`.
    pub fn open_rerun(&mut self, from: Vec<String>) {
        let Some((target, run, params)) = self.rerunnable() else {
            return;
        };
        self.open_launcher(target);
        let asked = self.remote.replies;
        if let Some(launcher) = &mut self.remote.launcher {
            launcher.rerun = Some(Rerun {
                run: run.clone(),
                from: from.clone(),
                params,
                preview: None,
                asked,
            });
        }
        self.remote.live_client.preview_rerun(&run, from);
    }

    /// Add the tasks a preview found changed to the rerun, and ask again.
    pub fn widen_rerun(&mut self) {
        let asked = self.remote.replies;
        let Some(rerun) = self.remote.launcher.as_mut().and_then(|l| l.rerun.as_mut()) else {
            return;
        };
        let Some(Ok(preview)) = &rerun.preview else {
            return;
        };
        for task in &preview.changed {
            if !rerun.from.contains(task) {
                rerun.from.push(task.clone());
            }
        }
        rerun.preview = None;
        rerun.asked = asked;
        let (run, from) = (rerun.run.clone(), rerun.from.clone());
        self.remote.live_client.preview_rerun(&run, from);
    }

    pub(crate) fn answer_rerun(&mut self, reran: Option<live::Reran>) {
        let Some(rerun) = self.remote.launcher.as_mut().and_then(|l| l.rerun.as_mut()) else {
            return;
        };
        let Some(reran) =
            reran.filter(|r| r.seq > rerun.asked && r.run == rerun.run && r.from == rerun.from)
        else {
            return;
        };
        rerun.asked = reran.seq;
        rerun.preview = Some(reran.result);
        self.remote.replies = self.remote.replies.max(reran.seq);
    }

    /// The shown run written up for a coding agent, about `task` when one is named.
    pub fn handoff(&self, task: Option<&str>) -> Option<crate::handoff::Handoff> {
        use crate::handoff::{Fix, Handoff, LOG_LINES};
        use crate::session::TaskState;
        use crucible_contract::session::TaskStatus;

        let launch = self.selected_live()?;
        let detail = self.selected_detail()?;
        let record = detail.launch.as_ref()?;
        let (draft, template) = self.draft_target()?;
        let root = self.settings.drafts_root()?;
        let mine = self.remote.working.as_ref().filter(|w| w.draft == draft);
        let pulled = mine.is_some_and(|w| {
            !self.remote.working_edited && Some(w.base) == record.launch.draft_version
        });
        let dir = match mine {
            Some(working) if pulled => working.dir.clone(),
            Some(_) => crate::draft::dir(&root, &format!("{draft}-agent")),
            None => crate::draft::dir(&root, &draft),
        };
        let fix = match template {
            Some(playbook) => Fix::Registered { playbook, draft },
            None => Fix::Draft { draft, pulled },
        };
        let failed = detail
            .fold
            .tasks
            .iter()
            .flat_map(|t| {
                let own = (t.name.clone(), t.state(), t.result.as_ref().map(|r| r.note.clone()));
                let instances = t.instances.iter().map(|i| {
                    (
                        format!("{}[{}]", t.name, i.key),
                        i.state(),
                        i.result.as_ref().map(|r| r.note.clone()),
                    )
                });
                std::iter::once(own).chain(instances)
            })
            .filter(|(_, state, _)| {
                matches!(state, TaskState::Settled(status) if *status != TaskStatus::Pass)
            })
            .map(|(name, _, note)| (name, note.unwrap_or_default()))
            .collect();
        let mut log: Vec<String> = detail
            .log
            .iter()
            .filter(|line| task.is_none_or(|task| line.is_for(task)))
            .map(|line| line.raw.clone())
            .rev()
            .take(LOG_LINES)
            .collect();
        log.reverse();
        let pack_dir = self
            .shown_pack()
            .and_then(|pack| pack.disk.as_ref())
            .map(|d| d.dir().to_path_buf());
        let mut problems: Vec<String> = self
            .checks
            .problems
            .iter()
            .flat_map(|(path, found)| {
                let file = pack_dir
                    .as_deref()
                    .and_then(|dir| path.strip_prefix(dir).ok())
                    .unwrap_or(path)
                    .display()
                    .to_string();
                found.iter().map(move |p| {
                    format!(
                        "{file}:{}:{} {}: {}",
                        p.start.line + 1,
                        p.start.character + 1,
                        format!("{:?}", p.severity).to_lowercase(),
                        p.message
                    )
                })
            })
            .collect();
        problems.sort();
        Some(Handoff {
            playbook: launch.id.clone(),
            key: launch.key.clone(),
            run: record.runs.first().map(|run| run.run_id.clone()),
            tracker: self.link_here(task)?.url(),
            task: task.map(ToString::to_string),
            why: launch.why.clone(),
            failed,
            log,
            problems,
            fix,
            dir,
            max_cost: record.launch.bounds.max_cost,
            max_time: Some(record.launch.bounds.max_time.clone())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "30m".to_string()),
        })
    }

    /// Write the brief for the shown run, about `task` when one is named, and return its text
    /// for the clipboard.
    pub fn hand_off(&mut self, task: Option<&str>) -> Option<String> {
        let Some(handoff) = self.handoff(task) else {
            self.run.handoff_note = Some(Err("This run has no pack to fix".to_string()));
            return None;
        };
        let text = crate::handoff::brief(&handoff);
        self.run.handoff_note = Some(
            crate::handoff::root()
                .ok_or_else(|| "no home directory for briefs".to_string())
                .and_then(|root| {
                    crate::handoff::save(&root, &handoff.key, task, &text)
                        .map_err(|e| format!("writing the brief: {e}"))
                }),
        );
        Some(text)
    }

    /// Open `file` at `line` on the Git host the shown pack is pinned to.
    pub fn open_on_git(&mut self, file: &str, line: usize) {
        let Some(url) = self.shown_pack().and_then(|pack| pack.web_url(file, line)) else {
            return;
        };
        self.editor_error = crate::editor::open_url(&url).err();
    }
}

#[cfg(test)]
mod tests {
    use crux::dto::RerunPreview;
    use serde_json::json;

    use crate::live::Target;
    use crate::studio::{Rerun, draft_id, launch_body};

    fn rerun(preview: Option<Result<RerunPreview, String>>) -> Rerun {
        Rerun {
            run: "run-7".into(),
            from: vec!["check".into()],
            params: json!({"repo": "a/b", "limit": 2}),
            preview,
            asked: 0,
        }
    }

    fn preview(changed: &[&str]) -> RerunPreview {
        RerunPreview {
            run_id: "run-7".into(),
            playbook: "triage".into(),
            draft_version: None,
            reused: Vec::new(),
            rerun: vec!["check".into()],
            reused_usd: 0.0,
            changed: changed.iter().map(|t| t.to_string()).collect(),
        }
    }

    #[test]
    fn a_draft_launch_sends_its_params_as_strings_with_the_digest() {
        let body = launch_body(
            &Target::Draft("triage-me".into()),
            json!({"repo": "a/b", "limit": 2, "deep": true}),
            3.0,
            "20m",
            Some("6h"),
            Some("sha256:cc"),
            None,
        );
        assert_eq!(
            body,
            json!({
                "params": {"repo": "a/b", "limit": "2", "deep": "true"},
                "max_cost": 3.0,
                "max_time": "20m",
                "max_queue": "6h",
                "schema_digest": "sha256:cc",
                "branch": "main",
            })
        );
    }

    #[test]
    fn a_branch_launch_keeps_its_branch_and_stringifies_params() {
        let body = launch_body(
            &Target::DraftBranch {
                id: "triage-me".into(),
                branch: "feature/reporting".into(),
            },
            json!({"limit": 2}),
            3.0,
            "20m",
            None,
            Some("sha256:cc"),
            None,
        );
        assert_eq!(body["branch"], "feature/reporting");
        assert_eq!(body["params"], json!({"limit": "2"}));
        assert_eq!(body["schema_digest"], "sha256:cc");
    }

    #[test]
    fn a_registered_rerun_keeps_typed_params_and_names_its_parent() {
        let ask = rerun(None);
        let body = launch_body(
            &Target::Playbook("triage".into()),
            ask.params.clone(),
            3.0,
            "20m",
            None,
            Some("ignored for a registered playbook"),
            Some(&ask),
        );
        assert_eq!(
            body,
            json!({
                "params": {"repo": "a/b", "limit": 2},
                "max_cost": 3.0,
                "max_time": "20m",
                "rerun": {"of": "run-7", "from": ["check"]},
            })
        );
    }

    #[test]
    fn a_rerun_waits_for_a_clean_preview() {
        assert!(rerun(None).blocked().is_some());
        assert_eq!(
            rerun(Some(Err("run run-7 has not finished".into()))).blocked(),
            Some("run run-7 has not finished".into())
        );
        assert_eq!(
            rerun(Some(Ok(preview(&["plan", "fetch"])))).blocked(),
            Some("Changed since the run: plan, fetch".into())
        );
        assert_eq!(rerun(Some(Ok(preview(&[])))).blocked(), None);
    }

    #[test]
    fn a_users_draft_of_a_playbook_is_a_slug() {
        assert_eq!(draft_id("triage", "weaton"), "triage-weaton");
        assert_eq!(draft_id("triage", "Will.Eaton@x"), "triage-will-eaton-x");
        assert_eq!(draft_id("triage", "@@"), "triage-draft");
    }
}
