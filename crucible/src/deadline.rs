//! Per-attempt deadlines, and their enforcement on a child process.

use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;

use crate::duration::{Shown, TaskTimeout};

/// Which limit set an attempt's deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    /// The task's own `timeout`, counted from the attempt's start.
    Task(TaskTimeout),
    /// The run's wall-clock ceiling.
    Run(Duration),
    Grace {
        ceiling: Duration,
        grace: Duration,
    },
}

/// How long a report that a workload is still waiting keeps counting after it was taken, so a
/// controller that stops answering cannot hold the ceiling off for good.
const WAITING_COUNTS_FOR: Duration = Duration::from_secs(120);

/// The time a run has spent waiting for a scheduler to admit its workloads, as last reported.
/// The run's wall-clock ceiling does not count it. Clones share one report.
#[derive(Clone, Default)]
pub struct QueuedTime(Arc<Mutex<Option<QueueReport>>>);

#[derive(Clone, Copy)]
struct QueueReport {
    total: Duration,
    waiting: bool,
    taken: Instant,
}

impl QueuedTime {
    /// Record the run's queued time `total` as of now, and whether a workload is still waiting.
    pub fn report(&self, total: Duration, waiting: bool) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(QueueReport {
            total,
            waiting,
            taken: Instant::now(),
        });
    }

    /// The queued time as of now: the last report, plus the time since it while a workload was
    /// still waiting.
    pub fn total(&self) -> Duration {
        match *self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            None => Duration::ZERO,
            Some(report) if report.waiting => report
                .total
                .saturating_add(report.taken.elapsed().min(WAITING_COUNTS_FOR)),
            Some(report) => report.total,
        }
    }
}

impl PartialEq for QueuedTime {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for QueuedTime {}

impl std::fmt::Debug for QueuedTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("QueuedTime").field(&self.total()).finish()
    }
}

/// The run's wall-clock ceiling. It counts active time only: the instant it falls moves later by
/// whatever time the run spends queued.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunCeiling {
    pub ceiling: Duration,
    pub grace: Option<Duration>,
    took_over: Instant,
    spent: Duration,
    queued: Option<QueuedTime>,
}

impl RunCeiling {
    pub fn starting(at: Instant, ceiling: Duration) -> Option<Self> {
        Self::after(at, ceiling, Duration::ZERO)
    }

    /// The ceiling of a run that had already been going for `elapsed` when this process took it
    /// over at `at`.
    pub fn after(at: Instant, ceiling: Duration, elapsed: Duration) -> Option<Self> {
        at.checked_add(ceiling.saturating_sub(elapsed))?;
        Some(RunCeiling {
            ceiling,
            grace: None,
            took_over: at,
            spent: elapsed,
            queued: None,
        })
    }

    /// The same ceiling, falling later by `queued`, which counts the whole run's queued time,
    /// before this process took it over too.
    pub fn excluding(self, queued: QueuedTime) -> Self {
        RunCeiling {
            queued: Some(queued),
            ..self
        }
    }

    pub fn graced(self, grace: Duration) -> Option<Self> {
        let graced = RunCeiling {
            grace: Some(grace),
            ..self
        };
        graced.falls()?;
        Some(graced)
    }

    fn falls(&self) -> Option<Instant> {
        let queued = self
            .queued
            .as_ref()
            .map_or(Duration::ZERO, QueuedTime::total);
        let allowed = self
            .ceiling
            .saturating_add(self.grace.unwrap_or_default())
            .saturating_add(queued);
        self.took_over
            .checked_add(allowed.saturating_sub(self.spent))
    }

    /// The instant the ceiling falls, as of now. One that overflows falls at once.
    pub fn ends(&self) -> Instant {
        self.falls().unwrap_or(self.took_over)
    }

    pub fn reached(&self) -> bool {
        Instant::now() >= self.ends()
    }

    fn bound(&self) -> Bound {
        match self.grace {
            Some(grace) => Bound::Grace {
                ceiling: self.ceiling,
                grace,
            },
            None => Bound::Run(self.ceiling),
        }
    }
}

/// The instant one attempt must be over by, and the limit that puts it there. The run's ceiling
/// moves later while the run is queued, so both are read as of now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Deadline {
    Task {
        at: Instant,
        limit: TaskTimeout,
    },
    Run(RunCeiling),
    Earlier {
        at: Instant,
        limit: TaskTimeout,
        run: RunCeiling,
    },
}

impl Deadline {
    /// Whichever falls first of the task's own limit counted from `now` and the run's ceiling.
    pub fn for_attempt(
        now: Instant,
        timeout: Option<TaskTimeout>,
        run: Option<RunCeiling>,
    ) -> Option<Deadline> {
        let own = timeout.and_then(|limit| Some((now.checked_add(limit.get())?, limit)));
        match (own, run) {
            (Some((at, limit)), Some(run)) => Some(Deadline::Earlier { at, limit, run }),
            (Some((at, limit)), None) => Some(Deadline::Task { at, limit }),
            (None, Some(run)) => Some(Deadline::Run(run)),
            (None, None) => None,
        }
    }

    /// A deadline `limit` from `now` that nothing moves.
    pub fn fixed(now: Instant, limit: Duration) -> Option<Deadline> {
        RunCeiling::starting(now, limit).map(Deadline::Run)
    }

    pub fn at(&self) -> Instant {
        self.current().0
    }

    /// The instant, when nothing can move it later.
    pub fn fixed_at(&self) -> Option<Instant> {
        let moves = |run: &RunCeiling| run.queued.is_some();
        match self {
            Deadline::Run(run) | Deadline::Earlier { run, .. } if moves(run) => None,
            _ => Some(self.at()),
        }
    }

    pub fn bound(&self) -> Bound {
        self.current().1
    }

    fn current(&self) -> (Instant, Bound) {
        match self {
            Deadline::Task { at, limit } => (*at, Bound::Task(*limit)),
            Deadline::Run(run) => (run.ends(), run.bound()),
            Deadline::Earlier { at, limit, run } => match run.ends() {
                ends if *at < ends => (*at, Bound::Task(*limit)),
                ends => (ends, run.bound()),
            },
        }
    }

    /// The note an attempt killed at this deadline settles with.
    pub fn note(&self) -> String {
        match self.bound() {
            Bound::Task(limit) => format!("timed out: the task ran past its {limit} limit"),
            Bound::Run(ceiling) => format!(
                "timed out: the run reached its {} wall-clock ceiling",
                Shown(ceiling)
            ),
            Bound::Grace { ceiling, grace } => format!(
                "timed out: the {} ensure grace after the run's {} wall-clock ceiling ran out",
                Shown(grace),
                Shown(ceiling)
            ),
        }
    }
}

/// A child [`Supervised`] has not reaped yet. Under a deadline it leads a process group that
/// left the terminal's foreground group, so an interrupt handler can only reach it through
/// this list; without one it is listed by its own pid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Live {
    Group(i32),
    Child(i32),
}

static LIVE: Mutex<Vec<Live>> = Mutex::new(Vec::new());

/// SIGTERM every child [`Supervised`] has not reaped yet, with its whole group when it leads one.
pub fn terminate_live_children() {
    let live = LIVE.lock().unwrap_or_else(PoisonError::into_inner);
    for entry in live.iter() {
        let _ = match *entry {
            Live::Group(pgid) => killpg(Pid::from_raw(pgid), Signal::SIGTERM),
            Live::Child(pid) => kill(Pid::from_raw(pid), Signal::SIGTERM),
        };
    }
}

fn track(entry: Live) {
    LIVE.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
}

fn untrack(entry: Live) {
    LIVE.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|&e| e != entry);
}

fn kill_group(pgid: i32) {
    let _ = killpg(Pid::from_raw(pgid), Signal::SIGKILL);
}

/// How often a reap under a deadline polls. Only reached once the child's output is drained, so
/// the child has almost always exited already.
const REAP_POLL: Duration = Duration::from_millis(10);

/// A child running under an optional deadline. Under one, the child leads a process group of its
/// own and the whole group is killed when the deadline passes, so neither the child nor anything
/// it started can hold the attempt, or the pipes the caller is draining, past it.
pub struct Supervised {
    child: Child,
    deadline: Option<Deadline>,
    live: Option<Live>,
    watchdog: Option<Watchdog>,
}

/// A reaped child, and the deadline it was killed at, if it was.
#[derive(Debug)]
pub struct Reaped {
    pub status: ExitStatus,
    pub killed_at: Option<Deadline>,
}

impl Supervised {
    pub fn spawn(cmd: &mut Command, deadline: Option<Deadline>) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        if deadline.is_some() {
            cmd.process_group(0);
        }
        let mut child = cmd.spawn()?;
        let pid = match i32::try_from(child.id()) {
            Ok(pid) => pid,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other(format!(
                    "child pid {} does not fit a process id: {e}",
                    child.id()
                )));
            }
        };
        let Some(deadline) = deadline else {
            track(Live::Child(pid));
            return Ok(Supervised {
                child,
                deadline: None,
                live: Some(Live::Child(pid)),
                watchdog: None,
            });
        };
        track(Live::Group(pid));
        let watchdog = match Watchdog::arm(pid, deadline.clone()) {
            Ok(watchdog) => watchdog,
            Err(e) => {
                let mut unwatched = Supervised {
                    child,
                    deadline: Some(deadline),
                    live: Some(Live::Group(pid)),
                    watchdog: None,
                };
                kill_group(pid);
                let _ = unwatched.reap(true);
                return Err(e);
            }
        };
        Ok(Supervised {
            child,
            deadline: Some(deadline),
            live: Some(Live::Group(pid)),
            watchdog: Some(watchdog),
        })
    }

    /// Kill the child now, with its whole process group when it leads one.
    pub fn kill(&mut self) {
        match self.live {
            Some(Live::Group(pgid)) => kill_group(pgid),
            Some(Live::Child(_)) | None => {
                let _ = self.child.kill();
            }
        }
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Reap the child once its output is drained, killing its group if the deadline passes first.
    pub fn wait(mut self) -> io::Result<Reaped> {
        let fired = self.watchdog.take().is_some_and(Watchdog::disarm);
        self.reap(fired)
    }

    fn reap(&mut self, fired: bool) -> io::Result<Reaped> {
        let result = self.reap_inner(fired);
        if let Some(entry) = self.live.take() {
            untrack(entry);
        }
        result
    }

    fn reap_inner(&mut self, fired: bool) -> io::Result<Reaped> {
        let (Some(deadline), Some(Live::Group(pgid))) = (self.deadline.clone(), self.live) else {
            return Ok(Reaped {
                status: self.child.wait()?,
                killed_at: None,
            });
        };
        let mut killed = fired;
        let status = loop {
            if let Some(status) = self.child.try_wait()? {
                break status;
            }
            let now = Instant::now();
            let at = deadline.at();
            if now >= at {
                kill_group(pgid);
                killed = true;
                break self.child.wait()?;
            }
            std::thread::sleep((at - now).min(REAP_POLL));
        };
        Ok(Reaped {
            status,
            killed_at: killed.then_some(deadline),
        })
    }
}

/// Kills a process group at a deadline unless stopped first. It is stopped before the group
/// leader is reaped: until then the leader's pid, and so the group id, cannot be reused.
struct Watchdog {
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<bool>>,
}

impl Watchdog {
    fn arm(pgid: i32, deadline: Deadline) -> io::Result<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let watched = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name(format!("deadline-{pgid}"))
            .spawn(move || {
                let (lock, wake) = &*watched;
                let mut stopped = lock.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if *stopped {
                        return false;
                    }
                    let now = Instant::now();
                    let at = deadline.at();
                    if now >= at {
                        kill_group(pgid);
                        return true;
                    }
                    stopped = wake
                        .wait_timeout(stopped, at - now)
                        .map(|(guard, _)| guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner().0);
                }
            })?;
        Ok(Watchdog {
            stop,
            thread: Some(thread),
        })
    }

    fn stop(&self) {
        let (lock, wake) = &*self.stop;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        wake.notify_all();
    }

    /// Stop the watchdog and say whether it had already fired.
    fn disarm(mut self) -> bool {
        self.stop();
        self.thread
            .take()
            .is_some_and(|thread| thread.join().unwrap_or(false))
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use crate::deadline::{Bound, Deadline, LIVE, Live, QueuedTime, RunCeiling, Supervised};
    use crate::duration::TaskTimeout;
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::PoisonError;
    use std::time::{Duration, Instant};

    fn timeout(s: &str) -> TaskTimeout {
        s.parse().unwrap()
    }

    fn alive(pid: i32) -> bool {
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok()
    }

    #[test]
    fn the_earlier_of_the_task_limit_and_the_run_ceiling_sets_the_deadline() {
        let now = Instant::now();
        let long_run = RunCeiling::starting(now, Duration::from_secs(3600));
        let short_run = RunCeiling::starting(now, Duration::from_secs(30));

        let own = Deadline::for_attempt(now, Some(timeout("90s")), long_run.clone()).unwrap();
        assert_eq!(own.bound(), Bound::Task(timeout("90s")));
        assert_eq!(own.at(), now + Duration::from_secs(90));

        let run = Deadline::for_attempt(now, Some(timeout("90s")), short_run).unwrap();
        assert_eq!(run.bound(), Bound::Run(Duration::from_secs(30)));
        assert_eq!(run.at(), now + Duration::from_secs(30));

        let undeclared = Deadline::for_attempt(now, None, long_run).unwrap();
        assert_eq!(undeclared.bound(), Bound::Run(Duration::from_secs(3600)));

        let unbounded_run = Deadline::for_attempt(now, Some(timeout("90s")), None).unwrap();
        assert_eq!(unbounded_run.bound(), Bound::Task(timeout("90s")));

        assert_eq!(Deadline::for_attempt(now, None, None), None);
    }

    #[test]
    fn a_taken_over_run_keeps_its_ceiling_and_loses_the_time_it_already_spent() {
        let now = Instant::now();
        let resumed =
            RunCeiling::after(now, Duration::from_secs(90), Duration::from_secs(60)).unwrap();
        assert_eq!(resumed.ceiling, Duration::from_secs(90));
        assert_eq!(resumed.ends(), now + Duration::from_secs(30));
        let spent =
            RunCeiling::after(now, Duration::from_secs(90), Duration::from_secs(120)).unwrap();
        assert_eq!(spent.ends(), now);
        assert!(spent.reached());
        let note = Deadline::for_attempt(now, None, Some(resumed))
            .unwrap()
            .note();
        assert_eq!(
            note,
            "timed out: the run reached its 90s wall-clock ceiling"
        );
    }

    #[test]
    fn a_deadline_note_names_the_limit_that_set_it() {
        let now = Instant::now();
        let own = Deadline::for_attempt(now, Some(timeout("10m")), None).unwrap();
        assert_eq!(own.note(), "timed out: the task ran past its 10m limit");
        let run = Deadline::for_attempt(
            now,
            None,
            RunCeiling::starting(now, Duration::from_secs(90)),
        )
        .unwrap();
        assert_eq!(
            run.note(),
            "timed out: the run reached its 90s wall-clock ceiling"
        );
    }

    #[test]
    fn a_graced_ceiling_ends_its_grace_later_and_names_both_limits() {
        let now = Instant::now();
        let run = RunCeiling::starting(now, Duration::from_secs(60)).unwrap();
        let graced = run.clone().graced(Duration::from_secs(30)).unwrap();
        assert_eq!(graced.ends(), now + Duration::from_secs(90));
        assert_eq!(graced.ceiling, Duration::from_secs(60));
        let deadline = Deadline::for_attempt(now, None, Some(graced.clone())).unwrap();
        assert_eq!(
            deadline.bound(),
            Bound::Grace {
                ceiling: Duration::from_secs(60),
                grace: Duration::from_secs(30)
            }
        );
        assert_eq!(
            deadline.note(),
            "timed out: the 30s ensure grace after the run's 1m wall-clock ceiling ran out"
        );
        let own = Deadline::for_attempt(now, Some(timeout("70s")), Some(graced)).unwrap();
        assert_eq!(
            own.bound(),
            Bound::Task(timeout("70s")),
            "a task limit still wins"
        );
        let none = run.clone().graced(Duration::ZERO).unwrap();
        assert_eq!(
            none.ends(),
            run.ends(),
            "a zero grace ends with the ceiling"
        );
    }

    /// The grandchild holds stdout open, so a kill that reached only the shell would leave the
    /// reader blocked for the grandchild's whole sleep.
    #[test]
    fn a_deadline_kills_the_whole_group_and_unblocks_its_reader() {
        let started = Instant::now();
        let deadline = Deadline::for_attempt(started, Some(timeout("0.5s")), None);
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("sleep 30 & echo $!; wait")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let mut child = Supervised::spawn(&mut cmd, deadline.clone()).unwrap();
        let mut out = String::new();
        child
            .child()
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let reaped = child.wait().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the reader outlived the deadline"
        );
        assert_eq!(reaped.killed_at, deadline);
        let grandchild: i32 = out.trim().parse().unwrap();
        let settle = Instant::now();
        while alive(grandchild) && settle.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !alive(grandchild),
            "the grandchild {grandchild} survived its group's kill"
        );
    }

    #[test]
    fn time_the_run_spends_queued_moves_a_running_childs_deadline_later() {
        let queued = QueuedTime::default();
        let run = RunCeiling::starting(Instant::now(), Duration::from_millis(200))
            .unwrap()
            .excluding(queued.clone());
        let deadline = Deadline::for_attempt(Instant::now(), None, Some(run));
        let mut cmd = Command::new("sleep");
        cmd.arg("1");
        let child = Supervised::spawn(&mut cmd, deadline).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        queued.report(Duration::from_secs(5), false);
        let reaped = child.wait().unwrap();
        assert_eq!(reaped.killed_at, None);
        assert!(reaped.status.success());
    }

    #[test]
    fn a_report_that_a_workload_still_waits_keeps_counting_until_the_next() {
        let queued = QueuedTime::default();
        queued.report(Duration::from_secs(60), true);
        std::thread::sleep(Duration::from_millis(30));
        assert!(queued.total() >= Duration::from_millis(60_030));
        queued.report(Duration::from_secs(61), false);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(queued.total(), Duration::from_secs(61));
    }

    #[test]
    fn a_child_that_finishes_in_time_is_not_killed() {
        let deadline = Deadline::for_attempt(Instant::now(), Some(timeout("30s")), None);
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("exit 3");
        let reaped = Supervised::spawn(&mut cmd, deadline)
            .unwrap()
            .wait()
            .unwrap();
        assert_eq!(reaped.status.code(), Some(3));
        assert_eq!(reaped.killed_at, None);
    }

    /// A child that closes its output early and then hangs is caught by the reap, not the reader.
    #[test]
    fn a_child_that_hangs_after_closing_its_output_is_killed_at_the_reap() {
        let started = Instant::now();
        let deadline = Deadline::for_attempt(started, Some(timeout("0.5s")), None);
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("exec >&- 2>&-; sleep 30")
            .stdout(Stdio::piped());
        let mut child = Supervised::spawn(&mut cmd, deadline.clone()).unwrap();
        let mut out = String::new();
        let _ = child
            .child()
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out);
        let reaped = child.wait().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(reaped.killed_at, deadline);
    }

    fn group_of(pid: u32) -> String {
        let out = Command::new("ps")
            .args(["-o", "pgid=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// An interrupt reaches every live child through one list: a child under a deadline by its
    /// group, one without by its own pid, and neither once it is reaped.
    #[test]
    fn every_live_child_is_listed_for_an_interrupt_until_it_is_reaped() {
        let listed = |entry: Live| {
            LIVE.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&entry)
        };
        let mut cmd = Command::new("true");
        let child = Supervised::spawn(&mut cmd, None).unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        assert!(listed(Live::Child(pid)));
        child.wait().unwrap();
        assert!(!listed(Live::Child(pid)));

        let deadline = Deadline::for_attempt(Instant::now(), Some("1h".parse().unwrap()), None);
        let mut cmd = Command::new("true");
        let child = Supervised::spawn(&mut cmd, deadline).unwrap();
        let pgid = i32::try_from(child.id()).unwrap();
        assert!(listed(Live::Group(pgid)));
        child.wait().unwrap();
        assert!(!listed(Live::Group(pgid)));
    }

    #[test]
    fn without_a_deadline_the_child_shares_the_callers_group() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("ps -o pgid= -p $$")
            .stdout(Stdio::piped());
        let mut child = Supervised::spawn(&mut cmd, None).unwrap();
        let mut out = String::new();
        child
            .child()
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let reaped = child.wait().unwrap();
        assert!(reaped.status.success());
        assert_eq!(reaped.killed_at, None);
        assert_eq!(out.trim(), group_of(std::process::id()));
    }
}
