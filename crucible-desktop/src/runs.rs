//! A playbook's launches laid out for the runs page: steps of a time axis, days on a calendar,
//! and the counts across them. Times are unix seconds, and hours and days are UTC ones, the zone
//! the launch labels use.

use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;

use crate::model::Verdict;

pub const DAY: i64 = 86_400;
const HOUR: i64 = 3_600;

/// The stretch of time the axis covers: the first launch to the last, or to `now` while one
/// runs, widened to an hour around a shorter history.
pub fn axis(landed: &[i64], running: bool, now: i64) -> (i64, i64) {
    let first = landed.iter().copied().min().unwrap_or(now);
    let last = landed.iter().copied().max().unwrap_or(now);
    let last = if running { last.max(now) } else { last };
    let short = (HOUR - (last - first)).max(0);
    (first - short / 2, last + short - short / 2)
}

/// A mark on the time axis.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tick {
    pub at: i64,
    pub label: String,
}

pub fn ticks(start: i64, end: i64) -> Vec<Tick> {
    const STEPS: [i64; 10] = [
        HOUR / 4,
        HOUR,
        3 * HOUR,
        6 * HOUR,
        12 * HOUR,
        DAY,
        2 * DAY,
        7 * DAY,
        30 * DAY,
        90 * DAY,
    ];
    let span = (end - start).max(1);
    let step = STEPS
        .into_iter()
        .find(|step| span / step < 8)
        .unwrap_or(365 * DAY);
    let mut marks = Vec::new();
    let mut mark = start.div_euclid(step) * step;
    while mark <= end {
        if mark >= start {
            let label = if mark.rem_euclid(DAY) == 0 {
                day_label(mark.div_euclid(DAY))
            } else {
                clock(mark)
            };
            marks.push(Tick { at: mark, label });
        }
        mark += step;
    }
    if step < DAY
        && let Some(first) = marks.first_mut()
        && first.label.contains(':')
    {
        let day = day_label(first.at.div_euclid(DAY));
        first.label = format!("{day} {}", first.label);
    }
    marks
}

fn clock(at: i64) -> String {
    let minutes = at.rem_euclid(DAY) / 60;
    format!("{:02}:{:02}", minutes / 60, minutes % 60)
}

/// The axis cut into whole steps of the clock, each holding the launches that landed in it:
/// indices into the times [`bins`] was given, oldest first. [`bins`] picks the finest step that
/// covers the stretch in at most the steps asked for, and leaves out times outside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bins {
    pub start: i64,
    pub step: i64,
    pub held: Vec<Vec<usize>>,
}

impl Bins {
    pub fn end(&self) -> i64 {
        self.start + self.step * self.held.len() as i64
    }
}

pub fn bins(landed: &[i64], start: i64, end: i64, most: usize) -> Bins {
    const MINUTE: i64 = 60;
    const STEPS: [i64; 17] = [
        MINUTE,
        2 * MINUTE,
        5 * MINUTE,
        10 * MINUTE,
        15 * MINUTE,
        30 * MINUTE,
        HOUR,
        2 * HOUR,
        3 * HOUR,
        6 * HOUR,
        12 * HOUR,
        DAY,
        2 * DAY,
        7 * DAY,
        14 * DAY,
        30 * DAY,
        90 * DAY,
    ];
    let most = i64::try_from(most.max(1)).unwrap_or(i64::MAX);
    let count = |step: i64| end.max(start).div_euclid(step) - start.div_euclid(step) + 1;
    let step = STEPS
        .into_iter()
        .find(|step| count(*step) <= most)
        .unwrap_or_else(|| {
            let span = end.max(start) - start;
            (span / (most - 1).max(1) / (365 * DAY) + 1) * 365 * DAY
        });
    let first = start.div_euclid(step) * step;
    let mut held = vec![Vec::new(); usize::try_from(count(step)).unwrap_or(1)];
    let mut order: Vec<usize> = (0..landed.len()).collect();
    order.sort_by_key(|i| landed[*i]);
    for i in order {
        let slot = usize::try_from((landed[i] - first).div_euclid(step)).ok();
        if let Some(bin) = slot.and_then(|slot| held.get_mut(slot)) {
            bin.push(i);
        }
    }
    Bins {
        start: first,
        step,
        held,
    }
}

/// The stretch of time the timeline covers, written `all`, `24h`, `7d` or, for two UTC days and
/// everything between them, `2026-12-01..2026-12-11`. `Last` counts days back from now; `Days`
/// holds day numbers, the first no later than the last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Range {
    #[default]
    All,
    Last(i64),
    Days {
        from: i64,
        to: i64,
    },
}

impl Range {
    pub const PRESETS: [Range; 4] = [Range::Last(1), Range::Last(7), Range::Last(30), Range::All];

    pub fn days(from: &str, to: &str) -> Option<Range> {
        let day = |text: &str| {
            let date: Date = text.trim().parse().ok()?;
            let stamp = date.to_zoned(TimeZone::UTC).ok()?.timestamp();
            Some(stamp.as_second().div_euclid(DAY))
        };
        let (from, to) = (day(from)?, day(to)?);
        (from <= to).then_some(Range::Days { from, to })
    }

    pub fn axis(self, landed: &[i64], running: bool, now: i64) -> (i64, i64) {
        match self {
            Range::All => axis(landed, running, now),
            Range::Last(days) => (now - days * DAY, now),
            Range::Days { from, to } => (from * DAY, (to + 1) * DAY - 1),
        }
    }
}

impl std::fmt::Display for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Range::All => f.write_str("all"),
            Range::Last(1) => f.write_str("24h"),
            Range::Last(days) => write!(f, "{days}d"),
            Range::Days { from, to } => write!(f, "{}..{}", date(*from), date(*to)),
        }
    }
}

impl std::str::FromStr for Range {
    type Err = ();

    fn from_str(text: &str) -> Result<Range, ()> {
        match text {
            "all" => return Ok(Range::All),
            "24h" => return Ok(Range::Last(1)),
            _ => {}
        }
        if let Some((from, to)) = text.split_once("..") {
            return Range::days(from, to).ok_or(());
        }
        text.strip_suffix('d')
            .and_then(|days| days.parse().ok())
            .filter(|days| (1..=3_650).contains(days))
            .map(Range::Last)
            .ok_or(())
    }
}

/// One UTC day's share of a stretch of the axis: the day number, and where the stretch enters
/// and leaves it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DaySpan {
    pub day: i64,
    pub from: i64,
    pub to: i64,
}

pub fn day_spans(start: i64, end: i64) -> Vec<DaySpan> {
    (start.div_euclid(DAY)..=(end - 1).div_euclid(DAY))
        .map(|day| DaySpan {
            day,
            from: start.max(day * DAY),
            to: end.min((day + 1) * DAY),
        })
        .collect()
}

pub fn levels(most: usize) -> Vec<usize> {
    let step = (0..)
        .flat_map(|power| [1, 2, 5].map(|unit| unit * 10usize.saturating_pow(power)))
        .find(|step| most / step <= 4)
        .unwrap_or(usize::MAX);
    (1..=most / step).map(|n| n * step).collect()
}

/// How many calendar weeks reach back from `today` to the first launch, between `least` and
/// `most`.
pub fn weeks_shown(first: i64, today: i64, least: usize, most: usize) -> usize {
    let today = today.div_euclid(DAY);
    let monday = |day: i64| day - weekday(day);
    let back = (monday(today) - monday(first.div_euclid(DAY))).max(0) / 7 + 1;
    usize::try_from(back).map_or(most, |weeks| weeks.clamp(least, most))
}

/// One calendar cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Day {
    /// Days since 1970-01-01.
    pub day: i64,
    pub runs: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
}

/// `weeks` whole weeks, Monday first, ending with the week that holds `today`, with each day's
/// launches counted. Launches outside the grid are left out.
pub fn calendar(launches: &[(i64, Verdict)], today: i64, weeks: usize) -> Vec<Day> {
    let today = today.div_euclid(DAY);
    let last = today + 6 - weekday(today);
    let first = last - (weeks as i64) * 7 + 1;
    let mut days: Vec<Day> = (first..=last)
        .map(|day| Day {
            day,
            ..Day::default()
        })
        .collect();
    for (at, verdict) in launches {
        let day = at.div_euclid(DAY);
        if day < first || day > last {
            continue;
        }
        let cell = &mut days[(day - first) as usize];
        cell.runs += 1;
        match verdict {
            Verdict::Valid => cell.passed += 1,
            Verdict::Invalid | Verdict::Error => cell.failed += 1,
            Verdict::Running => cell.running += 1,
            Verdict::Unfinished | Verdict::NotRun | Verdict::Cancelled => {}
        }
    }
    days
}

/// Which week columns carry a month label: the week each month starts in, and the first week
/// when no month starts in the next `room` weeks, so no label runs into the next.
pub fn month_labels(days: &[Day], room: usize) -> Vec<bool> {
    let starts: Vec<bool> = days
        .chunks(7)
        .map(|week| week.iter().any(|d| date(d.day).day() == 1))
        .collect();
    let mut labels = starts.clone();
    if let Some(first) = labels.first_mut() {
        *first = *first || !starts.iter().skip(1).take(room).any(|s| *s);
    }
    labels
}

/// The calendar date of a day number.
pub fn date(day: i64) -> Date {
    Timestamp::from_second(day * DAY)
        .map(|at| at.to_zoned(TimeZone::UTC).date())
        .unwrap_or_default()
}

/// 0 for Monday through 6 for Sunday.
pub fn weekday(day: i64) -> i64 {
    i64::from(date(day).weekday().to_monday_zero_offset())
}

/// "Nov 7" for a day number.
pub fn day_label(day: i64) -> String {
    date(day).strftime("%b %-d").to_string()
}

/// Counts across a playbook's launches.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Summary {
    pub runs: usize,
    pub passed: usize,
    pub failed: usize,
    pub running: usize,
    /// What the launches cost; `None` when none of them says.
    pub spent: Option<f64>,
}

impl Summary {
    pub fn of(launches: &[(Verdict, Option<f64>)]) -> Summary {
        let mut s = Summary::default();
        for (verdict, cost) in launches {
            s.runs += 1;
            if let Some(cost) = cost {
                s.spent = Some(s.spent.unwrap_or(0.0) + cost);
            }
            match verdict {
                Verdict::Valid => s.passed += 1,
                Verdict::Invalid | Verdict::Error => s.failed += 1,
                Verdict::Running => s.running += 1,
                Verdict::Unfinished | Verdict::NotRun | Verdict::Cancelled => {}
            }
        }
        s
    }

    /// Passed over settled, or `None` before anything settled.
    pub fn pass_rate(&self) -> Option<f32> {
        let settled = self.passed + self.failed;
        (settled > 0).then(|| self.passed as f32 / settled as f32)
    }
}

impl Day {
    /// Failed over settled, or `None` when nothing that day settled.
    pub fn fail_rate(&self) -> Option<f32> {
        let settled = self.passed + self.failed;
        (settled > 0).then(|| self.failed as f32 / settled as f32)
    }
}

#[cfg(test)]
mod tests {
    use crate::model::Verdict;
    use crate::runs::{
        Bins, DAY, Day, DaySpan, Range, Summary, Tick, axis, bins, calendar, date, day_label,
        day_spans, levels, month_labels, ticks, weekday, weeks_shown,
    };

    fn at(stamp: &str) -> i64 {
        stamp.parse::<jiff::Timestamp>().unwrap().as_second()
    }

    fn labels(marks: &[Tick]) -> Vec<&str> {
        marks.iter().map(|mark| mark.label.as_str()).collect()
    }

    #[test]
    fn the_axis_fits_the_launches_and_reaches_now_only_while_one_runs() {
        let (first, last, now) = (1_000_000, 1_000_000 + 3 * DAY, 1_000_000 + 30 * DAY);
        assert_eq!(axis(&[last, first], false, now), (first, last));
        assert_eq!(axis(&[last, first], true, now), (first, now));
        assert_eq!(axis(&[first], false, now), (first - 1_800, first + 1_800));
        assert_eq!(
            axis(&[first, first + 600], false, now),
            (first - 1_500, first + 2_100)
        );
        assert_eq!(axis(&[], false, now), (now - 1_800, now + 1_800));
    }

    #[test]
    fn a_short_history_is_marked_in_hours_and_a_long_one_in_days() {
        let hours = ticks(at("2026-11-09T13:40:00Z"), at("2026-11-09T16:10:00Z"));
        assert_eq!(labels(&hours), ["Nov 9 14:00", "15:00", "16:00"]);
        assert_eq!(hours[0].at, at("2026-11-09T14:00:00Z"));

        let over_midnight = ticks(at("2026-11-08T17:00:00Z"), at("2026-11-09T08:00:00Z"));
        assert_eq!(
            labels(&over_midnight),
            ["Nov 8 18:00", "21:00", "Nov 9", "03:00", "06:00"]
        );

        let days = ticks(at("2026-11-02T09:00:00Z"), at("2026-11-07T09:00:00Z"));
        assert_eq!(labels(&days), ["Nov 3", "Nov 4", "Nov 5", "Nov 6", "Nov 7"]);

        let weeks = ticks(at("2026-09-01T00:00:00Z"), at("2026-10-20T00:00:00Z"));
        assert!(weeks.len() <= 8 && weeks.len() >= 6, "{weeks:?}");
        assert!(ticks(5, 5).is_empty());
    }

    #[test]
    fn launches_gather_into_the_finest_whole_steps_that_fit() {
        let start = at("2026-12-09T08:10:00Z");
        let landed = [
            at("2026-12-09T09:59:59Z"),
            at("2026-12-09T08:10:00Z"),
            at("2026-12-11T13:00:00Z"),
            at("2026-12-09T09:05:00Z"),
            at("2026-12-12T00:00:00Z"),
            at("2026-12-01T00:00:00Z"),
        ];
        let hourly = bins(&landed, start, at("2026-12-11T13:20:00Z"), 64);
        assert_eq!(hourly.step, 3_600);
        assert_eq!(hourly.start, at("2026-12-09T08:00:00Z"));
        assert_eq!(hourly.end(), at("2026-12-11T14:00:00Z"));
        assert_eq!(hourly.held.len(), 54);
        assert_eq!(hourly.held[0], [1]);
        assert_eq!(hourly.held[1], [3, 0]);
        assert_eq!(hourly.held[53], [2]);
        assert_eq!(hourly.held.iter().map(Vec::len).sum::<usize>(), 4);

        let coarse = bins(&landed, start, at("2026-12-11T13:20:00Z"), 20);
        assert_eq!((coarse.step, coarse.held.len()), (3 * 3_600, 19));
        assert_eq!(coarse.start, at("2026-12-09T06:00:00Z"));
        assert_eq!(coarse.held[0], [1]);
        assert_eq!(coarse.held[1], [3, 0]);

        let hour = bins(&[start], start - 1_800, start + 1_800, 64);
        assert_eq!((hour.step, hour.held.len()), (60, 61));
        assert_eq!(hour.held[30], [0]);

        let years = bins(&[0, 4_000 * DAY], 0, 4_000 * DAY, 4);
        assert_eq!(years.step, 4 * 365 * DAY);
        assert_eq!(years.held, [vec![0], vec![], vec![1]]);

        let one = bins(&[], 100, 100, 64);
        assert_eq!(
            one,
            Bins {
                start: 60,
                step: 60,
                held: vec![vec![]]
            }
        );
        assert_eq!(bins(&[5, 70], 10, 0, 0).held, [vec![0]]);
    }

    #[test]
    fn a_range_reads_back_as_written_and_sets_the_axis() {
        let days = Range::Days {
            from: 20_788,
            to: 20_798,
        };
        for (range, written) in [
            (Range::All, "all"),
            (Range::Last(1), "24h"),
            (Range::Last(7), "7d"),
            (Range::Last(30), "30d"),
            (days, "2026-12-01..2026-12-11"),
        ] {
            assert_eq!(range.to_string(), written);
            assert_eq!(written.parse(), Ok(range));
        }
        assert_eq!(Range::days(" 2026-12-01", "2026-12-11 "), Some(days));
        assert_eq!(
            Range::days("2026-12-11", "2026-12-11"),
            Some(Range::Days {
                from: 20_798,
                to: 20_798
            })
        );
        assert_eq!(Range::days("2026-12-11", "2026-12-01"), None);
        assert_eq!(Range::days("2026-12-01", "soon"), None);
        for odd in ["", "7", "0d", "-3d", "99999d", "1d..2d", "soon"] {
            assert_eq!(odd.parse::<Range>(), Err(()), "{odd}");
        }

        let now = at("2026-12-11T20:00:00Z");
        let landed = [now - 3 * DAY, now - 60];
        assert_eq!(
            Range::All.axis(&landed, false, now),
            (now - 3 * DAY, now - 60)
        );
        assert_eq!(
            Range::Last(7).axis(&landed, false, now),
            (now - 7 * DAY, now)
        );
        assert_eq!(
            days.axis(&landed, false, now),
            (at("2026-12-01T00:00:00Z"), at("2026-12-11T23:59:59Z"))
        );
    }

    #[test]
    fn a_stretch_splits_at_utc_midnights() {
        let (start, end) = (at("2026-12-09T08:00:00Z"), at("2026-12-11T00:00:00Z"));
        let day = start.div_euclid(DAY);
        assert_eq!(
            day_spans(start, end),
            [
                DaySpan {
                    day,
                    from: start,
                    to: at("2026-12-10T00:00:00Z")
                },
                DaySpan {
                    day: day + 1,
                    from: at("2026-12-10T00:00:00Z"),
                    to: end
                },
            ]
        );
        assert_eq!(day_spans(start, start + 60).len(), 1);
        assert!(day_spans(start, start).len() <= 1);
    }

    #[test]
    fn count_levels_are_round_and_at_most_four() {
        assert_eq!(levels(8), [2, 4, 6, 8]);
        assert_eq!(levels(4), [1, 2, 3, 4]);
        assert_eq!(levels(11), [5, 10]);
        assert_eq!(levels(96), [20, 40, 60, 80]);
        assert_eq!(levels(40), [10, 20, 30, 40]);
        assert_eq!(levels(1), [1]);
        assert!(levels(0).is_empty());
    }

    #[test]
    fn the_calendar_reaches_back_to_the_first_launch_within_its_bounds() {
        let today = 20_400 * DAY;
        assert_eq!(weekday(20_400), 5);
        assert_eq!(weeks_shown(today, today, 4, 12), 4);
        assert_eq!(weeks_shown(today - 6 * DAY, today, 1, 12), 2);
        assert_eq!(weeks_shown(today - 5 * DAY, today, 1, 12), 1);
        assert_eq!(weeks_shown(today - 40 * DAY, today, 4, 12), 6);
        assert_eq!(weeks_shown(today - 400 * DAY, today, 4, 12), 12);
        assert_eq!(weeks_shown(today + DAY, today, 4, 12), 4);
    }

    #[test]
    fn a_day_is_rated_by_what_settled() {
        let day = |passed, failed, running| Day {
            runs: passed + failed + running,
            passed,
            failed,
            running,
            ..Day::default()
        };
        assert_eq!(day(2, 0, 0).fail_rate(), Some(0.0));
        assert_eq!(day(3, 1, 0).fail_rate(), Some(0.25));
        assert_eq!(day(0, 2, 1).fail_rate(), Some(1.0));
        assert_eq!(day(0, 0, 2).fail_rate(), None);
    }

    #[test]
    fn days_convert_to_dates_and_weekdays() {
        assert_eq!(date(0), jiff::civil::date(1970, 1, 1));
        assert_eq!(weekday(0), 3);
        assert_eq!(date(20_399), jiff::civil::date(2025, 11, 7));
        assert_eq!(weekday(20_399), 4);
        assert_eq!(date(-1), jiff::civil::date(1969, 12, 31));
        assert_eq!(date(11_016), jiff::civil::date(2000, 2, 29));
        assert_eq!(day_label(20_399), "Nov 7");
    }

    #[test]
    fn the_calendar_ends_on_the_sunday_of_this_week_and_counts_outcomes() {
        let today = 20_400 * DAY + 3_600;
        let launches = [
            (today, Verdict::Valid),
            (today + 60, Verdict::Error),
            (today - DAY, Verdict::Running),
            (today - 40 * DAY, Verdict::Valid),
        ];
        let days = calendar(&launches, today, 2);
        assert_eq!(days.len(), 14);
        assert_eq!(weekday(days[0].day), 0);
        assert_eq!(weekday(days[13].day), 6);
        let cell = days.iter().find(|d| d.day == 20_400).unwrap();
        assert_eq!((cell.runs, cell.passed, cell.failed), (2, 1, 1));
        let before = days.iter().find(|d| d.day == 20_399).unwrap();
        assert_eq!((before.runs, before.running), (1, 1));
        assert_eq!(days.iter().map(|d| d.runs).sum::<usize>(), 3);
    }

    #[test]
    fn the_summary_counts_and_rates_settled_runs() {
        let s = Summary::of(&[
            (Verdict::Valid, Some(1.5)),
            (Verdict::Error, None),
            (Verdict::Running, Some(0.5)),
            (Verdict::Valid, Some(1.0)),
        ]);
        assert_eq!((s.runs, s.passed, s.failed, s.running), (4, 2, 1, 1));
        assert!((s.spent.unwrap() - 3.0).abs() < 1e-9);
        assert_eq!(Summary::of(&[(Verdict::Valid, None)]).spent, None);
        assert_eq!(Summary::of(&[(Verdict::Valid, Some(0.0))]).spent, Some(0.0));
        assert!((s.pass_rate().unwrap() - 2.0 / 3.0).abs() < 1e-6);
        assert_eq!(Summary::of(&[(Verdict::Running, None)]).pass_rate(), None);
        let cancelled = Summary::of(&[(Verdict::Cancelled, None), (Verdict::Valid, None)]);
        assert_eq!((cancelled.runs, cancelled.failed), (2, 0));
        assert_eq!(cancelled.pass_rate(), Some(1.0));
    }

    fn weeks_from(monday: &str, weeks: i64) -> Vec<Day> {
        let start = monday
            .parse::<jiff::Timestamp>()
            .expect("stamp")
            .as_second()
            .div_euclid(DAY);
        (start..start + weeks * 7)
            .map(|day| Day {
                day,
                runs: 0,
                passed: 0,
                failed: 0,
                running: 0,
            })
            .collect()
    }

    #[test]
    fn the_first_week_gives_way_to_a_month_starting_close_behind_it() {
        let crowded = month_labels(&weeks_from("2026-08-24T00:00:00Z", 6), 2);
        assert_eq!(crowded, [false, true, false, false, false, true]);
        let roomy = month_labels(&weeks_from("2026-08-03T00:00:00Z", 6), 2);
        assert_eq!(roomy, [true, false, false, false, true, false]);
        assert!(month_labels(&[], 2).is_empty());
    }
}
