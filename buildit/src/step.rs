//! A build's step runner, the main process of its build pod (`jobs::build_job`). It keeps the
//! build's state in files next to its log:
//!
//! ```text
//! <log>            stage output, each stage headed by `$ argv`
//! <log>.stage      pid of the running stage's `timeout`
//! <log>.exit       `<code>[ timeout]`, hard-linked into place, first writer wins
//! ```
//!
//! A build also stamps each line of its log that names a step ([`BUILDAH_STAMPS`],
//! [`BUILDKIT_STAMPS`]), the first time it appears, and its end, into a steps file:
//! `<unix ns> <line>`, then `<unix ns> END <exit record>` once the runner has exited.
//!
//! A build with cluster caches restores their snapshots before the build stage and, when that
//! succeeds and the build may write to the shared cache, saves them after it ([`RESTORE`],
//! [`SAVE`]).
#![allow(clippy::disallowed_macros)]

use std::time::Duration;

use serde::{Deserialize, Serialize};

pub const FETCH_LIMIT: u64 = 512 * 1024 * 1024;
/// Where the runner writes its exit record and log path when the build pod passes no other file.
pub const TERMINATION_LOG: &str = "/tmp/buildit-runner.term";

/// The log lines a `buildah bud` build stamps: its steps, its commits and the cache stages.
pub const BUILDAH_STAMPS: &str = "^(STEP |COMMIT |CACHE )";
/// The log lines a `buildctl build` build stamps: each vertex `buildctl` names as a step of a
/// stage or as `CACHED`, the layer cache's imports and export, the image's export, and the cache
/// stages.
pub const BUILDKIT_STAMPS: &str = r"^(#[0-9]+ (\[|CACHED$|exporting to image|importing cache manifest from |inferred cache manifest type|exporting cache to )|CACHE )";

/// Arguments: the log, the build's timeout, the termination file, the regex of the log lines to
/// stamp, the steps file, the snapshot plan, the shared cache's URL, the save header file,
/// [`RESTORE`], [`SAVE`], then the build stage's argv.
pub(crate) const RUNNER: &str = r#"log=$1; shift; t=
stage() {
  lim=$1; shift
  printf '$ %s\n' "$*" >> "$log"
  s=$(date +%s)
  timeout "$lim" "$@" >> "$log" 2>&1 < /dev/null
  rc=$?; t=
  [ "$rc" -ne 0 ] && [ $(($(date +%s) - s)) -ge "$lim" ] && t=" timeout"
  return "$rc"
}
secs=$1; term=$2; stamps=$3; steps=$4; plan=$5; url=$6; auth=$7; restore=$8; save=$9; shift 9
sleep 2147483647 & hold=$!
{
  tail -n +1 -f -s 0.1 --pid=$hold "$log" 2> /dev/null \
    | grep --line-buffered -E "$stamps" \
    | while IFS= read -r l; do
        grep -qxF -e "$l" "$log.stamped" 2> /dev/null && continue
        printf '%s\n' "$l" >> "$log.stamped"
        printf '%s %s\n' "$(date +%s%N)" "$l"
      done
  n=50; while [ ! -s "$log.exit" ] && [ "$n" -gt 0 ]; do sleep 0.1; n=$((n - 1)); done
  printf '%s END %s\n' "$(date +%s%N)" "$(head -n 1 "$log.exit" 2> /dev/null)"
} >> "$steps" &
stamper=$!
if [ -n "$plan" ]; then
  printf '%s\n' "$restore" > "$log.restore"
  stage 900 sh "$log.restore" "$plan" "$url"
fi
stage "$secs" "$@"; c=$?; bt=$t
if [ "$c" -eq 0 ] && [ -n "$plan" ] && [ -s "$auth" ]; then
  printf '%s\n' "$save" > "$log.save"
  stage 900 sh "$log.save" "$plan" "$url" "$auth"
fi
t=$bt
kill "$hold" 2> /dev/null; wait "$hold" 2> /dev/null
printf '%s%s\n' "$c" "$t" > "$log.exit"
wait "$stamper" 2> /dev/null
[ -n "$term" ] && { cat "$log.exit"; printf '%s\n' "$log"; } > "$term" 2>/dev/null
exit 0"#;

/// Restores each cluster cache in a build's snapshot plan, `<name> <key> <dir> <use> <restore>`
/// per line: a directory this pod holds is kept when `<dir>.key` names its key or `<restore>` is
/// `newest`, else it is emptied and gets the snapshot under its key, or with `newest` the newest
/// one under its name. `<dir>.key` then names the snapshot it holds. Arguments: the plan and the
/// shared cache's URL.
pub(crate) const RESTORE: &str = r#"plan=$1; url=$2
while read -r name key dir use restore; do
  echo "CACHE restore $name"
  if [ -n "$(ls -A "$dir" 2> /dev/null)" ]; then
    if [ "$restore" = newest ] || [ "$(cat "$dir.key" 2> /dev/null)" = "$key" ]; then
      echo "cache $name: kept in this pod"
      continue
    fi
    echo "cache $name: emptied, this pod's copy is not $key"
    rm -rf "$dir" && mkdir -p "$dir"
  fi
  newest=
  [ "$restore" = newest ] && newest=$(curl -fsS --max-time 30 "$url/dirs/$name/newest" 2> /dev/null)
  got=
  for k in "$key" "$newest"; do
    case $k in "" | *[!0-9a-f]*) continue ;; esac
    rm -rf "$dir.part" "$dir.snap"
    if curl -fsS -o "$dir.snap" "$url/dirs/$name/$k" 2> /dev/null && mkdir -p "$dir.part" \
      && tar --zstd -xf "$dir.snap" -C "$dir.part"; then
      rm -rf "$dir" && mv "$dir.part" "$dir" && got=$k
    fi
    rm -rf "$dir.part" "$dir.snap"
    [ -n "$got" ] && break
  done
  printf '%s\n' "${got:-$key}" > "$dir.key"
  case $got in
    "") echo "cache $name: no snapshot" ;;
    "$key") echo "cache $name: restored $key" ;;
    *) echo "cache $name: restored the newest snapshot, $got" ;;
  esac
done < "$plan""#;

/// Saves each cluster cache in a build's snapshot plan marked `save` under its key, unless the
/// key has a snapshot already or the cache is empty, and points its name's newest at it.
/// Arguments: the plan, the shared cache's URL, and a file holding the `Authorization` header.
pub(crate) const SAVE: &str = r#"plan=$1; url=$2; auth=$3
while read -r name key dir use restore; do
  [ "$use" = save ] || continue
  echo "CACHE save $name"
  if curl -fsS -o /dev/null -I "$url/dirs/$name/$key" 2> /dev/null; then
    echo "cache $name: $key is saved already"
    continue
  fi
  if [ -z "$(ls -A "$dir" 2> /dev/null)" ]; then
    echo "cache $name: empty, not saved"
    continue
  fi
  rm -f "$dir.snap"
  if tar --zstd -cf "$dir.snap" -C "$dir" . \
    && curl -fsS -o /dev/null -H @"$auth" -T "$dir.snap" "$url/dirs/$name/$key" \
    && printf '%s' "$key" | curl -fsS -o /dev/null -H @"$auth" -T - "$url/dirs/$name/newest"; then
    echo "cache $name: saved $key, $(($(wc -c < "$dir.snap") / 1048576)) MiB"
  else
    echo "cache $name: not saved"
  fi
  rm -f "$dir.snap"
done < "$plan""#;

/// How much of a BuildKit build came from its layer cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerCacheUse {
    /// Whether a cache was there to read
    pub imported: bool,
    /// The Dockerfile steps the build reached, its FROMs aside
    pub steps: usize,
    /// The steps taken from the cache instead of run
    pub cached: usize,
}

/// The snapshotter a BuildKit build's pod recorded at the head of its steps file.
pub fn snapshotter(steps: &str) -> Option<String> {
    steps
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(_, text)| text.strip_prefix("SNAPSHOTTER "))
        .map(str::to_string)
}

/// What a build's steps file says of its layer cache; None for a build that read none.
pub fn layer_cache_use(steps: &str) -> Option<LayerCacheUse> {
    use std::collections::BTreeSet;
    let (mut asked, mut found) = (BTreeSet::new(), BTreeSet::new());
    let (mut reached, mut cached) = (BTreeSet::new(), BTreeSet::new());
    for line in steps.lines() {
        let vertex = line
            .split_once(' ')
            .and_then(|(_, text)| text.strip_prefix('#'))
            .and_then(|text| text.split_once(' '));
        let Some((vertex, what)) = vertex else {
            continue;
        };
        if what.starts_with("importing cache manifest from ") {
            asked.insert(vertex);
        } else if what.starts_with("inferred cache manifest type") {
            found.insert(vertex);
        } else if what == "CACHED" {
            cached.insert(vertex);
        } else if is_dockerfile_step(what) {
            reached.insert(vertex);
        }
    }
    (!asked.is_empty()).then(|| LayerCacheUse {
        imported: asked.intersection(&found).next().is_some(),
        steps: reached.len(),
        cached: reached.intersection(&cached).count(),
    })
}

fn is_dockerfile_step(vertex: &str) -> bool {
    let Some((stage, instruction)) = vertex.strip_prefix('[').and_then(|v| v.split_once("] "))
    else {
        return false;
    };
    let numbered = stage
        .rsplit(' ')
        .next()
        .and_then(|position| position.split_once('/'))
        .is_some_and(|(i, n)| i.parse::<u32>().is_ok() && n.parse::<u32>().is_ok());
    numbered && !instruction.starts_with("FROM ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Running,
    Exited { code: i32, timed_out: bool },
    Cancelled,
    // the runner died without an exit record
    Lost,
    // the pod hit its deadline without an exit record
    Expired,
}

impl State {
    /// `<exit code>[ timeout]`, as the runner and a run write it, or `cancelled`, `expired` or
    /// `lost`, as `buildit mcp` records a step that ended without writing one.
    pub fn record(raw: &str) -> Option<Self> {
        let (code, timed_out) = match raw.split_whitespace().collect::<Vec<_>>()[..] {
            ["cancelled"] => return Some(Self::Cancelled),
            ["expired"] => return Some(Self::Expired),
            ["lost"] => return Some(Self::Lost),
            [code] => (code, false),
            [code, "timeout"] => (code, true),
            _ => return None,
        };
        Some(Self::Exited {
            code: code.parse().ok()?,
            timed_out,
        })
    }

    /// The exit record [`State::record`] reads back; None while the step runs.
    pub fn to_record(self) -> Option<String> {
        Some(match self {
            Self::Running => return None,
            Self::Exited { code, timed_out } => {
                format!("{code}{}", if timed_out { " timeout" } else { "" })
            }
            Self::Cancelled => "cancelled".to_string(),
            Self::Expired => "expired".to_string(),
            Self::Lost => "lost".to_string(),
        })
    }

    pub fn status(self) -> Status {
        match self {
            Self::Running => Status::Running,
            Self::Exited { code: 0, .. } => Status::Succeeded,
            Self::Cancelled => Status::Cancelled,
            Self::Exited { .. } | Self::Lost | Self::Expired => Status::Failed,
        }
    }

    pub fn exit(self) -> Option<i32> {
        match self {
            Self::Exited { code, .. } => Some(code),
            Self::Running | Self::Cancelled | Self::Lost | Self::Expired => None,
        }
    }

    pub fn timed_out(self) -> bool {
        match self {
            Self::Exited { timed_out, .. } => timed_out,
            Self::Expired => true,
            Self::Running | Self::Cancelled | Self::Lost => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    Nothing,
    Ready,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Published {
    Fetched(Vec<String>),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub created: String,
    pub updated: String,
    pub state: State,
    pub fetch: Fetch,
    pub published: Option<Published>,
}

impl Snapshot {
    /// A step that has just started.
    pub fn running(at: &str) -> Self {
        Self {
            created: at.to_string(),
            updated: at.to_string(),
            state: State::Running,
            fetch: Fetch::Nothing,
            published: None,
        }
    }
}

/// Where a build's cluster cache snapshots are handled: the plan [`RESTORE`] and [`SAVE`] read,
/// the shared cache's URL, and the file holding the header a save sends, which exists only when
/// the build may save.
pub struct SnapshotFiles {
    pub plan: String,
    pub url: String,
    pub auth: String,
}

/// `steps` is the file the build stamps the log lines matching `stamps` into.
pub fn build_args(
    limit: Duration,
    stamps: &str,
    steps: &str,
    snapshots: Option<&SnapshotFiles>,
    cmd: &[String],
) -> Vec<String> {
    let (plan, url, auth) = match snapshots {
        Some(s) => (s.plan.as_str(), s.url.as_str(), s.auth.as_str()),
        None => ("", "", ""),
    };
    let mut args = vec![
        limit.as_secs().to_string(),
        TERMINATION_LOG.to_string(),
        stamps.to_string(),
        steps.to_string(),
        plan.to_string(),
        url.to_string(),
        auth.to_string(),
        RESTORE.to_string(),
        SAVE.to_string(),
    ];
    args.extend_from_slice(cmd);
    args
}

#[cfg(test)]
mod tests {
    use crate::step::{Published, State, Status};

    #[test]
    fn exit_records_read_as_states() {
        let exited = |code, timed_out| State::Exited { code, timed_out };
        let cases = [
            ("0", exited(0, false), Status::Succeeded, Some(0), false),
            ("1", exited(1, false), Status::Failed, Some(1), false),
            ("124", exited(124, false), Status::Failed, Some(124), false),
            (
                "124 timeout",
                exited(124, true),
                Status::Failed,
                Some(124),
                true,
            ),
            (
                "137 timeout",
                exited(137, true),
                Status::Failed,
                Some(137),
                true,
            ),
            (
                "cancelled",
                State::Cancelled,
                Status::Cancelled,
                None,
                false,
            ),
        ];
        for (raw, state, status, exit, timed_out) in cases {
            let parsed = State::record(raw).unwrap();
            assert_eq!(parsed, state, "{raw:?}");
            assert_eq!(parsed.status(), status, "{raw:?}");
            assert_eq!(parsed.exit(), exit, "{raw:?}");
            assert_eq!(parsed.timed_out(), timed_out, "{raw:?}");
        }
        for bad in [
            "",
            "x",
            "1 2",
            "1 timeout x",
            "timeout",
            "cancelled timeout",
        ] {
            assert_eq!(State::record(bad), None, "{bad:?}");
        }
        for state in [
            exited(0, false),
            exited(124, true),
            State::Cancelled,
            State::Expired,
            State::Lost,
        ] {
            assert_eq!(
                State::record(&state.to_record().unwrap()),
                Some(state),
                "{state:?}"
            );
        }
        assert_eq!(State::Running.to_record(), None);
        assert_eq!(State::Running.status(), Status::Running);
        assert_eq!(State::Lost.status(), Status::Failed);
        assert_eq!(State::Expired.status(), Status::Failed);
        assert_eq!(State::Expired.exit(), None);
        assert!(State::Expired.timed_out());
        assert_eq!(
            serde_json::to_value([
                Status::Running,
                Status::Succeeded,
                Status::Failed,
                Status::Cancelled
            ])
            .unwrap(),
            serde_json::json!(["running", "succeeded", "failed", "cancelled"])
        );
    }

    #[test]
    fn published_records_round_trip() {
        for p in [
            Published::Fetched(vec!["a".to_string(), "b/c".to_string()]),
            Published::Fetched(Vec::new()),
            Published::Error("multi\nline".to_string()),
        ] {
            let line = serde_json::to_string(&p).unwrap();
            assert!(!line.contains('\n'), "{line}");
            assert_eq!(serde_json::from_str::<Published>(&line).unwrap(), p);
        }
    }

    #[test]
    fn a_steps_file_says_how_much_of_a_build_came_from_the_layer_cache() {
        use crate::step::{LayerCacheUse, layer_cache_use};
        let stamped = |lines: &[&str]| -> String {
            lines
                .iter()
                .enumerate()
                .map(|(at, line)| format!("17000000000000000{at:02} {line}\n"))
                .collect()
        };
        let hit = stamped(&[
            "#1 [internal] load build definition from Dockerfile",
            "#3 [auth] library/alpine:pull token for registry-1.docker.io",
            "#4 importing cache manifest from r:5000/b:cache-00000000000000aa",
            "#5 importing cache manifest from r:5000/b:cache-sb-a-00000000000000aa",
            "#5 inferred cache manifest type: application/vnd.oci.image.manifest.v1+json done",
            "#6 [build 1/3] FROM docker.io/library/alpine:3.20@sha256:ab",
            "#7 [build 2/3] RUN make",
            "#7 CACHED",
            "#8 [build 3/3] COPY . .",
            "#9 [stage-1 2/2] COPY --from=build /out /out",
            "#6 CACHED",
            "#10 exporting to image",
            "#11 exporting cache to registry",
            "CACHE save deps",
            "END 0",
        ]);
        assert_eq!(
            layer_cache_use(&hit),
            Some(LayerCacheUse {
                imported: true,
                steps: 3,
                cached: 1
            }),
            "a FROM is no step, and one of two refs is enough"
        );
        let cold = stamped(&[
            "#4 importing cache manifest from r:5000/b:cache-00000000000000aa",
            "#5 [2/2] RUN make",
            "END 0",
        ]);
        assert_eq!(
            layer_cache_use(&cold),
            Some(LayerCacheUse {
                imported: false,
                steps: 1,
                cached: 0
            })
        );
        let without = stamped(&["#5 [2/2] RUN make", "#5 CACHED", "END 0"]);
        assert_eq!(layer_cache_use(&without), None);
        assert_eq!(
            layer_cache_use(&stamped(&["STEP 1/2: FROM base", "COMMIT img", "END 0"])),
            None
        );
        assert_eq!(layer_cache_use(""), None);
        assert_eq!(crate::step::snapshotter(&hit), None);
        let recorded = stamped(&["SNAPSHOTTER overlayfs", "#5 [2/2] RUN make", "END 0"]);
        assert_eq!(
            crate::step::snapshotter(&recorded).as_deref(),
            Some("overlayfs")
        );
    }

    /// A shared cache on disk, as `file://` URLs reach it, holding `snapshots` of cache `deps`,
    /// each `(key, file in it)`, with `newest` naming the last.
    fn shared_cache(root: &std::path::Path, snapshots: &[(&str, &str)]) -> String {
        let dirs = root.join("shared/dirs/deps");
        std::fs::create_dir_all(&dirs).unwrap();
        for (key, file) in snapshots {
            let src = root.join("src").join(key);
            std::fs::create_dir_all(&src).unwrap();
            std::fs::write(src.join(file), key).unwrap();
            let out = std::process::Command::new("tar")
                .args(["--zstd", "-cf"])
                .arg(dirs.join(key))
                .arg("-C")
                .arg(&src)
                .arg(".")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            std::fs::write(dirs.join("newest"), key).unwrap();
        }
        format!("file://{}", root.join("shared").display())
    }

    /// [`RESTORE`](crate::step::RESTORE) of cache `deps` at `dir`: what it logged and the files
    /// the cache then holds.
    fn restore(
        url: &str,
        dir: &std::path::Path,
        key: &str,
        restore: &str,
    ) -> (String, Vec<String>) {
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        let plan = dir.with_extension("plan");
        let line = format!("deps {key} {} restore {restore}\n", dir.display());
        std::fs::write(&plan, line).unwrap();
        let out = std::process::Command::new("sh")
            .args(["-c", crate::step::RESTORE, "sh"])
            .arg(&plan)
            .arg(url)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        (String::from_utf8(out.stdout).unwrap(), files)
    }

    #[test]
    fn a_keyed_cache_restores_only_the_snapshot_under_its_key_unless_it_takes_the_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let url = shared_cache(tmp.path(), &[("aa", "from-aa"), ("bb", "from-bb")]);
        let dir = |name: &str| tmp.path().join("pods").join(name).join("deps");

        let (log, files) = restore(&url, &dir("exact-miss"), "cc", "key");
        assert!(log.contains("cache deps: no snapshot"), "{log}");
        assert!(files.is_empty(), "{files:?}");

        let (log, files) = restore(&url, &dir("exact-hit"), "aa", "key");
        assert!(log.contains("cache deps: restored aa"), "{log}");
        assert_eq!(files, ["from-aa"]);

        let (log, files) = restore(&url, &dir("newest"), "cc", "newest");
        assert!(
            log.contains("cache deps: restored the newest snapshot, bb"),
            "{log}"
        );
        assert_eq!(files, ["from-bb"]);
    }

    #[test]
    fn a_pod_keeps_a_cache_only_while_it_holds_the_key_a_build_asks_for() {
        let tmp = tempfile::tempdir().unwrap();
        let url = shared_cache(tmp.path(), &[("aa", "from-aa"), ("bb", "from-bb")]);
        let dir = tmp.path().join("pod/deps");

        restore(&url, &dir, "aa", "key");
        std::fs::write(dir.join("built"), "").unwrap();
        let (log, files) = restore(&url, &dir, "aa", "key");
        assert!(log.contains("cache deps: kept in this pod"), "{log}");
        assert_eq!(files, ["built", "from-aa"]);

        let (log, files) = restore(&url, &dir, "bb", "key");
        assert!(
            log.contains("cache deps: emptied") && log.contains("cache deps: restored bb"),
            "{log}"
        );
        assert_eq!(files, ["from-bb"]);

        let (log, files) = restore(&url, &dir, "cc", "key");
        assert!(log.contains("cache deps: no snapshot"), "{log}");
        assert!(files.is_empty(), "{files:?}");
        std::fs::write(dir.join("built"), "").unwrap();
        let (log, files) = restore(&url, &dir, "cc", "key");
        assert!(log.contains("cache deps: kept in this pod"), "{log}");
        assert_eq!(files, ["built"]);

        let (log, files) = restore(&url, &dir, "dd", "newest");
        assert!(log.contains("cache deps: kept in this pod"), "{log}");
        assert_eq!(files, ["built"]);

        std::fs::remove_file(dir.with_extension("key")).unwrap();
        let (log, files) = restore(&url, &dir, "cc", "key");
        assert!(log.contains("cache deps: emptied"), "{log}");
        assert!(files.is_empty(), "{files:?}");
    }

    #[cfg(target_os = "linux")]
    fn read(p: &std::path::Path) -> String {
        std::fs::read_to_string(p).unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    fn ext(log: &std::path::Path, suffix: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!("{}.{suffix}", log.display()))
    }

    /// The runner as a build pod runs it, to its end.
    #[cfg(target_os = "linux")]
    fn build(log: &std::path::Path, secs: &str, stamps: &str, cmd: &[&str]) {
        build_with_caches(log, secs, stamps, ["", "", ""], cmd);
    }

    /// The runner as a build pod with cluster caches runs it: `snapshots` is the plan, the
    /// shared cache's URL and the save header file.
    #[cfg(target_os = "linux")]
    fn build_with_caches(
        log: &std::path::Path,
        secs: &str,
        stamps: &str,
        snapshots: [&str; 3],
        cmd: &[&str],
    ) {
        use std::path::Path;
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let (term, steps) = (ext(log, "term"), ext(log, "steps"));
        let mut args = vec![log, Path::new(secs), &term, Path::new(stamps), &steps];
        args.extend(snapshots.map(Path::new));
        args.extend([crate::step::RESTORE, crate::step::SAVE].map(Path::new));
        args.extend(cmd.iter().map(Path::new));
        let out = std::process::Command::new("sh")
            .args(["-c", crate::step::RUNNER, "sh"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn builds_record_exits_and_timeouts() {
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, secs: &str, cmd: &[&str]| {
            let log = dir.path().join(name).join("build.log");
            build(&log, secs, crate::step::BUILDAH_STAMPS, cmd);
            let record = format!("{}{}\n", read(&ext(&log, "exit")), log.display());
            assert_eq!(read(&ext(&log, "term")), record, "{name}");
            (
                State::record(read(&ext(&log, "exit")).trim()).unwrap(),
                read(&log),
            )
        };

        let (state, log) = run("ok", "30", &["sh", "-c", "echo hi; exit 3"]);
        assert_eq!(
            state,
            State::Exited {
                code: 3,
                timed_out: false
            }
        );
        assert_eq!(log, "$ sh -c echo hi; exit 3\nhi\n");
        let (state, _) = run("own-124", "30", &["sh", "-c", "exit 124"]);
        assert_eq!(
            state,
            State::Exited {
                code: 124,
                timed_out: false
            }
        );
        let (state, _) = run("slow", "1", &["sleep", "30"]);
        assert_eq!(
            state,
            State::Exited {
                code: 124,
                timed_out: true
            }
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_build_with_caches_keeps_its_own_timeout_and_exit() {
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, secs: &str, cmd: &str| {
            let log = dir.path().join(name).join("build.log");
            let (plan, auth) = (dir.path().join(name).join("plan"), dir.path().join("auth"));
            std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
            std::fs::write(&plan, "").unwrap();
            std::fs::write(&auth, "Authorization: Bearer t\n").unwrap();
            let cmd = cmd.replace("$plan", plan.to_str().unwrap());
            build_with_caches(
                &log,
                secs,
                crate::step::BUILDAH_STAMPS,
                [
                    plan.to_str().unwrap(),
                    "http://127.0.0.1:9",
                    auth.to_str().unwrap(),
                ],
                &["sh", "-c", &cmd],
            );
            (
                State::record(read(&ext(&log, "exit")).trim()).unwrap(),
                read(&log),
            )
        };

        let (state, log) = run("slow", "1", "sleep 5");
        assert_eq!(
            state,
            State::Exited {
                code: 124,
                timed_out: true
            },
            "{log}"
        );
        assert!(!log.contains(".save "), "{log}");

        let (state, log) = run("failed-save", "30", "rm $plan");
        assert_eq!(
            state,
            State::Exited {
                code: 0,
                timed_out: false
            },
            "{log}"
        );
        assert!(log.contains(".save "), "{log}");
    }

    /// The steps file of a build, once it holds `lines` lines.
    #[cfg(target_os = "linux")]
    fn stamped(log: &std::path::Path, lines: usize) -> Vec<(u128, String)> {
        let steps = ext(log, "steps");
        for _ in 0..50 {
            if read(&steps).lines().count() == lines {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        read(&steps)
            .lines()
            .map(|line| {
                let (at, text) = line.split_once(' ').unwrap();
                (at.parse().unwrap(), text.to_string())
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_buildkit_build_stamps_each_vertex_once_and_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs/build.log");
        let script = "echo '#1 [internal] load build definition from Dockerfile'; \
                      echo '#1 DONE 0.0s'; \
                      echo '#5 [build 2/3] RUN make'; echo '#5 0.100 cc a.c'; \
                      echo '#6 [stage-1 2/2] COPY --from=build /out /out'; \
                      echo '#5 [build 2/3] RUN make'; echo '#5 1.200 cc b.c'; echo '#5 DONE 1.3s'; \
                      echo '#2 importing cache manifest from r:5000/b:cache-aa'; \
                      echo '#2 inferred cache manifest type: application/vnd.oci.image.manifest.v1+json done'; \
                      echo '#2 DONE 0.0s'; echo '#6 CACHED'; echo '#3 ERROR: not found'; \
                      echo 'CACHE save deps'; echo '#7 exporting to image'; \
                      echo '#7 pushing layers 0.1s done'; echo '#8 exporting cache to registry'; \
                      echo '#8 writing layer sha256:ab done'";
        build(
            &log,
            "30",
            crate::step::BUILDKIT_STAMPS,
            &["sh", "-c", script],
        );
        let texts: Vec<String> = stamped(&log, 11).into_iter().map(|(_, t)| t).collect();
        assert_eq!(
            texts,
            [
                "#1 [internal] load build definition from Dockerfile",
                "#5 [build 2/3] RUN make",
                "#6 [stage-1 2/2] COPY --from=build /out /out",
                "#2 importing cache manifest from r:5000/b:cache-aa",
                "#2 inferred cache manifest type: application/vnd.oci.image.manifest.v1+json done",
                "#6 CACHED",
                "CACHE save deps",
                "#7 exporting to image",
                "#8 exporting cache to registry",
                "END 0",
            ]
        );
        assert_eq!(
            crate::step::layer_cache_use(&read(&ext(&log, "steps"))),
            Some(crate::step::LayerCacheUse {
                imported: true,
                steps: 2,
                cached: 1
            })
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_build_stamps_its_steps_and_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("logs/build.log");
        let script = "echo 'STEP 1/2: FROM base'; echo noise; sleep 1; \
                      echo 'STEP 2/2: RUN make'; echo 'COMMIT img'; exit 4";
        build(
            &log,
            "30",
            crate::step::BUILDAH_STAMPS,
            &["sh", "-c", script],
        );
        let stamped = stamped(&log, 4);
        let texts: Vec<&str> = stamped.iter().map(|(_, t)| t.as_str()).collect();
        assert!(texts.contains(&"STEP 1/2: FROM base"), "{texts:?}");
        assert!(texts.contains(&"STEP 2/2: RUN make"), "{texts:?}");
        assert!(texts.contains(&"COMMIT img"), "{texts:?}");
        assert!(texts.contains(&"END 4"), "{texts:?}");
        let at = |text: &str| stamped.iter().find(|(_, t)| t == text).unwrap().0;
        assert!(
            at("STEP 2/2: RUN make") - at("STEP 1/2: FROM base") >= 900_000_000,
            "{stamped:?}"
        );
        assert!(at("END 4") >= at("COMMIT img"), "{stamped:?}");
    }
}
