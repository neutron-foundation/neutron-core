// The page bridge, added with AddScriptToExecuteOnDocumentCreated. It defines
// window.neutron only in the main frame of allowed origins; the host checks
// the sender's origin (args.Source) and the token again, natively, for every
// message. The host replaces the three placeholder arguments at the end with
// JSON literals.
(function (id, token, allowed) {
  if (window !== window.top) {
    // A particle document is same-origin with a particle page above it, so
    // it could use that page's window.neutron; one framed below a foreign
    // frame stops before its scripts run.
    const ancestors = Array.from(location.ancestorOrigins || []);
    if (location.origin === 'particle://app' && ancestors.some((o) => !allowed.includes(o))) {
      window.stop();
      document.open();
      document.close();
    }
    return;
  }
  // A sandboxed document keeps its URL but has an opaque origin.
  if (self.origin === 'null' || !allowed.includes(location.protocol + '//' + location.host)) return;
  const wv = window.chrome && window.chrome.webview;
  if (!wv) return;
  const post = wv.postMessage.bind(wv);
  // Tells the host this document has the bridge, so it posts replies and
  // pushes here; a document the bridge skipped, such as a sandboxed one on
  // an allowed URL, never says so.
  post(JSON.stringify({ type: 'ready', token }));
  const listeners = new Map();
  const pending = new Map();
  let nextId = 1;
  const norm = (v) => (v === undefined ? null : v);
  // The host answers invokes and delivers ipc.send with PostWebMessageAsJson.
  wv.addEventListener('message', (e) => {
    const m = e.data;
    if (!m || typeof m !== 'object') return;
    if (m.type === 'reply' && pending.has(m.id)) {
      const p = pending.get(m.id);
      pending.delete(m.id);
      if ('error' in m) p.reject(new Error(m.error));
      else p.resolve(m.value);
    } else if (m.type === 'push') {
      for (const l of [...(listeners.get(m.channel) || [])]) {
        try { l(m.payload); } catch (err) { setTimeout(() => { throw err; }); }
      }
    }
  });
  const neutron = Object.freeze({
    invoke: (channel, payload) => new Promise((resolve, reject) => {
      const rid = nextId++;
      pending.set(rid, { resolve, reject });
      post(JSON.stringify({ token, type: 'invoke', id: rid, channel: String(channel), payload: norm(payload) }));
    }),
    send: (channel, payload) => { post(JSON.stringify({ token, type: 'send', channel: String(channel), payload: norm(payload) })); },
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
