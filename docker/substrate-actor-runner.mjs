import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { spawn, execFileSync } from "node:child_process";

const PORT = Number(process.env.ACTOR_PORT || "80");
const TASK_RESULT_FILE = "PLAN_TASK_RESULT.json";
const MAX_TASK_RESULT_BYTES = 1024 * 1024;

function readBody(req) {
  return new Promise((resolve, reject) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => resolve(Buffer.concat(chunks)));
    req.on("error", reject);
  });
}

function writeLine(res, obj) {
  if (!res.writableEnded) {
    res.write(JSON.stringify(obj) + "\n");
  }
}

const server = http.createServer(async (req, res) => {
  if (req.method === "GET" && (req.url === "/healthz" || req.url === "/readyz")) {
    res.writeHead(200, { "content-type": "text/plain" });
    res.end("ok\n");
    return;
  }

  if (req.method === "POST" && req.url === "/run") {
    let payload;
    try {
      const raw = await readBody(req);
      payload = JSON.parse(raw.toString("utf8"));
    } catch (err) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: `invalid json: ${err.message}` }));
      return;
    }

    res.writeHead(200, {
      "content-type": "application/x-ndjson",
      "transfer-encoding": "chunked",
      "x-content-type-options": "nosniff",
    });

    const workdir = fs.mkdtempSync(path.join(os.tmpdir(), "crucible-actor-"));
    const packDir = path.join(workdir, "pack");
    const repoDir = path.join(workdir, "workspace");
    const stateDir = path.join(workdir, "state");
    fs.mkdirSync(packDir, { recursive: true });
    fs.mkdirSync(repoDir, { recursive: true });
    fs.mkdirSync(stateDir, { recursive: true });

    try {
      if (payload.pack_tar_gz_b64) {
        const tarPath = path.join(workdir, "pack.tar.gz");
        fs.writeFileSync(tarPath, Buffer.from(payload.pack_tar_gz_b64, "base64"));
        execFileSync("tar", ["--no-same-owner", "-xzf", tarPath, "-C", packDir]);
      }

      execFileSync("git", ["init", "-q", repoDir]);
      execFileSync("git", ["-C", repoDir, "config", "user.email", "actor@crucible.local"]);
      execFileSync("git", ["-C", repoDir, "config", "user.name", "Crucible Actor"]);
      execFileSync("git", ["-C", repoDir, "commit", "--allow-empty", "-q", "-m", "init"]);

      const manifest = path.join(packDir, "crucible.toml");
      const argv = [
        "plan",
        "run",
        "--manifest",
        manifest,
        ...(payload.extra_args || []),
      ];

      const env = {
        ...process.env,
        ...(payload.env || {}),
      };

      const sessionPath = path.join(packDir, "state", "session.jsonl");
      let offset = 0;
      const flushSession = () => {
        if (!fs.existsSync(sessionPath)) return;
        const stat = fs.statSync(sessionPath);
        if (stat.size <= offset) return;
        const fd = fs.openSync(sessionPath, "r");
        try {
          const buf = Buffer.alloc(stat.size - offset);
          fs.readSync(fd, buf, 0, buf.length, offset);
          offset = stat.size;
          if (!res.writableEnded) {
            res.write(buf);
          }
        } finally {
          fs.closeSync(fd);
        }
      };

      const child = spawn("crucible", argv, {
        cwd: repoDir,
        env,
        stdio: ["ignore", "pipe", "pipe"],
      });

      const poll = setInterval(flushSession, 200);
      let stderrTail = "";
      child.stderr.on("data", (chunk) => {
        stderrTail = (stderrTail + chunk.toString("utf8")).slice(-4000);
      });

      child.on("close", (code) => {
        clearInterval(poll);
        flushSession();
        if (code !== 0 && offset === 0) {
          writeLine(res, {
            kind: "actor_error",
            exit_code: code,
            stderr: stderrTail,
          });
        }
        res.end();
      });

      child.on("error", (err) => {
        clearInterval(poll);
        writeLine(res, { kind: "actor_error", error: err.message });
        res.end();
      });
    } catch (err) {
      writeLine(res, { kind: "actor_error", error: String(err) });
      res.end();
    }
    return;
  }

  if (req.method === "POST" && req.url === "/turn") {
    let payload;
    try {
      const raw = await readBody(req);
      payload = JSON.parse(raw.toString("utf8"));
    } catch (err) {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: `invalid json: ${err.message}` }));
      return;
    }

    if (typeof payload.prompt !== "string") {
      res.writeHead(400, { "content-type": "application/json" });
      res.end(JSON.stringify({ error: "prompt must be a string" }));
      return;
    }

    res.writeHead(200, {
      "content-type": "application/x-ndjson",
      "transfer-encoding": "chunked",
      "x-content-type-options": "nosniff",
    });

    const rawSession =
      typeof payload.session_id === "string" && payload.session_id.trim()
        ? payload.session_id.trim()
        : `ephemeral-${Date.now()}`;
    const safeSession = rawSession.replace(/[^a-zA-Z0-9._-]/g, "_").slice(0, 64);
    const turnRoot = path.join(os.tmpdir(), "crucible-turns", safeSession);
    const workspaceDir = path.join(turnRoot, "workspace");
    const piSessionDir = path.join(turnRoot, "pi-sessions");
    const firstTurn = !fs.existsSync(workspaceDir);

    try {
      fs.mkdirSync(workspaceDir, { recursive: true });
      fs.mkdirSync(piSessionDir, { recursive: true });
      if (firstTurn) {
        execFileSync("git", ["init", "-q", workspaceDir]);
        execFileSync("git", ["-C", workspaceDir, "config", "user.email", "actor@crucible.local"]);
        execFileSync("git", ["-C", workspaceDir, "config", "user.name", "Crucible Actor"]);
        execFileSync("git", ["-C", workspaceDir, "commit", "--allow-empty", "-q", "-m", "init"]);
      }

      if (Array.isArray(payload.mcp_servers) && payload.mcp_servers.length > 0) {
        const mcpServers = {};
        for (const s of payload.mcp_servers) {
          if (s && typeof s.name === "string" && typeof s.url === "string") {
            mcpServers[s.name] = {
              type: "http",
              url: s.url,
              ...(s.headers ? { headers: s.headers } : {}),
            };
          }
        }
        fs.writeFileSync(
          path.join(workspaceDir, ".mcp.json"),
          JSON.stringify({ mcpServers }, null, 2) + "\n"
        );
      }

      const harness = typeof payload.harness === "string" && payload.harness ? payload.harness : "pi";
      const model = typeof payload.model === "string" ? payload.model : "";
      const env = {
        ...process.env,
        ...(payload.env || {}),
      };

      writeLine(res, { v: 1, kind: "meta", model });

      let bin;
      let argv;
      if (harness === "pi") {
        bin = "pi";
        argv = ["--mode", "json", "--print", "--session-dir", piSessionDir];
        if (!firstTurn && fs.readdirSync(piSessionDir).length > 0) {
          argv.push("--continue");
        }
        if (model) {
          argv.push("--model", model);
        }
        argv.push(payload.prompt);
      } else {
        bin = harness;
        argv = ["--print", payload.prompt];
      }

      const child = spawn(bin, argv, {
        cwd: workspaceDir,
        env,
        stdio: ["ignore", "pipe", "pipe"],
      });

      let stdoutBuf = "";
      let stderrTail = "";
      let emittedResult = false;
      let emittedError = false;
      let totalCost = 0;

      const handleStdoutLine = (line) => {
        const trimmed = line.trim();
        if (!trimmed) return;
        let parsed;
        try {
          parsed = JSON.parse(trimmed);
        } catch {
          writeLine(res, { v: 1, kind: "log", level: "info", label: harness, value: trimmed });
          return;
        }
        if (parsed && parsed.v === 1 && typeof parsed.kind === "string") {
          if (parsed.kind === "result") emittedResult = true;
          if (parsed.kind === "error") emittedError = true;
          writeLine(res, parsed);
          return;
        }
        if (parsed && typeof parsed.type === "string") {
          if (parsed.type === "message_end" && parsed.message && parsed.message.usage) {
            const cost = parsed.message.usage.cost?.total;
            if (typeof cost === "number" && Number.isFinite(cost)) {
              totalCost += cost;
            }
          }
          if (parsed.type === "agent_end") {
            emittedResult = true;
            writeLine(res, {
              v: 1,
              kind: "result",
              subtype: "success",
              is_error: false,
              turns: 1,
              cost_usd: totalCost,
            });
          }
        }
      };

      child.stdout.on("data", (chunk) => {
        stdoutBuf += chunk.toString("utf8");
        let idx;
        while ((idx = stdoutBuf.indexOf("\n")) !== -1) {
          const line = stdoutBuf.slice(0, idx);
          stdoutBuf = stdoutBuf.slice(idx + 1);
          handleStdoutLine(line);
        }
      });

      child.stderr.on("data", (chunk) => {
        stderrTail = (stderrTail + chunk.toString("utf8")).slice(-4000);
      });

      child.on("close", (code) => {
        if (stdoutBuf.length > 0) {
          handleStdoutLine(stdoutBuf);
        }
        const exitCode = typeof code === "number" ? code : 1;
        if (exitCode !== 0 && !emittedError) {
          writeLine(res, {
            v: 1,
            kind: "error",
            error_type: harness,
            message: stderrTail.trim() || `${bin} exited with code ${exitCode}`,
          });
        }
        if (!emittedResult && exitCode === 0) {
          writeLine(res, {
            v: 1,
            kind: "result",
            subtype: "success",
            is_error: false,
            turns: 1,
            cost_usd: totalCost,
          });
        }
        if (exitCode === 0) {
          const resultPath = path.join(workspaceDir, TASK_RESULT_FILE);
          if (fs.existsSync(resultPath)) {
            const stat = fs.statSync(resultPath);
            if (stat.isFile() && stat.size <= MAX_TASK_RESULT_BYTES) {
              writeLine(res, {
                v: 1,
                kind: "substrate_task_result",
                content: fs.readFileSync(resultPath, "utf8"),
              });
            }
          }
        }
        writeLine(res, { v: 1, kind: "exit", code: exitCode });
        res.end();
      });

      child.on("error", (err) => {
        writeLine(res, { v: 1, kind: "error", error_type: harness, message: err.message });
        writeLine(res, { v: 1, kind: "exit", code: 127 });
        res.end();
      });
    } catch (err) {
      writeLine(res, { v: 1, kind: "error", error_type: "actor", message: String(err) });
      writeLine(res, { v: 1, kind: "exit", code: 1 });
      res.end();
    }
    return;
  }

  res.writeHead(404);
  res.end("not found\n");
});

server.listen(PORT, "0.0.0.0", () => {
  console.log(`crucible actor runner listening on :${PORT}`);
});
