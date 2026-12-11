//! The join and stage a constructor's arguments name, with the warnings their spellings earn.

use crate::plan::ir::{Join, Stage};
use crate::plan::starlark::error::{CompileError, WarningKind};
use crate::plan::starlark::state::{CompileState, Result};
use crate::plan::workflow::WorkflowType;

pub(crate) fn authored_stage(value: &str, state: &CompileState) -> Result<Stage> {
    let stage = parse_stage(value)?;
    if stage == Stage::Epilogue && state.inner.borrow().lane == WorkflowType::Playbook {
        state.warn(WarningKind::EpilogueStage);
    }
    Ok(stage)
}

fn parse_stage(value: &str) -> Result<Stage> {
    match value {
        "iteration" => Ok(Stage::Iteration),
        "epilogue" => Ok(Stage::Epilogue),
        other => Err(CompileError::UnknownStage {
            got: other.to_owned(),
        }),
    }
}

pub(crate) fn authored_join(join: &str, _state: &CompileState) -> Result<Join> {
    parse_join(join)
}

pub(crate) fn parse_join(join: &str) -> Result<Join> {
    match join {
        "all" => Ok(Join::All),
        "passed" => Ok(Join::Passed),
        "settled" => Ok(Join::Settled),
        other => Err(CompileError::UnknownJoin {
            got: other.to_owned(),
        }),
    }
}
