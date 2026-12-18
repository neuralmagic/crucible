use crate::deploy::render::kube::{
    InteractiveMux, PlaybookLaunch, RenderError, Renderer, harness_flag, model_flag, sh_quote,
};
use crate::openshell::gateway::ComputeDriver;
use anyhow::Result;

/// The in-pod control bridge port (`--control-port`).
const CONTROL_PORT: u16 = 7777;

/// How many times a playbook pod starts its run before leaving it unfinished: the first start
/// and three resumes.
pub(in crate::deploy::render::kube) const MAX_PLAYBOOK_STARTS: u32 = 4;

impl Renderer<'_> {
    /// A non-empty session log means an earlier start of this run already produced rows, so this
    /// start is a continuation, not a fresh run.
    /// How a playbook pod picks up where it left off: `--resume` once a session exists, and for
    /// a rerun, `--rerun-of` the parent's evidence on the controller until then. Returns a line
    /// that sets the shell's arguments, and the flags to append to `crucible plan run`.
    fn playbook_resume(&self, pb: &PlaybookLaunch) -> Result<(String, String), RenderError> {
        let Some(rerun) = &pb.rerun else {
            return Ok((String::new(), self.resume_flag().to_string()));
        };
        if self.profile.cluster.ingest_url.is_none() {
            return Err(RenderError::RerunNeedsControllerUrl);
        }
        let parent = crucible_contract::artifact::path_segment(&rerun.parent);
        let from: String = rerun
            .from
            .iter()
            .map(|task| format!(" --from {}", sh_quote(task)))
            .collect();
        let rerun_args = format!(
            r#"--rerun-of "${{{url}}}/api/evidence/runs/{parent}"{from}"#,
            url = crucible_contract::ENV_CONTROLLER_URL,
        );
        Ok(if self.resumable() {
            (
                format!(
                    "\n  if [ -s \"$D/state/session.jsonl\" ]; then set -- --resume; else set -- {rerun_args}; fi"
                ),
                r#" "$@""#.to_string(),
            )
        } else {
            (String::new(), format!(" {rerun_args}"))
        })
    }

    /// Echo each `state/session.jsonl` line into the pod log as it lands, numbered by its line
    /// in the file, so a viewer on a spoke follows the session live. A start that does not resume
    /// begins the file afresh first, so the numbering never runs over a truncation. Returns the
    /// lines that start the echo and the lines that stop it once the engine has exited.
    ///
    /// ```text
    /// read fd 3 ──> line? ──yes──> number it, print it
    ///                 └──no (EOF)──> engine exited? ──yes──> done
    ///                                     └──no──> sleep 0.2s, read again
    /// ```
    fn session_echo(&self) -> (String, String) {
        let clear = if self.resumable() {
            ""
        } else {
            "\n  rm -f \"$D/state/session.jsonl\""
        };
        let marker = crucible_contract::RUN_SESSION_ECHO_MARKER;
        let max = crucible_contract::RUN_SESSION_ECHO_MAX;
        let start = format!(
            r#"{clear}
  touch "$D/state/session.jsonl"
  echo_done="${{TMPDIR:-/tmp}}/crucible-session-echo.$$"; rm -f "$echo_done"
  {{ exec 3< "$D/state/session.jsonl"; i=0; part=
    echo_line() {{ i=$((i+1)); [ ${{#1}} -le {max} ] && printf '%s%s %s\n' '{marker}' "$i" "$1"; }}
    while :; do
      if IFS= read -r l <&3; then echo_line "$part$l"; part=
      else part="$part$l"; [ -e "$echo_done" ] && break; sleep 0.2; fi
    done
    [ -n "$part" ] && echo_line "$part"; }} &
  echo_loop=$!"#
        );
        let stop = r#"
  touch "$echo_done"; wait "$echo_loop"; rm -f "$echo_done""#
            .to_string();
        (start, stop)
    }

    fn resume_flag(&self) -> &'static str {
        if self.resumable() {
            r#" $([ -s "$D/state/session.jsonl" ] && echo --resume)"#
        } else {
            ""
        }
    }

    /// The container args: the openshell-loop wrapper. Captures the pristine per-component base sha
    /// (the upstream sha the candidate diff is relative to), then runs crucible. Registry auth is not
    /// the wrapper's business: `REGISTRY_AUTH_FILE` (see [`Self::env`]) points podman at the mounted
    /// authfile, which the gateway's `podman system service` inherits.
    ///
    /// Session delivery is two-tier: when `CRUCIBLE_CONTROLLER_URL` is set, crucible uploads
    /// `state/session.jsonl` as the run's evidence itself, so the wrapper stops dumping the (up to
    /// 128 MiB) session into the pod logs. When it is absent the wrapper falls back to the
    /// `SESSION (rc=…)` delimiter contract, the controller scrapes everything after the shared
    /// [`crucible_contract::RUN_SESSION_DELIMITER`] line as the run's session log.
    pub(in crate::deploy::render::kube) fn wrapper_script(&self) -> Result<String> {
        let domain_dir = self.domain_dir();
        let manifest_file = self.manifest_file;
        let session_delimiter = crucible_contract::RUN_SESSION_DELIMITER;
        let session_undelivered = crucible_contract::RUN_SESSION_UNDELIVERED;
        if let Some(pb) = &self.opts.playbook {
            let max_cost = pb.max_cost;
            let max_time = pb.max_time;
            let param_flags: String = pb
                .params
                .iter()
                .map(|(name, value)| format!(" --param {}", sh_quote(&format!("{name}={value}"))))
                .collect();
            let driver_flag = match self.driver {
                ComputeDriver::Kubernetes => " --compute-driver=kubernetes",
                ComputeDriver::Podman => "",
            };
            let harness_flag = harness_flag(self.opts.harness, '=');
            let model_flag = model_flag(self.opts.model.as_ref(), '=');
            let variant_flag = pb
                .variant
                .as_ref()
                .map(|v| format!(" --variant {v}"))
                .unwrap_or_default();
            let (rerun_setup, resume_flag) = self.playbook_resume(pb)?;
            let interactive_flag = pb
                .interactive_mux
                .or_else(|| {
                    self.input
                        .interactive_playbook
                        .then_some(InteractiveMux::Tmux)
                })
                .map(|mux| match mux {
                    InteractiveMux::Tmux => " --interactive --mux tmux".to_string(),
                    InteractiveMux::Rex { port } => {
                        format!(" --interactive --mux rex --rex-port {port}")
                    }
                })
                .unwrap_or_default();
            let (echo_setup, echo_stop) = self.session_echo();
            let invalid_verdict = crate::plan::INVALID_VERDICT_EXIT;
            return Ok(format!(
                r#"D={domain_dir}
mkdir -p "$D/state"
n=$(( $(cat "$D/state/starts" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$D/state/starts"
if [ "$n" -le {MAX_PLAYBOOK_STARTS} ]; then{rerun_setup}{echo_setup}
  signalled=
  trap 'signalled=1; kill -TERM "$engine" 2>/dev/null' TERM INT
  crucible plan run --manifest "$D/{manifest_file}" --max-cost {max_cost} --max-time {max_time}{driver_flag}{harness_flag}{model_flag}{variant_flag}{param_flags}{interactive_flag}{resume_flag} &
  engine=$!
  if [ -n "$signalled" ]; then kill -TERM "$engine" 2>/dev/null; fi
  wait "$engine"
  rc=$?
  while [ -n "$signalled" ]; do
    signalled=
    wait "$engine"
    settled=$?
    [ "$settled" -eq 127 ] || rc=$settled
  done
  trap - TERM INT{echo_stop}
else
  echo "[crucible] this run has started $n times; leaving it unfinished" >&2
  rc=0
fi
if [ -z "${{CRUCIBLE_CONTROLLER_URL:-}}" ] || [ -e "$D/state/{session_undelivered}" ]; then
  echo "=================== {session_delimiter}$rc) ==================="
  cat "$D/state/session.jsonl" 2>/dev/null
fi
case $rc in 0|{invalid_verdict}) exit 0 ;; esac
exit $rc
"#
            ));
        }
        let sandbox_image = self
            .sandbox_image
            .as_deref()
            .ok_or(RenderError::MissingSandboxImage)?;
        let iterations = self.opts.iterations;
        let max_cost = self.opts.max_cost;
        // Publish-on-keep: when the profile names a bucket, the loop pod publishes its run record.
        let results_bucket_flag = match &self.profile.cluster.results_bucket {
            Some(b) if !b.is_empty() => format!(" --results-bucket={b}"),
            _ => String::new(),
        };
        // Publish-on-keep fork: a manifest's `[publish] pr_repo` still overrides this at run time;
        // the push token rides the profile's secret env (`AUTORESEARCH_PR_TOKEN`).
        let pr_repo_flag = match &self.opts.pr_repo {
            Some(r) if !r.is_empty() => format!(" --pr-repo={r}"),
            _ => String::new(),
        };
        let compute_driver_flag = match self.driver {
            ComputeDriver::Kubernetes => " --compute-driver=kubernetes",
            ComputeDriver::Podman => "",
        };
        let harness_flag = harness_flag(self.opts.harness, '=');
        let model_flag = model_flag(self.opts.model.as_ref(), '=');
        let resume_flag = self.resume_flag();
        let ended = crate::plan::INVALID_VERDICT_EXIT;
        Ok(format!(
            r#"D={domain_dir}
signalled=
trap 'signalled=1; kill -TERM "$engine" 2>/dev/null' TERM INT
crucible --manifest="$D/{manifest_file}" --ui=stream --agent-backend=openshell \
  --sandbox-image={sandbox_image} --control-port={CONTROL_PORT} --iterations={iterations} --max-cost={max_cost}{results_bucket_flag}{pr_repo_flag}{compute_driver_flag}{harness_flag}{model_flag}{resume_flag} &
engine=$!
if [ -n "$signalled" ]; then kill -TERM "$engine" 2>/dev/null; fi
wait "$engine"
rc=$?
while [ -n "$signalled" ]; do
  signalled=
  wait "$engine"
  settled=$?
  [ "$settled" -eq 127 ] || rc=$settled
done
trap - TERM INT
if [ -z "${{CRUCIBLE_CONTROLLER_URL:-}}" ] || [ -e "$D/state/{session_undelivered}" ]; then
  echo "=================== {session_delimiter}$rc) ==================="
  cat "$D/state/session.jsonl" 2>/dev/null
fi
case $rc in {ended}) exit 0 ;; esac
exit $rc
"#
        ))
    }
}
