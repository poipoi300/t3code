(() => {
  const [first, ...own] = location.hash.slice(1).split("&");
  const nonce = first.startsWith("nsh-guest=") ? first.slice(10) : null;
  if (nonce !== null) {
    history.replaceState(history.state, "", location.href.split("#")[0] + (own.length ? "#" + own.join("&") : ""));
  }

  const outer = window.parent;
  if (outer === window) return;
  const limit = 256 * 1024;
  const encoder = new TextEncoder();
  const pending = [];
  let pendingBytes = 0;
  let port;
  const parent = Object.freeze({
    postMessage(message) {
      if (message?.jsonrpc !== "2.0") return;
      let text;
      try { text = JSON.stringify(message); } catch { return; }
      if (typeof text !== "string" || text.length > limit) return;
      const bytes = encoder.encode(text).length;
      if (bytes > limit) return;
      if (port) port.postMessage(text);
      else if (pending.length < 16 && pendingBytes + bytes <= limit) {
        pending.push(text);
        pendingBytes += bytes;
      }
    },
  });
  // Legacy HTML snapshots and MCP SDKs send to window.parent. Expose only port-backed postMessage.
  Object.defineProperty(window, "parent", { value: parent });
  window.addEventListener("message", (event) => {
    if (port || !event.isTrusted || event.data !== "nsh-guest-port" || event.ports.length !== 1 ||
        (event.source !== outer && event.source !== window)) return;
    event.stopImmediatePropagation();
    port = event.ports[0];
    port.onmessage = ({ data }) => {
      if (data?.nshGuestNonce !== undefined || data?.jsonrpc !== "2.0") return;
      // MessageEvent accepts only Window/MessagePort as source; the SDK compares it to its transport target.
      const message = new MessageEvent("message", { data, origin: "null" });
      Object.defineProperty(message, "source", { value: parent });
      window.dispatchEvent(message);
    };
    port.postMessage({ nshGuestHello: nonce });
    for (const text of pending) port.postMessage(text);
    pending.length = 0;
    pendingBytes = 0;
  }, true);
})();
