(() => {
  const [first, ...own] = location.hash.slice(1).split("&");
  const nonce = first.startsWith("nsh-guest=") ? first.slice(10) : null;
  if (nonce !== null) {
    history.replaceState(history.state, "", location.href.split("#")[0] + (own.length ? "#" + own.join("&") : ""));
  }

  const outer = window.parent;
  if (outer === window) return;
  // Capture every built-in used below now, before any document script runs: a script could
  // otherwise hook these to read the port or the next nonce as they pass through.
  const apply = Reflect.apply;
  const { defineProperty, getOwnPropertyDescriptor } = Object;
  const stringify = JSON.stringify;
  const addListener = EventTarget.prototype.addEventListener;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const stopImmediate = Event.prototype.stopImmediatePropagation;
  const postToPort = MessagePort.prototype.postMessage;
  const setOnMessage = getOwnPropertyDescriptor(MessagePort.prototype, "onmessage").set;
  const encode = TextEncoder.prototype.encode;
  const Message = MessageEvent;
  const readers = {};
  for (const name of ["data", "source", "ports"]) {
    readers[name] = getOwnPropertyDescriptor(Message.prototype, name)?.get;
  }
  // A synthetic event without these accessors (and only that) falls back to its own property.
  const read = (event, name) => {
    try { return apply(readers[name], event, []); } catch { return event[name]; }
  };
  const limit = 256 * 1024;
  const encoder = new TextEncoder();
  const pending = [];
  let pendingBytes = 0;
  let port;
  let delivering = null;
  const parent = Object.freeze({
    postMessage(message) {
      if (message?.jsonrpc !== "2.0") return;
      let text;
      try { text = stringify(message); } catch { return; }
      if (typeof text !== "string" || text.length > limit) return;
      const bytes = apply(encode, encoder, [text]).length;
      if (bytes > limit) return;
      if (port) apply(postToPort, port, [text]);
      else if (pending.length < 16 && pendingBytes + bytes <= limit) {
        pending.push(text);
        pendingBytes += bytes;
      }
    },
  });
  // Legacy HTML snapshots and MCP SDKs send to window.parent. Expose only port-backed postMessage.
  defineProperty(window, "parent", { value: parent });
  // First in the capture phase, ahead of every script of the document, stored snapshots included:
  // other frames of a web page can post to this window, and only the embedding parent, the window
  // itself and our own port deliveries may reach the document's listeners.
  apply(addListener, window, ["message", (event) => {
    if (event === delivering) return;
    const source = read(event, "source");
    if (source !== outer && source !== window && source !== parent) apply(stopImmediate, event, []);
  }, true]);
  apply(addListener, window, ["message", (event) => {
    if (port || !event.isTrusted || read(event, "data") !== "nsh-guest-port" || read(event, "ports").length !== 1) return;
    const source = read(event, "source");
    if (source !== outer && source !== window) return;
    apply(stopImmediate, event, []);
    port = read(event, "ports")[0];
    apply(setOnMessage, port, [(event) => {
      const data = read(event, "data");
      if (data?.nshGuestNonce !== undefined || data?.jsonrpc !== "2.0") return;
      // MessageEvent accepts only Window/MessagePort as source; the SDK compares it to its transport target.
      const message = new Message("message", { data, origin: "null" });
      defineProperty(message, "source", { value: parent });
      delivering = message;
      try { apply(dispatch, window, [message]); } finally { delivering = null; }
    }]);
    apply(postToPort, port, [{ nshGuestHello: nonce }]);
    for (const text of pending) apply(postToPort, port, [text]);
    pending.length = 0;
    pendingBytes = 0;
  }, true]);
})();
