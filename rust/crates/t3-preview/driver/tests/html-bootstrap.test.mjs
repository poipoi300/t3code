import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { injectHtmlRenderBootstrap } from "../html-bootstrap.mjs";

const asset = readFileSync(new URL("../../assets/bootstrap.html", import.meta.url), "utf8");
const darkFragment = readFileSync(new URL("../../assets/dark-fragment.txt", import.meta.url), "utf8").trim();
const script = /<script>([\s\S]*)<\/script>$/.exec(asset)[1];

// Run the published bootstrap against a minimal DOM and return the pieces a test drives.
function load({ hash = "", parent = { postMessage() {} } } = {}) {
  const window = new EventTarget();
  window.parent = parent;
  const style = { textContent: "" };
  const document = new EventTarget();
  document.getElementById = (id) => (id === "t3-theme" ? style : null);
  document.documentElement = {};
  runInNewContext(script, {
    window,
    document,
    style,
    location: { hash, pathname: "/page", search: "", href: "https://guest.example/page" + hash },
    history: { state: null, replaceState() {} },
    URL,
    setTimeout,
  });
  const send = (source, variables, theme = "dark") =>
    window.dispatchEvent(Object.assign(new Event("message"), {
      source,
      data: { jsonrpc: "2.0", method: "ui/notifications/host-context-changed", params: { theme, styles: { variables } } },
    }));
  return { style, send, window, parent };
}

test("the baked bootstrap is what the generator emits", () => {
  assert.ok(injectHtmlRenderBootstrap("<head></head>").includes(asset));
});

test("theme updates come only from the embedding parent", () => {
  const { style, send, parent } = load();
  send({}, { "--background": "#ff0000" });
  assert.doesNotMatch(style.textContent, /ff0000/);
  send(parent, { "--background": "#123456" });
  assert.match(style.textContent, /--background:#123456;/);
});

test("theme values that can fetch resources are dropped, the rest kept", () => {
  const { style, send, parent } = load();
  for (const hostile of [
    "url(https://evil.example/a)",
    "URL( https://evil.example/a )",
    "\\75rl(https://evil.example/a)",
    "image-set(\"https://evil.example/a\" 1x)",
    "-webkit-image-set(url(x) 1x)",
    "image(\"x\")",
    "src(\"x\")",
    "cross-fade(url(x), red)",
    "element(#x)",
    "paint(x)",
    "@import \"https://evil.example/a\"",
    "red /* url( */",
  ]) {
    send(parent, { "--background": hostile, "--foreground": "#abcdef" });
    assert.doesNotMatch(style.textContent, /--background:/, hostile);
    assert.match(style.textContent, /--foreground:#abcdef;/, hostile);
  }
});

test("the initial fragment is held to the same rules", () => {
  const theme = { appearance: "dark", variables: { "--background": "url(https://evil.example/a)", "--foreground": "#abcdef" } };
  const { style } = load({ hash: "#t3-theme=" + encodeURIComponent(JSON.stringify(theme)) });
  assert.doesNotMatch(style.textContent, /--background:/);
  assert.match(style.textContent, /--foreground:#abcdef;/);
});

test("every value T3 itself sends is still applied", () => {
  const theme = JSON.parse(decodeURIComponent(darkFragment.slice("#t3-theme=".length)));
  theme.variables["--font-sans"] = '-apple-system, "Segoe UI", system-ui, sans-serif';
  theme.variables["--radius"] = "0.625rem";
  theme.variables["--ring"] = "oklch(0.7 0.1 250 / 50%)";
  theme.variables["--card"] = "rgb(1 2 3)";
  theme.variables["--muted"] = "color-mix(in srgb, #111 40%, white)";
  const { style } = load({ hash: "#t3-theme=" + encodeURIComponent(JSON.stringify(theme)) });
  for (const [name, value] of Object.entries(theme.variables)) {
    assert.ok(style.textContent.includes(`${name}:${value};`), name);
  }
});
