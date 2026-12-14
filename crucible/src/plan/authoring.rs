use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use crate::plan::ir::ValidPlan;
use crate::plan::workflow::WorkflowCfg;

pub const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_TASKS: usize = crate::plan::starlark::error::MAX_TASKS;

#[derive(Debug, serde::Serialize)]
pub struct Diagnostic {
    pub file: String,
    pub line: usize,
    pub column: usize,
    pub pointer: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{}:{}:{}: {}{}", .0.file, .0.line, .0.column, .0.message, crate::plan::diag::hint(.0.suggestion.as_deref()))]
    Invalid(Diagnostic),
}

impl Error {
    pub fn diagnostic(&self) -> &Diagnostic {
        match self {
            Self::Invalid(diagnostic) => diagnostic,
        }
    }
}

pub struct Authored {
    pub workflow: WorkflowCfg,
    pub plan: ValidPlan,
}

pub fn read(path: &Path) -> Result<Authored, Error> {
    parse(&read_source(path)?, path)
}

pub fn read_source(path: &Path) -> Result<String, Error> {
    let mut source = Vec::new();
    let failure = |message: String| Source::new("", path).error("", message, None);
    let file = std::fs::File::open(path)
        .map_err(|error| failure(format!("reading workflow JSON: {error}")))?;
    let bound = u64::try_from(MAX_BYTES)
        .map_err(|error| failure(format!("converting workflow JSON byte limit: {error}")))?;
    file.take(bound.saturating_add(1))
        .read_to_end(&mut source)
        .map_err(|error| failure(format!("reading workflow JSON: {error}")))?;
    if source.len() > MAX_BYTES {
        return Err(failure(format!("workflow JSON exceeds {MAX_BYTES} bytes")));
    }
    String::from_utf8(source)
        .map_err(|error| failure(format!("workflow JSON is not UTF-8: {error}")))
}

pub fn parse(text: &str, path: &Path) -> Result<Authored, Error> {
    let mut source = Source::new(text, path);
    if text.len() > MAX_BYTES {
        return Err(source.error("", format!("workflow JSON exceeds {MAX_BYTES} bytes"), None));
    }
    source.check_depth()?;
    let raw: &RawValue = serde_json::from_str(text).map_err(|error| source.syntax("", 0, error))?;
    source.index(raw, "")?;
    let value: Value = serde_json::from_str(text).map_err(|error| source.syntax("", 0, error))?;
    source.fields(
        &value,
        "",
        &["type", "result", "history_record", "params", "task"],
    )?;
    if value.get("type").and_then(Value::as_str) != Some("playbook") {
        return Err(source.error(
            "/type",
            "workflow JSON requires type = \"playbook\"".into(),
            None,
        ));
    }
    let mut count = 0;
    let mut tasks = BTreeMap::new();
    source.tasks(value.get("task"), "/task", "", &mut count, &mut tasks)?;
    let mut workflow: WorkflowCfg = serde_path_to_error::deserialize(
        &mut serde_json::Deserializer::from_str(text),
    )
    .map_err(|error| {
        let pointer = error
            .path()
            .iter()
            .map(|segment| match segment {
                serde_path_to_error::Segment::Seq { index } => format!("/{index}"),
                serde_path_to_error::Segment::Map { key } => format!("/{}", escape(key)),
                _ => String::new(),
            })
            .collect::<String>();
        source.error(&pointer, error.inner().to_string(), None)
    })?;
    crate::plan::ir::input_graph::infer(&mut workflow.tasks);
    workflow.validate_located().map_err(|located| {
        let task = located.0.iter().find(|name| tasks.contains_key(&name.0));
        let pointer = task
            .and_then(|name| tasks.get(&name.0))
            .map(String::as_str)
            .unwrap_or("");
        let parent = task
            .and_then(|name| name.0.rsplit_once('/'))
            .map_or("", |(parent, _)| parent);
        let suggestion = unknown_reference(&located.1)
            .and_then(|unknown| {
                crate::plan::diag::suggest(
                    unknown,
                    tasks.keys().filter_map(|name| {
                        let (scope, leaf) = name.rsplit_once('/').unwrap_or(("", name));
                        (scope == parent).then_some(leaf)
                    }),
                )
            })
            .map(str::to_owned);
        source.error(pointer, located.1.to_string(), suggestion)
    })?;
    let plan = workflow
        .playbook_plan()
        .map_err(|error| source.error("", format!("{error:#}"), None))?;
    Ok(Authored { workflow, plan })
}

fn unknown_reference(error: &crate::plan::workflow::WorkflowError) -> Option<&str> {
    fn plan(error: &crate::plan::ir::error::PlanError) -> Option<&str> {
        use crate::plan::ir::error::PlanError;
        match error {
            PlanError::UnknownDependency { dependency, .. } => Some(dependency),
            PlanError::UnknownReportResult { result, .. } => Some(result),
            PlanError::Many { errors } => errors.iter().find_map(|(_, error)| plan(error)),
            _ => None,
        }
    }
    match error {
        crate::plan::workflow::WorkflowError::Plan(error) => plan(error),
        _ => None,
    }
}

fn escape(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

struct Source<'a> {
    text: &'a str,
    path: &'a Path,
    offsets: BTreeMap<String, usize>,
}

impl<'a> Source<'a> {
    fn new(text: &'a str, path: &'a Path) -> Self {
        Self {
            text,
            path,
            offsets: BTreeMap::new(),
        }
    }

    fn error(&self, pointer: &str, message: String, suggestion: Option<String>) -> Error {
        let mut ancestor = pointer;
        let offset = loop {
            if let Some(offset) = self.offsets.get(ancestor) {
                break *offset;
            }
            let Some((parent, _)) = ancestor.rsplit_once('/') else {
                break 0;
            };
            ancestor = parent;
        };
        self.at(pointer, offset, message, suggestion)
    }

    fn at(
        &self,
        pointer: &str,
        offset: usize,
        message: String,
        suggestion: Option<String>,
    ) -> Error {
        let before = &self.text[..offset.min(self.text.len())];
        Error::Invalid(Diagnostic {
            file: self.path.display().to_string(),
            line: before.bytes().filter(|byte| *byte == b'\n').count() + 1,
            column: before
                .rsplit('\n')
                .next()
                .map_or(1, |line| line.chars().count() + 1),
            pointer: pointer.to_owned(),
            message,
            suggestion,
        })
    }

    fn syntax(&self, pointer: &str, start: usize, error: serde_json::Error) -> Error {
        let tail = &self.text[start..];
        let line_start = tail
            .split_inclusive('\n')
            .take(error.line().saturating_sub(1))
            .map(str::len)
            .sum::<usize>();
        let mut offset =
            (start + line_start + error.column().saturating_sub(1)).min(self.text.len());
        while !self.text.is_char_boundary(offset) {
            offset = offset.saturating_sub(1);
        }
        self.at(pointer, offset, error.to_string(), None)
    }

    fn check_depth(&self) -> Result<(), Error> {
        let (mut depth, mut quoted, mut escaped) = (0usize, false, false);
        for (offset, byte) in self.text.bytes().enumerate() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' | b'[' => {
                        depth += 1;
                        if depth > MAX_DEPTH {
                            return Err(self.at(
                                "",
                                offset,
                                format!("workflow JSON exceeds {MAX_DEPTH} levels of nesting"),
                                None,
                            ));
                        }
                    }
                    b'}' | b']' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn index(&mut self, raw: &'a RawValue, pointer: &str) -> Result<(), Error> {
        let start = raw
            .get()
            .as_ptr()
            .addr()
            .saturating_sub(self.text.as_ptr().addr());
        self.offsets.insert(pointer.to_owned(), start);
        match raw.get().as_bytes().first() {
            Some(b'{') => {
                let object: Object<'_> = serde_json::from_str(raw.get())
                    .map_err(|error| self.syntax(pointer, start, error))?;
                for (key, value) in object.0 {
                    self.index(value, &format!("{pointer}/{}", escape(&key)))?;
                }
            }
            Some(b'[') => {
                let array: Vec<&RawValue> = serde_json::from_str(raw.get())
                    .map_err(|error| self.syntax(pointer, start, error))?;
                for (index, value) in array.into_iter().enumerate() {
                    self.index(value, &format!("{pointer}/{index}"))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn fields(&self, value: &Value, pointer: &str, known: &[&str]) -> Result<(), Error> {
        let Some(object) = value.as_object() else {
            return Err(self.error(pointer, "expected an object".into(), None));
        };
        for key in object.keys() {
            if !known.contains(&key.as_str()) {
                return Err(self.error(
                    &format!("{pointer}/{}", escape(key)),
                    format!("unknown field {key:?}"),
                    crate::plan::diag::suggest(key, known.iter().copied()).map(str::to_owned),
                ));
            }
        }
        Ok(())
    }

    fn tasks(
        &self,
        value: Option<&Value>,
        pointer: &str,
        parent: &str,
        count: &mut usize,
        names: &mut BTreeMap<String, String>,
    ) -> Result<(), Error> {
        let Some(list) = value.and_then(Value::as_array) else {
            return Err(self.error(pointer, "task lists must be arrays".into(), None));
        };
        for (index, task) in list.iter().enumerate() {
            *count += 1;
            let pointer = format!("{pointer}/{index}");
            if *count > MAX_TASKS {
                return Err(self.error(
                    &pointer,
                    format!("workflow has more than {MAX_TASKS} tasks"),
                    None,
                ));
            }
            let kind = task.get("kind").and_then(Value::as_str).unwrap_or("");
            let specific: &[&str] = match kind {
                "agent" => &[
                    "prompt",
                    "harness",
                    "model",
                    "effort",
                    "sandbox",
                    "interactive",
                    "keep_open",
                ],
                "command" => &["command"],
                "evaluate" => &["command", "threshold", "direction"],
                "report" => &["destination", "template", "result", "severity_field"],
                "top_k" => &["k", "direction"],
                "route" => &["questions", "decider"],
                "call" => &[
                    "alias",
                    "target",
                    "bindings",
                    "budget",
                    "interface_digest",
                    "file_params",
                ],
                "block" => &["task", "catch", "ensure", "result", "exports", "loop"],
                "engine" => &["op", "source", "tiebreak"],
                _ => {
                    return Err(self.error(
                        &format!("{pointer}/kind"),
                        format!("unknown task kind {kind:?}"),
                        crate::plan::diag::suggest(
                            kind,
                            [
                                "agent", "command", "evaluate", "report", "top_k", "route", "call",
                                "block",
                            ],
                        )
                        .map(str::to_owned),
                    ));
                }
            };
            let known: Vec<_> = [
                "name",
                "kind",
                "depends_on",
                "inputs",
                "session",
                "needs",
                "required",
                "isolation",
                "execution",
                "join",
                "stage",
                "emits",
                "emits_files",
                "over",
                "max_fanout",
                "keyed",
                "when",
                "optional",
                "revise",
                "timeout",
                "history",
                "repair",
            ]
            .into_iter()
            .chain(specific.iter().copied())
            .collect();
            self.fields(task, &pointer, &known)?;
            self.task_fields(task, &pointer)?;
            let name = task.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(inputs) = task.get("inputs").and_then(Value::as_object) {
                for (name, reference) in inputs {
                    self.fields(
                        reference,
                        &format!("{pointer}/inputs/{}", escape(name)),
                        &["task", "field"],
                    )?;
                }
            }
            let path = if parent.is_empty() {
                name.to_owned()
            } else {
                format!("{parent}/{name}")
            };
            names.entry(path.clone()).or_insert_with(|| pointer.clone());
            if kind == "block" {
                self.tasks(
                    task.get("task"),
                    &format!("{pointer}/task"),
                    &path,
                    count,
                    names,
                )?;
                for section in ["catch", "ensure"] {
                    if let Some(list) = task.get(section) {
                        self.tasks(
                            Some(list),
                            &format!("{pointer}/{section}"),
                            &path,
                            count,
                            names,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn typed_field<T: serde::de::DeserializeOwned>(
        &self,
        value: &Value,
        pointer: &str,
    ) -> Result<(), Error> {
        serde_path_to_error::deserialize::<_, T>(value)
            .map(|_| ())
            .map_err(|error| {
                let suffix = error
                    .path()
                    .iter()
                    .map(|segment| match segment {
                        serde_path_to_error::Segment::Seq { index } => format!("/{index}"),
                        serde_path_to_error::Segment::Map { key } => format!("/{}", escape(key)),
                        _ => String::new(),
                    })
                    .collect::<String>();
                self.error(
                    &format!("{pointer}{suffix}"),
                    error.inner().to_string(),
                    None,
                )
            })
    }

    fn question_fields(&self, question: &Value, pointer: &str) -> Result<(), Error> {
        let specific: &[&str] = match question.get("type").and_then(Value::as_str) {
            Some("choice") => &["options", "multiple"],
            Some("score") => &["levels"],
            Some("pick") => &["source", "multiple"],
            Some("dynamic_choice") => &["options_from"],
            _ => &[],
        };
        let known: Vec<_> = ["type", "instructions", "drop"]
            .into_iter()
            .chain(specific.iter().copied())
            .collect();
        self.fields(question, pointer, &known)?;
        for field in ["options", "levels"] {
            if let Some(options) = question.get(field).and_then(Value::as_array) {
                for (index, option) in options.iter().enumerate() {
                    self.fields(
                        option,
                        &format!("{pointer}/{field}/{index}"),
                        &["label", "description"],
                    )?;
                }
            }
        }
        for field in ["source", "options_from"] {
            if let Some(source) = question.get(field) {
                self.fields(source, &format!("{pointer}/{field}"), &["task", "field"])?;
            }
        }
        Ok(())
    }

    fn condition(&self, value: &Value, pointer: &str) -> Result<(), Error> {
        self.fields(
            value,
            pointer,
            &[
                "task",
                "question",
                "field",
                "is",
                "any_option",
                "all",
                "any",
            ],
        )?;
        for kind in ["all", "any"] {
            if let Some(parts) = value.get(kind).and_then(Value::as_array) {
                for (index, part) in parts.iter().enumerate() {
                    self.condition(part, &format!("{pointer}/{kind}/{index}"))?;
                }
            }
        }
        self.typed_field::<crate::plan::ir::predicate::Predicate>(value, pointer)
    }

    fn task_fields(&self, task: &Value, pointer: &str) -> Result<(), Error> {
        if let Some(decider) = task.get("decider") {
            let known: &[&str] = match decider.get("kind").and_then(Value::as_str) {
                Some("model") => &["kind", "min_confidence", "files"],
                Some("output") => &["kind", "task"],
                Some("human") => &["kind", "review"],
                _ => &["kind"],
            };
            self.fields(decider, &format!("{pointer}/decider"), known)?;
        }
        if let Some(questions) = task.get("questions").and_then(Value::as_object) {
            for (name, question) in questions {
                self.question_fields(question, &format!("{pointer}/questions/{}", escape(name)))?;
            }
        }
        if let Some(destination) = task.get("destination") {
            self.fields(destination, &format!("{pointer}/destination"), &["slack"])?;
            if let Some(slack) = destination.get("slack") {
                self.fields(slack, &format!("{pointer}/destination/slack"), &[])?;
            }
        }
        if let Some(command) = task.get("command").filter(|value| value.is_object()) {
            self.fields(
                command,
                &format!("{pointer}/command"),
                &["executable", "args"],
            )?;
        }
        if let Some(resources) = task
            .get("execution")
            .and_then(|value| value.get("resources"))
            .filter(|value| !value.is_null())
        {
            self.fields(
                resources,
                &format!("{pointer}/execution/resources"),
                &["requests", "limits"],
            )?;
            for field in ["requests", "limits"] {
                if let Some(amounts) = resources.get(field) {
                    self.fields(
                        amounts,
                        &format!("{pointer}/execution/resources/{field}"),
                        &["cpu_millis", "memory_mib"],
                    )?;
                }
            }
        }
        for (field, known) in [
            (
                "execution",
                &["kind", "image", "working_dir", "resources"][..],
            ),
            ("loop", &["again", "rounds", "duration"][..]),
            ("revise", &["task", "tasks", "max_rounds"][..]),
        ] {
            if let Some(value) = task.get(field).filter(|value| !value.is_null()) {
                self.fields(value, &format!("{pointer}/{field}"), known)?;
            }
        }
        if let Some(condition) = task.get("when").filter(|value| !value.is_null()) {
            self.condition(condition, &format!("{pointer}/when"))?;
        }
        if let Some(command) = task.get("command") {
            self.typed_field::<crucible_contract::command::CommandSpec>(
                command,
                &format!("{pointer}/command"),
            )?;
        }
        if let Some(execution) = task.get("execution").filter(|value| !value.is_null()) {
            if let Some(directory) = execution
                .get("working_dir")
                .filter(|value| !value.is_null())
            {
                self.typed_field::<crucible_contract::execution::WorkingDirectory>(
                    directory,
                    &format!("{pointer}/execution/working_dir"),
                )?;
            }
            if let Some(resources) = execution.get("resources").filter(|value| !value.is_null()) {
                self.typed_field::<crucible_contract::execution::ResourceRequirements>(
                    resources,
                    &format!("{pointer}/execution/resources"),
                )?;
            }
            self.typed_field::<crucible_contract::execution::Execution>(
                execution,
                &format!("{pointer}/execution"),
            )?;
        }
        if let Some(again) = task.get("loop").and_then(|value| value.get("again")) {
            self.fields(
                again,
                &format!("{pointer}/loop/again"),
                &["task", "field", "is"],
            )?;
        }
        if let Some(over) = task.get("over").filter(|value| value.is_object()) {
            self.fields(
                over,
                &format!("{pointer}/over"),
                &["task", "field", "repeat"],
            )?;
        }
        if let Some(exports) = task.get("exports").and_then(Value::as_object) {
            for (name, reference) in exports {
                self.fields(
                    reference,
                    &format!("{pointer}/exports/{}", escape(name)),
                    &["task", "field"],
                )?;
            }
        }
        if let Some(keyed) = task.get("keyed").and_then(Value::as_array) {
            for (index, reference) in keyed.iter().enumerate() {
                self.fields(
                    reference,
                    &format!("{pointer}/keyed/{index}"),
                    &["task", "field"],
                )?;
            }
        }
        Ok(())
    }
}

struct Object<'a>(BTreeMap<String, &'a RawValue>);

impl<'de> Deserialize<'de> for Object<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Object<'de>;
            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object with unique fields")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = map.next_entry::<String, &RawValue>()? {
                    if fields.insert(key.clone(), value).is_some() {
                        return Err(serde::de::Error::custom(format!("duplicate field {key:?}")));
                    }
                }
                Ok(Object(fields))
            }
        }
        deserializer.deserialize_map(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::authoring::{MAX_BYTES, MAX_TASKS, parse};
    use serde_json::json;
    use std::path::Path;

    fn command(name: &str) -> serde_json::Value {
        json!({"name": name, "kind": "command", "command": "echo '{}'"})
    }

    #[test]
    fn compiler_output_is_accepted_without_rewriting_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let compiled = crate::plan::starlark::compile_source(
            "a = command(name = \"step\", run = \"echo '{}'\", emits = {\"score\": \"number\"})\nb = block(name = \"bundle\", tasks = [a], exports = {\"score\": a.score})\nworkflow(type = \"playbook\", tasks = [b])\n",
            &dir.path().join("workflow.star"), dir.path(),
        ).unwrap();
        let authored = parse(&compiled.canonical_json, Path::new("workflow.json")).unwrap();
        assert_eq!(
            serde_json::to_value(&authored.workflow).unwrap(),
            serde_json::to_value(&compiled.workflow).unwrap()
        );
        assert_eq!(authored.plan.walk().len(), 2);
    }

    #[test]
    fn task_typos_have_a_pointer_location_and_suggestion() {
        let source = "{\n  \"type\": \"playbook\",\n  \"task\": [{\"name\":\"a\",\"kind\":\"command\",\"command\":\"true\",\"requried\":false}]\n}";
        let error = parse(source, Path::new("workflow.json")).err().unwrap();
        let diagnostic = error.diagnostic();
        assert_eq!(diagnostic.pointer, "/task/0/requried");
        assert_eq!(diagnostic.line, 3);
        assert_eq!(
            &source.lines().nth(2).unwrap()[diagnostic.column - 1..][..5],
            "false"
        );
        assert_eq!(diagnostic.suggestion.as_deref(), Some("required"));
    }

    #[test]
    fn invalid_graphs_point_to_the_task_that_needs_repair() {
        let mut task = command("a");
        task["depends_on"] = json!(["missing"]);
        let source = json!({"type":"playbook", "task":[task]});
        let error = parse(&source.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/0");
        assert!(error.to_string().contains("missing"));
    }

    #[test]
    fn a_misspelled_dependency_suggests_a_task_in_the_same_scope() {
        let mut consumer = command("consume");
        consumer["depends_on"] = json!(["measur"]);
        let source = json!({"type":"playbook", "task":[command("measure"), consumer]});
        let error = parse(&source.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/1");
        assert_eq!(error.diagnostic().suggestion.as_deref(), Some("measure"));
    }

    #[test]
    fn authored_json_cannot_set_launch_limits_or_manifest_authority() {
        for field in ["budget", "max_cost", "max_time", "env", "servers", "file"] {
            let mut source = json!({"type":"playbook", "task":[command("a")]});
            source[field] = json!({});
            let error = parse(&source.to_string(), Path::new("workflow.json"))
                .err()
                .unwrap();
            assert_eq!(error.diagnostic().pointer, format!("/{field}"));
        }
    }

    #[test]
    fn loops_refuse_misspelled_bounds_instead_of_running_without_them() {
        let source = json!({"type":"playbook", "task":[{"name":"b", "kind":"block", "task":[command("a")], "loop":{"again":{"task":"a", "field":"go"}, "round":3}}]});
        let error = parse(&source.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/0/loop/round");
        assert_eq!(error.diagnostic().suggestion.as_deref(), Some("rounds"));
    }

    #[test]
    fn route_and_report_typos_are_located_before_they_can_be_ignored() {
        for (task, pointer, suggestion) in [
            (
                json!({"name":"r", "kind":"route", "questions":{}, "decider":{"kind":"model", "min_confidence":0.8, "file":[]}}),
                "/task/0/decider/file",
                Some("files"),
            ),
            (
                json!({"name":"r", "kind":"route", "questions":{"q":{"type":"noul", "instructions":"ok?", "drops":[]}}, "decider":{"kind":"human"}}),
                "/task/0/questions/q/drops",
                Some("drop"),
            ),
            (
                json!({"name":"r", "kind":"route", "questions":{"q":{"type":"choice", "instructions":"which?", "options":[{"label":"yes", "descripton":"ok"}]}}, "decider":{"kind":"human"}}),
                "/task/0/questions/q/options/0/descripton",
                Some("description"),
            ),
            (
                json!({"name":"r", "kind":"report", "destination":{"slack":{"url":"refused"}}, "template":"report.md"}),
                "/task/0/destination/slack/url",
                None,
            ),
        ] {
            let source = json!({"type":"playbook", "task":[task]});
            let error = parse(&source.to_string(), Path::new("workflow.json"))
                .err()
                .unwrap();
            assert_eq!(error.diagnostic().pointer, pointer);
            assert_eq!(error.diagnostic().suggestion.as_deref(), suggestion);
        }
    }

    #[test]
    fn optional_execution_resources_accept_null() {
        let mut task = command("a");
        task["execution"] = json!({"kind":"process", "resources":null});
        let source = json!({"type":"playbook", "task":[task]});
        assert!(parse(&source.to_string(), Path::new("workflow.json")).is_ok());
    }

    #[test]
    fn duplicate_fields_are_rejected_even_inside_embedded_values() {
        for source in [
            r#"{"type":"playbook","type":"custom","task":[]}"#,
            r#"{"type":"playbook","task":[{"name":"a","kind":"command","command":"true","required":true,"required":false}]}"#,
        ] {
            let error = parse(source, Path::new("workflow.json")).err().unwrap();
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }

    #[test]
    fn source_size_depth_and_total_tasks_are_bounded() {
        let source = " ".repeat(MAX_BYTES + 1);
        assert!(
            parse(&source, Path::new("workflow.json"))
                .err()
                .unwrap()
                .to_string()
                .contains("bytes")
        );
        let source = format!("{}0{}", "[".repeat(1000), "]".repeat(1000));
        assert!(
            parse(&source, Path::new("workflow.json"))
                .err()
                .unwrap()
                .to_string()
                .contains("nesting")
        );
        let source = json!({"type":"playbook", "task":(0..=MAX_TASKS).map(|n| command(&format!("task_{n}"))).collect::<Vec<_>>()});
        assert!(
            parse(&source.to_string(), Path::new("workflow.json"))
                .err()
                .unwrap()
                .to_string()
                .contains("128 tasks")
        );
    }

    #[test]
    fn strings_do_not_count_as_nesting_and_unicode_locations_are_valid() {
        let mut task = command("a");
        task["command"] = json!(format!("echo 'é{}'", "[\\\"".repeat(100)));
        let source = json!({"type":"playbook", "task":[task]}).to_string();
        assert!(parse(&source, Path::new("workflow.json")).is_ok());
        let error = parse(
            "{\"type\":\"playbook\",\"é\":true}",
            Path::new("workflow.json"),
        )
        .err()
        .unwrap();
        assert_eq!(error.diagnostic().pointer, "/é");
    }

    #[test]
    fn engine_operations_are_not_admitted_as_playbook_tasks() {
        let source =
            json!({"type":"playbook", "task":[{"name":"a","kind":"engine","op":"propose"}]});
        assert!(parse(&source.to_string(), Path::new("workflow.json")).is_err());
    }

    #[test]
    fn a_file_that_exceeds_the_byte_bound_is_refused_before_decoding_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workflow.json");
        std::fs::write(&file, "é".repeat(MAX_BYTES)).unwrap();
        let error = crate::plan::authoring::read(&file).err().unwrap();
        assert!(error.to_string().contains("exceeds"), "{error}");
    }

    #[test]
    fn container_execution_round_trips_from_dsl_through_json_and_toml() {
        let dir = tempfile::tempdir().unwrap();
        let compiled = crate::plan::starlark::compile_source(
            "a = command(name = \"step\", run = \"echo '{}'\", image = \"alpine:3.21\", isolated = True)\nb = evaluate(name = \"check\", run = \"echo '{}'\", image = \"registry.example:5000/tools:v2\", depends_on = [a])\nc = block(name = \"bundle\", tasks = [a, b])\nworkflow(type = \"playbook\", tasks = [c])\n",
            &dir.path().join("workflow.star"), dir.path(),
        ).unwrap();
        let authored = parse(&compiled.canonical_json, Path::new("workflow.json")).unwrap();
        let encoded = serde_json::to_value(&authored.workflow).unwrap();
        let task = &encoded["task"][0]["task"][0];
        assert_eq!(
            task["execution"],
            json!({"kind":"container", "image":"alpine:3.21"})
        );
        assert_eq!(task["isolation"], "worktree");
        let restored: crate::plan::workflow::WorkflowCfg =
            toml::from_str(&toml::to_string(&authored.workflow).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), encoded);
        assert!(encoded["task"][0].get("execution").is_none());
        let admitted =
            serde_json::to_value(crate::plan::admitted::plan_admitted(&authored.plan, None))
                .unwrap();
        let step = admitted["nested"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["name"] == "bundle/step")
            .unwrap();
        assert_eq!(step["execution"]["image"], "alpine:3.21");
    }

    #[test]
    fn execution_metadata_rejects_typos_invalid_images_and_non_command_tasks() {
        let mut task = command("step");
        task["execution"] = json!({"kind":"container", "imgae":"alpine:3.21"});
        let source = json!({"type":"playbook", "task":[task]});
        let error = parse(&source.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/0/execution/imgae");
        assert_eq!(error.diagnostic().suggestion.as_deref(), Some("image"));
        for execution in [
            json!({"kind":"container", "image":"bad image"}),
            json!({"kind":"container"}),
            json!({"kind":"unknown", "image":"alpine:3.21"}),
        ] {
            let mut task = command("step");
            task["execution"] = execution;
            assert!(
                parse(
                    &json!({"type":"playbook", "task":[task]}).to_string(),
                    Path::new("workflow.json")
                )
                .is_err()
            );
        }
        let source = json!({"type":"playbook", "task":[{
            "name":"agent", "kind":"agent", "prompt":"hello",
            "execution":{"kind":"container", "image":"alpine:3.21"}
        }]});
        let error = parse(&source.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert!(
            error.to_string().contains("requires a command or evaluate"),
            "{error}"
        );
    }

    #[test]
    fn invalid_dsl_images_are_located_at_the_image_argument() {
        let dir = tempfile::tempdir().unwrap();
        let error = crate::plan::starlark::compile_source(
            "a = command(\n    name = \"step\",\n    run = \"true\",\n    image = \"bad image\",\n)\nworkflow(type = \"playbook\", tasks = [a])\n",
            &dir.path().join("workflow.star"), dir.path(),
        ).err().unwrap();
        assert!(error.to_string().contains("workflow.star:4:"), "{error}");
    }
    #[test]
    fn structured_execution_round_trips_through_both_authoring_formats_and_admission() {
        let dir = tempfile::tempdir().unwrap();
        let compiled = crate::plan::starlark::compile_source(
            r#"a = command(name = "step", run = {"executable":"python3", "args":["-m", "pytest", "a b", "$HOME", ""]}, execution = {"kind":"container", "image":"python:3.13-slim", "working_dir":"app", "resources":{"requests":{"cpu_millis":250}, "limits":{"cpu_millis":1000, "memory_mib":4096}}})
b = block(name = "bundle", tasks = [a])
workflow(type = "playbook", tasks = [b])"#,
            &dir.path().join("workflow.star"), dir.path(),
        ).unwrap();
        let authored = parse(&compiled.canonical_json, Path::new("workflow.json")).unwrap();
        let encoded = serde_json::to_value(&authored.workflow).unwrap();
        let task = &encoded["task"][0]["task"][0];
        assert_eq!(
            task["command"]["args"],
            json!(["-m", "pytest", "a b", "$HOME", ""])
        );
        assert_eq!(task["execution"]["resources"]["limits"]["memory_mib"], 4096);
        let restored: crate::plan::workflow::WorkflowCfg =
            toml::from_str(&toml::to_string(&authored.workflow).unwrap()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), encoded);
        let admitted =
            serde_json::to_value(crate::plan::admitted::plan_admitted(&authored.plan, None))
                .unwrap();
        let step = &admitted["nested"][0];
        assert_eq!(step["execution"], task["execution"]);
        assert_eq!(step["command"], task["command"]);
    }

    #[test]
    fn structured_execution_errors_locate_arguments_and_suggest_nested_keys() {
        let dir = tempfile::tempdir().unwrap();
        for execution in [
            r#"{"kind":"process","working_dir":"../escape"}"#,
            r#"{"kind":"process","resources":{"limits":{"cpu_millis":0}}}"#,
        ] {
            let source = format!(
                "a = command(\n name = \"a\",\n run = \"true\",\n execution = {execution},\n)\nworkflow(type = \"playbook\", tasks = [a])"
            );
            let error = crate::plan::starlark::compile_source(
                &source,
                &dir.path().join("workflow.star"),
                dir.path(),
            )
            .err()
            .unwrap();
            assert!(error.to_string().contains("workflow.star:4:"), "{error}");
        }
        for (extra, pointer, suggestion) in [
            (
                json!({"command":{"exectuable":"true"}}),
                "/task/0/command/exectuable",
                "executable",
            ),
            (
                json!({"execution":{"kind":"process","resources":{"limits":{"cpu_milis":500}}}}),
                "/task/0/execution/resources/limits/cpu_milis",
                "cpu_millis",
            ),
        ] {
            let mut task = command("step");
            for (key, value) in extra.as_object().unwrap() {
                task[key] = value.clone();
            }
            let error = parse(
                &json!({"type":"playbook","task":[task]}).to_string(),
                Path::new("workflow.json"),
            )
            .err()
            .unwrap();
            assert_eq!(error.diagnostic().pointer, pointer);
            assert_eq!(error.diagnostic().suggestion.as_deref(), Some(suggestion));
        }
    }
    #[test]
    fn invalid_execution_values_point_to_the_offending_json_field() {
        for (extra, pointer) in [
            (
                json!({"command":{"executable":"tool", "args":[1]}}),
                "/task/0/command/args/0",
            ),
            (
                json!({"execution":{"kind":"process","working_dir":"../escape"}}),
                "/task/0/execution/working_dir",
            ),
            (
                json!({"execution":{"kind":"process","resources":{"limits":{"memory_mib":0}}}}),
                "/task/0/execution/resources/limits/memory_mib",
            ),
        ] {
            let mut task = command("step");
            for (key, value) in extra.as_object().unwrap() {
                task[key] = value.clone();
            }
            let error = parse(
                &json!({"type":"playbook","task":[task]}).to_string(),
                Path::new("workflow.json"),
            )
            .err()
            .unwrap();
            assert_eq!(error.diagnostic().pointer, pointer, "{error}");
        }
    }
    #[test]
    fn compound_json_round_trips_the_dsl_and_locates_operand_typos() {
        let dir = tempfile::tempdir().unwrap();
        let compiled = crate::plan::starlark::compile_source(
            "a = task.Command(\"a\", run = \"echo '{}'\", emits = {\"ready\": \"boolean\"})\nb = task.Command(\"b\", run = \"echo '{}'\", emits = {\"ready\": \"boolean\"})\nc = task.Command(\"c\", run = \"echo '{}'\", when = condition.Any(a.ready, b.ready))\nworkflow.Playbook(tasks = [a, b, c])",
            &dir.path().join("workflow.star"), dir.path(),
        ).unwrap();
        let authored = parse(&compiled.canonical_json, Path::new("workflow.json")).unwrap();
        assert_eq!(
            serde_json::to_value(&authored.workflow).unwrap(),
            serde_json::to_value(&compiled.workflow).unwrap()
        );
        let bad = json!({"type":"playbook", "task":[{"name":"a", "kind":"command", "command":"echo '{}'", "when":{"all":[{"task":"b","fied":"go"},{"task":"c","field":"go"}]}}]}).to_string();
        let error = parse(&bad, Path::new("workflow.json")).err().unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/0/when/all/0/fied");
        assert_eq!(error.diagnostic().suggestion.as_deref(), Some("field"));
    }
    #[test]
    fn named_json_infers_dependencies_and_matches_edition_three_dsl() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crucible.toml"), "edition = 3\n").unwrap();
        let compiled = crate::plan::starlark::compile_source(
            r#"scan = task.Command("scan", run = "true", emits = {"value": "integer"})
review = task.Command("review", run = "true", inputs = {"answer": scan.value})
workflow.Playbook(result = review)"#,
            &dir.path().join("workflow.star"),
            dir.path(),
        )
        .unwrap();
        let mut document: serde_json::Value =
            serde_json::from_str(&compiled.canonical_json).unwrap();
        document["task"][1]
            .as_object_mut()
            .unwrap()
            .remove("depends_on");
        let authored = parse(&document.to_string(), Path::new("workflow.json")).unwrap();
        assert_eq!(
            serde_json::to_value(&authored.workflow).unwrap(),
            serde_json::to_value(&compiled.workflow).unwrap()
        );
        assert_eq!(authored.plan.plan().version, 2);
        document["task"][1]["inputs"]["answer"] = json!({"task":"scan","fied":"value"});
        let error = parse(&document.to_string(), Path::new("workflow.json"))
            .err()
            .unwrap();
        assert_eq!(error.diagnostic().pointer, "/task/1/inputs/answer/fied");
        assert_eq!(error.diagnostic().suggestion.as_deref(), Some("field"));
    }
}
