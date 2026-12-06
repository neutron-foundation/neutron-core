// The page bridge, injected at document start into the main frame of every
// page. It defines window.neutron only on allowed origins; the host checks
// the origin again, natively, for every message. The host replaces the
// three placeholder arguments at the end with JSON literals. The host checks
// the sending frame (main frame, allowed origin) from WKFrameInfo; the token
// additionally proves a message came from this closure. Same code as
// cores/webkitgtk-host/src/bridge.js apart from these comments.
(function (id, token, allowed) {
  // A sandboxed document keeps its URL but has an opaque origin.
  if (self.origin === 'null' || !allowed.includes(location.protocol + '//' + location.host)) return;
  const handlers = window.webkit && window.webkit.messageHandlers;
  const handler = handlers && handlers.neutron;
  if (!handler) return;
  const post = handler.postMessage.bind(handler);
  const listeners = new Map();
  const norm = (v) => (v === undefined ? null : v);
  const call = (msg) =>
    post(JSON.stringify(Object.assign({ token }, msg))).then(
      (r) => (r === '' || r == null ? undefined : JSON.parse(r)),
      (e) => { throw new Error(typeof e === 'string' ? e : (e && e.message) || String(e)); },
    );
  // Named with the token: a document the bridge skipped, such as a
  // sandboxed one on an allowed URL, cannot define it to receive pushes.
  Object.defineProperty(window, '__neutronDeliver_' + token, {
    value: (m) => {
      for (const l of [...(listeners.get(m.channel) || [])]) {
        try { l(m.payload); } catch (e) { setTimeout(() => { throw e; }); }
      }
    },
  });
  const neutron = Object.freeze({
    invoke: (channel, payload) => call({ type: 'invoke', channel: String(channel), payload: norm(payload) }),
    send: (channel, payload) => { call({ type: 'send', channel: String(channel), payload: norm(payload) }).catch(() => {}); },
    on: (channel, listener) => {
      if (typeof listener !== 'function') throw new TypeError('listener must be a function');
      channel = String(channel);
      if (!listeners.has(channel)) listeners.set(channel, new Set());
      listeners.get(channel).add(listener);
      return () => { listeners.get(channel).delete(listener); };
    },
    particle: Object.freeze({ id }),
  });
  Object.defineProperty(window, 'neutron', { value: neutron, enumerable: true });
})(__ID__, __TOKEN__, __ALLOWED__);
