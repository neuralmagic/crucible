//! Admission of the lanes of one dispatch against the run's ceilings. A lane is admitted when it
//! starts, not when its batch is handed to the runner, so a wide fan-out stops at the cost ceiling
//! partway through rather than after every lane has run.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Write;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use crucible_contract::event::AgentEvent;
use crucible_contract::session::SessionEvent;

use crate::deadline::{Deadline, RunCeiling};
use crate::plan::attempt::{Attempt, BatchItem};
use crate::plan::ir::{Task, TaskName};
use crate::plan::machine::BlockedReason;

/// When each attempt of each task ran in this process, so a task's result can say how long the
/// task took: the time at least one of its attempts, instances or rounds was running. Gaps while
/// other tasks ran, such as between a revise loop's rounds, do not count.
#[derive(Debug, Default)]
pub struct TaskClock(Mutex<HashMap<String, Vec<Run>>>);

/// One attempt's start, and its end once it settled.
type Run = (Instant, Option<Instant>);

/// A task name's node half: everything before the first `[` of its instance key.
fn node_name(name: &str) -> &str {
    name.split('[').next().unwrap_or(name)
}

impl TaskClock {
    fn started(&self, task: &TaskName) -> usize {
        let mut spans = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let runs = spans.entry(node_name(&task.0).to_owned()).or_default();
        runs.push((Instant::now(), None));
        runs.len() - 1
    }

    fn finished(&self, task: &TaskName, run: usize) {
        let mut spans = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, end @ None)) = spans
            .get_mut(node_name(&task.0))
            .and_then(|runs| runs.get_mut(run))
        {
            *end = Some(Instant::now());
        }
    }

    /// Seconds `task`, or any of its instances, had an attempt running; zero when none started.
    pub fn secs(&self, task: &TaskName) -> f64 {
        self.ran(task).unwrap_or(0.0)
    }

    /// Seconds `task`, or any of its instances, had an attempt running; `None` when none started.
    pub fn ran(&self, task: &TaskName) -> Option<f64> {
        let now = Instant::now();
        let spans = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut runs: Vec<(Instant, Instant)> = spans
            .get(node_name(&task.0))?
            .iter()
            .map(|(start, end)| (*start, end.unwrap_or(now)))
            .collect();
        drop(spans);
        runs.sort();
        let mut runs = runs.into_iter();
        let (mut from, mut to) = runs.next()?;
        let mut total = 0.0;
        for (start, end) in runs {
            if start > to {
                total += (to - from).as_secs_f64();
                from = start;
            }
            to = to.max(end);
        }
        Some(total + (to - from).as_secs_f64())
    }
}

/// The current time as the session log writes it.
pub fn stamp() -> String {
    jiff::Timestamp::now().to_string()
}

/// Lanes of one dispatch in flight at once, unless the executor is configured otherwise.
pub const DEFAULT_WIDTH: NonZeroUsize = NonZeroUsize::MIN.saturating_add(7);

/// A dispatch's session-log buffer; the `File` it flushes to stays in [`Admission`], keeping
/// the borrow covariant. A `sync` append flushes and `sync_data`s first: a resumed run charges
/// a lane from its journaled start (RFC-0002:C-PLAYBOOK-RESUME).
#[derive(Default)]
struct JournalBuf {
    buf: Vec<u8>,
    flushed: Option<Instant>,
}

/// Buffered bytes that force a flush ahead of the cadence.
const JOURNAL_FLUSH_BYTES: usize = 8 * 1024;
/// Longest a journaled line waits in the buffer; the control bridge tailer polls no less often.
const JOURNAL_FLUSH_EVERY: Duration = Duration::from_millis(100);

impl JournalBuf {
    /// Take one encoded, newline-terminated line. The caller encodes outside the journal lock
    /// so concurrent lanes contend only over the buffer, not the serialization.
    fn append_line(&mut self, file: &File, line: &[u8], sync: bool) -> std::io::Result<()> {
        self.buf.extend_from_slice(line);
        let due = self.buf.len() >= JOURNAL_FLUSH_BYTES
            || self
                .flushed
                .is_none_or(|at| at.elapsed() >= JOURNAL_FLUSH_EVERY);
        if sync || due {
            self.flush(file)?;
            if sync {
                file.sync_data()?;
            }
        }
        Ok(())
    }

    fn flush(&mut self, mut file: &File) -> std::io::Result<()> {
        file.write_all(&self.buf)?;
        self.buf.clear();
        self.flushed = Some(Instant::now());
        Ok(())
    }
}

fn panicked() -> Attempt {
    Attempt::failed(0.0, "task thread panicked".to_string())
}

/// What a resumed run charges for an attempt of `task` that started and never settled: nothing
/// for a task that cannot spend, otherwise one lane's equal share of the cost ceiling. A dispatch
/// interrupted at full width is charged at most the whole ceiling, and a task that kills its
/// process on every attempt exhausts the ceiling within `width` resumes.
pub fn estimate_usd(task: &Task, budget: f64, width: NonZeroUsize) -> f64 {
    if !task.task.spends() {
        return 0.0;
    }
    let lanes = u32::try_from(width.get()).map_or(f64::from(u32::MAX), f64::from);
    budget / lanes
}

/// Which ceiling refused a lane. The lane never started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    CostCeiling,
    WallClockCeiling,
    DispatchCeiling,
}

impl From<Refusal> for BlockedReason {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::CostCeiling => BlockedReason::BudgetCeiling,
            Refusal::WallClockCeiling => BlockedReason::WallClockCeiling,
            Refusal::DispatchCeiling => BlockedReason::DispatchCeiling,
        }
    }
}

/// The run's ceilings as the lanes of one dispatch draw on them, possibly from several threads.
///
/// A lane that can spend is admitted while the run's settled spend plus what lanes in flight have
/// reported stays under the cost ceiling. The first refusal on cost refuses every later lane that
/// can spend, so dispatch stops at one point instead of resuming when an in-flight figure
/// settles lower. Any lane is refused once the run's wall-clock ceiling has fallen.
pub struct Admission<'j> {
    budget: f64,
    run_ceiling: Option<RunCeiling>,
    grace: Duration,
    graced: BTreeSet<TaskName>,
    dispatch_ceiling: u64,
    uncapped: BTreeSet<TaskName>,
    width: NonZeroUsize,
    tally: Mutex<Tally>,
    /// Lanes on several threads append to the one journal; the shared buffer keeps their lines
    /// whole.
    journal_file: Option<&'j File>,
    journal_buf: Mutex<JournalBuf>,
    clock: Option<&'j TaskClock>,
}

#[derive(Default)]
struct Tally {
    settled: f64,
    pending: BTreeMap<TaskName, f64>,
    share: f64,
    live: BTreeMap<u64, f64>,
    next: u64,
    closed: bool,
    dispatches: u64,
}

impl Tally {
    fn committed(&self) -> f64 {
        self.settled + self.live.values().sum::<f64>() + self.pending.values().sum::<f64>()
    }
    fn reached(&self, budget: f64) -> bool {
        self.committed() >= budget
    }
}

/// One admitted lane: the deadline it runs under, counted from when it was admitted, and the
/// handle it reports its spend through while it runs.
pub struct Lane<'a> {
    admission: &'a Admission<'a>,
    id: u64,
    pub(crate) reservation: Option<f64>,
    task: TaskName,
    attempt: u32,
    deadline: Option<Deadline>,
    run: Option<usize>,
}

impl Lane<'_> {
    /// Add one of this attempt's agent events to the session's transcript. A failed write costs
    /// the transcript a line, never the attempt.
    pub fn record(&self, event: AgentEvent) {
        let event = SessionEvent::TaskAgent {
            task: self.task.0.clone(),
            attempt: self.attempt,
            event,
        };
        if let Err(error) = self.admission.append(&event, false) {
            tracing::warn!(task = %self.task, attempt = self.attempt, %error, "recording an agent event failed");
        }
    }

    /// Add one of this attempt's output events to the session's transcript. A failed write costs
    /// the transcript a line, never the attempt.
    pub fn record_output(&self, output: crate::plan::output::Output) {
        let event = output.into_event(self.task.0.clone(), self.attempt);
        if let Err(error) = self.admission.append(&event, false) {
            tracing::warn!(task = %self.task, attempt = self.attempt, %error, "recording task output failed");
        }
    }

    pub fn deadline(&self) -> Option<Deadline> {
        self.deadline.clone()
    }

    pub fn journal(&self, event: &SessionEvent) -> std::io::Result<()> {
        self.admission.append(event, true)
    }

    /// What this lane's attempt has spent so far. A figure lower than one already reported is
    /// ignored: a lane's spend never goes down.
    pub fn spent_so_far(&self, usd: f64) {
        if !usd.is_finite() {
            return;
        }
        let mut tally = self.admission.tally();
        if let Some(live) = tally.live.get_mut(&self.id) {
            *live = live.max(usd);
        }
    }
}

impl Drop for Lane<'_> {
    fn drop(&mut self) {
        self.admission.tally().live.remove(&self.id);
        if let (Some(clock), Some(run)) = (self.admission.clock, self.run) {
            clock.finished(&self.task, run);
        }
    }
}

impl<'j> Admission<'j> {
    /// `spent` is what the run had settled before this dispatch.
    pub fn new(
        budget: f64,
        spent: f64,
        run_ceiling: Option<RunCeiling>,
        width: NonZeroUsize,
    ) -> Self {
        Admission {
            budget,
            run_ceiling,
            grace: Duration::ZERO,
            graced: BTreeSet::new(),
            dispatch_ceiling: u64::MAX,
            uncapped: BTreeSet::new(),
            width,
            tally: Mutex::new(Tally {
                settled: spent,
                share: budget,
                ..Tally::default()
            }),
            journal_file: None,
            journal_buf: Mutex::default(),
            clock: None,
        }
    }

    pub(crate) fn children(
        self,
        count: usize,
        prior: Option<&crate::plan::exec::Prior>,
        rows: &BTreeSet<TaskName>,
    ) -> Self {
        let mut tally = self.tally();
        if let Some(prior) = prior {
            tally.pending = prior
                .child_holds
                .iter()
                .filter(|(key, _)| !rows.contains(*key))
                .map(|(key, value)| (key.clone(), *value))
                .collect();
        }
        let width = u32::try_from(count.clamp(1, self.width.get())).unwrap_or(u32::MAX);
        tally.share = (self.budget - tally.settled).max(0.0) / f64::from(width);
        drop(tally);
        self
    }

    /// Record every admitted lane in `journal` before it runs.
    pub fn journaled(self, journal: Option<&'j File>) -> Self {
        Admission {
            journal_file: journal,
            ..self
        }
    }

    /// Note on `clock` when each task first starts.
    pub fn clocked(self, clock: Option<&'j TaskClock>) -> Self {
        Admission { clock, ..self }
    }

    pub fn graced(self, grace: Duration, graced: BTreeSet<TaskName>) -> Self {
        Admission {
            grace,
            graced,
            ..self
        }
    }

    pub fn counted(self, dispatches: u64, ceiling: u64, uncapped: BTreeSet<TaskName>) -> Self {
        self.tally().dispatches = dispatches;
        Admission {
            dispatch_ceiling: ceiling,
            uncapped,
            ..self
        }
    }

    pub(crate) fn sync_dispatches(&self, count: u64) {
        self.tally().dispatches = count;
    }

    pub fn dispatches(&self) -> u64 {
        self.tally().dispatches
    }

    fn ceiling(&self, task: &TaskName) -> Option<RunCeiling> {
        lane_ceiling(
            self.run_ceiling.clone(),
            self.grace,
            self.graced.contains(task),
        )
    }

    fn append(&self, event: &SessionEvent, sync: bool) -> std::io::Result<()> {
        let Some(file) = self.journal_file else {
            return Ok(());
        };
        let mut line = crucible_contract::session::encode(event);
        line.push('\n');
        let mut journal = self
            .journal_buf
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        journal.append_line(file, line.as_bytes(), sync)
    }

    fn tally(&self) -> MutexGuard<'_, Tally> {
        self.tally.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn admit(&self, lane: &BatchItem<'_>) -> Result<Lane<'_>, Refusal> {
        self.admit_task(lane.task, lane.attempt)
    }

    pub(crate) fn admit_task(&self, task: &Task, attempt: u32) -> Result<Lane<'_>, Refusal> {
        let ceiling = self.ceiling(&task.name);
        if ceiling.as_ref().is_some_and(RunCeiling::reached) {
            return Err(Refusal::WallClockCeiling);
        }
        let mut tally = self.tally();
        let resumed = tally.pending.remove(&task.name);
        let counts = attempt == 1 && resumed.is_none();
        if counts
            && !self.uncapped.contains(&task.name)
            && tally.dispatches >= self.dispatch_ceiling
        {
            return Err(Refusal::DispatchCeiling);
        }
        let spends = task.task.spends();
        if spends && resumed.is_none() && (tally.closed || tally.reached(self.budget)) {
            tally.closed = true;
            return Err(Refusal::CostCeiling);
        }
        let reservation = resumed.or_else(|| {
            task.task.child_budget().map(|requested| {
                requested
                    .cost_usd
                    .unwrap_or(tally.share)
                    .min(self.budget - tally.committed())
            })
        });
        if reservation.is_some_and(|usd| !usd.is_finite() || usd <= 0.0) {
            return Err(Refusal::CostCeiling);
        }
        if counts {
            tally.dispatches += 1;
        }
        let id = tally.next;
        tally.next += 1;
        tally.live.insert(id, reservation.unwrap_or_default());
        drop(tally);
        let run = self.clock.map(|clock| clock.started(&task.name));
        // Synced, so a resumed run can charge an attempt whose process died before it settled
        // (RFC-0002:C-PLAYBOOK-RESUME).
        if let Err(error) = self.append(
            &SessionEvent::TaskStarted {
                task: task.name.0.clone(),
                attempt,
                estimate_usd: reservation
                    .unwrap_or_else(|| estimate_usd(task, self.budget, self.width)),
                at: Some(stamp()),
            },
            true,
        ) {
            tracing::warn!(task = %task.name, attempt = attempt, %error, "journaling an attempt start failed");
        }
        Ok(Lane {
            admission: self,
            reservation,
            id,
            task: task.name.clone(),
            attempt,
            deadline: Deadline::for_attempt(Instant::now(), task.timeout, ceiling),
            run,
        })
    }

    /// Count what an admitted lane cost and retire its running figure. The lane's transcript
    /// flushes with it: a settled lane is what a resume replays.
    pub(crate) fn settle(&self, lane: Lane<'_>, attempt: &Attempt) {
        let mut tally = self.tally();
        tally.live.remove(&lane.id);
        tally.settled += attempt.cost_usd;
        drop(tally);
        self.flush_journal();
    }

    fn flush_journal(&self) {
        if let Some(file) = self.journal_file {
            let mut journal = self
                .journal_buf
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let _ = journal.flush(file);
        }
    }

    /// Run `lane` with a flusher ticking the journal every [`JOURNAL_FLUSH_EVERY`], so a quiet
    /// stretch (an agent mid-tool-call) still reaches the file within the cadence instead of
    /// waiting for the next event or the lane's settle. The channel closes when the lane ends;
    /// the flusher exits without lag.
    pub(crate) fn with_journal_flusher<T>(&self, lane: impl FnOnce() -> T) -> T {
        if self.journal_file.is_none() {
            return lane();
        }
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let flusher = scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(JOURNAL_FLUSH_EVERY)
                {
                    self.flush_journal();
                }
            });
            let out = lane();
            drop(stop);
            let _ = flusher.join();
            out
        })
    }

    /// Run `item` if the ceilings admit it, and count what it cost.
    pub fn run(
        &self,
        item: &BatchItem<'_>,
        lane: impl FnOnce(&Lane<'_>) -> Attempt,
    ) -> Result<Attempt, Refusal> {
        let admitted = self.admit(item)?;
        let attempt = self.with_journal_flusher(|| lane(&admitted));
        self.settle(admitted, &attempt);
        Ok(attempt)
    }

    /// Run every lane of `batch` on at most `width` threads. Lanes are admitted in
    /// batch order as each starts, so once one is refused on cost every later lane that can spend
    /// is too. Results are in batch order. A lane that panics settles as a measured failure.
    pub fn run_all<F>(&self, batch: &[BatchItem<'_>], lane: F) -> Vec<Result<Attempt, Refusal>>
    where
        F: Fn(&BatchItem<'_>, &Lane<'_>) -> Attempt + Sync,
    {
        let guarded = |item: &BatchItem<'_>, admitted: &Lane<'_>| {
            std::panic::catch_unwind(AssertUnwindSafe(|| lane(item, admitted)))
                .unwrap_or_else(|_| panicked())
        };
        if let [only] = batch {
            return vec![self.run(only, |admitted| guarded(only, admitted))];
        }
        let next = Mutex::new(0usize);
        let slots: Vec<OnceLock<Result<Attempt, Refusal>>> =
            batch.iter().map(|_| OnceLock::new()).collect();
        let take = || {
            let mut next = next.lock().unwrap_or_else(PoisonError::into_inner);
            let i = *next;
            let item = batch.get(i)?;
            *next += 1;
            Some((item, slots.get(i)?, self.admit(item)))
        };
        // The first width is admitted as one cohort before any lane runs: the ceiling counts
        // in-flight spend against later admissions, never against the wave that is still
        // starting, so a lane that reports spend the moment it launches cannot refuse its own
        // wave-mates. The resume estimate already charges the width as a unit, so admission
        // and estimation must agree on what a wave is.
        let cohort: std::collections::VecDeque<_> = (0..self.width.get().min(batch.len()))
            .filter_map(|_| take())
            .collect();
        let cohort = Mutex::new(cohort);
        std::thread::scope(|scope| {
            if self.journal_file.is_some() {
                // The sender closes when the scope body ends, so the flusher exits with the
                // dispatch; between closes it keeps a quiet journal within the cadence of the
                // file instead of waiting for the next event or a settle.
                let (_stop, stopped) = std::sync::mpsc::channel::<()>();
                scope.spawn(move || {
                    while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                        stopped.recv_timeout(JOURNAL_FLUSH_EVERY)
                    {
                        self.flush_journal();
                    }
                });
            }
            for _ in 0..self.width.get().min(batch.len()) {
                scope.spawn(|| {
                    let mut first =
                        { cohort.lock().unwrap_or_else(PoisonError::into_inner) }.pop_front();
                    while let Some((item, slot, admitted)) = first.take().or_else(take) {
                        let settled = admitted.map(|admitted| {
                            let attempt = guarded(item, &admitted);
                            self.settle(admitted, &attempt);
                            attempt
                        });
                        let _ = slot.set(settled);
                    }
                });
            }
        });
        slots
            .into_iter()
            .map(|slot| slot.into_inner().unwrap_or_else(|| Ok(panicked())))
            .collect()
    }
}

pub(crate) fn lane_ceiling(
    run_ceiling: Option<RunCeiling>,
    grace: Duration,
    graced: bool,
) -> Option<RunCeiling> {
    match graced {
        true => run_ceiling.map(|ceiling| ceiling.clone().graced(grace).unwrap_or(ceiling)),
        false => run_ceiling,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::num::NonZeroUsize;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use crate::deadline::{Bound, RunCeiling};
    use crate::plan::admission::{Admission, Refusal, TaskClock};
    use crate::plan::attempt::{Attempt, AttemptOutcome, BatchItem};
    use crate::plan::ir::{Join, Stage, Task, TaskKind, TaskName};

    fn task(name: &str, kind: TaskKind) -> Task {
        Task {
            params: Default::default(),
            inputs: Default::default(),
            bounded_outputs: false,
            block_worktree: None,
            name: name.into(),
            task: kind,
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
            over: None,
            max_fanout: None,
            keyed: Vec::new(),
            when: None,
            revise: None,
            timeout: None,
            history: None,
            repair: 0,
            optional: Vec::new(),
        }
    }

    fn agent(name: &str) -> Task {
        task(
            name,
            TaskKind::Agent {
                prompt: "audit".into(),
                harness: None,
                model: None,
                effort: None,
                sandbox: None,
                interactive: false,
                keep_open: false,
            },
        )
    }

    fn command(name: &str) -> Task {
        task(
            name,
            TaskKind::Command {
                command: "true".into(),
            },
        )
    }

    fn costing(usd: f64) -> Attempt {
        Attempt {
            outcome: AttemptOutcome::Pass(serde_json::json!({})),
            cost_usd: usd,
            repairs: Vec::new(),
        }
    }

    fn one(task: &Task) -> BatchItem<'_> {
        BatchItem {
            task,
            attempt: 1,
            inputs: BTreeMap::new(),
        }
    }

    fn width(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    #[test]
    fn a_lane_that_can_spend_is_refused_once_settled_spend_reaches_the_ceiling() {
        let admission = Admission::new(1.0, 0.0, None, width(1));
        let lane = agent("audit[a]");
        assert!(admission.run(&one(&lane), |_| costing(0.6)).is_ok());
        assert!(admission.run(&one(&lane), |_| costing(0.4)).is_ok());
        assert_eq!(
            admission.run(&one(&lane), |_| costing(0.1)).err(),
            Some(Refusal::CostCeiling)
        );
    }

    #[test]
    fn spend_a_lane_reports_while_running_counts_against_the_next_admission() {
        let admission = Admission::new(1.0, 0.25, None, width(2));
        let first = agent("audit[a]");
        let second = agent("audit[b]");
        let mut refused = None;
        let ran = admission.run(&one(&first), |lane| {
            lane.spent_so_far(0.5);
            lane.spent_so_far(0.75);
            lane.spent_so_far(0.1);
            refused = admission.run(&one(&second), |_| costing(0.0)).err();
            costing(0.2)
        });
        assert!(ran.is_ok());
        assert_eq!(refused, Some(Refusal::CostCeiling));
    }

    #[test]
    fn a_refusal_on_cost_holds_after_an_in_flight_figure_settles_lower() {
        let admission = Admission::new(1.0, 0.0, None, width(2));
        let lane = agent("audit[a]");
        let _ = admission.run(&one(&lane), |admitted| {
            admitted.spent_so_far(2.0);
            assert!(admission.run(&one(&lane), |_| costing(0.0)).is_err());
            costing(0.1)
        });
        assert_eq!(
            admission.run(&one(&lane), |_| costing(0.0)).err(),
            Some(Refusal::CostCeiling),
            "dispatch stopped once and stays stopped"
        );
    }

    #[test]
    fn a_lane_that_cannot_spend_is_admitted_past_the_cost_ceiling() {
        let admission = Admission::new(1.0, 5.0, None, width(1));
        assert_eq!(
            admission
                .run(&one(&agent("audit[a]")), |_| costing(0.0))
                .err(),
            Some(Refusal::CostCeiling)
        );
        assert!(
            admission
                .run(&one(&command("apply")), |_| costing(0.0))
                .is_ok()
        );
    }

    #[test]
    fn every_lane_is_refused_once_the_wall_clock_ceiling_has_fallen() {
        let ceiling = RunCeiling::after(Instant::now(), Duration::ZERO, Duration::ZERO);
        let admission = Admission::new(10.0, 0.0, ceiling, width(1));
        for lane in [agent("audit[a]"), command("apply")] {
            assert_eq!(
                admission.run(&one(&lane), |_| costing(0.0)).err(),
                Some(Refusal::WallClockCeiling)
            );
        }
    }

    #[test]
    fn a_graced_lane_is_admitted_after_the_wall_clock_ceiling_until_its_grace_runs_out() {
        let fell = RunCeiling::after(Instant::now(), Duration::ZERO, Duration::ZERO);
        let graced = |grace| {
            Admission::new(10.0, 0.0, fell.clone(), width(1))
                .graced(grace, BTreeSet::from([TaskName::from("cleanup")]))
        };
        let admission = graced(Duration::from_secs(60));
        let deadline = admission
            .run(&one(&command("cleanup")), |lane| {
                let deadline = lane.deadline().unwrap();
                assert_eq!(
                    deadline.bound(),
                    Bound::Grace {
                        ceiling: Duration::ZERO,
                        grace: Duration::from_secs(60)
                    }
                );
                costing(0.0)
            })
            .map(|_| ());
        assert!(deadline.is_ok());
        assert_eq!(
            admission
                .run(&one(&command("other")), |_| costing(0.0))
                .err(),
            Some(Refusal::WallClockCeiling),
            "a lane outside the graced set is held to the ceiling"
        );
        assert_eq!(
            graced(Duration::ZERO)
                .run(&one(&command("cleanup")), |_| costing(0.0))
                .err(),
            Some(Refusal::WallClockCeiling),
            "a zero grace admits nothing after the ceiling"
        );
    }

    #[test]
    fn a_lanes_deadline_is_counted_from_its_own_admission() {
        let mut limited = agent("audit[a]");
        limited.timeout = Some("1h".parse().unwrap());
        let admission = Admission::new(10.0, 0.0, None, width(1));
        let before = Instant::now();
        let deadline = admission
            .run(&one(&limited), |lane| {
                let deadline = lane.deadline().unwrap();
                assert_eq!(deadline.bound(), Bound::Task("1h".parse().unwrap()));
                assert!(deadline.at() >= before + Duration::from_secs(3600));
                costing(0.0)
            })
            .map(|_| ());
        assert!(deadline.is_ok());
    }

    #[test]
    fn run_all_keeps_at_most_width_lanes_in_flight_and_answers_in_batch_order() {
        let tasks: Vec<Task> = (0..12).map(|i| command(&format!("lint[{i}]"))).collect();
        let batch: Vec<BatchItem<'_>> = tasks
            .iter()
            .map(|task| BatchItem {
                task,
                attempt: 1,
                inputs: BTreeMap::new(),
            })
            .collect();
        let admission = Admission::new(10.0, 0.0, None, width(3));
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let results = admission.run_all(&batch, |item, _| {
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(20));
            in_flight.fetch_sub(1, Ordering::SeqCst);
            Attempt {
                outcome: AttemptOutcome::Pass(serde_json::json!({"lane": item.task.name.0})),
                cost_usd: 0.0,
                repairs: Vec::new(),
            }
        });
        assert!(peak.load(Ordering::SeqCst) <= 3, "{peak:?}");
        let lanes: Vec<String> = results
            .into_iter()
            .map(|r| match r.map(|a| a.outcome) {
                Ok(AttemptOutcome::Pass(v)) => v["lane"].as_str().unwrap().to_owned(),
                _ => panic!("every lane passes"),
            })
            .collect();
        let names: Vec<String> = tasks.iter().map(|t| t.name.0.clone()).collect();
        assert_eq!(lanes, names);
    }

    #[test]
    fn run_all_stops_admitting_lanes_that_can_spend_at_the_ceiling() {
        let tasks: Vec<Task> = (0..8).map(|i| agent(&format!("audit[{i}]"))).collect();
        let batch: Vec<BatchItem<'_>> = tasks
            .iter()
            .map(|task| BatchItem {
                task,
                attempt: 1,
                inputs: BTreeMap::new(),
            })
            .collect();
        let admission = Admission::new(1.0, 0.0, None, width(2));
        let results = admission.run_all(&batch, |_, _| costing(0.3));
        let ran = results.iter().filter(|r| r.is_ok()).count();
        assert!((4..=5).contains(&ran), "{ran} lanes ran");
        assert!(results[..4].iter().all(Result::is_ok));
        assert!(
            results
                .iter()
                .skip_while(|r| r.is_ok())
                .all(|r| r.as_ref().err() == Some(&Refusal::CostCeiling)),
            "once a lane is refused every later one is"
        );
    }

    #[test]
    fn a_task_is_timed_by_how_long_any_of_its_attempts_instances_or_rounds_ran() {
        let clock = TaskClock::default();
        let admission = Admission::new(10.0, 0.0, None, width(4)).clocked(Some(&clock));
        let fetch = command("fetch");
        let first = admission.run(&one(&fetch), |_| {
            std::thread::sleep(Duration::from_millis(200));
            costing(0.0)
        });
        assert!(first.is_ok());
        let retry = BatchItem {
            task: &fetch,
            attempt: 2,
            ..one(&fetch)
        };
        assert!(admission.run(&retry, |_| costing(0.0)).is_ok());
        let fetch_secs = clock.secs(&fetch.name);
        assert!(
            fetch_secs >= 0.2,
            "a retry does not restart the task's clock: {fetch_secs}"
        );

        let first = command("check[round-1]");
        let second = command("check[round-2]");
        let nap = |_: &crate::plan::admission::Lane<'_>| {
            std::thread::sleep(Duration::from_millis(150));
            costing(0.0)
        };
        let rounds = Instant::now();
        assert!(admission.run(&one(&first), nap).is_ok());
        let waited = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        let waited = waited.elapsed().as_secs_f64();
        assert!(admission.run(&one(&second), nap).is_ok());
        let rounds = rounds.elapsed().as_secs_f64();
        let check = clock.secs(&crate::plan::ir::TaskName("check".into()));
        assert!(check >= 0.3, "both rounds count: {check}");
        assert!(
            check <= rounds - waited,
            "the wait between a revise loop's rounds does not count: {check} of {rounds}, \
             {waited} of it waiting"
        );

        let a = agent("edit[a]");
        let b = agent("edit[b]");
        let together = Instant::now();
        let both = admission.run_all(&[one(&a), one(&b)], |_, _| {
            std::thread::sleep(Duration::from_millis(200));
            costing(0.0)
        });
        let together = together.elapsed().as_secs_f64();
        assert!(both.iter().all(Result::is_ok));
        let edit = clock.secs(&crate::plan::ir::TaskName("edit".into()));
        assert!(edit >= 0.2, "the node ran as long as its instances: {edit}");
        assert!(
            edit <= together,
            "instances running together count once: {edit} of {together}"
        );
        assert_eq!(
            clock.ran(&crate::plan::ir::TaskName("editor".into())),
            None,
            "a task that only shares a prefix never started"
        );
    }

    /// A lane is recorded as it is admitted, with its attempt and what a resume would charge
    /// for it, so a lane the ceiling refused leaves nothing to charge.
    #[test]
    fn lanes_on_several_threads_record_whole_lines_tagged_with_their_attempt() {
        use crucible_contract::event::AgentEvent;
        use crucible_contract::session::{SessionEvent, decode};

        let journal = tempfile::NamedTempFile::new().unwrap();
        let admission =
            Admission::new(100.0, 0.0, None, width(8)).journaled(Some(journal.as_file()));
        let tasks: Vec<Task> = (0..4).map(|n| agent(&format!("edit[k{n}]"))).collect();
        let block = "y".repeat(48 * 1024);
        std::thread::scope(|scope| {
            for task in &tasks {
                let (admission, block) = (&admission, &block);
                scope.spawn(move || {
                    let item = BatchItem {
                        task,
                        attempt: 3,
                        ..one(task)
                    };
                    let ran = admission.run(&item, |lane| {
                        for _ in 0..20 {
                            lane.record(AgentEvent::Text {
                                delta: block.clone(),
                            });
                        }
                        costing(0.0)
                    });
                    assert!(ran.is_ok());
                });
            }
        });
        let text = std::fs::read_to_string(journal.path()).unwrap();
        let mut recorded = 0;
        for line in text.lines() {
            match decode(line)
                .unwrap_or_else(|| panic!("a torn line: {}", &line[..80.min(line.len())]))
            {
                SessionEvent::TaskAgent {
                    task,
                    attempt,
                    event: AgentEvent::Text { delta },
                } => {
                    assert!(task.starts_with("edit[k"), "{task}");
                    assert_eq!(attempt, 3);
                    assert_eq!(delta.len(), block.len());
                    recorded += 1;
                }
                SessionEvent::TaskStarted { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(recorded, 80);
    }

    #[test]
    fn the_dispatch_ceiling_counts_first_attempts_and_refuses_only_capped_ones() {
        use crucible_contract::session::{SessionEvent, decode};

        let journal = tempfile::NamedTempFile::new().unwrap();
        let (probe, tidy, scan, again) = (
            command("probe"),
            command("tidy"),
            command("scan"),
            command("again"),
        );
        let attempt = |task, attempt| BatchItem {
            task,
            attempt,
            inputs: BTreeMap::new(),
        };
        let admission = Admission::new(1.0, 0.0, None, width(4))
            .journaled(Some(journal.as_file()))
            .counted(1, 2, BTreeSet::from([TaskName::from("tidy")]));
        let ran = |item: &BatchItem<'_>| admission.run(item, |_| costing(0.0)).err();
        assert_eq!(
            ran(&attempt(&again, 2)),
            None,
            "a plain retry does not count"
        );
        assert_eq!(admission.dispatches(), 1);
        assert_eq!(ran(&one(&probe)), None);
        assert_eq!(admission.dispatches(), 2);
        assert_eq!(ran(&one(&scan)), Some(Refusal::DispatchCeiling));
        assert_eq!(ran(&one(&tidy)), None, "an uncapped lane still counts");
        assert_eq!(admission.dispatches(), 3);
        let started: Vec<(String, u32)> = std::fs::read_to_string(journal.path())
            .unwrap()
            .lines()
            .filter_map(decode)
            .filter_map(|event| match event {
                SessionEvent::TaskStarted { task, attempt, .. } => Some((task, attempt)),
                _ => None,
            })
            .collect();
        assert_eq!(
            started,
            [
                ("again".to_owned(), 2),
                ("probe".to_owned(), 1),
                ("tidy".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn the_wall_clock_refuses_before_the_dispatch_ceiling_and_that_before_the_cost_ceiling() {
        let spent = agent("spent");
        let past = RunCeiling::starting(Instant::now(), Duration::ZERO);
        let admission = Admission::new(1.0, 1.0, past, width(1)).counted(5, 5, BTreeSet::new());
        assert_eq!(
            admission.run(&one(&spent), |_| costing(0.0)).err(),
            Some(Refusal::WallClockCeiling)
        );
        let admission = Admission::new(1.0, 1.0, None, width(1)).counted(5, 5, BTreeSet::new());
        assert_eq!(
            admission.run(&one(&spent), |_| costing(0.0)).err(),
            Some(Refusal::DispatchCeiling)
        );
        let admission = Admission::new(1.0, 1.0, None, width(1)).counted(4, 5, BTreeSet::new());
        assert_eq!(
            admission.run(&one(&spent), |_| costing(0.0)).err(),
            Some(Refusal::CostCeiling)
        );
        assert_eq!(admission.dispatches(), 4, "a refused lane does not count");
    }

    #[test]
    fn an_admitted_lane_is_journaled_before_it_runs_and_a_refused_one_is_not() {
        use crucible_contract::session::{SessionEvent, decode};

        let started = |path: &std::path::Path| -> Vec<(String, u32, f64)> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .filter_map(decode)
                .map(|event| match event {
                    SessionEvent::TaskStarted {
                        task,
                        attempt,
                        estimate_usd,
                        at,
                    } => {
                        assert!(
                            at.as_deref()
                                .is_some_and(|at| at.parse::<jiff::Timestamp>().is_ok()),
                            "a start says when: {at:?}"
                        );
                        (task, attempt, estimate_usd)
                    }
                    other => panic!("not a task start: {other:?}"),
                })
                .collect()
        };
        let journal = tempfile::NamedTempFile::new().unwrap();
        let admission = Admission::new(1.0, 0.0, None, width(4)).journaled(Some(journal.as_file()));
        let audit = agent("audit[a]");
        let apply = command("apply");
        let retried = BatchItem {
            task: &audit,
            attempt: 2,
            ..one(&audit)
        };
        let ran = admission.run(&retried, |_| {
            assert_eq!(started(journal.path()).len(), 1, "journaled before it ran");
            costing(1.0)
        });
        assert!(ran.is_ok());
        assert_eq!(
            admission.run(&one(&audit), |_| costing(0.0)).err(),
            Some(Refusal::CostCeiling)
        );
        assert!(admission.run(&one(&apply), |_| costing(0.0)).is_ok());
        assert_eq!(
            started(journal.path()),
            [
                ("audit[a]".to_owned(), 2, 0.25),
                ("apply".to_owned(), 1, 0.0)
            ]
        );
    }

    #[test]
    fn a_lane_whose_thread_panics_settles_failed_and_the_rest_still_run() {
        let tasks: Vec<Task> = (0..4).map(|i| command(&format!("lint[{i}]"))).collect();
        let batch: Vec<BatchItem<'_>> = tasks
            .iter()
            .map(|task| BatchItem {
                task,
                attempt: 1,
                inputs: BTreeMap::new(),
            })
            .collect();
        let admission = Admission::new(10.0, 0.0, None, width(2));
        let results = admission.run_all(&batch, |item, _| {
            assert_ne!(item.task.name.0, "lint[1]", "lane panicked");
            costing(0.0)
        });
        let failed: Vec<bool> = results
            .iter()
            .map(|r| matches!(r, Ok(a) if matches!(a.outcome, AttemptOutcome::Fail { .. })))
            .collect();
        assert_eq!(failed, [false, true, false, false]);
    }
}
