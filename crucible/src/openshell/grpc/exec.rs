use crate::openshell::grpc::{ExecResult, Gateway, GrpcError};
use crate::openshell::workspace::scoped;
use anyhow::Result;
use openshell_core::proto::{ExecSandboxRequest, exec_sandbox_event::Payload as ExecPayload};
use tokio_util::sync::CancellationToken;

impl Gateway {
    /// Stream `ExecSandbox` output. Consumes the tonic server stream directly: each stdout
    /// [`ExecSandboxEvent`](openshell_core::proto::ExecSandboxEvent) chunk is split into complete
    /// lines and handed to `on_stdout_line` (the caller feeds them to a
    /// `crate::agent::turn::StreamPump`); stderr is collected and returned in the [`ExecResult`]. The
    /// exit code is not surfaced (the old CLI-child path ignored it too).
    ///
    /// Cancellation: `select!`s `cancel` against `stream.message()`. On trip the stream is dropped,
    /// which cancels the RPC server-side and kills the remote command (there is no local child to
    /// signal). Bytes and lines are preserved in order, and a clean stream end flushes any trailing
    /// partial stdout/stderr line.
    #[tracing::instrument(skip_all, fields(rpc = "exec_sandbox", phase = "exec", sandbox = name))]
    pub async fn exec(
        &self,
        name: &str,
        command: &[String],
        cancel: &CancellationToken,
        mut on_stdout_line: impl FnMut(&str),
    ) -> Result<ExecResult> {
        let request = scoped(ExecSandboxRequest {
            sandbox: name.to_string(),
            command: command.to_vec(),
            ..ExecSandboxRequest::default()
        });

        // Open the stream first so a start failure (e.g. sandbox not ready) surfaces here rather
        // than half-way through the pump.
        let mut client = self.client();
        let mut stream = client
            .exec_sandbox(request)
            .await
            .map_err(GrpcError::rpc(format!("exec_sandbox({name})")))?
            .into_inner();

        let mut stdout = LineSplitter::default();
        let mut stderr = LineSplitter::default();
        let mut stderr_lines: Vec<String> = Vec::new();
        let mut exit_code: Option<i32> = None;
        let mut transport_error: Option<(tonic::Code, String)> = None;
        loop {
            tokio::select! {
                // `biased`: poll the stream arm first so a final output line that is already
                // ready gets drained even when cancel fires in the same tick. Cancellation still
                // wins on the next iteration, so Ctrl-C latency is bounded by one message-arm poll.
                biased;
                msg = stream.message() => match msg {
                    Ok(Some(event)) => match event.payload {
                        Some(ExecPayload::Stdout(out)) => {
                            stdout.push(&out.data, &mut on_stdout_line);
                        }
                        Some(ExecPayload::Stderr(err)) => {
                            stderr.push(&err.data, |line| stderr_lines.push(line.to_string()));
                        }
                        Some(ExecPayload::Exit(e)) => exit_code = Some(e.exit_code),
                        None => {}
                    },
                    Ok(None) => break, // stream ended cleanly
                    Err(status) => {
                        // The stream broke mid-exec. Carried out rather than dropped: without it
                        // the caller sees no exit code and reads the turn as complete.
                        transport_error = Some((status.code(), status.message().to_string()));
                        break;
                    }
                },
                // Ctrl-C (via the run-module bridge): drop the stream, which cancels the RPC
                // server-side. Trailing partials are still flushed below.
                _ = cancel.cancelled() => break,
            }
        }
        // Flush any trailing (unterminated) partial lines.
        stdout.finish(&mut on_stdout_line);
        stderr.finish(|line| stderr_lines.push(line.to_string()));
        Ok(ExecResult {
            stderr_lines,
            exit_code,
            transport_error,
        })
    }
}

/// Split a stream of byte-chunks into complete lines, invoking a callback per line. Used for both
/// exec output streams: stdout lines flow to the `crate::agent::turn::StreamPump`, stderr lines into a
/// collected `Vec`. The async exec has no `impl Read` path, so it splits bytes into lines itself,
/// in order. The trailing partial (unterminated) line is flushed by
/// [`LineSplitter::finish`].
#[derive(Default)]
struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    /// Feed a byte-chunk; call `on_line` once per complete (newline-terminated) line, in order.
    /// Invalid UTF-8 is replaced lossily and the line still flows, deliberate: a garbled byte
    /// must not stop the stream, unlike the old CLI reader that errored on the first bad UTF-8.
    fn push(&mut self, data: &[u8], mut on_line: impl FnMut(&str)) {
        for &b in data {
            if b == b'\n' {
                // Match `BufReader::lines`: a CRLF-terminated line yields the bare line, so drop
                // the `\r` that precedes the `\n`.
                if self.pending.last() == Some(&b'\r') {
                    self.pending.pop();
                }
                on_line(&String::from_utf8_lossy(&self.pending));
                self.pending.clear();
            } else {
                self.pending.push(b);
            }
        }
    }

    /// Flush any trailing partial line (bytes not yet terminated by a newline).
    fn finish(self, mut on_line: impl FnMut(&str)) {
        if !self.pending.is_empty() {
            on_line(&String::from_utf8_lossy(&self.pending));
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::openshell::grpc::exec::*;

    #[test]
    fn line_splitter_splits_across_chunks_in_order_and_flushes_trailing() {
        // A newline split mid-chunk, plus a trailing partial line the stream never terminates,
        // the exact shape claude's stream-json stdout arrives in over the gRPC exec stream.
        let mut ls = LineSplitter::default();
        let mut lines: Vec<String> = Vec::new();
        ls.push(b"one\ntw", |l| lines.push(l.to_string()));
        ls.push(b"o\nthree", |l| lines.push(l.to_string()));
        assert_eq!(lines, vec!["one", "two"], "complete lines emit in order");
        ls.finish(|l| lines.push(l.to_string()));
        assert_eq!(
            lines,
            vec!["one", "two", "three"],
            "the trailing partial flushes on finish"
        );
    }

    #[test]
    fn line_splitter_strips_crlf_like_bufreader() {
        // CRLF-terminated stdout must yield the bare line (matching `BufReader::lines`), while a
        // lone trailing `\r` at EOF (no newline) is left intact, same as `BufReader::lines`,
        // which only strips the `\r` that precedes a `\n`.
        let mut ls = LineSplitter::default();
        let mut lines: Vec<String> = Vec::new();
        ls.push(b"alpha\r\nbeta\r\ntail\r", |l| lines.push(l.to_string()));
        assert_eq!(lines, vec!["alpha", "beta"], "CRLF lines emit bare");
        ls.finish(|l| lines.push(l.to_string()));
        assert_eq!(
            lines,
            vec!["alpha", "beta", "tail\r"],
            "an unterminated trailing `\\r` is kept, like BufReader::lines"
        );
    }
}
