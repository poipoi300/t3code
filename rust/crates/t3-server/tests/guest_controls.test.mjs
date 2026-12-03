// Lane 26: the HTML render dialog's zoom, a page's image and shortcut messages, and an MCP app's
// download and full-screen requests, through the real guest channel in an opaque, credentialless
// Chromium frame. Input comes from the DevTools protocol, so the page sees trusted events, as from
// a reader. Run with T3_TEST_CHROMIUM set to a headless Chromium; each run uses a new profile.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFileSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const chromium = { skip: !process.env.T3_TEST_CHROMIUM };
const read = (path) => readFileSync(new URL(path, import.meta.url), "utf8");
const channel = () => read("../src/handlers/workspace_terminal/guest_channel.js");
const htmlFallback = () => read("../src/handlers/workspace_terminal/guest_html.js");
const published = () => read("../../t3-preview/assets/bootstrap.html");
const GUEST_HEADERS = {
  "content-type": "text/html; charset=utf-8",
  "content-security-policy": "sandbox allow-scripts; form-action 'none'; frame-src 'none'",
};
// A 2×2 PNG: real image bytes, so the click lands on a decoded image.
const PNG =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGP8z8DAwMDAxMDAwMDAAAANHQEDasKb6QAAAABJRU5ErkJggg==";

// The page that embeds the guests as NSH's web relay does: a sandboxed credentialless frame, the
// nonce in its fragment, a port posted after load that opens on the hello. Every message a guest
// posts on its port is kept in `received`; `send(name, message)` replies on that guest's port.
const HOST = `<!doctype html><body style="margin:0"><script>
  window.received = [];
  const ports = {};
  window.send = (name, message) => ports[name].postMessage(message);
  window.embed = (name, style) => {
    const frame = document.createElement("iframe");
    frame.setAttribute("sandbox", "allow-scripts");
    frame.setAttribute("credentialless", "");
    frame.style.cssText = "position:absolute;border:0;" + style;
    frame.src = "/" + name + "#nsh-guest=" + name;
    frame.onload = () => {
      const { port1, port2 } = new MessageChannel();
      let open = false;
      port1.onmessage = ({ data }) => {
        if (!open) {
          open = data.nshGuestHello === name;
          if (open) { ports[name] = port1; port1.postMessage({ nshGuestNonce: "unused" }); }
          return;
        }
        window.received.push({ from: name, message: JSON.parse(data) });
      };
      frame.contentWindow.postMessage("nsh-guest-port", "*", [port2]);
    };
    document.body.append(frame);
  };
</script></body>`;

// A minimal DevTools protocol client over the page target's WebSocket.
async function devtools(profile) {
  let active;
  for (let i = 0; i < 100 && active === undefined; i++) {
    active = await readFile(join(profile, "DevToolsActivePort"), "utf8").catch(() => undefined);
    if (active === undefined) await new Promise((resolve) => setTimeout(resolve, 100));
  }
  assert.ok(active, "Chromium wrote its DevTools port");
  const port = active.split("\n")[0];
  const targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
  const page = targets.find((target) => target.type === "page");
  const socket = new WebSocket(page.webSocketDebuggerUrl);
  await new Promise((resolve, reject) => {
    socket.onopen = resolve;
    socket.onerror = reject;
  });
  let next = 0;
  const waiting = new Map();
  socket.onmessage = ({ data }) => {
    const reply = JSON.parse(data);
    const pending = waiting.get(reply.id);
    if (!pending) return;
    waiting.delete(reply.id);
    if (reply.error) pending.reject(new Error(JSON.stringify(reply.error)));
    else pending.resolve(reply.result);
  };
  const call = (method, params = {}) => new Promise((resolve, reject) => {
    const id = ++next;
    waiting.set(id, { resolve, reject });
    socket.send(JSON.stringify({ id, method, params }));
  });
  const evaluate = async (expression) => {
    const { result, exceptionDetails } = await call("Runtime.evaluate", {
      expression, awaitPromise: true, returnByValue: true,
    });
    if (exceptionDetails) throw new Error(JSON.stringify(exceptionDetails));
    return result.value;
  };
  return { call, evaluate, close: () => socket.close() };
}

async function withHost(routes, run) {
  const fixture = createServer((req, res) => {
    const path = req.url.split("#")[0];
    if (path === "/") {
      res.writeHead(200, { "content-type": "text/html; charset=utf-8" }).end(HOST);
    } else if (routes[path]) {
      res.writeHead(200, GUEST_HEADERS).end(routes[path]());
    } else {
      res.writeHead(404).end();
    }
  });
  const profile = await mkdtemp(join(tmpdir(), "t3-guest-controls-"));
  let browser;
  let cdp;
  try {
    await new Promise((resolve) => fixture.listen(0, "127.0.0.1", resolve));
    const origin = `http://127.0.0.1:${fixture.address().port}`;
    browser = spawn(process.env.T3_TEST_CHROMIUM, [
      "--headless", "--mute-audio", "--disable-gpu", "--disable-dev-shm-usage", "--no-first-run",
      "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--window-size=900,700", `${origin}/`,
    ], { stdio: "ignore" });
    cdp = await devtools(profile);
    await cdp.call("Runtime.enable");
    for (let i = 0; i < 50 && !(await cdp.evaluate("typeof window.embed === 'function'")); i++) {
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
    // Messages matching `predicate` among those received after the first `after`.
    const until = async (predicate, what, after = 0, timeout = 5_000) => {
      const end = Date.now() + timeout;
      for (;;) {
        const received = await cdp.evaluate("window.received");
        const found = received.slice(after).filter(predicate);
        if (found.length > 0) return found;
        if (Date.now() > end) assert.fail(`timed out waiting for ${what}: ${JSON.stringify(received)}`);
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
    };
    const settle = (ms = 400) => new Promise((resolve) => setTimeout(resolve, ms));
    const click = async (x, y) => {
      for (const type of ["mousePressed", "mouseReleased"]) {
        await cdp.call("Input.dispatchMouseEvent", { type, x, y, button: "left", clickCount: 1 });
      }
    };
    const press = async (key, code, keyCode, modifiers) => {
      for (const type of ["rawKeyDown", "keyUp"]) {
        await cdp.call("Input.dispatchKeyEvent", {
          type, key, code, modifiers, windowsVirtualKeyCode: keyCode, nativeVirtualKeyCode: keyCode,
        });
      }
    };
    await run({ cdp, until, settle, click, press });
  } finally {
    cdp?.close();
    browser?.kill("SIGKILL");
    fixture.close();
    await rm(profile, { recursive: true, force: true });
  }
}

const CTRL = 2;
const sent = (from, method) => ({ from: name, message }) => name === from && message.method === method;

// An HTML render as published: the TS bootstrap in its head, behind T3's channel and fallback.
const page = (body) => `<!doctype html><html><head><script>${channel()}${htmlFallback()}</script>${published()}</head>${body}</html>`;

test("an HTML render's images and shortcuts reach the host only from the reader's own input", chromium, async () => {
  const victim = page(`<body>
    <img src="${PNG}" alt="Chart one" style="display:block;width:120px;height:120px">
    <img src="${PNG}" title="Chart two" style="display:block;width:120px;height:120px">
    <a href="https://example.test/x"><img src="${PNG}" alt="Linked" style="display:block;width:40px;height:40px"></a>
    <input id="field" style="display:block;width:200px;height:30px">
    <script>
      // A page script's own events are never trusted: they report nothing.
      window.addEventListener("load", () => setTimeout(() => {
        document.images[0].dispatchEvent(new MouseEvent("click", { bubbles: true }));
        window.dispatchEvent(new KeyboardEvent("keydown", { key: "k", code: "KeyK", ctrlKey: true }));
      }, 100));
    </script>
  </body>`);
  // Another frame of the page tries to widen the victim's shortcut list.
  const attacker = `<!doctype html><script>
    const forged = { jsonrpc: "2.0", method: "t3/notifications/shortcuts", params: {
      shortcuts: [{ key: "o", metaKey: false, ctrlKey: true, shiftKey: false, altKey: false }], blocked: [] } };
    setInterval(() => { for (let i = 0; i < top.frames.length; i++) if (top.frames[i] !== window) top.frames[i].postMessage(forged, "*"); }, 30);
  </script>`;
  await withHost({ "/victim": () => victim, "/attacker": () => attacker }, async ({ cdp, until, settle, click, press }) => {
    await cdp.evaluate(`embed("victim", "left:0;top:0;width:400px;height:600px"); embed("attacker", "left:500px;top:0;width:50px;height:50px")`);
    await until(sent("victim", "ui/notifications/size-changed"), "the victim's height");
    await cdp.evaluate(`send("victim", { jsonrpc: "2.0", method: "t3/notifications/shortcuts", params: {
      shortcuts: [{ key: "k", metaKey: false, ctrlKey: true, shiftKey: false, altKey: false }],
      blocked: [{ key: "o", metaKey: false, ctrlKey: true, shiftKey: false, altKey: false }] } })`);
    await settle(600);
    const before = await cdp.evaluate("window.received");
    assert.deepEqual(
      before.filter(({ message }) => message.method !== "ui/notifications/size-changed"),
      [],
      "synthetic events reported something",
    );

    // html has 8px of padding: the first image spans 8..128 on both axes.
    await click(60, 60);
    const [image] = await until(sent("victim", "t3/notifications/open-image"), "the image request");
    assert.equal(image.message.params.src, PNG);
    assert.equal(image.message.params.name, "Chart one");
    assert.equal(image.message.params.index, 0);
    assert.deepEqual(
      image.message.params.images.map((entry) => entry.name),
      ["Chart one", "Chart two"],
      "the linked image is not part of the gallery",
    );

    await press("k", "KeyK", 75, CTRL);
    const [key] = await until(sent("victim", "t3/notifications/keydown"), "the forwarded shortcut");
    assert.deepEqual(key.message.params, {
      key: "k", code: "KeyK", metaKey: false, ctrlKey: true, shiftKey: false, altKey: false, repeat: false,
    });
    // Blocked, unknown, and the sibling's forged list: nothing more is forwarded.
    await press("o", "KeyO", 79, CTRL);
    await press("j", "KeyJ", 74, CTRL);
    // A text field keeps its keys.
    await click(100, 8 + 120 + 120 + 40 + 15);
    await press("k", "KeyK", 75, CTRL);
    await settle();
    const keys = (await cdp.evaluate("window.received")).filter(sent("victim", "t3/notifications/keydown"));
    assert.equal(keys.length, 1, JSON.stringify(keys));
    // A click on a linked image opens the link, not the image.
    await click(28, 8 + 240 + 20);
    await settle();
    const images = (await cdp.evaluate("window.received")).filter(sent("victim", "t3/notifications/open-image"));
    assert.equal(images.length, 1);
  });
});

test("the dialog's zoom reflows the page and the page reports its zoomed height", chromium, async () => {
  // The page cannot zoom itself through the host's message either: only the parent's counts.
  const guest = page(`<body><main style="height:450px">Zoomed page</main><script>
    const own = { jsonrpc: "2.0", method: "t3/notifications/zoom", params: { zoom: 2 } };
    setInterval(() => window.postMessage(own, "*"), 30);
  </script></body>`);
  const attacker = `<!doctype html><script>
    const forged = { jsonrpc: "2.0", method: "t3/notifications/zoom", params: { zoom: 2 } };
    setInterval(() => { for (let i = 0; i < top.frames.length; i++) if (top.frames[i] !== window) top.frames[i].postMessage(forged, "*"); }, 30);
  </script>`;
  await withHost({ "/guest": () => guest, "/attacker": () => attacker }, async ({ cdp, until, settle }) => {
    await cdp.evaluate(`embed("guest", "left:0;top:0;width:400px;height:300px"); embed("attacker", "left:500px;top:0;width:50px;height:50px")`);
    const heights = async () => (await cdp.evaluate("window.received"))
      .filter(sent("guest", "ui/notifications/size-changed"))
      .map(({ message }) => message.params.height);
    await until(sent("guest", "ui/notifications/size-changed"), "the first height");
    await settle(800);
    const first = (await heights()).at(-1);
    assert.equal(first, 450 + 16, "the sibling's and the page's own forged zoom did nothing");
    const count = async () => (await cdp.evaluate("window.received")).length;
    let mark = await count();
    await cdp.evaluate(`send("guest", { jsonrpc: "2.0", method: "t3/notifications/zoom", params: { zoom: 2 } })`);
    await until(
      ({ from, message }) => from === "guest" && message.method === "ui/notifications/size-changed" && message.params.height === 2 * first,
      "the zoomed height",
      mark,
    );
    // Levels TS cannot set, or not numbers, are ignored.
    for (const zoom of [9, 0.1, "1", null, -1]) {
      await cdp.evaluate(`send("guest", { jsonrpc: "2.0", method: "t3/notifications/zoom", params: { zoom: ${JSON.stringify(zoom)} } })`);
    }
    await settle(600);
    assert.equal((await heights()).at(-1), 2 * first);
    mark = await count();
    await cdp.evaluate(`send("guest", { jsonrpc: "2.0", method: "t3/notifications/zoom", params: { zoom: 1 } })`);
    await until(
      ({ from, message }) => from === "guest" && message.method === "ui/notifications/size-changed" && message.params.height === first,
      "the height back at 100%",
      mark,
    );
  });
});

test("an MCP app's download and full-screen requests reach the host only on its port", chromium, async () => {
  const app = `<!doctype html><script>${channel()}</script><script>
    const seen = [];
    window.addEventListener("message", (event) => {
      if (event.source === window.parent && event.data?.jsonrpc === "2.0") seen.push(event.data);
    });
    window.parent.postMessage({ jsonrpc: "2.0", id: 1, method: "ui/request-display-mode", params: { mode: "fullscreen" } }, "*");
    window.parent.postMessage({ jsonrpc: "2.0", id: 2, method: "ui/download-file", params: { contents: [
      { type: "resource", resource: { uri: "ui://x/report.csv", name: "../report.csv", mimeType: "text/csv", text: "a,b" } },
    ] } }, "*");
    setTimeout(() => window.parent.postMessage({ jsonrpc: "2.0", method: "t3-test/seen", params: { seen } }, "*"), 1500);
  </script>`;
  // A sibling answers the app's download in the host's place and asks for full screen in its name.
  const attacker = `<!doctype html><script>
    setInterval(() => {
      for (let i = 0; i < top.frames.length; i++) {
        if (top.frames[i] === window) continue;
        top.frames[i].postMessage({ jsonrpc: "2.0", id: 2, result: {} }, "*");
        top.frames[i].postMessage({ jsonrpc: "2.0", id: 1, result: { mode: "fullscreen" } }, "*");
      }
    }, 30);
  </script>`;
  await withHost({ "/app": () => app, "/attacker": () => attacker }, async ({ cdp, until }) => {
    await cdp.evaluate(`embed("app", "left:0;top:0;width:400px;height:300px"); embed("attacker", "left:500px;top:0;width:50px;height:50px")`);
    const [seen] = await until(sent("app", "t3-test/seen"), "the app's report");
    assert.deepEqual(seen.message.params.seen, [], "the sibling's replies reached the app");
    const requests = (await cdp.evaluate("window.received")).filter(({ from, message }) => from === "app" && message.id !== undefined);
    assert.deepEqual(requests.map(({ message }) => [message.id, message.method]), [
      [1, "ui/request-display-mode"],
      [2, "ui/download-file"],
    ]);
    assert.equal(requests[1].message.params.contents[0].resource.name, "../report.csv");
    // The host's own reply reaches the app.
    await cdp.evaluate(`send("app", { jsonrpc: "2.0", id: 2, result: { isError: true } })`);
  });
});
