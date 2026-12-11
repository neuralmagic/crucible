//! The ceilings that stop dispatch in every frame, and the ones a dispatch ran past.

use crate::deadline::{Bound, Deadline};
use crate::plan::admission::Refusal;
use crate::plan::attempt::AttemptOutcome;
use crate::plan::exec::types::PlanExit;
use crate::plan::machine::{BlockedReason, PlanEvent};

/// Why the plan stopped dispatching, fixed on the first halt. Everything still pending settles
/// as blocked on this reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunHalt {
    Budget,
    Time,
    Dispatch,
}

impl RunHalt {
    pub(crate) fn exit(self) -> PlanExit {
        match self {
            RunHalt::Budget => PlanExit::BudgetExceeded,
            RunHalt::Time => PlanExit::TimeExceeded,
            RunHalt::Dispatch => PlanExit::DispatchesExceeded,
        }
    }

    pub(crate) fn event(self) -> PlanEvent {
        match self {
            RunHalt::Budget => PlanEvent::BudgetCeiling,
            RunHalt::Time => PlanEvent::WallClockCeiling,
            RunHalt::Dispatch => PlanEvent::DispatchCeiling,
        }
    }

    pub(crate) fn blocked(self) -> BlockedReason {
        match self {
            RunHalt::Budget => BlockedReason::BudgetCeiling,
            RunHalt::Time => BlockedReason::WallClockCeiling,
            RunHalt::Dispatch => BlockedReason::DispatchCeiling,
        }
    }

    pub(crate) fn stops(self, spends: bool, capped: bool) -> bool {
        match self {
            RunHalt::Budget => spends,
            RunHalt::Time => true,
            RunHalt::Dispatch => capped,
        }
    }
}

/// The run ceilings one dispatch ran past: spend beyond the budget, or an attempt the runner
/// killed at the run's wall-clock ceiling rather than at its own limit. A killed epilogue attempt
/// does not halt the run: the main graph already settled how it ended.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Overrun {
    pub(crate) budget: bool,
    pub(crate) time: bool,
    pub(crate) dispatch: bool,
}

impl Overrun {
    pub(crate) fn of(outcome: &AttemptOutcome) -> Self {
        Overrun {
            budget: false,
            time: matches!(
                outcome,
                AttemptOutcome::TimedOut(Deadline {
                    bound: Bound::Run(_) | Bound::Grace { .. },
                    ..
                })
            ),
            dispatch: false,
        }
    }

    pub(crate) fn refused(&mut self, refusal: Refusal) {
        match refusal {
            Refusal::CostCeiling => self.budget = true,
            Refusal::WallClockCeiling => self.time = true,
            Refusal::DispatchCeiling => self.dispatch = true,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::admission::Refusal;
    use crate::plan::exec::halt::{Overrun, RunHalt};
    use crate::plan::exec::types::PlanExit;
    use crate::plan::machine::{BlockedReason, PlanEvent};

    #[test]
    fn the_cost_ceiling_stops_only_what_can_spend_and_the_dispatch_ceiling_what_it_caps() {
        for capped in [true, false] {
            assert!(RunHalt::Budget.stops(true, capped));
            assert!(!RunHalt::Budget.stops(false, capped));
            assert!(RunHalt::Time.stops(true, capped));
            assert!(RunHalt::Time.stops(false, capped));
        }
        for spends in [true, false] {
            assert!(RunHalt::Dispatch.stops(spends, true));
            assert!(!RunHalt::Dispatch.stops(spends, false));
        }
    }

    #[test]
    fn each_halt_names_its_exit_event_and_reason() {
        assert_eq!(RunHalt::Budget.exit(), PlanExit::BudgetExceeded);
        assert_eq!(RunHalt::Time.exit(), PlanExit::TimeExceeded);
        assert_eq!(RunHalt::Budget.event(), PlanEvent::BudgetCeiling);
        assert_eq!(RunHalt::Time.event(), PlanEvent::WallClockCeiling);
        assert_eq!(RunHalt::Budget.blocked(), BlockedReason::BudgetCeiling);
        assert_eq!(RunHalt::Time.blocked(), BlockedReason::WallClockCeiling);
        assert_eq!(RunHalt::Dispatch.exit(), PlanExit::DispatchesExceeded);
        assert_eq!(RunHalt::Dispatch.event(), PlanEvent::DispatchCeiling);
        assert_eq!(RunHalt::Dispatch.blocked(), BlockedReason::DispatchCeiling);
    }

    #[test]
    fn a_refusal_marks_the_ceiling_it_names() {
        let mut overrun = Overrun::default();
        overrun.refused(Refusal::CostCeiling);
        assert!(overrun.budget && !overrun.time);
        overrun.refused(Refusal::WallClockCeiling);
        assert!(overrun.budget && overrun.time && !overrun.dispatch);
        overrun.refused(Refusal::DispatchCeiling);
        assert!(overrun.dispatch);
    }
}
