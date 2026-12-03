#!/usr/bin/env python3
"""Run the live annotation tests (`prv_2::annotation_highlights_live_viewer_at_*_width`) against a
private server with a deterministic CDP edge. See preview_live.md for the command."""

import argparse
import base64
import json
import os
from pathlib import Path
import selectors
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time


HERE = Path(__file__).resolve().parent
WORKER_FIXTURE = HERE.parents[2] / "t3-preview" / "driver" / "tests" / "worker-fixture.cjs"
THREAD_SAMPLE = HERE.parents[3] / "fixtures" / "samples" / "OrchestrationV2AppThread.jsonl"
VIEWPORT_JPEG = (HERE / "prv_2.jpg").read_bytes()

PLAYWRIGHT = """
const {chromium} = require(FIXTURE);
const launch = chromium.launch;
chromium.launch = async (...options) => {
  const browser = await launch(...options);
  const create = browser.newContext;
  browser.newContext = async (...options) => {
    const context = await create(...options);
    const connect = context.newCDPSession;
    context.newCDPSession = async (...options) => {
      const session = await connect(...options);
      const send = session.send;
      session.send = async (method, params) => {
        if (method === 'Page.captureScreenshot') return {data: JPEG};
        if (method === 'Page.startScreencast') {
          queueMicrotask(() => session.emit('Page.screencastFrame', {
            data: JPEG,
            sessionId: 1,
            metadata: {deviceWidth: 1280, deviceHeight: 800},
          }));
        }
        return send(method, params);
      };
      return session;
    };
    return context;
  };
  return browser;
};
chromium.launchPersistentContext = async (_directory, options) =>
  (await chromium.launch(options)).newContext();
// The worker's startup check requires it; these tests launch their browser instead.
chromium.connectOverCDP ??= async () => {
  throw new Error('the live preview test does not attach to a running browser');
};
exports.chromium = chromium;
"""


def pairing_url(server):
    assert server.stdout is not None
    # Read bytes directly so the readiness check also sees complete lines already buffered.
    seen = b""
    deadline = time.monotonic() + 20
    with selectors.DefaultSelector() as selector:
        selector.register(server.stdout, selectors.EVENT_READ)
        while time.monotonic() < deadline and len(seen) < 32768:
            if not selector.select(max(0, deadline - time.monotonic())):
                break
            chunk = os.read(server.stdout.fileno(), 4096)
            if not chunk:
                break
            seen += chunk
            for line in seen.split(b"\n")[:-1]:
                if line.startswith(b"Pairing URL: "):
                    return line.removeprefix(b"Pairing URL: ").decode()
    raise RuntimeError("private preview server did not issue a pairing URL")


def seed_thread(database: Path) -> None:
    # Start from the exported contract so the payload includes all required fields.
    with THREAD_SAMPLE.open(encoding="utf-8") as samples:
        thread = json.loads(samples.readline())
    timestamp = "2026-01-01T00:00:00Z"
    thread.update(
        createdBy="user",
        creationSource="web",
        id="thread",
        projectId="project",
        title="Preview test",
        providerInstanceId="codex",
        modelSelection={"instanceId": "codex", "model": "gpt-5.4"},
        runtimeMode="full-access",
        interactionMode="default",
        branch=None,
        worktreePath=None,
        activeProviderThreadId=None,
        lineage={"rootThreadId": "thread", "parentThreadId": None, "relationshipToParent": None},
        forkedFrom=None,
        createdAt=timestamp,
        updatedAt=timestamp,
        archivedAt=None,
        settledAt=None,
        settledOverride=None,
        lastVisitedAt=None,
        deletedAt=None,
    )
    with sqlite3.connect(database) as conn:
        conn.execute("""
            INSERT INTO orchestration_v2_projection_threads
              (thread_id, project_id, title, default_provider, provider_instance_id,
               runtime_mode, interaction_mode, created_at, updated_at, payload_json)
            VALUES (:id, :projectId, :title, :providerInstanceId, :providerInstanceId,
                    :runtimeMode, :interactionMode, :createdAt, :updatedAt, :payload_json)
        """, dict(thread, payload_json=json.dumps(thread)))


def run(width, args):
    with tempfile.TemporaryDirectory(prefix="preview-live-", dir=args.scratch) as private:
        root = Path(private)
        server_dir = root / "server"
        executable = server_dir / "tools/chrome-headless-shell/linux64/157.0.8103.78/chrome-headless-shell"
        executable.parent.mkdir(parents=True)
        executable.write_text("#!/bin/sh\nexit 1\n")
        executable.chmod(0o700)
        module = root / "playwright.cjs"
        module.write_text(
            PLAYWRIGHT.replace("FIXTURE", json.dumps(str(WORKER_FIXTURE))).replace(
                "JPEG", json.dumps(base64.b64encode(VIEWPORT_JPEG).decode())
            )
        )
        env = {
            "PATH": os.environ["PATH"],
            # The server refuses to start without an account home; never the user's own.
            "HOME": str(root),
            "XDG_RUNTIME_DIR": str(root),
            "T3_PREVIEW_PLAYWRIGHT_MODULE": str(module),
            "T3CODE_PORT_DISCOVERY": "0",
            "T3_UI_ENGINE_PANICS": "fail",
        }
        with (root / "server.stderr").open("wb") as stderr:
            server = subprocess.Popen(
                [args.server, "serve", "--no-browser", "--host", "127.0.0.1", "--port", "0",
                 "--base-dir", server_dir, "--home-dir", server_dir],
                cwd=root, env=env, stdout=subprocess.PIPE, stderr=stderr,
            )
            try:
                url = pairing_url(server)
                seed_thread(server_dir / "userdata/statev2.sqlite")
                info = root / "test-info.json"
                with os.fdopen(os.open(info, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w") as out:
                    json.dump({"clientDir": str(root / "client"), "pairingUrl": url}, out)
                env["T3_PREVIEW_TEST_INFO"] = str(info)
                code = subprocess.run(
                    [args.tests, "--ignored", "--exact", f"prv_2::annotation_highlights_live_viewer_at_{width}_width"],
                    cwd=root, env=env, timeout=45, check=False,
                ).returncode
                if code != 0:
                    # The server's log goes with the private directory: show its end first.
                    tail = (root / "server.stderr").read_bytes()[-6000:]
                    sys.stderr.write(f"--- server stderr (last {len(tail)} bytes) ---\n")
                    sys.stderr.write(tail.decode(errors="replace"))
                return code
            finally:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", type=Path, required=True)
    parser.add_argument("--tests", type=Path, required=True)
    parser.add_argument("--scratch", type=Path, required=True)
    args = parser.parse_args()
    if shutil.which("node") is None:
        parser.error("the worker fixture requires a Node executable on PATH")
    outcomes = [run(width, args) for width in ("desktop", "phone")]
    raise SystemExit(max(outcomes))
