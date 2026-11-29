(() => {
  const parent = window.parent;
  if (parent === window) return;
  document.addEventListener("DOMContentLoaded", () => {
    // Published snapshots already implement these messages through the port-backed parent.
    if (document.getElementById("t3-theme")) return;
    const style = document.createElement("style");
    document.head.append(style);
    function applyTheme(theme, variables) {
      if (theme !== "light" && theme !== "dark" || !variables || typeof variables !== "object") return;
      const declarations = Object.entries(variables)
        .filter(([name]) => /^--[a-z0-9-]+$/.test(name))
        .map(([name, value]) => name + ":" + String(value).replace(/[;{}<>]/g, ""));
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
