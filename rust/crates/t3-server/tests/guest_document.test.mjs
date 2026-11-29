import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import test from "node:test";

const source = () => readFileSync(
  new URL("../src/handlers/workspace_terminal/guest_channel.js", import.meta.url),
  "utf8",
);

for (const engine of ["web", "linux"]) {
  test(`the guest channel preserves the theme and binds JSON-RPC on ${engine}`, () => {
    const nonce = engine === "web" ? "first" : null;
    const hash = `#${nonce === null ? "" : `nsh-guest=${nonce}&`}t3-theme=dark`;
    const window = new EventTarget();
    const outer = { postMessage: () => assert.fail("window transport used") };
    window.parent = outer;
    const href = `https://guest.example/asset?t3-guest=1${hash}`;
    const scrubbed = [];
    runInNewContext(source(), {
      window, MessageEvent, Object, JSON, TextEncoder,
      location: { hash, href },
      history: { replaceState: (_, __, url) => scrubbed.push(url) },
    });
    assert.deepEqual(scrubbed, nonce === null ? [] : ["https://guest.example/asset?t3-guest=1#t3-theme=dark"]);
    const request = { jsonrpc: "2.0", id: 1, method: "ui/initialize" };
    window.parent.postMessage(request, "*");
    const posted = [];
    const port = { postMessage: (msg) => posted.push(msg) };
    const offer = (sender, candidate) => window.dispatchEvent(Object.defineProperty(Object.assign(new Event("message"), {
      source: sender, data: "nsh-guest-port", ports: [candidate],
    }), "isTrusted", { value: true }));
    offer({}, { postMessage: () => assert.fail("accepted a foreign port") });
    offer(engine === "web" ? outer : window, port);
    offer(outer, { postMessage: () => assert.fail("accepted a second port") });
    assert.equal(posted[0].nshGuestHello, nonce);
    assert.deepEqual(JSON.parse(posted[1]), request);
    const received = [];
    window.addEventListener("message", (event) => {
      assert.equal(event.source, window.parent);
      received.push(event.data);
    });
    port.onmessage({ data: { nshGuestNonce: "next" } });
    const reply = { jsonrpc: "2.0", id: 1, result: {} };
    port.onmessage({ data: reply });
    assert.deepEqual(received, [reply]);
  });
}

test("an opaque Chromium guest runs both T3 document protocols", { skip: !process.env.T3_TEST_CHROMIUM }, async () => {
  const { execFile } = await import("node:child_process");
  const { createServer } = await import("node:http");
  const { mkdtemp, rm } = await import("node:fs/promises");
  const { tmpdir } = await import("node:os");
  const { join } = await import("node:path");
  const { promisify } = await import("node:util");
  const bootstrap = source();
  const htmlBootstrap = readFileSync(new URL("../src/handlers/workspace_terminal/guest_html.js", import.meta.url), "utf8");
  const fixture = createServer((req, res) => {
    res.setHeader("content-type", "text/html; charset=utf-8");
    if (req.url === "/mcp") {
      res.end(`<!doctype html><script>${bootstrap}</script><script>
        window.addEventListener("message", (e) => {
          if (e.source !== window.parent || e.data?.id !== 1) return;
          window.parent.postMessage({jsonrpc:"2.0",method:"ready",params:{scheme: location.hash, isolated: self.origin === "null"},}, "*");
        });
        window.parent.postMessage({jsonrpc:"2.0",id:1,method:"ui/initialize"}, "*");
        </script>`);
    } else if (req.url === "/html") {
      res.end(`<!doctype html><script>${bootstrap}${htmlBootstrap}</script><main style="height: 450px">HTML render</main>`);
    } else {
      res.end(`<!doctype html><body><output id="mcp-result"></output><output id="html-result"></output><script>
        for (const name of ["mcp", "html"]) {
          const frame = document.createElement("iframe");
          frame.setAttribute("sandbox", "allow-scripts");
          frame.setAttribute("credentialless", "");
          frame.src = "/" + name + "#nsh-guest=" + name + "&t3-theme=dark";
          frame.onload = () => {
            const { port1, port2 } = new MessageChannel();
            let open = false;
            port1.onmessage = ({data}) => {
              if (!open) {
                open = data.nshGuestHello === name;
                if (open) port1.postMessage({nshGuestNonce:"unused"});
                return;
              }
              const rpc = JSON.parse(data);
              if (rpc.method === "ui/initialize") port1.postMessage({jsonrpc:"2.0",id:rpc.id,result:{}});
              if (rpc.method === "ready" && rpc.params.scheme === "#t3-theme=dark" && rpc.params.isolated) {
                document.getElementById("mcp-result").textContent = "MCP port ready";
              }
              if (rpc.method === "ui/notifications/size-changed" && rpc.params.height >= 450) {
                document.getElementById("html-result").textContent = "HTML port ready";
              }
            };
            frame.contentWindow.postMessage("nsh-guest-port", "*", [port2]);
          };
          document.body.append(frame);
        }
      </script>`);
    }
  });
  const profile = await mkdtemp(join(tmpdir(), "t3-guest-documents-"));
  try {
    await new Promise((resolve) => fixture.listen(0, "127.0.0.1", resolve));
    const address = fixture.address();
    const { stdout } = await promisify(execFile)(process.env.T3_TEST_CHROMIUM, [
      "--headless", "--mute-audio", "--disable-gpu", "--disable-dev-shm-usage", "--no-first-run",
      `--user-data-dir=${profile}`, "--virtual-time-budget=5000", "--dump-dom", `http://127.0.0.1:${address.port}/`,
    ], { timeout: 20_000 });
    assert.match(stdout, /<output id="mcp-result">MCP port ready<\/output>/);
    assert.match(stdout, /<output id="html-result">HTML port ready<\/output>/);
  } finally {
    fixture.close();
    await rm(profile, { recursive: true, force: true });
  }
});
