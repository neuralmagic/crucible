//! What a playbook takes from whoever launches it.
//!
//! A `params` block is read out of the AST, never evaluated. That is the whole point of
//! requiring it to be a literal first statement: an operator, a launch form, or an orchestrator
//! validating an ask all need to know what a pack accepts without running a line of it.
//!
//! Values are bound during compilation, so the compiled graph carries no unresolved reference
//! and the frozen artifact is exactly what will run.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use starlark_syntax::syntax::ast::{ArgumentP, AstLiteral, Expr, Stmt};
use starlark_syntax::syntax::module::AstModuleFields;
use starlark_syntax::syntax::{AstModule, Dialect};

use crate::plan::diag;
use crate::plan::param::ParamValue;
use crate::plan::starlark::error::{
    CompileError, MAX_NESTING_DEPTH, MAX_SOURCE_BYTES, SourceAnchor,
};
use crate::plan::starlark::gate::{Condition, Gate, Gates, Sense};
use crucible_contract::calls::{FileRef, MAX_FILE_PARAM_BYTES};
use crucible_contract::emits::JsonSchema;

type Result<T> = std::result::Result<T, CompileError>;

/// The types a parameter may take. Deliberately small: every one has an unambiguous spelling on
/// a command line and in JSON, which is what lets one declaration serve both.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParamType {
    String,
    Int,
    Number,
    Bool,
    /// Spelled as the declaration spells it, so the stored form and [`ParamType::parse`] agree.
    #[serde(rename = "list<string>")]
    StringList,
    Json,
    File,
}

impl ParamType {
    pub const ALL: [ParamType; 7] = [
        ParamType::String,
        ParamType::Int,
        ParamType::Number,
        ParamType::Bool,
        ParamType::StringList,
        ParamType::Json,
        ParamType::File,
    ];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "string" => Some(ParamType::String),
            "int" | "integer" => Some(ParamType::Int),
            "number" => Some(ParamType::Number),
            "bool" | "boolean" => Some(ParamType::Bool),
            "list<string>" => Some(ParamType::StringList),
            "json" => Some(ParamType::Json),
            "file" => Some(ParamType::File),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ParamType::String => "string",
            ParamType::Int => "int",
            ParamType::Number => "number",
            ParamType::Bool => "bool",
            ParamType::StringList => "list<string>",
            ParamType::Json => "json",
            ParamType::File => "file",
        }
    }

    fn numeric(self) -> bool {
        matches!(self, ParamType::Int | ParamType::Number)
    }

    /// The type a property of [`Params::json_schema`] declares; anything it does not emit reads
    /// as a string.
    pub fn from_schema(property: &serde_json::Value) -> Self {
        match property
            .get(PARAM_TYPE_KEY)
            .and_then(serde_json::Value::as_str)
        {
            Some("json") => return ParamType::Json,
            Some("file") => return ParamType::File,
            _ => {}
        }
        match property.get("type").and_then(serde_json::Value::as_str) {
            Some("integer") => ParamType::Int,
            Some("number") => ParamType::Number,
            Some("boolean") => ParamType::Bool,
            Some("array") => ParamType::StringList,
            _ => ParamType::String,
        }
    }

    /// Turn what a launcher typed into this type. `Err` is what the value should have been.
    pub fn read(self, raw: &str) -> std::result::Result<ParamValue, &'static str> {
        match self {
            ParamType::String => Ok(ParamValue::String(raw.to_owned())),
            ParamType::Bool => match raw {
                "true" | "True" => Ok(ParamValue::Bool(true)),
                "false" | "False" => Ok(ParamValue::Bool(false)),
                _ => Err("true or false"),
            },
            ParamType::Int => raw
                .parse::<i32>()
                .map(ParamValue::Int)
                .map_err(|_| "a whole number"),
            ParamType::Number => raw
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(ParamValue::Number)
                .ok_or("a number"),
            // A JSON array where the items might contain commas, a comma-separated list where
            // they do not. Both spellings are unambiguous on sight, which a bare split is not.
            ParamType::StringList => {
                if raw.trim_start().starts_with('[') {
                    crucible_contract::json::from_str::<Vec<String>>(raw)
                        .map(ParamValue::StringList)
                        .map_err(|_| "a JSON array of strings")
                } else {
                    Ok(ParamValue::StringList(
                        raw.split(',').map(|s| s.trim().to_owned()).collect(),
                    ))
                }
            }
            ParamType::Json => match crucible_contract::json::from_str::<serde_json::Value>(raw) {
                Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_)))
                    if raw.len() <= crucible_contract::calls::MAX_JSON_PARAM_BYTES =>
                {
                    Ok(ParamValue::Json(value))
                }
                _ => Err("a JSON object or array of at most 64 KiB"),
            },
            ParamType::File => Err("an uploaded file"),
        }
    }
}

/// One declared parameter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamSpec {
    pub name: String,
    pub ty: ParamType,
    pub required: bool,
    pub default: Option<ParamValue>,
    pub doc: String,
    pub pattern: Option<String>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub choices: Vec<String>,
    /// A string a launch form takes in a text area. The bound value is the same string.
    #[serde(default)]
    pub multiline: bool,
    /// The producer task output whose latest passing value offers this parameter's choices.
    #[serde(default)]
    pub choices_from: Option<ChoicesFrom>,
    /// The choices are suggestions: a value outside them is accepted.
    #[serde(default)]
    pub allow_other: bool,
    /// The producer task output whose latest passing value, keyed by another parameter's value,
    /// a launch form shows greyed out in this parameter's empty input.
    #[serde(default)]
    pub placeholder_from: Option<ChoicesFrom>,
    /// The producer task output, keyed by another parameter's value, whose message for that value
    /// a launcher must confirm by setting this boolean true.
    #[serde(default)]
    pub confirm_from: Option<ChoicesFrom>,
    /// The condition that must hold, with its gate in effect, for this one to be taken.
    #[serde(default)]
    pub enabled_by: Option<Condition>,
    /// The condition that must not hold, unless its gate is out of effect, for this one to be
    /// taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_by: Option<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_document: Option<JsonSchema>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media_type: Vec<String>,
}

/// A task in the same workflow and the field it emits for a parameter's form: a list of strings,
/// or with `keyed_by`, an object from another parameter's values to what that value selects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoicesFrom {
    pub task: String,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyed_by: Option<String>,
}

impl ParamSpec {
    /// The task outputs this parameter's form reads: its choices, placeholder, and confirmation.
    pub fn sources(&self) -> impl Iterator<Item = &ChoicesFrom> {
        self.choices_from
            .iter()
            .chain(&self.placeholder_from)
            .chain(&self.confirm_from)
    }

    pub fn gate(&self) -> Option<(Sense, &Condition)> {
        match (&self.enabled_by, &self.disabled_by) {
            (Some(condition), _) => Some((Sense::EnabledBy, condition)),
            (None, Some(condition)) => Some((Sense::DisabledBy, condition)),
            (None, None) => None,
        }
    }

    /// A value the declaration admits, for a compile that has no launch values. The two probes
    /// differ wherever the declaration admits two values that can be named without a launcher:
    /// a pattern-constrained string is its default under both.
    pub fn probe(&self, second: bool) -> ParamValue {
        let text = || format!("crucible-probe-{}", u8::from(second));
        let number = |whole: bool| {
            let low = match (self.min, self.max) {
                (Some(min), _) if whole => min.ceil(),
                (Some(min), _) => min,
                (None, Some(max)) if whole => max.min(0.0).floor(),
                (None, Some(max)) => max.min(0.0),
                (None, None) => 0.0,
            };
            let next = low + 1.0;
            if second && self.max.is_none_or(|max| next <= max) {
                next
            } else {
                low
            }
        };
        match self.ty {
            ParamType::String => {
                let choice = if second {
                    self.choices.last()
                } else {
                    self.choices.first()
                };
                ParamValue::String(match (choice, &self.pattern, &self.default) {
                    (Some(choice), _, _) => choice.clone(),
                    (None, Some(_), Some(ParamValue::String(default))) => default.clone(),
                    _ => text(),
                })
            }
            ParamType::Int => ParamValue::Int(number(true) as i32),
            ParamType::Number => ParamValue::Number(number(false)),
            ParamType::Bool => ParamValue::Bool(second),
            ParamType::StringList => ParamValue::StringList(match (second, self.choices.first()) {
                (false, _) => Vec::new(),
                (true, Some(choice)) => vec![choice.clone()],
                (true, None) => vec![text()],
            }),
            ParamType::Json => ParamValue::Json(match second {
                false => serde_json::json!({}),
                true => serde_json::json!([]),
            }),
            ParamType::File => ParamValue::Json(serde_json::json!({
                "path": text(),
                "size": 0,
                "digest": PROBE_DIGEST,
            })),
        }
    }
}

pub const PARAM_TYPE_KEY: &str = "x-param-type";

pub const SCHEMA_PATH_KEY: &str = "x-schema-path";

pub const MAX_BYTES_KEY: &str = "x-max-bytes";

pub const MEDIA_TYPE_KEY: &str = "x-media-type";

pub fn embedded(schema: &JsonSchema) -> serde_json::Value {
    let mut document = schema.document().clone();
    if let Some(object) = document.as_object_mut() {
        object.remove("$schema");
    }
    document
}

pub fn embedded_schema(property: &serde_json::Value) -> Option<&serde_json::Value> {
    property.get("allOf")?.as_array()?.first()
}

pub const PROBE_DIGEST: &str =
    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Every field a declaration may carry, for the did-you-mean on a typo.
pub const FIELDS: &[&str] = &[
    "type",
    "required",
    "default",
    "doc",
    "pattern",
    "min",
    "max",
    "choices",
    "multiline",
    "choices_from",
    "allow_other",
    "placeholder_from",
    "confirm_from",
    "enabled_by",
    "disabled_by",
    "schema",
    "max_bytes",
    "media_type",
];

/// Every parameter a source declares, in source order. Serializes as the bare list, so a launcher
/// can store the declarations it read and bind against them later without the engine in the loop.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Params(Vec<ParamSpec>);

fn statements(module: &AstModule) -> &[starlark_syntax::syntax::ast::AstStmt] {
    let statement = module.statement();
    match &statement.node {
        Stmt::Statements(statements) => statements,
        _ => std::slice::from_ref(statement),
    }
}

fn header_position(module: &AstModule) -> Option<(usize, bool)> {
    let statements = statements(module);
    let position = statements.iter().position(|s| match &s.node {
        Stmt::Assign(assign) => matches!(
            &assign.lhs.node,
            starlark_syntax::syntax::ast::AssignTarget::Identifier(name)
                if name.node.ident == "params"
        ),
        _ => false,
    })?;
    let leading = statements[..position]
        .iter()
        .all(|s| matches!(s.node, Stmt::Load(_)));
    Some((position, leading))
}

impl Params {
    /// Read the block without evaluating the source.
    ///
    /// A source with no `params` declares none. A `params` that follows anything but `load()`, or
    /// not a literal, is refused rather than ignored: silently skipping it would let a pack
    /// believe it declared parameters that no launcher can see.
    pub(crate) fn read(module: &AstModule) -> Result<Self> {
        let Some((position, leading)) = header_position(module) else {
            return Ok(Params::default());
        };
        if !leading {
            return Err(CompileError::ParamsNotFirst);
        }
        let Stmt::Assign(assign) = &statements(module)[position].node else {
            return Ok(Params::default());
        };
        let Expr::Dict(entries) = &assign.rhs.node else {
            return Err(CompileError::ParamsNotLiteral {
                detail: "params must be a dictionary literal".to_string(),
            });
        };
        let shadows_param = statements(module).iter().any(|statement| {
            matches!(&statement.node, Stmt::Load(load) if load.args.iter().any(|argument| argument.local.node.ident == "param"))
        });
        let mut specs = Vec::new();
        for (key, value) in entries {
            if shadows_param && matches!(value.node, Expr::Call(..)) {
                return Err(CompileError::At {
                    at: module.codemap().file_span(value.span),
                    inner: Box::new(CompileError::ParamsNotLiteral { detail: "typed parameter constructors cannot use an imported param binding; rename that import or use a literal declaration".to_owned() }),
                });
            }
            let name = literal_string(&key.node).ok_or(CompileError::ParamsNotLiteral {
                detail: "every parameter name must be a string literal".to_string(),
            })?;
            if crate::plan::param::is_address(&name) {
                return Err(CompileError::ParamNameHasDot { param: name });
            }
            specs.push(
                spec(&name, &value.node)
                    .and_then(|spec| {
                        if matches!(value.node, Expr::Call(..))
                            && let Some(default) = &spec.default
                        {
                            check(&spec, default)?;
                        }
                        Ok(spec)
                    })
                    .map_err(|inner| {
                        if matches!(value.node, Expr::Call(..)) {
                            CompileError::At {
                                at: module.codemap().file_span(value.span),
                                inner: Box::new(inner),
                            }
                        } else {
                            inner
                        }
                    })?,
            );
        }
        for spec in &specs {
            for from in spec.sources() {
                let Some(key) = &from.keyed_by else { continue };
                let keyed = specs.iter().find(|s| &s.name == key);
                let detail = match keyed {
                    None => "that parameter is not declared",
                    Some(_) if key == &spec.name => "a parameter cannot be keyed by itself",
                    Some(k) if k.ty != ParamType::String => "that parameter is not a string",
                    Some(_) => continue,
                };
                return Err(CompileError::ParamKeyedByInvalid {
                    param: spec.name.clone(),
                    keyed_by: key.clone(),
                    detail,
                });
            }
            if spec.enabled_by.is_some() && spec.disabled_by.is_some() {
                return Err(CompileError::ParamGatedTwice {
                    param: spec.name.clone(),
                });
            }
            let Some((sense, condition)) = spec.gate() else {
                continue;
            };
            let named = specs.iter().find(|other| other.name == condition.param());
            let detail = match (named, condition) {
                (None, _) => Some("names an undeclared parameter"),
                (Some(other), Condition::Switch(_)) if other.ty != ParamType::Bool => {
                    Some("names a parameter that is not a bool")
                }
                (Some(other), Condition::Choice { .. }) if other.ty != ParamType::String => {
                    Some("names a parameter that is not a string")
                }
                (Some(other), Condition::Choice { .. }) if other.choices.is_empty() => {
                    Some("names a parameter without static choices")
                }
                _ if spec.required => Some("cannot gate a required parameter"),
                _ => None,
            };
            if let Some(detail) = detail {
                return Err(CompileError::ParamBadGate {
                    param: spec.name.clone(),
                    field: sense.field(),
                    gate: condition.clone(),
                    detail,
                });
            }
            if let (Some(other), Condition::Choice { param, value }) = (named, condition)
                && !other.choices.contains(value)
            {
                return Err(CompileError::ParamGateNotAChoice {
                    param: spec.name.clone(),
                    field: sense.field(),
                    gate: param.clone(),
                    value: value.clone(),
                    choices: other.choices.clone(),
                });
            }
        }
        let params = Params(specs);
        if let Some(cycle) = params.gates().cycle() {
            return Err(CompileError::ParamGateCycle { cycle });
        }
        Ok(params)
    }

    /// Bind supplied values, filling defaults and refusing what the declaration forbids. A
    /// parameter its gate does not admit binds nothing, and supplying it is refused.
    ///
    /// Everything a launcher supplies arrives as text, because a command line and a JSON form
    /// and an ask all hand over text. Parsing is the declaration's job, which is what keeps
    /// `max_steps = "many"` from reaching the graph.
    pub fn bind(
        &self,
        supplied: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, ParamValue>> {
        if let Some(unknown) = supplied
            .keys()
            .find(|k| !self.0.iter().any(|s| &&s.name == k))
        {
            return Err(CompileError::UnknownParam {
                name: unknown.clone(),
                suggestion: diag::suggest(unknown, self.0.iter().map(|s| s.name.as_str()))
                    .map(str::to_owned),
            });
        }
        let mut bound = BTreeMap::new();
        for spec in &self.0 {
            let value = match supplied.get(&spec.name) {
                Some(raw) if spec.ty == ParamType::File => file_value(spec, raw)?,
                Some(raw) => parse(spec, raw)?,
                None => match &spec.default {
                    Some(default) => default.clone(),
                    None => {
                        return Err(CompileError::MissingParam {
                            name: spec.name.clone(),
                            doc: spec.doc.clone(),
                        });
                    }
                },
            };
            check(spec, &value)?;
            bound.insert(spec.name.clone(), value);
        }
        let gates = self.gates();
        let effect = gates.in_effect(|name| bound.get(name).map(ParamValue::json));
        if let Some((name, refusal)) = supplied
            .keys()
            .find_map(|name| Some((name, effect.refusal(name)?)))
        {
            return Err(CompileError::ParamNotEnabled {
                name: name.clone(),
                gate: refusal.gate,
                state: refusal.state,
                admit: refusal.admit,
            });
        }
        bound.retain(|name, _| effect.takes(name));
        Ok(bound)
    }

    /// The declarations, in the order the source wrote them.
    pub fn specs(&self) -> &[ParamSpec] {
        &self.0
    }

    pub fn gates(&self) -> Gates {
        Gates::new(self.0.iter().filter_map(|spec| {
            let (sense, condition) = spec.gate()?;
            Some((
                spec.name.clone(),
                Gate {
                    sense,
                    condition: condition.clone(),
                },
            ))
        }))
    }

    pub(crate) fn read_schemas(
        &mut self,
        mut read: impl FnMut(&str) -> Result<JsonSchema>,
    ) -> Result<()> {
        for spec in &mut self.0 {
            if let Some(path) = &spec.schema {
                spec.schema_document = Some(read(path)?);
            }
        }
        Ok(())
    }

    /// Whether the source declares no parameters at all. A graph that is not a function of its
    /// launch arguments can be frozen; one that is must be compiled per run.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The declaration as a JSON Schema document, so one source serves command-line validation,
    /// ask validation, and a generated launch form.
    pub fn json_schema(&self) -> serde_json::Value {
        let mut properties = serde_json::Map::new();
        let mut required = Vec::new();
        for spec in &self.0 {
            let mut property = serde_json::Map::new();
            let (ty, items) = match spec.ty {
                ParamType::String => (serde_json::json!("string"), None),
                ParamType::Int => (serde_json::json!("integer"), None),
                ParamType::Number => (serde_json::json!("number"), None),
                ParamType::Bool => (serde_json::json!("boolean"), None),
                ParamType::StringList => (
                    serde_json::json!("array"),
                    Some(serde_json::json!({"type": "string"})),
                ),
                ParamType::Json => (serde_json::json!(["object", "array"]), None),
                ParamType::File => (serde_json::json!("object"), None),
            };
            property.insert("type".into(), ty);
            if matches!(spec.ty, ParamType::Json | ParamType::File) {
                property.insert(PARAM_TYPE_KEY.into(), serde_json::json!(spec.ty.as_str()));
            }
            if let Some(schema) = &spec.schema_document {
                property.insert("allOf".into(), serde_json::json!([embedded(schema)]));
            } else if let Some(path) = &spec.schema {
                property.insert(SCHEMA_PATH_KEY.into(), serde_json::json!(path));
            }
            if let Some(max_bytes) = spec.max_bytes {
                property.insert(MAX_BYTES_KEY.into(), serde_json::json!(max_bytes));
            }
            if !spec.media_type.is_empty() {
                property.insert(MEDIA_TYPE_KEY.into(), serde_json::json!(spec.media_type));
            }
            if let Some(items) = items {
                property.insert("items".into(), items);
            }
            if !spec.doc.is_empty() {
                property.insert("description".into(), serde_json::json!(spec.doc));
            }
            if let Some(default) = &spec.default {
                property.insert("default".into(), default.json());
            }
            if let Some(pattern) = &spec.pattern {
                property.insert("pattern".into(), serde_json::json!(pattern));
            }
            if let Some(min) = spec.min {
                property.insert("minimum".into(), serde_json::json!(min));
            }
            if let Some(max) = spec.max {
                property.insert("maximum".into(), serde_json::json!(max));
            }
            if !spec.choices.is_empty() && spec.ty == ParamType::StringList {
                property.insert(
                    "items".into(),
                    serde_json::json!({"type": "string", "enum": spec.choices}),
                );
                property.insert("uniqueItems".into(), serde_json::json!(true));
            } else if !spec.choices.is_empty() {
                let key = if spec.allow_other {
                    "x-choices"
                } else {
                    "enum"
                };
                property.insert(key.into(), serde_json::json!(spec.choices));
            }
            if let Some(from) = &spec.choices_from {
                property.insert("x-choices-from".into(), serde_json::json!(from));
            }
            if let Some(from) = &spec.placeholder_from {
                property.insert("x-placeholder-from".into(), serde_json::json!(from));
            }
            if let Some(from) = &spec.confirm_from {
                property.insert("x-confirm-from".into(), serde_json::json!(from));
            }
            if spec.allow_other {
                property.insert("x-allow-other".into(), serde_json::json!(true));
            }
            if spec.multiline {
                property.insert("x-multiline".into(), serde_json::json!(true));
            }
            if let Some((sense, condition)) = spec.gate() {
                property.insert(sense.schema_key().into(), serde_json::json!(condition));
            }
            if spec.required {
                required.push(spec.name.clone());
            }
            properties.insert(spec.name.clone(), serde_json::Value::Object(property));
        }
        serde_json::json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "properties": properties,
            "required": required,
            // Object keys do not survive a JSONB round trip in order; a launch form reads this.
            "x-order": self.0.iter().map(|spec| spec.name.as_str()).collect::<Vec<_>>(),
        })
    }
}

pub(crate) const CONSTRUCTORS: &[(&str, ParamType)] = &[
    ("param.String", ParamType::String),
    ("param.Int", ParamType::Int),
    ("param.Number", ParamType::Number),
    ("param.Bool", ParamType::Bool),
    ("param.StringList", ParamType::StringList),
    ("param.Json", ParamType::Json),
    ("param.File", ParamType::File),
    ("param.Enum", ParamType::String),
];

pub(crate) fn constructor_type(name: &str) -> Option<ParamType> {
    CONSTRUCTORS
        .iter()
        .find_map(|(constructor, ty)| (*constructor == name).then_some(*ty))
}

fn declaration<'a>(
    name: &str,
    expression: &'a Expr,
) -> Result<(BTreeMap<String, &'a Expr>, Option<ParamType>)> {
    let mut declared = BTreeMap::new();
    let ty = match expression {
        Expr::Dict(fields) => {
            for (key, value) in fields {
                let key =
                    literal_string(&key.node).ok_or_else(|| CompileError::ParamsNotLiteral {
                        detail: format!(
                            "every field of parameter {name:?} must be named by a string"
                        ),
                    })?;
                insert_field(&mut declared, name, key, &value.node)?;
            }
            None
        }
        Expr::Call(callee, arguments) => {
            let constructor = match &callee.node {
                Expr::Dot(root, member) if matches!(&root.node, Expr::Identifier(root) if root.node.ident == "param") =>
                {
                    format!("param.{}", member.node)
                }
                _ => {
                    return Err(CompileError::ParamsNotLiteral {
                        detail: format!(
                            "parameter {name:?} must use a literal dictionary or param.String, Int, Number, Bool, StringList, Json, File, or Enum"
                        ),
                    });
                }
            };
            let ty = constructor_type(&constructor).ok_or_else(|| {
                CompileError::UnknownParamConstructor {
                    param: name.to_owned(),
                    suggestion: diag::suggest(
                        &constructor,
                        CONSTRUCTORS.iter().map(|(name, _)| *name),
                    )
                    .map(str::to_owned),
                    constructor: constructor.clone(),
                }
            })?;
            for (index, argument) in arguments.args.iter().enumerate() {
                let (key, value) = match &argument.node {
                    ArgumentP::Named(key, value) if key.node != "type" => {
                        (key.node.clone(), &value.node)
                    }
                    ArgumentP::Positional(value) if constructor == "param.Enum" && index == 0 => {
                        ("choices".to_owned(), &value.node)
                    }
                    _ => {
                        return Err(CompileError::ParamsNotLiteral {
                            detail: format!(
                                "parameter {name:?}: {constructor} takes literal named options; only param.Enum accepts a leading choices list, and type cannot be overridden"
                            ),
                        });
                    }
                };
                insert_field(&mut declared, name, key, value)?;
            }
            if constructor == "param.Enum"
                && declared
                    .get("choices")
                    .map(|e| literal_strings(e, name))
                    .transpose()?
                    .is_none_or(|choices| choices.is_empty())
            {
                return Err(CompileError::ParamsNotLiteral {
                    detail: format!(
                        "parameter {name:?}: param.Enum requires a nonempty literal choices list"
                    ),
                });
            }
            Some(ty)
        }
        _ => {
            return Err(CompileError::ParamsNotLiteral {
                detail: format!(
                    "parameter {name:?} must be a dictionary literal or a typed param constructor"
                ),
            });
        }
    };
    Ok((declared, ty))
}

fn insert_field<'a>(
    declared: &mut BTreeMap<String, &'a Expr>,
    name: &str,
    field: String,
    value: &'a Expr,
) -> Result<()> {
    if !FIELDS.contains(&field.as_str()) {
        return Err(CompileError::UnknownParamField {
            param: name.to_owned(),
            suggestion: diag::suggest(&field, FIELDS.iter().copied()).map(str::to_owned),
            field,
        });
    }
    if declared.insert(field.clone(), value).is_some() {
        return Err(CompileError::ParamsNotLiteral {
            detail: format!("parameter {name:?} repeats field {field:?}"),
        });
    }
    Ok(())
}

fn spec(name: &str, expression: &Expr) -> Result<ParamSpec> {
    let (declared, constructor_type) = declaration(name, expression)?;
    let ty = match constructor_type {
        Some(ty) => ty,
        None => {
            let ty_name = field(&declared, name, "type", "a string literal", literal_string)?
                .ok_or_else(|| CompileError::ParamNeedsType {
                    param: name.to_owned(),
                })?;
            ParamType::parse(&ty_name).ok_or_else(|| CompileError::UnknownParamType {
                param: name.to_owned(),
                suggestion: diag::suggest(&ty_name, ParamType::ALL.map(ParamType::as_str))
                    .map(str::to_owned),
                got: ty_name,
            })?
        }
    };

    let required =
        field(&declared, name, "required", "True or False", literal_bool)?.unwrap_or(false);
    let default = declared
        .get("default")
        .map(|e| literal_value(ty, e, name))
        .transpose()?;
    if required && default.is_some() {
        return Err(CompileError::ParamRequiredWithDefault {
            param: name.to_owned(),
        });
    }
    if !required && default.is_none() {
        return Err(CompileError::ParamNeedsDefault {
            param: name.to_owned(),
        });
    }

    let pattern = field(
        &declared,
        name,
        "pattern",
        "a string literal",
        literal_string,
    )?;
    if pattern.is_some() && ty != ParamType::String {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "pattern",
            ty: ty.as_str(),
        });
    }
    if let Some(pattern) = &pattern
        && let Err(error) = regex_lite::Regex::new(pattern)
    {
        return Err(CompileError::ParamBadPattern {
            param: name.to_owned(),
            detail: error.to_string(),
        });
    }
    let min = field(&declared, name, "min", "a number literal", literal_number)?;
    let max = field(&declared, name, "max", "a number literal", literal_number)?;
    if (min.is_some() || max.is_some()) && !ty.numeric() {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "min/max",
            ty: ty.as_str(),
        });
    }
    let choices = declared
        .get("choices")
        .map(|e| literal_strings(e, name))
        .transpose()?
        .unwrap_or_default();
    if !choices.is_empty() && !matches!(ty, ParamType::String | ParamType::StringList) {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "choices",
            ty: ty.as_str(),
        });
    }
    let choices_from = field(
        &declared,
        name,
        "choices_from",
        "a dictionary literal {\"task\": ..., \"field\": ...}, with an optional \"keyed_by\"",
        literal_choices_from,
    )?;
    if choices_from.is_some() && ty != ParamType::String {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "choices_from",
            ty: ty.as_str(),
        });
    }
    if choices_from.is_some() && !choices.is_empty() {
        return Err(CompileError::ParamChoicesConflict {
            param: name.to_owned(),
        });
    }
    let allow_other = field(
        &declared,
        name,
        "allow_other",
        "True or False",
        literal_bool,
    )?
    .unwrap_or(false);
    if allow_other && choices.is_empty() && choices_from.is_none() {
        return Err(CompileError::ParamAllowOtherWithoutChoices {
            param: name.to_owned(),
        });
    }
    if allow_other && ty != ParamType::String {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "allow_other",
            ty: ty.as_str(),
        });
    }
    let placeholder_from = field(
        &declared,
        name,
        "placeholder_from",
        "a dictionary literal {\"task\": ..., \"field\": ..., \"keyed_by\": ...}",
        |e| literal_choices_from(e).filter(|f| f.keyed_by.is_some()),
    )?;
    if placeholder_from.is_some() && ty != ParamType::String {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "placeholder_from",
            ty: ty.as_str(),
        });
    }
    let confirm_from = field(
        &declared,
        name,
        "confirm_from",
        "a dictionary literal {\"task\": ..., \"field\": ..., \"keyed_by\": ...}",
        |e| literal_choices_from(e).filter(|f| f.keyed_by.is_some()),
    )?;
    if confirm_from.is_some() {
        let detail = if ty != ParamType::Bool {
            Some("only a bool can confirm")
        } else if required {
            Some("a required parameter is always supplied, so it confirms nothing")
        } else if default == Some(ParamValue::Bool(true)) {
            Some("a default of True would confirm every flagged value unasked")
        } else {
            None
        };
        if let Some(detail) = detail {
            return Err(CompileError::ParamBadConfirmFrom {
                param: name.to_owned(),
                detail,
            });
        }
    }
    let multiline =
        field(&declared, name, "multiline", "True or False", literal_bool)?.unwrap_or(false);
    if multiline && ty != ParamType::String {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "multiline",
            ty: ty.as_str(),
        });
    }
    let schema = field(
        &declared,
        name,
        "schema",
        "a string literal",
        literal_string,
    )?;
    if schema.is_some() && ty != ParamType::Json {
        return Err(CompileError::ParamConstraintMismatch {
            param: name.to_owned(),
            constraint: "schema",
            ty: ty.as_str(),
        });
    }
    let max_bytes = field(
        &declared,
        name,
        "max_bytes",
        "a whole number literal of at least 1",
        |e| literal_number(e).filter(|n| n.fract() == 0.0 && *n >= 1.0),
    )?;
    let media_type = match declared.get("media_type") {
        None => Vec::new(),
        Some(list @ Expr::List(_)) => literal_strings(list, name)?,
        Some(_) => field(
            &declared,
            name,
            "media_type",
            "a string literal or a list of them",
            literal_string,
        )?
        .into_iter()
        .collect(),
    };
    if ty != ParamType::File {
        let constraint = match (max_bytes, media_type.is_empty()) {
            (Some(_), _) => Some("max_bytes"),
            (None, false) => Some("media_type"),
            (None, true) => None,
        };
        if let Some(constraint) = constraint {
            return Err(CompileError::ParamConstraintMismatch {
                param: name.to_owned(),
                constraint,
                ty: ty.as_str(),
            });
        }
    }
    let max_bytes = match (ty, max_bytes) {
        (ParamType::File, None) => {
            return Err(CompileError::ParamFileNeedsMaxBytes {
                param: name.to_owned(),
            });
        }
        (_, Some(bytes)) if bytes > MAX_FILE_PARAM_BYTES as f64 => {
            return Err(CompileError::ParamMaxBytesTooLarge {
                param: name.to_owned(),
                max: MAX_FILE_PARAM_BYTES,
            });
        }
        (_, bytes) => bytes.map(|b| b as u64),
    };

    Ok(ParamSpec {
        name: name.to_owned(),
        ty,
        required,
        default,
        doc: field(&declared, name, "doc", "a string literal", literal_string)?.unwrap_or_default(),
        pattern,
        min,
        max,
        choices,
        multiline,
        choices_from,
        allow_other,
        placeholder_from,
        confirm_from,
        enabled_by: field(&declared, name, "enabled_by", GATE_SHAPE, literal_condition)?,
        disabled_by: field(
            &declared,
            name,
            "disabled_by",
            GATE_SHAPE,
            literal_condition,
        )?,
        schema,
        schema_document: None,
        max_bytes,
        media_type,
    })
}

/// Read one declared field. A field that is absent and a field whose value is not the literal
/// shape the declaration needs are different facts, so a wrong shape is refused rather than
/// falling back to the absent case's default.
fn field<T>(
    declared: &BTreeMap<String, &Expr>,
    param: &str,
    name: &'static str,
    expected: &'static str,
    read: impl Fn(&Expr) -> Option<T>,
) -> Result<Option<T>> {
    match declared.get(name) {
        None => Ok(None),
        Some(expression) => match read(expression) {
            Some(value) => Ok(Some(value)),
            None => Err(CompileError::ParamFieldWrongShape {
                param: param.to_owned(),
                field: name,
                expected,
            }),
        },
    }
}

fn literal_string(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Literal(AstLiteral::String(s)) => Some(s.node.clone()),
        _ => None,
    }
}

const GATE_SHAPE: &str =
    "a bool parameter's name, or a one-entry table from a string parameter to one of its choices";

fn literal_condition(expression: &Expr) -> Option<Condition> {
    if let Some(param) = literal_string(expression) {
        return Some(Condition::Switch(param));
    }
    let Expr::Dict(entries) = expression else {
        return None;
    };
    match entries.as_slice() {
        [(param, value)] => Some(Condition::Choice {
            param: literal_string(&param.node)?,
            value: literal_string(&value.node)?,
        }),
        _ => None,
    }
}

fn literal_choices_from(expression: &Expr) -> Option<ChoicesFrom> {
    let Expr::Dict(entries) = expression else {
        return None;
    };
    let mut task = None;
    let mut field = None;
    let mut keyed_by = None;
    for (key, value) in entries {
        let slot = match literal_string(&key.node)?.as_str() {
            "task" => &mut task,
            "field" => &mut field,
            "keyed_by" => &mut keyed_by,
            _ => return None,
        };
        if slot.replace(literal_string(&value.node)?).is_some() {
            return None;
        }
    }
    Some(ChoicesFrom {
        task: task?,
        field: field?,
        keyed_by,
    })
}

fn literal_bool(expression: &Expr) -> Option<bool> {
    match expression {
        Expr::Identifier(name) if name.node.ident == "True" => Some(true),
        Expr::Identifier(name) if name.node.ident == "False" => Some(false),
        _ => None,
    }
}

fn literal_number(expression: &Expr) -> Option<f64> {
    match expression {
        Expr::Minus(inner) => literal_number(&inner.node).map(|n| -n),
        Expr::Literal(AstLiteral::Int(n)) => match &n.node {
            starlark_syntax::lexer::TokenInt::I32(v) => Some(f64::from(*v)),
            starlark_syntax::lexer::TokenInt::BigInt(_) => None,
        },
        Expr::Literal(AstLiteral::Float(f)) => Some(f.node),
        _ => None,
    }
}

fn literal_strings(expression: &Expr, param: &str) -> Result<Vec<String>> {
    let Expr::List(items) = expression else {
        return Err(CompileError::ParamsNotLiteral {
            detail: format!("parameter {param:?} choices must be a list of string literals"),
        });
    };
    items
        .iter()
        .map(|item| {
            literal_string(&item.node).ok_or(CompileError::ParamsNotLiteral {
                detail: format!("parameter {param:?} choices must be string literals"),
            })
        })
        .collect()
}

fn literal_value(ty: ParamType, expression: &Expr, param: &str) -> Result<ParamValue> {
    let wrong = || CompileError::ParamDefaultWrongType {
        param: param.to_owned(),
        ty: ty.as_str(),
    };
    match ty {
        ParamType::String => literal_string(expression)
            .map(ParamValue::String)
            .ok_or_else(wrong),
        ParamType::Bool => literal_bool(expression)
            .map(ParamValue::Bool)
            .ok_or_else(wrong),
        ParamType::Int => literal_number(expression)
            .filter(|n| n.fract() == 0.0 && *n >= f64::from(i32::MIN) && *n <= f64::from(i32::MAX))
            .map(|n| ParamValue::Int(n as i32))
            .ok_or_else(wrong),
        ParamType::Number => literal_number(expression)
            .map(ParamValue::Number)
            .ok_or_else(wrong),
        ParamType::StringList => literal_strings(expression, param).map(ParamValue::StringList),
        ParamType::Json | ParamType::File => Err(wrong()),
    }
}

/// Turn what a launcher typed into the declared type.
fn parse(spec: &ParamSpec, raw: &str) -> Result<ParamValue> {
    spec.ty
        .read(raw)
        .map_err(|expected| CompileError::ParamValueWrongType {
            param: spec.name.clone(),
            got: raw.to_owned(),
            expected: expected.to_owned(),
        })
}

/// Enforce the declared constraint on a bound value, whether it was supplied or defaulted.
fn check(spec: &ParamSpec, value: &ParamValue) -> Result<()> {
    let out_of_range =
        |n: f64| spec.min.is_some_and(|min| n < min) || spec.max.is_some_and(|max| n > max);
    match value {
        ParamValue::String(s) => {
            if let Some(pattern) = &spec.pattern
                && !regex_lite::Regex::new(pattern).is_ok_and(|regex| regex.is_match(s))
            {
                return Err(CompileError::ParamConstraintFailed {
                    param: spec.name.clone(),
                    got: s.clone(),
                    detail: format!("must match {pattern}"),
                });
            }
            if !spec.allow_other && !spec.choices.is_empty() && !spec.choices.contains(s) {
                return Err(CompileError::ParamConstraintFailed {
                    param: spec.name.clone(),
                    got: s.clone(),
                    detail: format!("must be one of {}", spec.choices.join(", ")),
                });
            }
        }
        ParamValue::StringList(items) if !spec.choices.is_empty() => {
            if let Some(item) = items.iter().find(|item| !spec.choices.contains(item)) {
                return Err(CompileError::ParamConstraintFailed {
                    param: spec.name.clone(),
                    got: item.clone(),
                    detail: format!("each entry must be one of {}", spec.choices.join(", ")),
                });
            }
            if let Some(item) = items
                .iter()
                .enumerate()
                .find_map(|(i, item)| items[..i].contains(item).then_some(item))
            {
                return Err(CompileError::ParamConstraintFailed {
                    param: spec.name.clone(),
                    got: item.clone(),
                    detail: "each entry may be picked once".to_string(),
                });
            }
        }
        ParamValue::Int(n) if out_of_range(f64::from(*n)) => {
            return Err(CompileError::ParamConstraintFailed {
                param: spec.name.clone(),
                got: n.to_string(),
                detail: range(spec),
            });
        }
        ParamValue::Number(n) if out_of_range(*n) => {
            return Err(CompileError::ParamConstraintFailed {
                param: spec.name.clone(),
                got: n.to_string(),
                detail: range(spec),
            });
        }
        ParamValue::Json(value) if spec.ty == ParamType::Json => {
            if let Some(why) = spec
                .schema_document
                .as_ref()
                .and_then(|schema| schema.refusal(value))
            {
                return Err(CompileError::ParamConstraintFailed {
                    param: spec.name.clone(),
                    got: shortened(&value.to_string()),
                    detail: format!("must match its schema: {why}"),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

fn shortened(text: &str) -> String {
    const SHOWN: usize = 80;
    match text.char_indices().nth(SHOWN) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// What a launcher hands a file parameter: the absolute path the file was staged at, alone or as
/// an object that may also state its media type, digest, and size.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SuppliedFile {
    path: String,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

fn file_value(spec: &ParamSpec, raw: &str) -> Result<ParamValue> {
    let refused = |detail: String| CompileError::ParamConstraintFailed {
        param: spec.name.clone(),
        got: shortened(raw),
        detail,
    };
    let supplied = if raw.trim_start().starts_with('{') {
        crucible_contract::json::from_str::<SuppliedFile>(raw)
            .map_err(|e| refused(format!("is not a staged file reference: {e}")))?
    } else {
        SuppliedFile {
            path: raw.to_owned(),
            media_type: None,
            digest: None,
            size: None,
        }
    };
    let path = std::path::Path::new(&supplied.path);
    if !path.is_absolute() && supplied.digest.as_deref() == Some(PROBE_DIGEST) {
        return Ok(spec.probe(false));
    }
    if !path.is_absolute() {
        return Err(refused(
            "must name the staged file by its absolute path".into(),
        ));
    }
    let limit = spec.max_bytes.unwrap_or(MAX_FILE_PARAM_BYTES);
    let metadata =
        std::fs::symlink_metadata(path).map_err(|e| refused(format!("cannot be read: {e}")))?;
    if !metadata.is_file() {
        return Err(refused("is not a regular file".into()));
    }
    if metadata.len() > limit {
        return Err(refused(format!(
            "is {} bytes; at most {limit} are allowed",
            metadata.len()
        )));
    }
    let bytes = std::fs::read(path).map_err(|e| refused(format!("cannot be read: {e}")))?;
    let size = bytes.len() as u64;
    if size > limit {
        return Err(refused(format!(
            "is {size} bytes; at most {limit} are allowed"
        )));
    }
    let digest = crucible_contract::artifact::content_digest(&bytes);
    if supplied.digest.as_ref().is_some_and(|d| d != &digest) {
        return Err(refused(format!(
            "has digest {digest}, not the one supplied"
        )));
    }
    if supplied.size.is_some_and(|s| s != size) {
        return Err(refused(format!("is {size} bytes, not the size supplied")));
    }
    if !spec.media_type.is_empty() {
        match &supplied.media_type {
            Some(media) if spec.media_type.contains(media) => {}
            Some(media) => {
                return Err(refused(format!(
                    "is {media}; must be one of {}",
                    spec.media_type.join(", ")
                )));
            }
            None => {
                return Err(refused(format!(
                    "names no media type; must be one of {}",
                    spec.media_type.join(", ")
                )));
            }
        }
    }
    let file = FileRef {
        digest,
        size,
        path: Some(supplied.path),
        media_type: supplied.media_type,
    };
    serde_json::to_value(file)
        .map(ParamValue::Json)
        .map_err(|e| refused(e.to_string()))
}

fn range(spec: &ParamSpec) -> String {
    match (spec.min, spec.max) {
        (Some(min), Some(max)) => format!("must be between {min} and {max}"),
        (Some(min), None) => format!("must be at least {min}"),
        (None, Some(max)) => format!("must be at most {max}"),
        (None, None) => "must be in range".to_string(),
    }
}

const COMPILE_STACK_BYTES: usize = 256 * 1024 * 1024;

pub(crate) fn on_compile_stack<T: Send>(work: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .stack_size(COMPILE_STACK_BYTES)
            .name("crucible-compile".to_string())
            .spawn_scoped(scope, work)
            .map_err(|error| CompileError::Eval(format!("spawning the compile thread: {error}")))?;
        handle.join().map_err(|_| CompileError::EvalPanic {
            detail: "the compile thread died".to_owned(),
        })?
    })
}

pub(crate) fn parse_error(error: starlark_syntax::Error) -> CompileError {
    CompileError::Parse {
        at: error.span().map(SourceAnchor::from),
        message: error.to_string(),
    }
}

pub fn dialect() -> Dialect {
    Dialect {
        enable_top_level_stmt: true,
        enable_load_reexport: false,
        ..Dialect::Standard
    }
}

pub fn reject_deep_nesting(source: &str, filename: &Path) -> Result<()> {
    let mut depth: usize = 0;
    let mut operators: usize = 0;
    let mut line: usize = 1;
    let mut worst: usize = 0;
    let mut worst_line: usize = 1;

    let bytes: Vec<char> = source.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            '\n' => {
                line += 1;
                if depth == 0 && !(i > 0 && bytes[i - 1] == '\\') {
                    operators = 0;
                }
                i += 1;
            }
            '#' => {
                while i < bytes.len() && bytes[i] != '\n' {
                    i += 1;
                }
            }
            '"' | '\'' => {
                let quote = c;
                let triple = bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote);
                i += if triple { 3 } else { 1 };
                while let Some(&ch) = bytes.get(i) {
                    if ch == '\\' {
                        if bytes.get(i + 1) == Some(&'\n') {
                            line += 1;
                        }
                        i += 2;
                        continue;
                    }
                    if ch == '\n' {
                        line += 1;
                        if !triple {
                            break;
                        }
                    }
                    if ch == quote {
                        if !triple {
                            i += 1;
                            break;
                        }
                        if bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
                            i += 3;
                            break;
                        }
                    }
                    i += 1;
                }
            }
            '(' | '[' | '{' => {
                depth += 1;
                i += 1;
            }
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            '+' | '-' | '*' | '/' | '%' | '<' | '>' | '=' | '!' | '|' | '&' | '^' | '~' | '.' => {
                let comparison = c != '=' || bytes.get(i + 1) == Some(&'=');
                let assignment_target =
                    c == '=' && i > 0 && !matches!(bytes[i - 1], '=' | '<' | '>' | '!');
                if comparison || !assignment_target {
                    operators += 1;
                }
                i += 1;
            }
            _ if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_alphanumeric() || bytes[i] == '_') {
                    i += 1;
                }
                let word: String = bytes[start..i].iter().collect();
                if matches!(
                    word.as_str(),
                    "not" | "and" | "or" | "if" | "else" | "in" | "lambda"
                ) {
                    operators += 1;
                }
            }
            _ => i += 1,
        }
        let here = depth + operators;
        if here > worst {
            worst = here;
            worst_line = line;
        }
        if here > MAX_NESTING_DEPTH {
            return Err(CompileError::SourceTooDeep {
                depth: here,
                line: worst_line,
                path: filename.display().to_string(),
            });
        }
    }
    Ok(())
}

#[tracing::instrument(skip_all, fields(source = %filename.display()), err)]
pub fn read_params(source: &str, filename: &Path) -> Result<Params> {
    on_compile_stack(|| {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(CompileError::SourceTooLarge {
                bytes: source.len(),
            });
        }
        reject_deep_nesting(source, filename)?;
        let ast = AstModule::parse(
            &filename.display().to_string(),
            source.to_owned(),
            &dialect(),
        )
        .map_err(parse_error)?;
        Params::read(&ast)
    })
}

#[cfg(test)]
mod tests {
    use crate::plan::starlark::compile_source;
    use crate::plan::starlark::params::read_params;
    use std::path::Path;

    #[test]
    fn typed_declarations_preserve_schema_bindings_and_compiled_bytes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("crucible.toml"), "edition = 3\n").unwrap();
        let typed = r#"params = {
    "repo": param.String(default = "project", pattern = "^[a-z]+$"),
    "attempts": param.Int(default = 3, min = 1, max = 10),
    "mode": param.Enum(["quick", "thorough"], default = "quick"),
    "enabled": param.Bool(default = True),
    "ratio": param.Number(default = 0.5, min = 0, max = 1),
    "tags": param.StringList(default = ["a"], choices = ["a", "b"]),
}
a = task.Agent("a", prompt = "Review " + pack.param("repo"))
workflow.Playbook(tasks = [a], result = a)
"#;
        let legacy = r#"params = {
    "repo": {"type": "string", "default": "project", "pattern": "^[a-z]+$"},
    "attempts": {"type": "int", "default": 3, "min": 1, "max": 10},
    "mode": {"type": "string", "choices": ["quick", "thorough"], "default": "quick"},
    "enabled": {"type": "bool", "default": True},
    "ratio": {"type": "number", "default": 0.5, "min": 0, "max": 1},
    "tags": {"type": "list<string>", "default": ["a"], "choices": ["a", "b"]},
}
a = task.Agent("a", prompt = "Review " + pack.param("repo"))
workflow.Playbook(tasks = [a], result = a)
"#;
        let file = dir.path().join("workflow.star");
        assert_eq!(
            read_params(typed, &file).unwrap(),
            read_params(legacy, &file).unwrap()
        );
        assert_eq!(
            compile_source(typed, &file, dir.path())
                .unwrap()
                .canonical_json,
            compile_source(legacy, &file, dir.path())
                .unwrap()
                .canonical_json
        );
    }

    #[test]
    fn typed_headers_are_introspected_without_running_source() {
        let params = read_params("params = {\"file\": param.File(required = True, max_bytes = 1024), \"data\": param.Json(required = True)}\nfail(\"must not run\")", Path::new("workflow.star")).unwrap();
        assert_eq!(params.specs().len(), 2);
    }

    #[test]
    fn typed_headers_refuse_dynamic_or_ambiguous_options_with_locations() {
        for (declaration, message) in [
            ("param.Strng(default = \"a\")", "did you mean"),
            ("param.Int(default = count)", "default"),
            ("param.Int(default = 11, max = 10)", "10"),
            (
                "param.Int(type = \"string\", default = 1)",
                "cannot be overridden",
            ),
            ("param.Enum([], default = \"a\")", "nonempty"),
            (
                "param.Enum([\"a\"], choices = [\"b\"], default = \"a\")",
                "repeats",
            ),
            ("param.String(defalt = \"a\")", "did you mean"),
            ("param.Int(**options)", "literal named options"),
        ] {
            let source = format!("params = {{\n  \"x\": {declaration},\n}}\n");
            let error = read_params(&source, Path::new("workflow.star")).unwrap_err();
            assert!(
                error.message().contains(message),
                "{error}: {}",
                error.message()
            );
            assert!(error.to_string().contains("workflow.star:2:"), "{error}");
        }
    }
    #[test]
    fn typed_headers_refuse_a_shadowed_constructor_namespace() {
        let error = read_params(
            "load(\"helper.star\", param = \"custom\")\nparams = {\"x\": param.Int(default = 1)}",
            Path::new("workflow.star"),
        )
        .unwrap_err();
        assert!(error.message().contains("imported param binding"));
        assert!(error.to_string().contains("workflow.star:2:"));
    }
    #[test]
    fn typed_headers_refuse_a_constructor_namespace_loaded_after_the_header() {
        let error = read_params(
            "params = {\"x\": param.Int(default = 1)}\nload(\"helper.star\", param = \"custom\")",
            Path::new("workflow.star"),
        )
        .unwrap_err();
        assert!(error.message().contains("imported param binding"));
        assert!(error.to_string().contains("workflow.star:1:"));
    }
}
