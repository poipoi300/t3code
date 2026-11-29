import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { createRequire } from "node:module";
import { test } from "node:test";

const require = createRequire(new URL("../../../../apps/web/package.json", import.meta.url));
const { chromium } = require("playwright");
const bridge = readFileSync(
  new URL("../src/screens/thread/rows/embed/guest_bridge.html", import.meta.url),
  "utf8",
);
const bootstrapSource = readFileSync(
  new URL("../../t3-server/src/handlers/workspace_terminal/mcp_app_document.rs", import.meta.url),
  "utf8",
);
const bootstrap = /const CHANNEL_BOOTSTRAP: &str = r#"(.*?)"#;/s.exec(bootstrapSource)?.[1];
assert.ok(bootstrap);
const nsh = readFileSync(process.env.T3_NSH_WEB_SOURCE, "utf8");

function documentWithBridge(config) {
  return (
    "<!doctype html><body>" +
    bridge.replace("__T3_GUEST_CONFIG__", JSON.stringify(config).replaceAll("<", "\\u003c"))
  );
}

test("NSH web guests isolate origins and instances, bound ingress, and revoke on navigation", async () => {
  const browser = await chromium.launch({
    executablePath: process.env.T3_TEST_CHROMIUM,
    args: ["--mute-audio"],
  });
  const cookiesReceivedByGuests = [];
  const server = createServer((request, response) => {
    const path = new URL(request.url, "http://127.0.0.1").pathname;
    if (path === "/nsh.js") {
      response.writeHead(200, { "Content-Type": "text/javascript" });
      response.end(nsh + "\nexport { Player };");
      return;
    }
    if (path === "/guest-a" || path === "/guest-b" || path === "/html" || path === "/replacement") {
      cookiesReceivedByGuests.push(request.headers.cookie ?? "");
      response.writeHead(200, {
        "Content-Type": "text/html",
        "Content-Security-Policy": "sandbox allow-scripts allow-forms",
      });
      response.end(
        "<!doctype html>" +
          (path.startsWith("/guest") ? bootstrap : "") +
          '<script>window.received=[];addEventListener("message",e=>{if(e.source===parent)received.push(e.data)})</script>' +
          (path === "/html"
            ? '<script>parent.postMessage({jsonrpc:"2.0",id:"startup",method:"ping"},"*")</script>'
            : "") +
          (path === "/replacement" ? '<img src="/held-image">' : "") +
          "<p>Guest preview</p>",
      );
      return;
    }
    response.writeHead(200, {
      "Content-Type": "text/html",
      "Content-Security-Policy": "frame-ancestors 'none'",
      "X-Frame-Options": "DENY",
    });
    response.end("<!doctype html><body>");
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const base = "http://127.0.0.1:" + server.address().port;
  try {
    const page = await browser.newPage();
    await page
      .context()
      .addCookies([{ url: base, name: "test-session", value: "fixture", httpOnly: true }]);
    assert.equal((await page.context().cookies(base))[0]?.value, "fixture");
    await page.addInitScript(() => Object.defineProperty(performance, "now", { value: () => 0 }));
    await page.goto(base);
    await page.evaluate(
      async (documents) => {
        const { Player } = await import("/nsh.js");
        const player = Object.create(Player.prototype);
        const views = new Map();
        window.messages = [];
        window.hostSecret = "dummy test value";
        player.view = (id) => views.get(id);
        player.event = (id, kind, { data }) => {
          if (kind === "onMessage") messages.push([id, data]);
        };
        window.toGuest = (id, data) => views.get(id)._frameEl.contentWindow.postMessage(data, "*");
        for (const [id, html] of documents.entries()) {
          const frame = document.createElement("iframe");
          const view = { _id: id, _frameEl: frame, _events: new Set(["onMessage"]) };
          views.set(id, view);
          frame.addEventListener("load", () => {
            player.webLoaded(view);
            toGuest(id, "T");
          });
          player.op_web(["web", id, null, html, null, null, null, true, true]);
          document.body.append(frame);
        }
      },
      ["/guest-a", "/guest-b", "/html"].map((path) =>
        documentWithBridge({
          url: base + path,
          title: path,
          permissions: "",
          mcp: path.startsWith("/guest"),
          bytes: 256 * 1024,
          burst: 32,
          rate: 60,
          downloadBytes: 25 * 1024 * 1024,
        }),
      ),
    );
    const guest = (path) => page.frame({ url: (url) => new URL(url).pathname === path });
    for (const path of ["/guest-a", "/guest-b", "/html"]) {
      if (!guest(path)) {
        await page.waitForEvent("framenavigated", { predicate: (frame) => guest(path) === frame });
      }
    }
    const a = guest("/guest-a");
    const b = guest("/guest-b");
    const html = guest("/html");
    for (const frame of [a, b, html]) {
      await frame.waitForLoadState();
      assert.deepEqual(
        await frame.evaluate(() => {
          const denied = (read) => {
            try {
              read();
              return false;
            } catch (error) {
              return error.name === "SecurityError";
            }
          };
          return {
            opaque: self.origin === "null",
            noBridge: typeof window.nsh === "undefined" && denied(() => parent.nsh),
            noHostData: denied(() => top.hostSecret),
            noTopNavigation: denied(() => {
              top.location.hash = "guest";
            }),
          };
        }),
        { opaque: true, noBridge: true, noHostData: true, noTopNavigation: true },
      );
    }
    assert.equal(page.url(), base + "/");
    assert.deepEqual(cookiesReceivedByGuests, ["", "", ""]);
    await page.waitForFunction(() =>
      messages.some(([id, message]) => id === 2 && message.includes("startup")),
    );
    await a.evaluate(() => {
      top.frames[1].postMessage({ jsonrpc: "2.0", id: "wrong-instance", method: "ping" }, "*");
      parent.postMessage(
        { jsonrpc: "2.0", id: "oversized", method: "ping", padding: "x".repeat(256 * 1024) },
        "*",
      );
      parent.postMessage({ jsonrpc: "2.0", id: "ping-a", method: "ping" }, "*");
    });
    await b.evaluate(() =>
      parent.postMessage({ jsonrpc: "2.0", id: "ping-b", method: "ping" }, "*"),
    );
    await page.waitForFunction(
      () =>
        messages.some(([id, message]) => id === 0 && message.includes("ping-a")) &&
        messages.some(([id, message]) => id === 1 && message.includes("ping-b")),
    );
    assert.equal(
      await page.evaluate(() => messages.find(([, message]) => message.includes("ping-b"))[1][0]),
      "0",
    );
    await b.getByText("Guest preview").click();
    await b.evaluate(() =>
      parent.postMessage({ jsonrpc: "2.0", id: "clicked", method: "ping" }, "*"),
    );
    await page.waitForFunction(() =>
      messages.some(
        ([id, message]) => id === 1 && message.startsWith("1") && message.includes("clicked"),
      ),
    );
    await page.evaluate(() => toGuest(0, 'P{"jsonrpc":"2.0","id":"reply-a","result":{}}'));
    await a.waitForFunction(() => received.some((message) => message.id === "reply-a"));
    assert.deepEqual(await b.evaluate(() => received), []);
    assert.equal(
      await page.evaluate(() =>
        messages.some(([, message]) => /wrong-instance|oversized/.test(message)),
      ),
      false,
    );

    await a.evaluate(() => {
      for (let id = 0; id < 100; ++id)
        parent.postMessage({ jsonrpc: "2.0", id: "burst-" + id, method: "ping" }, "*");
    });
    // The frozen bridge clock permits 30 more events after the oversized input and ping.
    await page.waitForFunction(
      () => messages.filter(([, message]) => message.includes("burst-")).length === 30,
    );
    assert.equal(
      await page.evaluate(() => messages.some(([, message]) => message.includes("burst-30"))),
      false,
    );

    await html.evaluate(() => {
      window.kept = 42;
    });
    await page.evaluate(() => toGuest(2, "Z1.5"));
    await page
      .frameLocator("iframe")
      .nth(2)
      .locator("iframe")
      .evaluate((frame) => {
        if (frame.style.transform !== "scale(1.5)")
          throw Error("Zoom did not reach the retained iframe");
      });
    assert.equal(await html.evaluate(() => window.kept), 42);

    const saved = page.waitForEvent("download");
    await page.evaluate(() => {
      toGuest(1, 'D{"name":"report.txt","mime":"text/plain","size":4}');
      toGuest(1, "C" + btoa("data"));
      toGuest(1, "F");
    });
    const download = await saved;
    assert.equal(download.suggestedFilename(), "report.txt");
    assert.equal(readFileSync(await download.path(), "utf8"), "data");

    let releaseImage;
    const imageHeld = new Promise((resolve) => {
      releaseImage = resolve;
    });
    await page.route("**/held-image", async (route) => {
      await imageHeld;
      await route.abort();
    });
    try {
      await a.evaluate((url) => {
        location.href = url;
      }, base + "/replacement");
      await a.waitForURL("**/replacement", { waitUntil: "domcontentloaded" });
      await page.evaluate(() => {
        toGuest(0, 'P{"jsonrpc":"2.0","id":"late","result":{"private":"original document"}}');
        toGuest(1, 'P{"jsonrpc":"2.0","id":"control","result":{}}');
      });
      await b.waitForFunction(() => received.some((message) => message.id === "control"));
      assert.deepEqual(await a.evaluate(() => received), []);
    } finally {
      releaseImage();
    }
    await page.waitForFunction(() => messages.some(([id, message]) => id === 0 && message === "X"));
  } finally {
    await browser.close();
    await new Promise((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});
