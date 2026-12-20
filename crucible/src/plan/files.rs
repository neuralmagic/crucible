//! The declared files a run's tasks captured, under `state/files/<task>/<declared>`, where
//! `<task>` is [`TaskName::dir_name`]. A task's set is published whole or not at all: a
//! directory exists only for a task that delivered every file it declared, so a partial capture
//! never reaches a descendant.

use std::path::{Path, PathBuf};

use crate::plan::ir::{Task, TaskName};

pub struct CapturedFiles {
    root: PathBuf,
}

impl CapturedFiles {
    pub fn new(state: &Path) -> Self {
        CapturedFiles {
            root: state.join("files"),
        }
    }

    /// The directory every set is published under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, task: &TaskName) -> PathBuf {
        self.root.join(task.dir_name().as_ref())
    }

    pub fn path(&self, task: &TaskName, declared: &str) -> PathBuf {
        self.dir(task).join(declared)
    }

    /// Whether a complete set captured in this run is there to stage for `task`'s dependents.
    pub fn has(&self, task: &TaskName) -> bool {
        self.dir(task).is_dir()
    }

    /// The bytes of one declared file captured under `producer`'s name, if any.
    pub fn read(&self, producer: &TaskName, declared: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path(producer, declared)).ok()
    }

    /// Discard the set published under `task`'s name, and for a mapped node the sets published
    /// under its instances' names too: a node that did not expand this run has no instance
    /// rows, so nothing else in the run ever reaches them. Called when a task settles without
    /// producing evidence, so a set from an earlier run cannot outlive its producer's silence.
    pub fn drop(&self, task: &Task) {
        let _ = std::fs::remove_dir_all(self.dir(&task.name));
        if task.over.is_none() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let node = format!("{}[", task.name.dir_name());
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(&node) && name.ends_with(']') {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::files::CapturedFiles;
    use crate::plan::ir::{ItemKey, Join, Stage, Task, TaskKind, TaskName};

    fn mapped(name: &str) -> Task {
        Task {
            params: Default::default(),
            inputs: Default::default(),
            bounded_outputs: false,
            block_worktree: None,
            name: name.into(),
            task: TaskKind::Command {
                command: "true".into(),
            },
            depends_on: Vec::new(),
            session: None,
            needs: "any".into(),
            required: true,
            execution: None,
            isolation: None,
            join: Join::default(),
            stage: Stage::Iteration,
            emits: crate::plan::ir::Emits::default(),
            emits_files: Vec::new(),
            over: Some(crate::plan::ir::over::Over::Ref(
                crate::plan::ir::OutputRef {
                    task: "discover".into(),
                    field: crate::plan::ir::OutputField("items".into()),
                },
            )),
            max_fanout: Some(4),
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    #[test]
    fn a_set_is_seen_once_published_and_dropped_with_its_instances() {
        let state = tempfile::tempdir().unwrap();
        let files = CapturedFiles::new(state.path());
        let audit = mapped("audit");
        let alpha = TaskName::instance(&audit.name, &ItemKey::new("alpha").unwrap());
        let other: TaskName = "report".into();
        assert!(!files.has(&audit.name));
        assert_eq!(files.read(&alpha, "out.json"), None);
        for name in [&audit.name, &alpha, &other] {
            std::fs::create_dir_all(files.dir(name)).unwrap();
        }
        std::fs::write(files.path(&alpha, "out.json"), b"{}").unwrap();
        assert!(files.has(&audit.name));
        assert!(files.has(&alpha));
        assert_eq!(files.read(&alpha, "out.json"), Some(b"{}".to_vec()));
        files.drop(&audit);
        assert!(!files.has(&audit.name), "the node's own set is dropped");
        assert!(!files.has(&alpha), "an instance's set goes with its node");
        assert!(files.has(&other), "another task's set stays");
    }

    /// A key that holds a separator or climbs still names one directory directly under the
    /// root, and dropping the node drops it.
    #[test]
    fn an_instance_whose_key_holds_a_separator_publishes_under_one_escaped_directory() {
        let state = tempfile::tempdir().unwrap();
        let files = CapturedFiles::new(state.path());
        let audit = mapped("audit");
        for (key, dir) in [
            ("llm-d/llm-d-router", "audit[llm-d%2Fllm-d-router]"),
            ("../../escape", "audit[%2E.%2F..%2Fescape]"),
        ] {
            let instance = TaskName::instance(&audit.name, &ItemKey::new(key).unwrap());
            assert_eq!(files.dir(&instance), files.root().join(dir));
            assert_eq!(files.dir(&instance).parent(), Some(files.root()));
            std::fs::create_dir_all(files.dir(&instance)).unwrap();
            std::fs::write(files.path(&instance, "out.txt"), key).unwrap();
            assert_eq!(
                files.read(&instance, "out.txt"),
                Some(key.as_bytes().to_vec())
            );
        }
        assert!(!state.path().join("escape]").exists());
        files.drop(&audit);
        assert_eq!(std::fs::read_dir(files.root()).unwrap().count(), 0);
    }

    #[test]
    fn dropping_a_node_drops_its_instances_by_the_nodes_directory_name() {
        let state = tempfile::tempdir().unwrap();
        let files = CapturedFiles::new(state.path());
        let key = ItemKey::new("k").unwrap();
        let flat = mapped("x%2Fy");
        let nested = mapped("b/m");
        let kept = TaskName::instance(&"x".into(), &key);
        for node in [&flat, &nested] {
            std::fs::create_dir_all(files.dir(&TaskName::instance(&node.name, &key))).unwrap();
        }
        std::fs::create_dir_all(files.dir(&kept)).unwrap();
        files.drop(&flat);
        assert!(!files.has(&TaskName::instance(&flat.name, &key)));
        files.drop(&nested);
        assert!(!files.has(&TaskName::instance(&nested.name, &key)));
        assert!(files.has(&kept), "another node's instance stays");
    }
}
