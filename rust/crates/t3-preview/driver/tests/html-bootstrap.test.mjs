import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { injectHtmlRenderBootstrap, themeValueOk } from "../html-bootstrap.mjs";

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

// LOW-6 of the T06 re-review: an unbalanced quote, parenthesis or bracket survived the denylist and
// swallowed the `}` that closes `:root` plus the base sheet that follows it.
const BALANCED_PAIRS = ['"', "'", "(", "[", "rgb(", 'rgb("', "calc(", "a\"b", "'a\"", "\"a'"];

test("a theme value with an unbalanced delimiter is dropped before it can swallow the base sheet", () => {
  for (const hostile of BALANCED_PAIRS) {
    const { style, send, parent } = load();
    send(parent, { "--a": hostile, "--background": "#224466" });
    assert.doesNotMatch(style.textContent, /--a:/, hostile);
    assert.match(style.textContent, /--background:#224466;}html\{box-sizing:border-box;padding:8px/, hostile);
  }
});

test("the initial fragment cannot swallow the base sheet either", () => {
  for (const hostile of BALANCED_PAIRS) {
    const theme = { appearance: "dark", variables: { "--a": hostile, "--background": "#224466" } };
    const { style } = load({ hash: "#t3-theme=" + encodeURIComponent(JSON.stringify(theme)) });
    assert.doesNotMatch(style.textContent, /--a:/, hostile);
    assert.match(style.textContent, /--background:#224466;}html\{box-sizing:border-box/, hostile);
  }
});

test("only colour functions may be called in a theme value", () => {
  for (const ok of ["rgb(1 2 3)", "RGBA(1, 2, 3, 0.5)", "hsl(0 0% 0%)", "hwb(0 0% 0%)", "lab(1 2 3)", "lch(1 2 3)",
    "oklab(1 2 3)", "oklch(0.7 0.1 250 / 50%)", "color(srgb 1 0 0)", "light-dark(#fff, #000)",
    "color-mix(in oklab, rgb(1 2 3) 40%, light-dark(#111, white))"]) {
    assert.equal(themeValueOk(ok), true, ok);
  }
  for (const bad of ["calc(1px + 2px)", "var(--x)", "env(x)", "attr(a)", "url(x)", "u rl(x)", "rgb (1 2 3)",
    "rgb(1 2 3))", "rgb(rgb(rgb(rgb(rgb(1)))))", "-webkit-image-set(x)", "1rgb(1)", "rgb(1)(2)", "image-set(x)"]) {
    assert.equal(themeValueOk(bad), false, bad);
  }
});

test("the allowlist accepts the value shapes T3 sends and nothing that can end a declaration", () => {
  for (const ok of ["#0a0a0a", "#fff", "#12345678", "transparent", "currentColor", "0.625rem", "8px", "0", "-1.5em",
    '-apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif',
    '"SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace', "'Fira Code', monospace"]) {
    assert.equal(themeValueOk(ok), true, ok);
  }
  for (const bad of ["", " ", "red;", "red}", "{red", "<x>", "a[0]", "a\\b", "red /* x */", "a/b", "@import x", "red!important",
    'a"b;c"', '"unterminated', '"a(b"', '"a\\"', "a:b", "a=b", "\u0000", "é", "x".repeat(600), 7, null, undefined, {}]) {
    assert.equal(themeValueOk(bad), false, String(bad));
  }
});
