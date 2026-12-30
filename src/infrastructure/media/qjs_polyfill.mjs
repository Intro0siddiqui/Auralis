// Minimal Web API shims for running Auralis's YouTube resolver headlessly in QuickJS-ng.
// Evaluated as a classic global script before ES modules load.
(function () {
const g = globalThis;
if (typeof g.self === 'undefined') g.self = g;
if (typeof g.window === 'undefined') g.window = g;

if (typeof g.Event === 'undefined') {
  g.Event = class Event {
    constructor(type, init = {}) {
      this.type = String(type);
      this.bubbles = !!init.bubbles;
      this.cancelable = !!init.cancelable;
      this.defaultPrevented = false;
      this.target = null;
    }
    preventDefault() { if (this.cancelable) this.defaultPrevented = true; }
    stopPropagation() {}
  };
}

if (typeof g.CustomEvent === 'undefined') {
  g.CustomEvent = class CustomEvent extends g.Event {
    constructor(type, init = {}) {
      super(type, init);
      this.detail = init.detail ?? null;
    }
  };
}

if (typeof g.EventTarget === 'undefined') {
  g.EventTarget = class EventTarget {
    constructor() { this._l = new Map(); }
    addEventListener(type, fn, opts) {
      if (!fn) return;
      if (!this._l.has(type)) this._l.set(type, []);
      this._l.get(type).push({ fn, once: !!(opts && opts.once) });
    }
    removeEventListener(type, fn) {
      const arr = this._l.get(type);
      if (!arr) return;
      const i = arr.findIndex((e) => e.fn === fn);
      if (i >= 0) arr.splice(i, 1);
    }
    dispatchEvent(ev) {
      const arr = this._l.get(ev.type);
      if (!arr) return true;
      for (const e of arr.slice()) {
        if (e.once) this.removeEventListener(ev.type, e.fn);
        if (typeof e.fn === 'function') e.fn.call(this, ev);
        else if (typeof e.fn?.handleEvent === 'function') e.fn.handleEvent(ev);
      }
      return !ev.defaultPrevented;
    }
  };
}

if (typeof g.setTimeout === 'undefined') {
  let _tid = 1;
  g.setTimeout = (fn, _ms = 0, ...args) => {
    Promise.resolve().then(() => fn(...args));
    return _tid++;
  };
  g.clearTimeout = () => {};
}

if (typeof g.atob === 'undefined') {
  const chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  g.btoa = (str) => {
    const bytes = new Uint8Array(str.length);
    for (let i = 0; i < str.length; i++) bytes[i] = str.charCodeAt(i) & 0xff;
    let out = '';
    for (let i = 0; i < bytes.length; i += 3) {
      const a = bytes[i], b = i + 1 < bytes.length ? bytes[i + 1] : 0, c = i + 2 < bytes.length ? bytes[i + 2] : 0;
      const n = (a << 16) | (b << 8) | c;
      out += chars[(n >> 18) & 63] + chars[(n >> 12) & 63] + (i + 1 < bytes.length ? chars[(n >> 6) & 63] : '=') + (i + 2 < bytes.length ? chars[n & 63] : '=');
    }
    return out;
  };
  g.atob = (b64) => {
    const clean = String(b64).replace(/[^A-Za-z0-9+/]/g, '');
    let out = '';
    for (let i = 0; i < clean.length; i += 4) {
      const n = (chars.indexOf(clean[i]) << 18) | (chars.indexOf(clean[i + 1]) << 12) | ((clean[i + 2] ? chars.indexOf(clean[i + 2]) : 0) << 6) | (clean[i + 3] ? chars.indexOf(clean[i + 3]) : 0);
      out += String.fromCharCode((n >> 16) & 255);
      if (clean[i + 2]) out += String.fromCharCode((n >> 8) & 255);
      if (clean[i + 3]) out += String.fromCharCode(n & 255);
    }
    return out;
  };
}

if (typeof g.TextEncoder === 'undefined') {
  g.TextEncoder = class TextEncoder {
    encode(str = '') {
      const out = [];
      for (let i = 0; i < str.length; i++) {
        let c = str.charCodeAt(i);
        if (c < 0x80) out.push(c);
        else if (c < 0x800) out.push(0xc0 | (c >> 6), 0x80 | (c & 0x3f));
        else if (c >= 0xd800 && c <= 0xdbff && i + 1 < str.length) {
          const c2 = str.charCodeAt(++i);
          c = 0x10000 + ((c & 0x3ff) << 10) + (c2 & 0x3ff);
          out.push(0xf0 | (c >> 18), 0x80 | ((c >> 12) & 0x3f), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
        } else out.push(0xe0 | (c >> 12), 0x80 | ((c >> 6) & 0x3f), 0x80 | (c & 0x3f));
      }
      return new Uint8Array(out);
    }
  };
}

if (typeof g.TextDecoder === 'undefined') {
  g.TextDecoder = class TextDecoder {
    decode(input = new Uint8Array()) {
      const b = input instanceof Uint8Array ? input : new Uint8Array(input.buffer || input);
      let s = '';
      for (let i = 0; i < b.length;) {
        const c = b[i++];
        if (c < 0x80) s += String.fromCharCode(c);
        else if (c < 0xe0) s += String.fromCharCode(((c & 0x1f) << 6) | (b[i++] & 0x3f));
        else if (c < 0xf0) s += String.fromCharCode(((c & 0x0f) << 12) | ((b[i++] & 0x3f) << 6) | (b[i++] & 0x3f));
        else {
          const cp = ((c & 0x07) << 18) | ((b[i++] & 0x3f) << 12) | ((b[i++] & 0x3f) << 6) | (b[i++] & 0x3f);
          const u = cp - 0x10000;
          s += String.fromCharCode(0xd800 + (u >> 10), 0xdc00 + (u & 0x3ff));
        }
      }
      return s;
    }
  };
}

if (typeof g.URLSearchParams === 'undefined') {
  g.URLSearchParams = class URLSearchParams {
    constructor(init = '') {
      this._pairs = [];
      if (typeof init === 'string') {
        const s = init.startsWith('?') ? init.slice(1) : init;
        if (s) for (const part of s.split('&')) {
          const eq = part.indexOf('=');
          const k = eq >= 0 ? part.slice(0, eq) : part;
          const v = eq >= 0 ? part.slice(eq + 1) : '';
          this._pairs.push([decodeURIComponent(k.replace(/\+/g, ' ')), decodeURIComponent(v.replace(/\+/g, ' '))]);
        }
      } else if (init && typeof init === 'object') {
        for (const [k, v] of Object.entries(init)) this._pairs.push([String(k), String(v)]);
      }
    }
    get(k) { const p = this._pairs.find(([a]) => a === k); return p ? p[1] : null; }
    set(k, v) {
      const i = this._pairs.findIndex(([a]) => a === k);
      if (i >= 0) { this._pairs[i][1] = String(v); this._pairs = this._pairs.filter(([a], idx) => a !== k || idx === i); }
      else this._pairs.push([String(k), String(v)]);
    }
    append(k, v) { this._pairs.push([String(k), String(v)]); }
    delete(k) { this._pairs = this._pairs.filter(([a]) => a !== k); }
    has(k) { return this._pairs.some(([a]) => a === k); }
    toString() { return this._pairs.map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(v)}`).join('&'); }
    [Symbol.iterator]() { return this._pairs[Symbol.iterator](); }
  };
}

if (typeof g.URL === 'undefined') {
  g.URL = class URL {
    constructor(url, base) {
      let s = String(url);
      if (base && !/^[a-zA-Z][a-zA-Z0-9+.-]*:/.test(s)) {
        const b = new URL(base);
        s = s.startsWith('/') ? `${b.protocol}//${b.host}${s}` : `${b.protocol}//${b.host}${b.pathname.replace(/[^/]*$/, '')}${s}`;
      }
      const m = s.match(/^([a-zA-Z][a-zA-Z0-9+.-]*:)\/\/([^/?#]*)([^?#]*)(\?[^#]*)?(#.*)?$/);
      if (!m) throw new TypeError(`Invalid URL: ${s}`);
      this.protocol = m[1];
      this.host = m[2];
      const hp = this.host.split(':');
      this.hostname = hp[0];
      this.port = hp[1] || '';
      this.origin = `${this.protocol}//${this.host}`;
      this.pathname = m[3] || '/';
      this.searchParams = new g.URLSearchParams(m[4] || '');
      this.hash = m[5] || '';
    }
    get search() { const q = this.searchParams.toString(); return q ? `?${q}` : ''; }
    set search(v) { this.searchParams = new g.URLSearchParams(v); }
    get href() { return `${this.origin}${this.pathname}${this.search}${this.hash}`; }
    toString() { return this.href; }
  };
}

if (typeof g.Headers === 'undefined') {
  g.Headers = class Headers {
    constructor(init = {}) {
      this._m = new Map();
      if (init instanceof Headers) init.forEach((v, k) => this.set(k, v));
      else if (Array.isArray(init)) for (const [k, v] of init) this.set(k, v);
      else if (init && typeof init === 'object') for (const [k, v] of Object.entries(init)) this.set(k, v);
    }
    set(k, v) { this._m.set(String(k).toLowerCase(), String(v)); }
    get(k) { return this._m.get(String(k).toLowerCase()) ?? null; }
    has(k) { return this._m.has(String(k).toLowerCase()); }
    forEach(cb) { this._m.forEach((v, k) => cb(v, k, this)); }
    entries() { return this._m.entries(); }
    [Symbol.iterator]() { return this._m.entries(); }
  };
}

if (typeof g.performance === 'undefined') {
  const start = Date.now();
  g.performance = { now: () => Date.now() - start };
}

if (typeof g.AbortController === 'undefined') {
  g.AbortController = class AbortController {
    constructor() { this.signal = { aborted: false, addEventListener() {}, removeEventListener() {} }; }
    abort() { this.signal.aborted = true; }
  };
}

if (typeof g.Response === 'undefined') {
  g.Response = class Response {
    constructor(body = '', init = {}) {
      // Binary-safe: SABR (vendored googlevideo) reads UMP bodies as bytes
      // via `response.body.getReader()`. String bodies keep the old path.
      if (body instanceof Uint8Array) {
        this._bytes = body;
        this._body = null;
      } else if (body instanceof ArrayBuffer) {
        this._bytes = new Uint8Array(body);
        this._body = null;
      } else {
        this._body = body == null ? '' : String(body);
        this._bytes = null;
      }
      this.status = init.status ?? 200;
      this.statusText = init.statusText ?? '';
      this.ok = this.status >= 200 && this.status < 300;
      this.headers = init.headers instanceof g.Headers ? init.headers : new g.Headers(init.headers || {});
    }
    _encode() {
      return this._bytes || new g.TextEncoder().encode(this._body);
    }
    get body() {
      const bytes = this._encode();
      let sent = false;
      return {
        getReader: () => ({
          read: async () => {
            if (sent) return { done: true, value: undefined };
            sent = true;
            return { done: false, value: bytes };
          },
          cancel: async () => { sent = true; },
        }),
      };
    }
    async text() { return this._bytes ? new g.TextDecoder().decode(this._bytes) : this._body; }
    async json() { return JSON.parse(await this.text()); }
    async arrayBuffer() { return this._encode().buffer; }
    clone() { return new g.Response(this._bytes || this._body, { status: this.status, statusText: this.statusText, headers: this.headers }); }
  };
}

if (typeof g.ReadableStream === 'undefined') {
  // Minimal queue-based shim: enough for the vendored SabrStream, which
  // captures the controller in `start()` and enqueues media chunks while
  // our wrapper concurrently drains via `getReader()`.
  g.ReadableStream = class ReadableStream {
    constructor(underlying = {}) {
      this._queue = [];
      this._waiters = [];
      this._closed = false;
      this._error = null;
      const self = this;
      const controller = {
        enqueue(chunk) {
          if (self._closed || self._error) return;
          const w = self._waiters.shift();
          if (w) w.resolve({ done: false, value: chunk });
          else self._queue.push(chunk);
        },
        error(err) {
          self._error = err;
          self._drain();
        },
        close() {
          self._closed = true;
          self._drain();
        },
      };
      this._controller = controller;
      if (underlying && typeof underlying.start === 'function') underlying.start(controller);
    }
    _drain() {
      while (this._waiters.length) {
        const w = this._waiters.shift();
        if (this._queue.length) w.resolve({ done: false, value: this._queue.shift() });
        else if (this._error) w.reject(this._error);
        else if (this._closed) w.resolve({ done: true, value: undefined });
        else { this._waiters.unshift(w); break; }
      }
    }
    getReader() {
      const self = this;
      return {
        read() {
          return new Promise((resolve, reject) => {
            if (self._queue.length) { resolve({ done: false, value: self._queue.shift() }); return; }
            if (self._error) { reject(self._error); return; }
            if (self._closed) { resolve({ done: true, value: undefined }); return; }
            self._waiters.push({ resolve, reject });
          });
        },
        cancel: async () => { self._closed = true; self._drain(); },
      };
    }
  };
}

if (typeof g.Request === 'undefined') {
  g.Request = class Request {
    constructor(input, init = {}) {
      if (input instanceof Request) {
        this.url = input.url;
        this.method = init.method || input.method || 'GET';
        this.headers = new g.Headers(init.headers || input.headers);
        this._body = init.body !== undefined ? init.body : input._body;
      } else {
        this.url = String(input);
        this.method = init.method || 'GET';
        this.headers = new g.Headers(init.headers || {});
        this._body = init.body ?? null;
      }
      this.body = this._body;
    }
    async text() {
      if (this._body == null) return '';
      if (typeof this._body === 'string') return this._body;
      if (this._body instanceof Uint8Array || this._body instanceof ArrayBuffer) {
        return new g.TextDecoder().decode(this._body);
      }
      return String(this._body);
    }
    clone() { return new g.Request(this); }
  };
}

if (typeof g.Intl === 'undefined') {
  function DateTimeFormat() {
    if (!(this instanceof DateTimeFormat)) return new DateTimeFormat();
  }
  DateTimeFormat.prototype.resolvedOptions = () => ({ timeZone: 'UTC', locale: 'en-US' });
  DateTimeFormat.prototype.format = (d) => new Date(d).toISOString();
  function NumberFormat() {
    if (!(this instanceof NumberFormat)) return new NumberFormat();
  }
  NumberFormat.prototype.resolvedOptions = () => ({ locale: 'en-US' });
  NumberFormat.prototype.format = (n) => String(n);
  g.Intl = { DateTimeFormat, NumberFormat };
}

if (typeof g.__rust_http_fetch === 'function') {
  // Binary-safe request encoding: Uint8Array/ArrayBuffer/typed-array bodies
  // ride as base64 (the Rust bridge decodes them with the `base64` crate).
  const btoaBytes = (bytes) => {
    let binary = '';
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
      const end = Math.min(i + CHUNK, bytes.length);
      for (let j = i; j < end; j++) binary += String.fromCharCode(bytes[j]);
    }
    return g.btoa(binary);
  };
  const rustInvoke = async (cmd, args = {}) => {
    if (cmd === 'http_fetch') {
      const raw = g.__rust_http_fetch(JSON.stringify(args.request || args));
      const parsed = JSON.parse(raw);
      if (parsed && parsed.ok === false) throw new Error(parsed.error || 'http_fetch failed');
      return parsed;
    }
    throw new Error(`Unsupported native bridge command: ${cmd}`);
  };
  g.Auralis = g.Auralis || {};
  g.Auralis.bridge = { invoke: rustInvoke };
  if (typeof g.fetch === 'undefined') {
    g.fetch = async (input, init = {}) => {
      const url = typeof input === 'string' ? input : (input?.url || input?.href || String(input));
      const method = init?.method || input?.method || 'GET';
      const headers = {};
      if (init?.headers) {
        if (typeof init.headers.forEach === 'function') init.headers.forEach((v, k) => { if (v != null) headers[k] = v; });
        else Object.assign(headers, init.headers);
      }
      const body = init?.body;
      let bodyBase64 = null;
      let bodyUtf8 = null;
      if (body != null) {
        if (typeof body === 'string') {
          bodyUtf8 = body;
        } else if (body instanceof Uint8Array) {
          bodyBase64 = btoaBytes(body);
        } else if (body instanceof ArrayBuffer) {
          bodyBase64 = btoaBytes(new Uint8Array(body));
        } else if (body && typeof body === 'object' && body.buffer !== undefined) {
          bodyBase64 = btoaBytes(new Uint8Array(body.buffer, body.byteOffset || 0, body.byteLength));
        } else {
          bodyUtf8 = String(body);
        }
      }
      const request = { url, method, headers };
      if (bodyBase64) request.body_base64 = bodyBase64;
      else if (bodyUtf8) request.body = bodyUtf8;
      const resp = await rustInvoke('http_fetch', { request });
      let bytes = null;
      if (resp.body_base64) {
        const bin = g.atob(resp.body_base64);
        bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i) & 0xff;
      } else if (typeof resp.body === 'string') {
        bytes = new g.TextEncoder().encode(resp.body);
      }
      return new g.Response(bytes || (resp.body != null ? resp.body : ''), { status: resp.status, statusText: resp.status_text, headers: resp.headers });
    };
  }
}
})();
