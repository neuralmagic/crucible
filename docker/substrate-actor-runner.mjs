import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { spawn, execFileSync } from "node:child_process";

const PORT = Number(process.env.ACTOR_PORT || "8080");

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

  res.writeHead(404);
  res.end("not found\n");
});

server.listen(PORT, "0.0.0.0", () => {
  console.log(`crucible actor runner listening on :${PORT}`);
});
