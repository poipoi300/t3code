import {test} from "node:test";
import assert from "node:assert/strict";
import {spawn} from "node:child_process";
import fs from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import {fileURLToPath} from "node:url";

const driver = fileURLToPath(new URL("..", import.meta.url));

// The Rust driver starts the worker from a folder under TMPDIR. On macOS TMPDIR is under
// /var, a link to /private/var, and Linux homes and TMPDIRs are often links too.
test("the worker answers when it is started through a linked folder", async () => {
  const directory = await fs.realpath(await fs.mkdtemp(path.join(os.tmpdir(), "t3-preview-entry-test-")));
  try {
    const linked = path.join(directory, "linked-driver");
    await fs.symlink(driver, linked, "dir");
    const child = spawn(process.execPath, [path.join(linked, "worker.mjs")], {
      env: {
        ...process.env,
        T3_PREVIEW_PLAYWRIGHT_MODULE: path.join(driver, "tests", "playwright-fixture.cjs"),
        T3_PREVIEW_CONFIG: JSON.stringify({
          downloadsDir: path.join(directory, "downloads"),
          profilesDir: path.join(directory, "profiles"),
        }),
      },
      stdio: ["pipe", "pipe", "inherit"],
    });
    let output = "";
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", chunk => { output += chunk; });
    const exited = new Promise(resolve => child.on("exit", resolve));
    child.stdin.write(`${JSON.stringify({id: 1, command: "viewerDetach", key: {threadId: "thread", tabId: "tab"}, viewerId: "viewer"})}\n`);
    let timer;
    const reply = await Promise.race([
      new Promise(resolve => {
        const check = () => {
          const line = output.split("\n").find(entry => entry.startsWith('{"id":1,'));
          if (line) resolve(JSON.parse(line));
        };
        child.stdout.on("data", check);
        check();
      }),
      exited.then(code => ({exited: code})),
      new Promise(resolve => { timer = setTimeout(() => resolve({timedOut: true}), 10_000); }),
    ]);
    clearTimeout(timer);
    child.stdin.end();
    await exited;
    assert.deepEqual(reply, {id: 1, ok: true, result: {}});
  } finally {
    await fs.rm(directory, {recursive: true, force: true});
  }
});
