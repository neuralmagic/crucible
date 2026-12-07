#![allow(clippy::disallowed_macros)]

use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use serde::Serialize;

pub const MAX_READ: u64 = 4 * 1024 * 1024;
const LINE_CAP: usize = 1024;
const REGEX_SIZE: usize = 1024 * 1024;
const MAX_CONTEXT: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogName {
    Build,
    Run(u32),
}

impl LogName {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "build" => Ok(Self::Build),
            _ => match s.strip_prefix("run:").and_then(|n| n.parse().ok()) {
                Some(n) => Ok(Self::Run(n)),
                None => bail!("which must be build or run:<n>, got {s:?}"),
            },
        }
    }

    pub(crate) fn file(self) -> String {
        match self {
            Self::Build => "build.log".to_string(),
            Self::Run(n) => format!("run-{n}.log"),
        }
    }
}

impl fmt::Display for LogName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Build => f.write_str("build"),
            Self::Run(n) => write!(f, "run:{n}"),
        }
    }
}

#[derive(Debug)]
pub enum Query {
    Tail { lines: usize },
    Range { from: usize, to: Option<usize> },
    Grep { pattern: Regex, context: usize },
}

impl Query {
    pub fn grep(pattern: &str, context: usize) -> Result<Self> {
        let pattern = RegexBuilder::new(pattern)
            .size_limit(REGEX_SIZE)
            .build()
            .with_context(|| format!("bad grep pattern {pattern:?}"))?;
        Ok(Self::Grep {
            pattern,
            context: context.min(MAX_CONTEXT),
        })
    }
}

#[derive(Debug, Serialize)]
pub struct Page {
    pub lines: String,
    pub total_lines: usize,
    pub matched: usize,
    pub truncated: bool,
    pub truncated_head: bool,
}

/// Bytes `offset..next_offset` of a log, verbatim; `eof` once they reach its current end.
#[derive(Debug, Serialize)]
pub struct Chunk {
    pub text: String,
    pub offset: u64,
    pub next_offset: u64,
    pub eof: bool,
}

impl Chunk {
    /// `read` holds the log from `offset`; more than `max` bytes of it means the log goes on.
    pub fn new(offset: u64, read: &[u8], max: usize) -> Self {
        let end = if read.len() <= max {
            read.len()
        } else {
            (max.saturating_sub(3)..max)
                .rev()
                .find(|&i| read[i] & 0xC0 != 0x80)
                .filter(|&i| {
                    std::str::from_utf8(&read[i..max]).is_err_and(|e| e.error_len().is_none())
                })
                .filter(|&i| i > 0)
                .unwrap_or(max)
        };
        Self {
            text: String::from_utf8_lossy(&read[..end]).into_owned(),
            offset,
            next_offset: offset.saturating_add(u64::try_from(end).unwrap_or(u64::MAX)),
            eof: end == read.len(),
        }
    }
}

/// Up to `len` bytes of `file` from `offset`.
pub async fn read_at(file: &Path, offset: u64, len: u64) -> Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = tokio::fs::File::open(file)
        .await
        .with_context(|| format!("opening {}", file.display()))?;
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .with_context(|| format!("seeking {} to {offset}", file.display()))?;
    let mut read = Vec::new();
    f.take(len)
        .read_to_end(&mut read)
        .await
        .with_context(|| format!("reading {}", file.display()))?;
    Ok(read)
}

/// Up to `len` bytes of `log` after its first `offset`, which are read and dropped as they come.
pub async fn read_from(
    log: impl futures_util::AsyncRead,
    offset: u64,
    len: u64,
) -> std::io::Result<Vec<u8>> {
    use futures_util::AsyncReadExt;
    let mut log = std::pin::pin!(log);
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    let (mut skipped, mut kept) = (0u64, Vec::new());
    let mut buf = vec![0u8; 16 * 1024];
    while kept.len() < len {
        let n = log.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        let skip = usize::try_from(offset - skipped)
            .unwrap_or(usize::MAX)
            .min(n);
        skipped += skip as u64;
        let rest = &buf[skip..n];
        kept.extend_from_slice(&rest[..(len - kept.len()).min(rest.len())]);
    }
    Ok(kept)
}

pub struct Log {
    text: String,
    truncated_head: bool,
}

impl Log {
    pub(crate) fn last(mut bytes: Vec<u8>, window: u64) -> Self {
        let keep = usize::try_from(window.saturating_add(1)).unwrap_or(usize::MAX);
        bytes.drain(..bytes.len().saturating_sub(keep));
        Self::from_bytes(bytes, window)
    }

    fn from_bytes(mut bytes: Vec<u8>, window: u64) -> Self {
        let truncated_head = bytes.len() as u64 > window;
        if truncated_head {
            let cut = bytes
                .iter()
                .position(|b| *b == b'\n')
                .map_or(bytes.len(), |i| i + 1);
            bytes.drain(..cut);
        }
        Self {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            truncated_head,
        }
    }

    /// The query for the output of the step a failed build stopped at: the lines of the BuildKit
    /// vertex that reported an `ERROR`, else every line from the last buildah `STEP`.
    pub fn failed_step(&self) -> Option<Query> {
        let vertex = self.text.lines().rev().find_map(|line| {
            let (id, rest) = line.strip_prefix('#')?.split_once(' ')?;
            let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            (digits && rest.starts_with("ERROR:")).then_some(id)
        });
        if let Some(id) = vertex {
            return Query::grep(&format!("^#{id} "), 0).ok();
        }
        let from_step = self
            .text
            .lines()
            .rev()
            .position(|line| line.starts_with("STEP "))?;
        Some(Query::Tail {
            lines: from_step + 1,
        })
    }

    pub fn query(&self, query: &Query, max_bytes: usize) -> Page {
        let total = self.text.lines().count();
        let mut out = Budget::new(max_bytes);
        let matched = match query {
            Query::Tail { lines: n } => {
                let picks = (*n).min(total);
                let numbered = (0..total).rev().zip(self.text.lines().rev());
                for (i, line) in numbered.take(picks) {
                    if !out.push(render(i, ':', line)) {
                        break;
                    }
                }
                out.reverse();
                picks
            }
            Query::Range { from, to } => {
                let start = from.max(&1) - 1;
                let picks = to.unwrap_or(total).min(total).saturating_sub(start);
                let numbered = self.text.lines().enumerate().skip(start);
                for (i, line) in numbered.take(picks) {
                    if !out.push(render(i, ':', line)) {
                        break;
                    }
                }
                picks
            }
            Query::Grep { pattern, context } => {
                let hits: Vec<bool> = self.text.lines().map(|l| pattern.is_match(l)).collect();
                let mut next_hit = None;
                let mut next_kept: Option<usize> = None;
                let numbered = (0..total).rev().zip(self.text.lines().rev());
                for (i, line) in numbered {
                    if hits[i] {
                        next_hit = Some(i);
                    }
                    let kept = next_hit.is_some_and(|h| h - i <= *context)
                        || hits[i.saturating_sub(*context)..i].contains(&true);
                    if !kept {
                        continue;
                    }
                    let mut row = render(i, if hits[i] { ':' } else { '-' }, line);
                    if next_kept.is_some_and(|k| k > i + 1) {
                        row.push_str("\n--");
                    }
                    if !out.push(row) {
                        break;
                    }
                    next_kept = Some(i);
                }
                out.reverse();
                hits.iter().filter(|h| **h).count()
            }
        };
        let (lines, truncated) = out.finish();
        Page {
            lines,
            total_lines: total,
            matched,
            truncated,
            truncated_head: self.truncated_head,
        }
    }
}

fn render(i: usize, mark: char, line: &str) -> String {
    if line.len() <= LINE_CAP {
        return format!("{}{mark}{line}", i + 1);
    }
    let cut = line.floor_char_boundary(LINE_CAP);
    format!(
        "{}{mark}{}... [{} bytes cut]",
        i + 1,
        &line[..cut],
        line.len() - cut
    )
}

struct Budget {
    rows: Vec<String>,
    used: usize,
    max: usize,
    truncated: bool,
}

impl Budget {
    fn new(max: usize) -> Self {
        Self {
            rows: Vec::new(),
            used: 0,
            max,
            truncated: false,
        }
    }

    fn push(&mut self, row: String) -> bool {
        self.used += row.len() + 1;
        self.truncated = self.used > self.max;
        if !self.truncated {
            self.rows.push(row);
        }
        !self.truncated
    }

    fn reverse(&mut self) {
        self.rows.reverse();
    }

    fn finish(self) -> (String, bool) {
        let mut out = self.rows.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        (out, self.truncated)
    }
}

#[cfg(test)]
mod tests {
    use crate::logs::{Chunk, Log, LogName, MAX_READ, Query, read_at, read_from};

    fn log(text: &str) -> Log {
        Log::from_bytes(text.as_bytes().to_vec(), MAX_READ)
    }

    fn numbered(n: usize) -> Log {
        log(&(1..=n).map(|i| format!("line {i}\n")).collect::<String>())
    }

    #[test]
    fn log_names_are_build_or_numbered_runs() {
        let build = LogName::parse("build").unwrap();
        assert_eq!(build.file(), "build.log");
        let run = LogName::parse("run:7").unwrap();
        assert_eq!(run.file(), "run-7.log");
        assert_eq!(run.to_string(), "run:7");
        assert_eq!(run, LogName::Run(7));
        for bad in [
            "",
            "Build",
            "run:",
            "run:-1",
            "run:1/../x",
            "../build",
            "run-1",
        ] {
            assert!(LogName::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn tail_and_range_number_lines_from_one() {
        let log = numbered(10);
        let page = log.query(&Query::Tail { lines: 2 }, 1024);
        assert_eq!(page.lines, "9:line 9\n10:line 10\n");
        assert_eq!(
            (page.total_lines, page.matched, page.truncated),
            (10, 2, false)
        );
        let page = log.query(
            &Query::Range {
                from: 3,
                to: Some(4),
            },
            1024,
        );
        assert_eq!(page.lines, "3:line 3\n4:line 4\n");
        let page = log.query(
            &Query::Range {
                from: 0,
                to: Some(1),
            },
            1024,
        );
        assert_eq!(page.lines, "1:line 1\n");
        let page = log.query(&Query::Range { from: 9, to: None }, 1024);
        assert_eq!(page.lines, "9:line 9\n10:line 10\n");
        let page = log.query(
            &Query::Range {
                from: 20,
                to: Some(30),
            },
            1024,
        );
        assert_eq!((page.lines.as_str(), page.matched), ("", 0));
        assert_eq!(log.query(&Query::Tail { lines: 99 }, 1024).matched, 10);
    }

    #[test]
    fn grep_marks_matches_context_and_gaps() {
        let log = numbered(12);
        let page = log.query(&Query::grep("^line (2|4|10)$", 1).unwrap(), 1024);
        assert_eq!(
            page.lines,
            "1-line 1\n2:line 2\n3-line 3\n4:line 4\n5-line 5\n--\n9-line 9\n10:line 10\n11-line 11\n"
        );
        assert_eq!((page.total_lines, page.matched), (12, 3));
        let page = log.query(&Query::grep("line 1[12]", 0).unwrap(), 1024);
        assert_eq!(page.lines, "11:line 11\n12:line 12\n");
        let page = log.query(&Query::grep("nope", 3).unwrap(), 1024);
        assert_eq!((page.lines.as_str(), page.matched), ("", 0));
    }

    #[test]
    fn grep_rejects_bad_and_oversized_patterns() {
        assert!(Query::grep("(", 0).is_err());
        assert!(Query::grep(r"\w{1000}{1000}", 0).is_err());
        let Query::Grep { context, .. } = Query::grep("x", 1000).unwrap() else {
            panic!("not a grep");
        };
        assert_eq!(context, 20);
    }

    #[test]
    fn output_keeps_whole_lines_within_max_bytes() {
        let log = numbered(10);
        let page = log.query(&Query::Tail { lines: 10 }, 20);
        assert_eq!(
            (page.lines.as_str(), page.truncated),
            ("9:line 9\n10:line 10\n", true)
        );
        let page = log.query(&Query::Range { from: 1, to: None }, 20);
        assert_eq!(
            (page.lines.as_str(), page.truncated),
            ("1:line 1\n2:line 2\n", true)
        );
        assert!(page.lines.len() <= 20);
    }

    #[test]
    fn grep_overflow_keeps_the_newest_matches() {
        let log = numbered(12);
        let page = log.query(&Query::grep("^line (2|4|10|11)$", 1).unwrap(), 54);
        assert_eq!(
            (page.lines.as_str(), page.truncated, page.matched),
            (
                "5-line 5\n--\n9-line 9\n10:line 10\n11:line 11\n12-line 12\n",
                true,
                4
            )
        );
    }

    #[test]
    fn huge_logs_of_short_lines_render_only_what_fits() {
        let lines = 2 * 1024 * 1024;
        let log = log(&"x\n".repeat(lines));
        let started = std::time::Instant::now();
        let tail = log.query(&Query::Tail { lines: usize::MAX }, 20);
        assert_eq!(
            (tail.lines.as_str(), tail.matched, tail.truncated),
            ("2097151:x\n2097152:x\n", lines, true)
        );
        let range = log.query(&Query::Range { from: 1, to: None }, 8);
        assert_eq!(
            (range.lines.as_str(), range.truncated),
            ("1:x\n2:x\n", true)
        );
        let grep = log.query(&Query::grep("x", 20).unwrap(), 10);
        assert_eq!(
            (grep.lines.as_str(), grep.matched, grep.truncated),
            ("2097152:x\n", lines, true)
        );
        assert_eq!(grep.total_lines, lines);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn long_lines_are_clipped_on_a_char_boundary() {
        let line = format!("{}é{}", "a".repeat(1023), "b".repeat(500));
        let page = log(&line).query(&Query::Tail { lines: 1 }, 64 * 1024);
        assert_eq!(
            page.lines,
            format!("1:{}... [502 bytes cut]\n", "a".repeat(1023))
        );
    }

    #[test]
    fn reads_past_the_window_drop_the_partial_first_line() {
        let window = usize::try_from(MAX_READ).unwrap();
        let mut bytes = b"partial\nwhole\n".to_vec();
        bytes.resize(window + 1, b'x');
        let log = Log::from_bytes(bytes, MAX_READ);
        let page = log.query(
            &Query::Range {
                from: 1,
                to: Some(1),
            },
            64 * 1024,
        );
        assert!(page.truncated_head);
        assert_eq!(page.lines, "1:whole\n");
        assert_eq!(page.total_lines, 2);

        let page =
            Log::from_bytes(b"ok \xff\n".to_vec(), MAX_READ).query(&Query::Tail { lines: 1 }, 1024);
        assert!(!page.truncated_head);
        assert_eq!(page.lines, "1:ok \u{fffd}\n");
    }

    #[test]
    fn container_logs_keep_the_newest_window() {
        let page = |log: Log| log.query(&Query::Range { from: 1, to: None }, 1024);
        let short = page(Log::last(b"a\nb\n".to_vec(), 16));
        assert!(!short.truncated_head);
        assert_eq!(short.lines, "1:a\n2:b\n");
        let long = page(Log::last(b"first\nsecond\nthird\n".to_vec(), 9));
        assert!(long.truncated_head);
        assert_eq!(long.lines, "1:third\n");
        let exact = page(Log::last(b"0123456789".to_vec(), 9));
        assert!(exact.truncated_head);
        assert_eq!(exact.lines, "");
        assert_eq!(page(Log::last(Vec::new(), 9)).total_lines, 0);
    }

    #[test]
    fn byte_chunks_end_on_a_character_boundary() {
        let text = "aé€😀b".as_bytes();
        let pages: Vec<(String, u64, bool)> = [(0, 2), (1, 2), (1, 3), (3, 4), (6, 4), (10, 4)]
            .iter()
            .map(|&(at, max)| {
                let c = Chunk::new(at, &text[usize::try_from(at).unwrap()..], max);
                (c.text, c.next_offset, c.eof)
            })
            .collect();
        assert_eq!(
            pages,
            [
                ("a".to_string(), 1, false),
                ("é".to_string(), 3, false),
                ("é".to_string(), 3, false),
                ("€".to_string(), 6, false),
                ("😀".to_string(), 10, false),
                ("b".to_string(), 11, true),
            ]
        );
        let cut = Chunk::new(0, &"€".as_bytes()[..2], 1024);
        assert_eq!(
            (cut.text.as_str(), cut.next_offset, cut.eof),
            ("\u{fffd}", 2, true)
        );
        let ends_cut = Chunk::new(0, &"a€".as_bytes()[..3], 1024);
        assert_eq!(
            (ends_cut.text.as_str(), ends_cut.next_offset, ends_cut.eof),
            ("a\u{fffd}", 3, true)
        );
        for bad in [0xC0, 0xF5, 0xF7] {
            let c = Chunk::new(0, &[b'a', b'b', bad, b'c', b'd'], 3);
            assert_eq!(
                (c.text.as_str(), c.next_offset, c.eof),
                ("ab\u{fffd}", 3, false),
                "{bad:#x}"
            );
        }
    }

    #[tokio::test]
    async fn a_streamed_log_drops_its_skipped_prefix_across_reads() {
        let whole: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        for (offset, len) in [
            (0, 10),
            (16_383, 2),
            (16_384, 40_000),
            (99_990, 50),
            (200_000, 5),
        ] {
            let got = read_from(futures_util::io::Cursor::new(&whole), offset, len)
                .await
                .unwrap();
            let start = usize::try_from(offset).unwrap().min(whole.len());
            let end = (start + usize::try_from(len).unwrap()).min(whole.len());
            assert_eq!(got, whole[start..end], "{offset}+{len}");
        }
        let endless =
            futures_util::io::AsyncReadExt::take(futures_util::io::repeat(b'x'), u64::MAX);
        let far = read_from(endless, 1 << 30, 4).await.unwrap();
        assert_eq!(far, b"xxxx");
    }

    #[tokio::test]
    async fn paging_a_kept_log_by_offset_returns_all_of_it_verbatim() {
        let mut whole = "first line\n".to_string();
        whole.push_str(&format!("{}é\n", "long".repeat(50_000)));
        while u64::try_from(whole.len()).unwrap() <= MAX_READ + 4096 {
            whole.push_str("€ filler line\n");
        }
        whole.push_str("last line, no newline");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("build.log");
        std::fs::write(&file, &whole).unwrap();
        for max in [1024, 65_536] {
            let (mut got, mut offset, mut calls) = (String::new(), 0, 0);
            loop {
                let read = read_at(&file, offset, u64::try_from(max).unwrap() + 1)
                    .await
                    .unwrap();
                let chunk = Chunk::new(offset, &read, max);
                assert!(chunk.text.len() <= max);
                assert_eq!(chunk.offset, offset);
                got.push_str(&chunk.text);
                offset = chunk.next_offset;
                calls += 1;
                if chunk.eof {
                    break;
                }
            }
            assert_eq!(got, whole);
            assert_eq!(offset, u64::try_from(whole.len()).unwrap());
            assert!(calls > whole.len() / max);
        }
        let past = read_at(&file, u64::try_from(whole.len()).unwrap() + 9, 1025)
            .await
            .unwrap();
        let chunk = Chunk::new(u64::try_from(whole.len()).unwrap() + 9, &past, 1024);
        assert_eq!((chunk.text.as_str(), chunk.eof), ("", true));
    }

    #[test]
    fn a_failed_buildkit_build_points_at_its_erroring_vertex() {
        let log = log("#5 [base 1/2] FROM busybox\n\
             #7 [base 2/2] RUN make\n\
             #5 DONE 0.1s\n\
             #7 0.20 cc -c a.c\n\
             #7 0.31 a.c:3: error: expected ';'\n\
             #7 ERROR: process \"/bin/sh -c make\" did not complete successfully: exit code: 2\n\
             ------\n\
              > [base 2/2] RUN make:\n\
             Dockerfile:2\n\
             error: failed to solve\n");
        let step = log.failed_step().unwrap();
        assert_eq!(
            log.query(&step, 1024).lines,
            "2:#7 [base 2/2] RUN make\n\
             --\n\
             4:#7 0.20 cc -c a.c\n\
             5:#7 0.31 a.c:3: error: expected ';'\n\
             6:#7 ERROR: process \"/bin/sh -c make\" did not complete successfully: exit code: 2\n"
        );
    }

    #[test]
    fn a_failed_buildah_build_points_at_its_last_step() {
        let log = log("$ buildah bud\n\
             STEP 1/2: FROM busybox\n\
             STEP 2/2: RUN make\n\
             a.c:3: error: expected ';'\n\
             Error: building at STEP \"RUN make\": exit status 2\n");
        let step = log.failed_step().unwrap();
        assert_eq!(
            log.query(&step, 1024).lines,
            "3:STEP 2/2: RUN make\n\
             4:a.c:3: error: expected ';'\n\
             5:Error: building at STEP \"RUN make\": exit status 2\n"
        );
        assert!(self::log("$ setup\nfailed\n").failed_step().is_none());
    }
}
