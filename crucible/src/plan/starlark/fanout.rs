//! `over`, `each()`, `repeat()`, `keyed`, and `max_fanout`: what a mapped task runs once per item of.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use crate::plan::ir::over::{Over, RepeatN};
use crate::plan::ir::{MAX_FANOUT_CEILING, OutputRef, Task};
use crate::plan::starlark::error::CompileError;
use crate::plan::starlark::state::{Result, Value, replaced, take_value, wrong_type};
use crate::plan::starlark::values::{DeclaredOutput, Each, EachList};

/// `over = each(producer.field, max = N)`, or the deprecated `over = producer.field` beside
/// `max_fanout = N`.
pub(crate) fn take_fanout(
    named: &mut BTreeMap<String, Value>,
) -> Result<(Option<Over>, Option<u32>)> {
    let max_fanout = fanout_width(named.remove("max_fanout"))?;
    let (over, max) = match named.remove("over") {
        None | Some(Value::None) => return Ok((None, max_fanout)),
        Some(Value::Each(_)) if max_fanout.is_some() => {
            return Err(replaced("max_fanout", "over = each(..., max = ...)"));
        }
        Some(Value::Each(each)) => (over_of(each.list)?, each.max),
        Some(Value::Output(output)) => (Over::Ref(list_field(output)?), max_fanout),
        Some(Value::List(items)) => (Over::Items(item_strings(items)?), max_fanout),
        Some(_) => return Err(CompileError::OverNotOutputField),
    };
    Ok((Some(over), max))
}

fn over_of(list: EachList) -> Result<Over> {
    Ok(match list {
        EachList::Field(output) => Over::Ref(list_field(output)?),
        EachList::Items(items) => Over::Items(items),
        EachList::Repeat(repeat) => Over::Repeat(RepeatN { repeat }),
    })
}

fn list_field(output: DeclaredOutput) -> Result<OutputRef> {
    match output.ty {
        None => Ok(output.reference),
        Some(declared) if declared.is_list() => match declared.item_refusal() {
            None => Ok(output.reference),
            Some(why) => Err(CompileError::OverItemsNotStrings {
                reference: output.reference.to_string(),
                declared,
                why,
            }),
        },
        Some(declared) => Err(CompileError::OverNotAList {
            reference: output.reference.to_string(),
            declared,
        }),
    }
}

fn item_strings(items: Vec<Value>) -> Result<Vec<String>> {
    items
        .into_iter()
        .map(|item| match item {
            Value::String(text) => Ok(text),
            Value::External(segments) => Ok(segments.into_iter().map(|s| s.text).collect()),
            _ => Err(CompileError::OverListEntryNotString),
        })
        .collect()
}

pub(crate) fn each_value(named: &mut BTreeMap<String, Value>) -> Result<Value> {
    let list = match take_value(named, "list")? {
        Value::Output(output) => EachList::Field(output),
        Value::List(items) => EachList::Items(item_strings(items)?),
        _ => return Err(CompileError::OverNotOutputField),
    };
    let max = fanout_width(named.remove("max"))?;
    Ok(Value::Each(Each { list, max }))
}

pub(crate) fn repeat_value(named: &mut BTreeMap<String, Value>) -> Result<Value> {
    let repeat = match take_value(named, "times")? {
        Value::Int(n) => u32::try_from(n)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or(CompileError::RepeatOutOfRange { got: n })?,
        _ => return Err(wrong_type("times", "a positive integer")),
    };
    Ok(Value::Each(Each {
        list: EachList::Repeat(repeat),
        max: None,
    }))
}

pub(crate) fn take_keyed(named: &mut BTreeMap<String, Value>) -> Result<Vec<OutputRef>> {
    let items = match named.remove("keyed") {
        None | Some(Value::None) => return Ok(Vec::new()),
        Some(Value::List(items)) => items,
        Some(single) => vec![single],
    };
    items
        .into_iter()
        .map(|item| match item {
            Value::Output(output) => match output.ty {
                Some(declared) if !declared.is_object() => Err(CompileError::KeyedNotObject {
                    reference: output.reference.to_string(),
                    declared,
                }),
                _ => Ok(output.reference),
            },
            _ => Err(CompileError::KeyedNotOutputField),
        })
        .collect()
}

pub(crate) fn fanout_width(value: Option<Value>) -> Result<Option<u32>> {
    match value {
        None | Some(Value::None) => Ok(None),
        Some(Value::Int(n)) if n >= 1 && n as u32 <= MAX_FANOUT_CEILING => Ok(Some(n as u32)),
        Some(Value::Int(n)) => Err(CompileError::FanoutOutOfRange { got: n }),
        Some(_) => Err(CompileError::FanoutNotInteger),
    }
}

/// A fan-out's session and width. Checked here, where the task is whole, rather
/// than at plan validation, so the diagnostic carries the source location the constructor was
/// written at.
pub(crate) fn check_fanout(task: &Task) -> Result<()> {
    match (&task.over, task.max_fanout) {
        (None, None) => Ok(()),
        (None, Some(_)) => Err(CompileError::FanoutWithoutOver {
            task: task.name.0.clone(),
        }),
        (Some(_), _) => {
            if let Some(session) = &task.session {
                return Err(CompileError::OverWithSession {
                    task: task.name.0.clone(),
                    session: session.clone(),
                });
            }
            Ok(())
        }
    }
}
