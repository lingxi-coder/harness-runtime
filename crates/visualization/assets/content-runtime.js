// LingXi content runtime, inlined ahead of the author fragment.
//
// The document runs in an opaque-origin sandbox. Its only channel out is the
// MessagePort the parent shell transfers once; this file exposes that channel
// as the `lingxi` global and reports the document height for auto-sizing.
(() => {
  "use strict";

  const boot = window.__lingxiVisualizationBoot || {};
  const generation = boot.generation;
  const MAX_STATE_BYTES = 16 * 1024;
  const MAX_DRAFT_CHARS = 2000;
  const SAVE_DEBOUNCE_MS = 250;
  const SAVE_MAX_WAIT_MS = 1000;
  const SUSPEND_HANDLER_MS = 1000;
  const TOKEN_NAME = /^--[a-z0-9-]{1,64}$/;
  const TOKEN_VALUE = /^[A-Za-z0-9 #%(),./-]{1,64}$/;
  const encoder = new TextEncoder();

  let port = null;
  const outbox = [];
  let confirmed = normalizeState(boot.state);
  let theme = boot.theme || { mode: "light", tokens: {} };
  let expanded = boot.expanded === true;
  let queued = null;
  let saveTimer = 0;
  let inflight = null;
  let nextSaveAt = 0;
  let nextRequestId = 1;
  let suspending = false;
  const handlers = { suspend: new Set(), theme: new Set(), state: new Set(), expanded: new Set() };

  function normalizeState(value) {
    const state = value && typeof value === "object" ? value : {};
    return {
      version: Number.isSafeInteger(state.version) ? state.version : 0,
      modelContent: state.modelContent ?? null,
      privateContent: state.privateContent ?? null,
    };
  }

  const clone = (value) => (value == null ? null : JSON.parse(JSON.stringify(value)));

  function post(type, payload = {}) {
    const message = { ...payload, type, generation };
    if (port) {
      port.postMessage(message);
    } else {
      outbox.push(message);
    }
  }

  function notify(set, value) {
    for (const handler of set) {
      try {
        handler(value);
      } catch (error) {
        reportError(error);
      }
    }
  }

  function subscribe(set, handler) {
    if (typeof handler !== "function") {
      throw new TypeError("handler must be a function");
    }
    set.add(handler);
    return () => set.delete(handler);
  }

  function snapshot() {
    return Object.freeze({
      version: confirmed.version,
      modelContent: clone(confirmed.modelContent),
      privateContent: clone(confirmed.privateContent),
    });
  }

  function applyTheme(next) {
    if (!next || typeof next !== "object") {
      return;
    }
    const mode = next.mode === "dark" ? "dark" : "light";
    let css = ":root{";
    for (const [name, value] of Object.entries(next.tokens || {})) {
      if (TOKEN_NAME.test(name) && typeof value === "string" && TOKEN_VALUE.test(value)) {
        css += `${name}:${value};`;
      }
    }
    css += "}";
    document.documentElement.dataset.theme = mode;
    const style = document.getElementById("lingxi-theme");
    if (style) {
      style.textContent = css;
    }
    theme = { mode, tokens: { ...(next.tokens || {}) } };
    notify(handlers.theme, theme);
  }

  function flushSave() {
    saveTimer = 0;
    if (inflight || !queued) {
      return;
    }
    // The shell timestamps actual admission, which can be later than post().
    const wait = nextSaveAt - Date.now();
    if (wait > 0) {
      saveTimer = setTimeout(flushSave, wait);
      return;
    }
    const job = queued;
    queued = null;
    // Fill omitted fields only after any preceding save has settled.
    const payload = job.base === confirmed ? job.payload : statePayload(job.fields, confirmed);
    if (!payload) {
      job.reject(new RangeError("state exceeds 16 KiB"));
      return;
    }
    job.base = null;
    job.modelContent = JSON.parse(payload.modelContent);
    job.privateContent = JSON.parse(payload.privateContent);
    job.requestId = nextRequestId++;
    inflight = job;
    post("state.save", {
      requestId: job.requestId,
      baseVersion: confirmed.version,
      ...payload,
    });
  }

  function settleSave(requestId, outcome) {
    if (!inflight || inflight.requestId !== requestId) {
      return;
    }
    const job = inflight;
    inflight = null;
    nextSaveAt = outcome.nextSaveAt ?? nextSaveAt;
    if (outcome.ok) {
      confirmed = { version: outcome.version, modelContent: job.modelContent, privateContent: job.privateContent };
      job.resolve({ version: outcome.version });
      notify(handlers.state, snapshot());
    } else {
      if (outcome.state) {
        // A newer state won; adopt it so the next save rebases on it.
        confirmed = normalizeState(outcome.state);
        notify(handlers.state, snapshot());
      }
      job.reject(new Error(`state not saved: ${outcome.reason}`));
    }
    if (queued && !saveTimer) {
      flushSave();
    }
  }

  function statePayload(fields, base) {
    const modelContent = fields.modelContent ?? JSON.stringify(base.modelContent);
    const privateContent = fields.privateContent ?? JSON.stringify(base.privateContent);
    const json = '{"modelContent":' + modelContent + ',"privateContent":' + privateContent + '}';
    return encoder.encode(json).length <= MAX_STATE_BYTES ? { modelContent, privateContent } : null;
  }

  function saveState(next = {}) {
    if (suspending) {
      return Promise.reject(new Error("visualization is suspending"));
    }
    const fields = { ...queued?.fields };
    try {
      for (const key of ["modelContent", "privateContent"]) {
        if (!(key in next)) continue;
        fields[key] = JSON.stringify(next[key] ?? null);
        if (fields[key] === undefined) throw new TypeError();
      }
    } catch {
      return Promise.reject(new TypeError("state must be JSON-serializable"));
    }
    const base = inflight ?? confirmed;
    const payload = statePayload(fields, base);
    if (!payload) {
      return Promise.reject(new RangeError("state exceeds 16 KiB"));
    }
    const now = Date.now();
    if (!queued) {
      const batch = { deadline: now + SAVE_MAX_WAIT_MS };
      batch.promise = new Promise((resolve, reject) => Object.assign(batch, { resolve, reject }));
      queued = batch;
    }
    const batch = queued;
    Object.assign(batch, { fields, base, payload });
    clearTimeout(saveTimer);
    if (now >= batch.deadline) flushSave();
    else saveTimer = setTimeout(flushSave, Math.min(SAVE_DEBOUNCE_MS, batch.deadline - now));
    return batch.promise;
  }

  function draftFollowup(text) {
    if (typeof text !== "string" || text.trim().length === 0) {
      throw new TypeError("draft must be non-empty text");
    }
    if ([...text].length > MAX_DRAFT_CHARS) {
      throw new RangeError(`draft exceeds ${MAX_DRAFT_CHARS} characters`);
    }
    post("followup.draft", { text });
  }

  async function suspend(data) {
    if (suspending) return;
    suspending = true;
    nextSaveAt = data.nextSaveAt ?? nextSaveAt;
    // No new saves can enter. Keep both promises even as queued becomes inflight.
    const saves = [inflight, queued].filter(Boolean).map(job => job.promise);
    const settled = Promise.allSettled(saves);
    clearTimeout(saveTimer);
    flushSave();
    const handlersDone = Promise.allSettled([...handlers.suspend].map(handler => Promise.resolve().then(handler)));
    const remaining = data.deadline == null ? SUSPEND_HANDLER_MS : Math.max(0, data.deadline - Date.now());
    let timeout;
    const timedOut = await Promise.race([
      Promise.all([settled, handlersDone]).then(() => false),
      new Promise(resolve => { timeout = setTimeout(() => resolve(true), remaining); }),
    ]);
    clearTimeout(timeout);
    if (timedOut) {
      clearTimeout(saveTimer);
      const error = new Error("state not saved: suspend timeout");
      inflight?.reject(error);
      queued?.reject(error);
      inflight = queued = null;
    }
    const saveFailed = (await settled).some(result => result.status === "rejected");
    post("suspended", { timedOut, saveFailed });
  }

  function onShellMessage(event) {
    const data = event.data;
    if (!data || typeof data !== "object" || data.generation !== generation) {
      return;
    }
    switch (data.type) {
      case "theme":
        applyTheme(data.theme);
        break;
      case "state.saved":
        settleSave(data.requestId, { ...data, ok: true });
        break;
      case "state.rejected":
        settleSave(data.requestId, { ...data, ok: false });
        break;
      case "suspend":
        void suspend(data);
        break;
      case "expanded":
        expanded = data.expanded === true;
        notify(handlers.expanded, expanded);
        scheduleResize();
        break;
      default:
        break;
    }
  }

  window.addEventListener("message", (event) => {
    const data = event.data;
    if (port || event.source !== window.parent || !data || data.type !== "lingxi.connect") {
      return;
    }
    if (data.generation !== generation || !event.ports || event.ports.length !== 1) {
      return;
    }
    port = event.ports[0];
    port.onmessage = onShellMessage;
    for (const message of outbox.splice(0)) {
      port.postMessage(message);
    }
    post("ready");
    scheduleResize();
  });

  let lastHeight = -1;
  let resizeFrame = 0;
  function scheduleResize() {
    if (resizeFrame) {
      return;
    }
    resizeFrame = requestAnimationFrame(() => {
      resizeFrame = 0;
      const root = document.documentElement;
      const height = Math.ceil(Math.max(root.scrollHeight, document.body ? document.body.scrollHeight : 0));
      if (Math.abs(height - lastHeight) >= 1) {
        lastHeight = height;
        post("resize", { height });
      }
    });
  }
  const observer = new ResizeObserver(scheduleResize);
  observer.observe(document.documentElement);
  document.addEventListener("DOMContentLoaded", () => {
    if (document.body) {
      observer.observe(document.body);
    }
    scheduleResize();
  });
  window.addEventListener("load", scheduleResize);

  function reportError(error) {
    post("error", { message: String(error?.message ?? error).slice(0, 500) });
  }
  window.addEventListener("error", (event) => reportError(event.error ?? event.message));
  window.addEventListener("unhandledrejection", (event) => reportError(event.reason));

  const api = Object.freeze({
    get state() {
      return snapshot();
    },
    get theme() {
      return { mode: theme.mode, tokens: { ...theme.tokens } };
    },
    get locale() {
      return typeof boot.locale === "string" ? boot.locale : "en";
    },
    get expanded() {
      return expanded;
    },
    saveState,
    draftFollowup,
    requestExpand: () => post("expand.request"),
    onSuspend: (handler) => subscribe(handlers.suspend, handler),
    onTheme: (handler) => subscribe(handlers.theme, handler),
    onState: (handler) => subscribe(handlers.state, handler),
    onExpanded: (handler) => subscribe(handlers.expanded, handler),
  });
  Object.defineProperty(window, "lingxi", { value: api, enumerable: true });
})();
