(() => {
  const parent = window.parent;
  if (parent === window) return;
  // theme-value:begin
  function themeValueOk(value) {
    if (typeof value !== "string" || value.trim() === "" || value.length > 512) return false;
    var depth = 0;
    var name = "";
    for (var i = 0; i < value.length; i++) {
      var c = value.charAt(i);
      if (c === '"' || c === "'") {
        var end = value.indexOf(c, i + 1);
        if (depth > 0 || end < 0 || !/^[A-Za-z0-9 _.+-]*$/.test(value.slice(i + 1, end))) return false;
        i = end;
        name = "";
      } else if (c === "(") {
        if (depth >= 4 || !/^(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color|color-mix|light-dark)$/i.test(name)) return false;
        depth++;
        name = "";
      } else if (c === ")") {
        if (depth === 0) return false;
        depth--;
        name = "";
      } else if (/[A-Za-z0-9_-]/.test(c)) {
        name += c;
      } else if (/[ \t\r\n#%.,+]/.test(c) || (c === "/" && depth > 0)) {
        name = "";
      } else {
        return false;
      }
    }
    return depth === 0;
  }
  // theme-value:end
  // The full-screen dialog's zoom (TS sets `zoom` on the frame's container, HtmlRenderDialog.tsx).
  // A native guest view cannot be scaled from outside, so the document zooms its own root: it lays
  // out at its width / zoom and is drawn zoom times larger, and reports its height zoomed. Published
  // snapshots take it too, so this is not behind their own bootstrap below.
  window.addEventListener("message", (event) => {
    const data = event.data;
    if (event.source !== parent || data?.jsonrpc !== "2.0" || data.method !== "t3/notifications/zoom") return;
    const zoom = data.params?.zoom;
    if (typeof zoom !== "number" || !(zoom >= 0.5 && zoom <= 2)) return;
    document.documentElement.style.zoom = zoom === 1 ? "" : String(zoom);
  });
  document.addEventListener("DOMContentLoaded", () => {
    // Published snapshots already implement these messages through the port-backed parent.
    if (document.getElementById("t3-theme")) return;
    const style = document.createElement("style");
    document.head.append(style);
    function applyTheme(theme, variables) {
      if (theme !== "light" && theme !== "dark" || !variables || typeof variables !== "object") return;
      const declarations = Object.entries(variables)
        .map(([name, value]) => [name, String(value)])
        .filter(([name, value]) => /^--[a-z0-9-]+$/.test(name) && themeValueOk(value))
        .map(([name, value]) => name + ":" + value);
      style.textContent = ":root{color-scheme:" + theme + ";" + declarations.join(";") + "}";
    }
    try {
      const initial = JSON.parse(new URLSearchParams(location.hash.slice(1)).get("t3-theme"));
      if (initial) applyTheme(initial.appearance, initial.variables);
    } catch {}
    window.addEventListener("message", (event) => {
      if (event.source !== parent || event.data?.method !== "ui/notifications/host-context-changed") return;
      const params = event.data.params;
      applyTheme(params?.theme, params?.styles?.variables);
    });
    const send = (method, params, id) => parent.postMessage({ jsonrpc: "2.0", method, params, id }, "*");
    let height;
    function measure() {
      const root = document.documentElement;
      const next = Math.ceil(root.scrollHeight > root.clientHeight ? root.scrollHeight : root.getBoundingClientRect().height);
      if (height === next) return;
      height = next;
      send("ui/notifications/size-changed", { height });
    }
    const observer = new ResizeObserver(measure);
    observer.observe(document.documentElement);
    if (document.body) observer.observe(document.body);
    measure();
    let nextLink = 0;
    document.addEventListener("click", (event) => {
      const link = event.isTrusted && event.composedPath().find((element) => element?.matches?.("a[href]"));
      if (!link) return;
      // The attribute, not link.href: an SVG anchor's href is an SVGAnimatedString object.
      let url;
      try { url = new URL(link.getAttribute("href"), document.baseURI); } catch { return; }
      if (!/^https?:$/.test(url.protocol) || url.href.split("#")[0] === location.href.split("#")[0]) return;
      event.preventDefault();
      send("ui/open-link", { url: url.href }, "t3-link-" + (++nextLink));
    }, true);
  }, { once: true });
})();
