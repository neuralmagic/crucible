//! What one agent turn hands back, and the stream pump that folds its events into that.

use crate::agent::event::{AgentEvent, Pricing, RawStream, Tokens, cost_of};
use crate::agent::tool_chain::{StopReason, ToolChain};
use crucible_contract::TransportCause;
use crucible_harness::line::LineFormat;

/// How a turn ended when it did not complete: the agent never produced output because the
/// transport itself failed. Distinct from a turn that ran and answered badly.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TurnFailure {
    /// The local transport could not be launched (bad argv, missing binary, harness error).
    #[error("agent spawn failed: {0}")]
    Spawn(String),
    /// The openshell driver's multi-step flow failed; `cause` says at which step.
    #[error("openshell orchestration failed: {message}")]
    Orchestration {
        cause: TransportCause,
        message: String,
    },
    /// The turn was killed at its deadline. The agent ran; it ran out of time.
    #[error("{}", .0.note())]
    DeadlineExceeded(crucible::deadline::Deadline),
    /// A `[[agent.tool_plugins]]` guard stopped the turn.
    #[error(transparent)]
    Stopped(StopReason),
}

impl TurnFailure {
    /// What the failure counts as on a task result.
    pub fn transport_cause(&self) -> TransportCause {
        match self {
            TurnFailure::Spawn(_) => TransportCause::Agent,
            TurnFailure::Orchestration { cause, .. } => *cause,
            TurnFailure::DeadlineExceeded(_) => TransportCause::Agent,
            TurnFailure::Stopped(_) => TransportCause::Agent,
        }
    }
}

/// One turn's result: what it cost, and whether it ran at all. `failure` is `Some` when the turn
/// never completed; `cost_usd` still carries whatever the turn spent before it broke, so a partial
/// turn is not silently free.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnOutcome {
    pub cost_usd: f64,
    pub failure: Option<TurnFailure>,
}

impl TurnOutcome {
    /// A turn that ran to completion at `cost_usd`. Says nothing about the quality of its output.
    pub fn completed(cost_usd: f64) -> Self {
        Self {
            cost_usd,
            failure: None,
        }
    }

    /// A turn that broke at `failure` after spending `cost_usd`.
    pub fn failed(cost_usd: f64, failure: TurnFailure) -> Self {
        Self {
            cost_usd,
            failure: Some(failure),
        }
    }

    pub fn failure(&self) -> Option<&TurnFailure> {
        self.failure.as_ref()
    }
}

/// Whether the in-process OTLP collector should run for this turn. Opt-in ("result bundling": "result
/// mode is opt-in exactly like `--marker`"), keyed on `CRUCIBLE_OTEL` being truthy in the
/// manifest's `[agent].env` or the process environment. Off by default keeps a local run's behavior
/// byte-identical to today (pricing-table estimate). Promoting this to a first-class manifest field
/// is a follow-up.
pub(crate) fn otel_enabled(env: &[(String, String)]) -> bool {
    let truthy = |v: &str| matches!(v.trim(), "1" | "true" | "yes" | "on");
    if let Some((_, v)) = env.iter().find(|(k, _)| k == "CRUCIBLE_OTEL") {
        return truthy(v);
    }
    std::env::var("CRUCIBLE_OTEL")
        .map(|v| truthy(&v))
        .unwrap_or(false)
}

/// The upstream OTLP/HTTP receiver the collector mirrors this turn's agent telemetry to, named by
/// `CRUCIBLE_OTEL_FORWARD` in the manifest's `[agent].env` or the process environment. Unset keeps
/// the collector a terminal sink (capture stays in `otel.jsonl`).
///
/// Spans are re-parented onto the turn span before they leave, so the agent's `llm_request` spans
/// nest under the run instead of forming an orphan trace: the agent's exporter cannot adopt a
/// parent itself, since the OTel JS SDK does not read `TRACEPARENT` from the environment.
pub(crate) fn otel_forward(
    env: &[(String, String)],
) -> Option<crucible_harness::otel::OtelForward> {
    let endpoint = match env.iter().find(|(k, _)| k == "CRUCIBLE_OTEL_FORWARD") {
        Some((_, v)) => v.clone(),
        None => std::env::var("CRUCIBLE_OTEL_FORWARD").ok()?,
    };
    if endpoint.trim().is_empty() {
        return None;
    }
    let tp = crate::agent::engine::current_trace_env().map(|(tp, _)| tp);
    Some(crucible_harness::otel::OtelForward::new(
        endpoint,
        tp.as_deref(),
    ))
}

/// Whether session-log tool events carry bounded inputs and result excerpts. On unless
/// `CRUCIBLE_SESSION_TOOL_IO=compact` in the manifest `[agent].env` or the process env, which
/// keeps only the name+summary form.
pub(crate) fn tool_io_full(env: &[(String, String)]) -> bool {
    let full = |v: &str| !v.trim().eq_ignore_ascii_case("compact");
    if let Some((_, v)) = env.iter().find(|(k, _)| k == "CRUCIBLE_SESSION_TOOL_IO") {
        return full(v);
    }
    std::env::var("CRUCIBLE_SESSION_TOOL_IO")
        .map(|v| full(&v))
        .unwrap_or(true)
}

/// What a drained agent stream amounted to: its running cost, and the tool chain stop that cut it
/// short.
pub(crate) struct PumpEnd {
    pub(crate) cost: TurnCost,
    pub(crate) stopped: Option<StopReason>,
}

/// The decoder-driving core of an agent stdout pump: one [`StreamDecoder`] plus the
/// turn's running [`TurnCost`]. Pure and sync, no I/O. Each
/// complete stdout line is [`push`](StreamPump::push)ed in; the local-child path feeds it off a
/// `BufReader` ([`pump_stream`]), the openshell exec path feeds it lines straight off the
/// gRPC stream. Splitting the loop from the byte source is what lets the async exec path reuse the
/// exact same accounting + sink dispatch from any line source (BufReader or gRPC stream).
pub(crate) struct StreamPump {
    decoder: Box<dyn LineFormat + Send>,
    chain_decoder: Option<Box<dyn LineFormat + Send>>,
    cost: TurnCost,
    chain: ToolChain,
    events: Vec<AgentEvent>,
    chain_events: Vec<AgentEvent>,
    mcp_spans: McpSpanTracker,
}

impl StreamPump {
    /// A fresh pump over the harness's `decoder` (see `Backend::decoder`), its events run through
    /// `chain` and its cost settled under `pricing`. `chain_decoder` decodes the same lines with
    /// full tool IO for the chain when `decoder` is compact; `None` hands the chain `decoder`'s own
    /// events.
    pub(crate) fn new(
        decoder: Box<dyn LineFormat + Send>,
        chain_decoder: Option<Box<dyn LineFormat + Send>>,
        chain: ToolChain,
        pricing: Pricing,
    ) -> Self {
        Self {
            decoder,
            chain_decoder,
            cost: TurnCost::new(pricing),
            chain,
            events: Vec::new(),
            chain_events: Vec::new(),
            mcp_spans: McpSpanTracker::default(),
        }
    }

    /// Feed one complete stdout line: decode it into [`AgentEvent`]s, fold each into the
    /// running totals, and drive `sink`. `json` matches the front-end mode, `true` consumers read
    /// the event, `false` (console) prints a human line.
    pub(crate) fn push(
        &mut self,
        line: &str,
        json: bool,
        redactor: Option<&crucible_harness::redact::Redactor>,
        sink: &mut impl FnMut(&str, RawStream, Option<&AgentEvent>),
    ) {
        let StreamPump {
            decoder,
            chain_decoder,
            cost,
            chain,
            events,
            chain_events,
            mcp_spans,
        } = self;
        mcp_spans.observe_raw_line(line);
        // Compact mode runs two decoders over one line, so the Value parse is shared; solo,
        // the decoder parses through its own entry, which is a typed fast path where the
        // harness has one. Both decode into reused buffers.
        match chain_decoder {
            Some(chain_decoder) => {
                let parsed = crucible_harness::line::parse_line(line);
                decoder.push_parsed_into(&parsed, events);
                chain_decoder.push_parsed_into(&parsed, chain_events);
            }
            None => decoder.push_into(line, events),
        }
        // With a redactor, the pump scrubs each event once and renders the console line from
        // the scrubbed event, so the same content is never scanned twice; `json` mode passes
        // the raw line, whose escaped spellings still need its own scan. Without one, the
        // caller's wrapper does the scrubbing.
        for ev in events.iter() {
            cost.observe(ev);
            match redactor {
                Some(redactor) => {
                    let scrubbed = redactor.event(ev);
                    let scrubbed = &*scrubbed;
                    mcp_spans.observe_event(scrubbed);
                    if json {
                        let line = redactor.text(line);
                        sink(&line, RawStream::Stdout, Some(scrubbed));
                    } else if let Some(human) = human_line(scrubbed) {
                        sink(&human, RawStream::Stdout, Some(scrubbed));
                    }
                }
                None => {
                    mcp_spans.observe_event(ev);
                    if json {
                        sink(line, RawStream::Stdout, Some(ev));
                    } else if let Some(human) = human_line(ev) {
                        sink(&human, RawStream::Stdout, Some(ev));
                    }
                }
            }
        }
        let chain_events = match chain_decoder.as_deref() {
            Some(_) => chain_events.as_slice(),
            None => events.as_slice(),
        };
        for ev in chain_events {
            if let Some(reason) = chain.observe(ev) {
                emit(redactor, &stop_event(reason), sink);
            }
        }
    }

    /// The tool chain stop this stream has hit, if any; the caller ends the agent on it.
    pub(crate) fn stopped(&self) -> Option<&StopReason> {
        self.chain.stopped()
    }

    /// The turn's running cost and chain stop once the stream ends, after the chain's end-of-turn
    /// reports reach `sink`.
    pub(crate) fn finish(
        mut self,
        redactor: Option<&crucible_harness::redact::Redactor>,
        sink: &mut impl FnMut(&str, RawStream, Option<&AgentEvent>),
    ) -> PumpEnd {
        self.mcp_spans.finish();
        report_chain(redactor, &self.chain, sink);
        PumpEnd {
            cost: self.cost,
            stopped: self.chain.into_stopped(),
        }
    }
}

#[derive(Default)]
struct McpSpanTracker {
    open: std::collections::HashMap<
        String,
        std::collections::VecDeque<(String, std::time::SystemTime)>,
    >,
}

impl McpSpanTracker {
    fn observe_raw_line(&mut self, line: &str) {
        if !line.contains("\"tool_execution_start\"") {
            return;
        }
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            return;
        };
        if msg.get("type").and_then(serde_json::Value::as_str) != Some("tool_execution_start") {
            return;
        }
        let Some(name) = msg.get("toolName").and_then(serde_json::Value::as_str) else {
            return;
        };
        if !is_mcp_tool(name) {
            return;
        }
        self.open
            .entry(name.to_string())
            .or_default()
            .push_back((String::new(), std::time::SystemTime::now()));
    }

    fn observe_event(&mut self, ev: &AgentEvent) {
        let AgentEvent::Tool {
            name,
            summary,
            result,
            failed,
            ..
        } = ev
        else {
            return;
        };
        if !is_mcp_tool(name) {
            return;
        }
        if result.is_none() && !*failed {
            self.open
                .entry(name.clone())
                .or_default()
                .push_back((summary.clone(), std::time::SystemTime::now()));
            return;
        }
        let end = std::time::SystemTime::now();
        let (start_summary, start) = self
            .open
            .get_mut(name)
            .and_then(std::collections::VecDeque::pop_front)
            .unwrap_or_else(|| (String::new(), end));
        let input = if !start_summary.is_empty() {
            start_summary.as_str()
        } else {
            summary.as_str()
        };
        let err = failed.then(|| result.as_deref().unwrap_or(summary.as_str()));
        crate::agent::engine::emit_mcp_tool_span(
            &tracing::Span::current(),
            name,
            input,
            err,
            *failed,
            start,
            end,
        );
    }

    fn finish(&mut self) {
        let end = std::time::SystemTime::now();
        let parent = tracing::Span::current();
        for (name, mut pending) in self.open.drain() {
            while let Some((summary, start)) = pending.pop_front() {
                crate::agent::engine::emit_mcp_tool_span(
                    &parent,
                    &name,
                    &summary,
                    Some("turn ended before tool result"),
                    true,
                    start,
                    end,
                );
            }
        }
    }
}

fn is_mcp_tool(name: &str) -> bool {
    name.starts_with("mcp__") || name.starts_with("mcp:") || name == "mcp_tool_call"
}

/// Send each of `chain`'s end-of-turn reports to `sink` as a `Log` event.
pub(crate) fn report_chain(
    redactor: Option<&crucible_harness::redact::Redactor>,
    chain: &ToolChain,
    sink: &mut impl FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    for (label, value) in chain.reports() {
        tracing::info!(label, report = %value, "tool chain report");
        emit(
            redactor,
            &AgentEvent::Log {
                level: "info".into(),
                label: label.into(),
                value: Some(value.to_string()),
            },
            sink,
        );
    }
}

fn emit(
    redactor: Option<&crucible_harness::redact::Redactor>,
    ev: &AgentEvent,
    sink: &mut impl FnMut(&str, RawStream, Option<&AgentEvent>),
) {
    // Everything the pump hands the sink goes through one scrubbing point, the stop event and
    // the chain reports included: a wedge report embeds the raw tool summaries it stopped on.
    let scrubbed = match redactor {
        Some(redactor) => redactor.event(ev),
        None => std::borrow::Cow::Borrowed(ev),
    };
    let human = human_line(&scrubbed).unwrap_or_default();
    sink(&human, RawStream::Stderr, Some(&scrubbed));
}

/// The run-log event for a tool chain stop.
pub(crate) fn stop_event(reason: &StopReason) -> AgentEvent {
    AgentEvent::Error {
        error_type: "tool_plugin".into(),
        message: reason.to_string(),
    }
}

/// The turn a chain stop leaves, or a completed one.
pub(crate) fn ended_turn(cost: f64, stopped: Option<StopReason>) -> TurnOutcome {
    match stopped {
        Some(reason) => TurnOutcome::failed(cost, TurnFailure::Stopped(reason)),
        None => TurnOutcome::completed(cost),
    }
}

/// One turn's running cost: the highest cost its harness reported and its largest token sample,
/// settled under the turn's [`Pricing`].
#[derive(Debug, Clone)]
pub(crate) struct TurnCost {
    pricing: Pricing,
    reported: f64,
    tokens: Option<Tokens>,
}

impl TurnCost {
    pub(crate) fn new(pricing: Pricing) -> Self {
        Self {
            pricing,
            reported: 0.0,
            tokens: None,
        }
    }

    /// Fold `ev` into the totals; `true` when the settled figure can have moved (a cost or
    /// token sample arrived), so a per-event reporter can skip the unchanged ones.
    pub(crate) fn observe(&mut self, ev: &AgentEvent) -> bool {
        let mut changed = cost_of(ev).is_some_and(|c| self.report(c));
        if let AgentEvent::Tokens(t) = ev
            && self.tokens.as_ref().is_none_or(|b| t.total >= b.total)
        {
            self.tokens = Some(t.clone());
            changed = true;
        }
        changed
    }

    /// A cost the harness reported outside its event stream. Returns whether the figure rose.
    pub(crate) fn report(&mut self, usd: f64) -> bool {
        let rose = usd > self.reported;
        self.reported = self.reported.max(usd);
        rose
    }

    pub(crate) fn total(&self) -> f64 {
        self.pricing.settle(self.reported, self.tokens.as_ref())
    }
}

/// Render observable activity and failed results for the headless console. A plain text delta
/// borrows; every other kind formats.
pub(crate) fn human_line(ev: &AgentEvent) -> Option<std::borrow::Cow<'_, str>> {
    match ev {
        AgentEvent::Text { delta } => Some(std::borrow::Cow::Borrowed(delta.as_str())),
        AgentEvent::Thinking { delta } => {
            Some(std::borrow::Cow::Owned(format!("\u{1f9e0} {delta}")))
        }
        AgentEvent::Tool {
            name,
            summary,
            subagent,
            ..
        } => {
            let icon = if *subagent { "\u{1f916}" } else { "\u{1f527}" };
            let summary = if crate::turn_trace::redact_enabled() {
                crate::turn_trace::redact(summary)
            } else {
                summary.clone()
            };
            Some(std::borrow::Cow::Owned(
                format!("{icon} {name} {summary}").trim_end().to_string(),
            ))
        }
        AgentEvent::Tokens(t) => Some(std::borrow::Cow::Owned(format!(
            "\u{1f4ca} TOKENS in={} out={} cache_r={} cache_w={} total={}",
            t.input, t.output, t.cache_read, t.cache_write, t.total
        ))),
        AgentEvent::Retry {
            attempt,
            max,
            error,
        } => Some(std::borrow::Cow::Owned(format!(
            "\u{1f504} Retry {attempt}/{max} {error}"
        ))),
        AgentEvent::Error {
            error_type,
            message,
        } => Some(std::borrow::Cow::Owned(format!(
            "\u{274c} Error: {error_type}: {message}"
        ))),
        AgentEvent::Log {
            label,
            value: Some(value),
            ..
        } if label.starts_with("tool_") => Some(std::borrow::Cow::Owned(format!(
            "\u{1f9e9} {label}: {value}"
        ))),
        AgentEvent::Result {
            is_error: true,
            subtype,
            error,
            ..
        } => Some(std::borrow::Cow::Owned(format!(
            "\u{274c} Error: {subtype}: {}",
            error.as_deref().unwrap_or("agent reported a failed turn"),
        ))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::agent::event::{Pricing, Tokens};
    use crate::agent::tool_chain::{StopReason, ToolChain, Wedged};
    use crate::agent::turn::{PumpEnd, StreamPump, TurnCost};
    use crate::manifest::ToolPluginSpec;
    use crucible_contract::event::{AgentEvent, RawStream};
    use crucible_contract::inference::{TokenPrice, UsdPerMtok};
    use crucible_harness::stream_json::StreamJsonParser;
    use std::num::NonZeroUsize;

    /// One Claude `stream-json` tool call, and its result when `result` is given, as the CLI emits them.
    fn claude_call(id: usize, command: &str, result: Option<(&str, bool)>) -> Vec<String> {
        let input = serde_json::json!({ "command": command }).to_string();
        let mut lines = vec![
            serde_json::json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":format!("toolu_{id}"),"name":"Bash"}}}).to_string(),
            serde_json::json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":input}}}).to_string(),
            serde_json::json!({"type":"stream_event","event":{"type":"content_block_stop"}}).to_string(),
        ];
        if let Some((text, is_error)) = result {
            lines.push(serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":format!("toolu_{id}"),"is_error":is_error,"content":text}]}}).to_string());
        }
        lines
    }

    fn limit(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    fn pricing() -> Pricing {
        Pricing::resolve("claude-opus-4-6", None)
    }

    /// Drives `lines` through the real Claude decoder and a pump, stopping at the first wedge.
    fn pump(lines: &[String], tool_io: bool, n: usize) -> (PumpEnd, usize, Vec<AgentEvent>) {
        let decoder = Box::new(StreamJsonParser::default().with_tool_io(tool_io));
        let mut pump = StreamPump::new(decoder, None, guard(n), pricing());
        let mut events = Vec::new();
        let mut read = 0;
        for line in lines {
            pump.push(
                line,
                true,
                None,
                &mut |_l: &str, _s: RawStream, ev: Option<&AgentEvent>| events.extend(ev.cloned()),
            );
            read += 1;
            if pump.stopped().is_some() {
                break;
            }
        }
        let end = pump.finish(
            None,
            &mut |_l: &str, _s: RawStream, ev: Option<&AgentEvent>| events.extend(ev.cloned()),
        );
        (end, read, events)
    }

    fn guard(n: usize) -> ToolChain {
        ToolChain::new(&[ToolPluginSpec::RepeatGuard { limit: limit(n) }])
    }

    fn wedged(end: PumpEnd) -> Option<Wedged> {
        end.stopped.map(|StopReason::Wedged(wedged)| wedged)
    }

    #[test]
    fn the_chain_reads_full_results_while_the_run_log_stays_compact() {
        let polls: Vec<String> = (0..40)
            .flat_map(|i| {
                let status = format!("{}% built", i * 2);
                claude_call(i, "buildit status b-1", Some((status.as_str(), false)))
            })
            .collect();
        let run = |lines: &[String]| {
            let mut pump = StreamPump::new(
                Box::new(StreamJsonParser::default()),
                Some(Box::new(StreamJsonParser::default().with_tool_io(true))),
                ToolChain::new(&crate::manifest::default_chain()),
                pricing(),
            );
            let mut logged = Vec::new();
            let mut sink =
                |_l: &str, _s: RawStream, ev: Option<&AgentEvent>| logged.extend(ev.cloned());
            for line in lines {
                pump.push(line, true, None, &mut sink);
            }
            (pump.finish(None, &mut sink), logged)
        };
        let (end, logged) = run(&polls);
        assert!(
            end.stopped.is_none(),
            "a poll whose answer changes is progress"
        );
        assert!(
            logged.iter().all(|ev| !matches!(
                ev,
                AgentEvent::Tool {
                    result: Some(_),
                    ..
                }
            )),
            "the compact log carries no tool results"
        );
        let same: Vec<String> = (0..40)
            .flat_map(|i| claude_call(i, "buildit status b-1", Some(("0% built", false))))
            .collect();
        assert!(matches!(run(&same).0.stopped, Some(StopReason::Wedged(_))));
    }

    /// The wedge stop event embeds the raw tool summaries it stopped on; through the pump's
    /// redactor it must reach the sink masked, like every other event and line the pump emits.
    #[test]
    fn a_wedge_stop_reaches_the_sink_masked() {
        use crucible_harness::redact::{Redactor, SecretRules};
        let rules = SecretRules::default();
        assert!(rules.ready(), "builtin rules compiled");
        let redactor = Redactor::with_rules(rules);
        let secret = "not-a-real-password-0123456789";
        let lines: Vec<String> = (0..4)
            .flat_map(|i| {
                claude_call(
                    i,
                    &format!("server=db.internal;password={secret};"),
                    Some(("boom", true)),
                )
            })
            .collect();
        let mut pump = StreamPump::new(
            Box::new(StreamJsonParser::default()),
            None,
            guard(3),
            pricing(),
        );
        let mut seen = Vec::new();
        for line in &lines {
            pump.push(line, false, Some(&redactor), &mut |line: &str,
                                                          _stream: RawStream,
                                                          ev: Option<
                &AgentEvent,
            >| {
                seen.push(format!("{line} {ev:?}"));
            });
            if pump.stopped().is_some() {
                break;
            }
        }
        let end = pump.finish(
            Some(&redactor),
            &mut |_l: &str, _s: RawStream, ev: Option<&AgentEvent>| {
                if let Some(ev) = ev {
                    seen.push(format!("{ev:?}"));
                }
            },
        );
        assert!(end.stopped.is_some(), "the guard trips");
        let rendered = seen.join("\n");
        assert!(!rendered.contains(secret), "leaked: {rendered}");
        assert!(
            rendered.contains(crucible_harness::redact::MASK),
            "{rendered}"
        );
    }

    #[test]
    fn the_same_command_issued_limit_times_in_a_row_wedges_the_turn() {
        let command = "go list -deps ./cmd/server 2>&1 | tail -2";
        let lines: Vec<String> = (0..40)
            .flat_map(|i| claude_call(i, command, None))
            .collect();
        let (end, read, events) = pump(&lines, false, 25);
        assert_eq!(
            wedged(end),
            Some(Wedged {
                calls: vec![format!("Bash `$ {command}`")],
                repeats: 25,
            })
        );
        assert_eq!(read, 25 * 3, "the pump stops at the 25th call");
        assert!(events.iter().any(|ev| matches!(
            ev,
            AgentEvent::Error { error_type, message }
                if error_type == "tool_plugin" && message.contains("repeated 25 times in a row")
        )));
    }

    #[test]
    fn one_call_short_of_the_limit_is_not_a_wedge() {
        let lines: Vec<String> = (0..24).flat_map(|i| claude_call(i, "make", None)).collect();
        assert_eq!(wedged(pump(&lines, false, 25).0), None);
    }

    #[test]
    fn a_different_call_restarts_the_count() {
        let mut lines: Vec<String> = (0..20).flat_map(|i| claude_call(i, "make", None)).collect();
        lines.extend(claude_call(20, "make test", None));
        lines.extend((21..41).flat_map(|i| claude_call(i, "make", None)));
        assert_eq!(wedged(pump(&lines, false, 25).0), None);
    }

    #[test]
    fn a_command_that_fails_the_same_way_every_time_wedges_through_its_failure_lines() {
        let lines: Vec<String> = (0..30)
            .flat_map(|i| claude_call(i, "./run.sh", Some(("permission denied", true))))
            .collect();
        let (end, _, _) = pump(&lines, false, 25);
        let wedged = wedged(end).unwrap();
        assert_eq!(
            wedged.calls,
            ["Bash `$ ./run.sh`"],
            "the call, not its failure line, is reported"
        );
    }

    #[test]
    fn polling_whose_answer_changes_is_progress_under_full_tool_io() {
        let lines: Vec<String> = (0..60)
            .flat_map(|i| {
                let status = format!("build {}% done", i * 100 / 60);
                claude_call(i, "buildit status b-1", Some((status.as_str(), false)))
            })
            .collect();
        assert_eq!(wedged(pump(&lines, true, 25).0), None);
    }

    #[test]
    fn polling_that_gets_the_same_answer_every_time_is_a_wedge_under_full_tool_io() {
        let lines: Vec<String> = (0..30)
            .flat_map(|i| claude_call(i, "cat /tmp/deps.json", Some(("{}", false))))
            .collect();
        assert!(wedged(pump(&lines, true, 25).0).is_some());
    }

    #[test]
    fn a_wedge_is_reported_once() {
        let lines: Vec<String> = (0..80).flat_map(|i| claude_call(i, "ls", None)).collect();
        let decoder = Box::new(StreamJsonParser::default());
        let mut pump = StreamPump::new(decoder, None, guard(3), pricing());
        let mut errors = 0;
        for line in &lines {
            pump.push(
                line,
                true,
                None,
                &mut |_l: &str, _s: RawStream, ev: Option<&AgentEvent>| {
                    errors += usize::from(matches!(ev, Some(AgentEvent::Error { .. })));
                },
            );
        }
        assert_eq!(errors, 1);
    }

    #[test]
    fn a_failed_result_is_visible_without_a_separate_error_event() {
        let event = AgentEvent::Result {
            subtype: "error_during_execution".into(),
            is_error: true,
            turns: 0,
            cost_usd: 0.0,
            error: Some("Prompt too long".into()),
        };

        assert!(
            crate::agent::turn::human_line(&event)
                .unwrap()
                .contains("Prompt too long")
        );
        assert!(crate::agent::turn::human_line(&result(0.0)).is_none());
    }

    fn result(cost_usd: f64) -> AgentEvent {
        AgentEvent::Result {
            subtype: "success".into(),
            is_error: false,
            turns: 4,
            cost_usd,
            error: None,
        }
    }

    fn tokens(input: u64, output: u64, cache_read: u64, cache_write: u64) -> AgentEvent {
        AgentEvent::Tokens(Tokens {
            input,
            output,
            cache_read,
            cache_write,
            total: input + output + cache_read + cache_write,
            rate: None,
            cost_usd: None,
        })
    }

    fn settle(pricing: Pricing, events: &[AgentEvent]) -> f64 {
        let mut cost = TurnCost::new(pricing);
        for ev in events {
            cost.observe(ev);
        }
        cost.total()
    }

    #[test]
    fn a_self_hosted_turn_reporting_25_dollars_settles_at_zero() {
        let events = [tokens(3_000_000, 400_000, 9_000_000, 200_000), result(25.0)];
        let pricing = Pricing::resolve("zai-org/glm-5", None);
        assert_eq!(settle(pricing, &events), 0.0);
        let mut backfilled = TurnCost::new(pricing);
        backfilled.report(25.0);
        assert_eq!(backfilled.total(), 0.0);
    }

    #[test]
    fn a_vendor_turn_keeps_the_cost_its_harness_reported() {
        let events = [tokens(3_000_000, 400_000, 9_000_000, 200_000), result(25.0)];
        assert_eq!(
            settle(Pricing::resolve("claude-opus-4-6", None), &events),
            25.0
        );
        let estimated = settle(
            Pricing::resolve("claude-opus-4-6", None),
            &[tokens(1_000_000, 0, 0, 0)],
        );
        assert!((estimated - 5.0).abs() < 1e-9, "{estimated}");
    }

    #[test]
    fn a_priced_binding_settles_at_its_largest_token_sample_times_its_price() {
        let usd = |v| UsdPerMtok::new(v).unwrap();
        let price = TokenPrice {
            input: usd(1.0),
            output: usd(4.0),
            cache_read: usd(0.1),
            cache_write: usd(2.0),
        };
        let events = [
            tokens(1_000_000, 100_000, 0, 0),
            tokens(3_000_000, 400_000, 9_000_000, 200_000),
            result(25.0),
        ];
        let want = 3.0 * 1.0 + 0.4 * 4.0 + 9.0 * 0.1 + 0.2 * 2.0;
        for model in ["zai-org/glm-5", "claude-opus-4-6"] {
            let got = settle(Pricing::resolve(model, Some(&price)), &events);
            assert!((got - want).abs() < 1e-9, "{model}: got {got}, want {want}");
        }
    }

    #[test]
    fn tool_lines_scrub_credentials_from_the_summary() {
        let ev = AgentEvent::Tool {
            name: "mcp__buildit__run".to_string(),
            summary: "failed: push to https://bot:hunter2@quay.io refused, GH_TOKEN=abc123"
                .to_string(),
            subagent: false,
            input: None,
            result: None,
            failed: false,
        };
        let line = crate::agent::turn::human_line(&ev).unwrap();
        assert_eq!(
            line,
            "\u{1f527} mcp__buildit__run failed: push to https://***@quay.io/ refused, GH_TOKEN=***"
        );
    }

    #[test]
    fn mcp_span_tracker_pairs_starts_and_results_and_ignores_non_mcp_tools() {
        let mut tracker = crate::agent::turn::McpSpanTracker::default();
        tracker.observe_event(&AgentEvent::Tool {
            name: "Bash".into(),
            summary: "$ ls".into(),
            subagent: false,
            input: None,
            result: None,
            failed: false,
        });
        assert!(tracker.open.is_empty());

        tracker.observe_event(&AgentEvent::Tool {
            name: "mcp__kueue__workload_submit".into(),
            summary: "queue=gpu".into(),
            subagent: false,
            input: None,
            result: None,
            failed: false,
        });
        assert_eq!(
            tracker
                .open
                .get("mcp__kueue__workload_submit")
                .map(std::collections::VecDeque::len),
            Some(1)
        );
        tracker.observe_event(&AgentEvent::Tool {
            name: "mcp__kueue__workload_submit".into(),
            summary: "result".into(),
            subagent: false,
            input: None,
            result: Some("ok".into()),
            failed: false,
        });
        assert_eq!(
            tracker
                .open
                .get("mcp__kueue__workload_submit")
                .map(std::collections::VecDeque::len),
            Some(0)
        );

        tracker.observe_raw_line(
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"mcp__kueue__workload_status"}"#,
        );
        assert_eq!(
            tracker
                .open
                .get("mcp__kueue__workload_status")
                .map(std::collections::VecDeque::len),
            Some(1)
        );
        tracker.finish();
        assert!(tracker.open.is_empty());
    }
}
