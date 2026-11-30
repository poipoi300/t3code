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
  const { defineProperty, getOwnPropertyDescriptor, hasOwn } = Object;
  const stringify = JSON.stringify;
  // `length` is a getter on %TypedArray%.prototype: a page could hook it once it runs.
  const byteLength = getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), "length").get;
  const addListener = EventTarget.prototype.addEventListener;
  const dispatch = EventTarget.prototype.dispatchEvent;
  const stopImmediate = Event.prototype.stopImmediatePropagation;
  const postToPort = MessagePort.prototype.postMessage;
  const setOnMessage = getOwnPropertyDescriptor(MessagePort.prototype, "onmessage").set;
  const encode = TextEncoder.prototype.encode;
  const Message = MessageEvent;
  // Objects the channel keeps or hands to built-ins have no prototype: a page that hooks
  // Object.prototype or Array.prototype after this script ran must find nothing to hook on them.
  const readers = { __proto__: null };
  for (const name of ["data", "source", "ports"]) {
    readers[name] = getOwnPropertyDescriptor(Message.prototype, name)?.get;
  }
  // A synthetic event without these accessors (and only that) falls back to its own property.
  const read = (event, name) => {
    try { return apply(readers[name], event, []); } catch { return event[name]; }
  };
  const limit = 256 * 1024;
  const encoder = new TextEncoder();
  const pending = { __proto__: null };
  let queued = 0;
  let pendingBytes = 0;
  let port;
  const parent = Object.freeze({
    postMessage(message) {
      if (message?.jsonrpc !== "2.0") return;
      let text;
      try { text = stringify(message); } catch { return; }
      if (typeof text !== "string" || text.length > limit) return;
      const bytes = apply(byteLength, apply(encode, encoder, [text]), []);
      if (bytes > limit) return;
      if (port) apply(postToPort, port, [text]);
      else if (queued < 16 && pendingBytes + bytes <= limit) {
        pending[queued++] = text;
        pendingBytes += bytes;
      }
    },
  });
  // Legacy HTML snapshots and MCP SDKs send to window.parent. Expose only port-backed postMessage.
  defineProperty(window, "parent", { value: parent });
  // First in the capture phase, ahead of every script of the document, stored snapshots included:
  // other frames of a web page can post to this window, and only the embedding parent and the window
  // itself may reach the document's listeners. Only events the browser delivers are screened: they are
  // trusted, and a page's own synthetic events (ours from the port included) never are, so they cannot
  // come from another frame and keep reaching the page's listeners.
  apply(addListener, window, ["message", (event) => {
    if (event.isTrusted !== true) return;
    const source = read(event, "source");
    if (source !== outer && source !== window && source !== parent) apply(stopImmediate, event, []);
  }, true]);
  apply(addListener, window, ["message", (event) => {
    if (!event.isTrusted || read(event, "data") !== "nsh-guest-port" || read(event, "ports").length !== 1) return;
    const source = read(event, "source");
    if (source !== outer && source !== window) return;
    // No offer reaches the document, a second one included: it carries a live port.
    apply(stopImmediate, event, []);
    // The web offers from the parent and names a nonce; only WebKitGTK's isolated world, which names
    // none, offers from this window. A document must not hand itself the nonce.
    if (port || (nonce !== null && source !== outer)) return;
    port = read(event, "ports")[0];
    apply(setOnMessage, port, [(event) => {
      const data = read(event, "data");
      // Own properties only: a page's Object.prototype getter would otherwise see each reply.
      if (data == null || hasOwn(data, "nshGuestNonce") || !hasOwn(data, "jsonrpc") || data.jsonrpc !== "2.0") return;
      // MessageEvent accepts only Window/MessagePort as source; the SDK compares it to its transport target.
      const message = new Message("message", { __proto__: null, data, origin: "null" });
      defineProperty(message, "source", { __proto__: null, value: parent });
      apply(dispatch, window, [message]);
    }]);
    apply(postToPort, port, [{ nshGuestHello: nonce }]);
    for (let i = 0; i < queued; i++) apply(postToPort, port, [pending[i]]);
    queued = 0;
    pendingBytes = 0;
  }, true]);
})();
