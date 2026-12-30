// What an imported iCUE widget finds in its frame. The importer (package-core/src/icue.rs)
// loads this before anything of the widget's, after icue/env.js, which holds its settings,
// translations and plugins. The widget's own code isn't changed: it gets the globals iCUE
// gives it, and the parts of the web a sandboxed frame lacks (fetch, WebSocket, localStorage,
// images from other sites), each carried over the bridge to Rust, which checks every one.
//
// Order, as iCUE's documentation gives it: settings become globals, then the widget's scripts
// run, then each plugin's onInitialized, then onICUEInitialized and onDataUpdated.
(() => {
  'use strict';
  const env = window.__icue, host = window.Dashledge;
  if (!env || !host) return;
  const ask = (name, args) => host.command('icue.' + name, args);
  const here = () => document.baseURI;
  const call = (fn, ...args) => { try { return typeof fn === 'function' ? fn(...args) : undefined; } catch (error) { console.error(error); } };
  const soon = (promise, ms, otherwise) => Promise.race([promise.catch(() => otherwise), new Promise(done => setTimeout(done, ms, otherwise))]);

  // ---- Bytes ----
  const toBase64 = buffer => {
    const bytes = new Uint8Array(buffer);
    let text = '';
    for (let i = 0; i < bytes.length; i += 0x8000) text += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return btoa(text);
  };
  const fromBase64 = text => Uint8Array.from(atob(text), c => c.charCodeAt(0));

  // ---- A site the user hasn't approved ----
  // The widget sees an ordinary network error. The person sees where to allow it: in
  // Settings, never here, so nothing in this frame can approve itself.
  const waiting = new Set();
  let bar = null;
  function blocked(origin) {
    if (waiting.has(origin)) return;
    waiting.add(origin);
    if (!bar) {
      const box = document.createElement('div');
      box.style.cssText = 'all:initial;position:fixed;left:0;right:0;bottom:0;z-index:2147483647';
      const root = box.attachShadow({mode: 'closed'}), line = document.createElement('div'), text = document.createElement('span'), close = document.createElement('button');
      line.style.cssText = 'display:flex;align-items:center;gap:12px;padding:4px 4px 4px 16px;background:#20231f;color:#edf0e6;font:16px/1.4 system-ui,sans-serif';
      text.style.flex = '1';
      close.style.cssText = 'min-width:44px;min-height:44px;border:0;background:none;color:inherit;font:inherit;font-size:22px';
      close.textContent = '×';
      close.setAttribute('aria-label', 'Close');
      close.onclick = () => box.remove();
      line.append(text, close);
      root.append(line);
      bar = {box, text};
    }
    bar.text.textContent = 'This widget wants to reach ' + [...waiting].map(o => o.replace(/^https?:\/\//, '')).join(', ') + '. Allow it in Dashledge Settings, on this widget’s page.';
    (document.body || document.documentElement).append(bar.box);
  }
  const failure = error => {
    const site = /Blocked: (\S+)/.exec(String(error?.message || error));
    if (site) blocked(site[1]);
    return new TypeError('Failed to fetch');
  };

  // ---- fetch ----
  const queue = [];
  let flying = 0;
  function turn() {
    while (flying < 6 && queue.length) {
      flying++;
      const {run, done, fail} = queue.shift();
      run().then(done, fail).finally(() => { flying--; turn(); });
    }
  }
  const queued = run => new Promise((done, fail) => { queue.push({run, done, fail}); turn(); });
  const aborted = signal => signal?.reason ?? new DOMException('The operation was aborted.', 'AbortError');
  const own = url => url.origin === new URL(here()).origin && url.protocol === new URL(here()).protocol && url.host === new URL(here()).host;

  async function send(url, method, headers, body, signal) {
    for (let hop = 0; hop < 6; hop++) {
      if (signal?.aborted) throw aborted(signal);
      const reply = await queued(() => ask('fetch', {url: url.href, method, headers: [...headers], ...(body ? {body: toBase64(body)} : {})})).catch(error => { throw failure(error); });
      const next = [301, 302, 303, 307, 308].includes(reply.status) && reply.headers.location;
      if (!next) return {...reply, url: url.href, bytes: fromBase64(reply.body)};
      // Each hop is asked for like any other address, so a redirect can't leave the sites
      // the user approved, and a sign-in never follows one to another site.
      const to = new URL(next, url);
      if (to.origin !== url.origin) headers.delete('authorization');
      if (reply.status === 303 || (reply.status < 303 && method === 'POST')) { method = 'GET'; body = null; headers.delete('content-type'); }
      url = to;
    }
    throw new TypeError('Failed to fetch');
  }
  window.fetch = async (input, init = {}) => {
    const from = input && typeof input === 'object' && 'url' in input ? input : null;
    const url = new URL(from ? from.url : String(input), here());
    const signal = init.signal ?? from?.signal;
    if (signal?.aborted) throw aborted(signal);
    const work = (async () => {
      let status = 200, answered = {}, bytes, final = url.href;
      if (['data:', 'blob:'].includes(url.protocol)) throw new TypeError('Failed to fetch');
      if (own(url)) {
        // One of the widget's own files.
        try { bytes = await ask('asset', {path: decodeURIComponent(new URL(url.pathname, url).href.slice(new URL('.', here()).href.length))}); }
        catch { return new Response('', {status: 404}); }
        answered = {'content-type': /\.json$/i.test(url.pathname) ? 'application/json' : 'text/plain'};
      } else if (url.protocol === 'file:') {
        const file = await ask('read', {path: decodeURIComponent(url.pathname).replace(/^\/([A-Za-z]:)/, '$1')}).catch(() => null);
        if (typeof file?.content !== 'string') throw new TypeError('Failed to fetch');
        bytes = new TextEncoder().encode(file.content);
      } else {
        const method = String(init.method ?? from?.method ?? 'GET').toUpperCase(), headers = new Headers(init.headers ?? from?.headers);
        let body = init.body ?? null;
        if (body === null && from && !['GET', 'HEAD'].includes(method)) body = await from.arrayBuffer();
        if (body !== null && !['GET', 'HEAD'].includes(method)) {
          // Response knows how to turn a form, a blob or a string into bytes and a type.
          const packed = new Response(body), type = packed.headers.get('content-type');
          if (type && !headers.has('content-type')) headers.set('content-type', type);
          body = await packed.arrayBuffer();
        } else body = null;
        const reply = await send(url, method, headers, body, signal);
        ({status, headers: answered, bytes, url: final} = reply);
      }
      const response = new Response([101, 204, 205, 304].includes(status) ? null : bytes, {status: status < 200 ? 200 : status, headers: answered});
      Object.defineProperties(response, {url: {value: final}, redirected: {value: final !== url.href}});
      return response;
    })();
    if (!signal) return work;
    return Promise.race([work, new Promise((_, fail) => signal.addEventListener('abort', () => fail(aborted(signal)), {once: true}))]);
  };
  navigator.sendBeacon = (url, data) => { window.fetch(url, {method: 'POST', body: data}).catch(() => {}); return true; };

  // XMLHttpRequest over the same fetch, for older code.
  window.XMLHttpRequest = class XMLHttpRequest extends EventTarget {
    static UNSENT = 0; static OPENED = 1; static HEADERS_RECEIVED = 2; static LOADING = 3; static DONE = 4;
    UNSENT = 0; OPENED = 1; HEADERS_RECEIVED = 2; LOADING = 3; DONE = 4;
    readyState = 0; status = 0; statusText = ''; response = null; responseType = ''; responseURL = ''; timeout = 0; withCredentials = false; upload = new EventTarget();
    #headers = new Headers(); #reply = null; #stop = null; #text = '';
    open(method, url) { this.method = method; this.url = url; this.#headers = new Headers(); this.#at(1); }
    setRequestHeader(name, value) { this.#headers.append(name, value); }
    overrideMimeType() {}
    getResponseHeader(name) { return this.#reply?.headers.get(name) ?? null; }
    getAllResponseHeaders() { return [...(this.#reply?.headers ?? [])].map(([k, v]) => k + ': ' + v + '\r\n').join(''); }
    get responseText() { return this.#text; }
    get responseXML() { return this.#text ? new DOMParser().parseFromString(this.#text, 'text/xml') : null; }
    abort() { this.#stop?.abort(); }
    #tell(type) { const event = new ProgressEvent(type); this.dispatchEvent(event); call(this['on' + type]?.bind(this), event); }
    #at(state) { this.readyState = state; this.#tell('readystatechange'); }
    async send(body) {
      const stop = this.#stop = new AbortController();
      let late = false;
      const timer = this.timeout > 0 && setTimeout(() => { late = true; stop.abort(); }, this.timeout);
      try {
        const reply = this.#reply = await window.fetch(this.url, {method: this.method, headers: this.#headers, body, signal: stop.signal});
        const bytes = await reply.arrayBuffer(), type = this.responseType;
        this.status = reply.status; this.responseURL = reply.url;
        if (type === '' || type === 'text' || type === 'json') this.#text = new TextDecoder().decode(bytes);
        if (type === 'json') { try { this.response = JSON.parse(this.#text); } catch { this.response = null; } }
        else this.response = type === 'arraybuffer' ? bytes : type === 'blob' ? new Blob([bytes], {type: reply.headers.get('content-type') || ''}) : type === 'document' ? new DOMParser().parseFromString(new TextDecoder().decode(bytes), 'text/html') : this.#text;
        this.#at(2); this.#at(3); this.#at(4); this.#tell('load');
      } catch { this.#at(4); this.#tell(late ? 'timeout' : stop.signal.aborted ? 'abort' : 'error'); }
      clearTimeout(timer);
      this.#tell('loadend');
    }
  };

  // ---- WebSocket ----
  const sockets = new Map(), early = new Map();
  window.WebSocket = class WebSocket extends EventTarget {
    static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
    CONNECTING = 0; OPEN = 1; CLOSING = 2; CLOSED = 3;
    readyState = 0; protocol = ''; extensions = ''; bufferedAmount = 0; binaryType = 'blob';
    onopen = null; onmessage = null; onerror = null; onclose = null;
    #id = null;
    constructor(url, protocols = []) {
      super();
      const full = new URL(url, here());
      this.url = full.href.replace(/^http/, 'ws');
      ask('socket', {url: this.url, protocols: [].concat(protocols).map(String)}).then(id => {
        this.#id = id;
        if (this.readyState > 1) return ask('close', {stream: id}).catch(() => {});
        sockets.set(id, this);
        for (const message of early.get(id) || []) this._take(message);
        early.delete(id);
      }, error => { failure(error); this.#tell(new Event('error')); this.#end(1006); });
    }
    #tell(event) { this.dispatchEvent(event); call(this['on' + event.type]?.bind(this), event); }
    #end(code) {
      if (this.readyState === 3) return;
      this.readyState = 3;
      sockets.delete(this.#id);
      this.#tell(new CloseEvent('close', {code, wasClean: code === 1000}));
    }
    _take(m) {
      if (m.event === 'open') { this.readyState = 1; this.#tell(new Event('open')); }
      else if (m.event === 'message') this.#tell(new MessageEvent('message', {data: m.text, origin: new URL(this.url).origin}));
      else if (m.event === 'binary') this.#tell(new MessageEvent('message', {data: this.binaryType === 'arraybuffer' ? m.data : new Blob([m.data])}));
      else if (m.event === 'error') this.#tell(new Event('error'));
      else if (m.event === 'close') this.#end(Number(m.code) || 1006);
    }
    send(data) {
      if (this.readyState === 0) throw new DOMException('Still in CONNECTING state.', 'InvalidStateError');
      if (this.readyState !== 1) return;
      const stream = this.#id;
      if (typeof data === 'string') ask('send', {stream, text: data}).catch(() => {});
      else new Response(data).arrayBuffer().then(bytes => ask('send', {stream, binary: toBase64(bytes)})).catch(() => {});
    }
    close(code = 1000) {
      if (this.readyState > 1) return;
      this.readyState = 2;
      if (this.#id !== null) ask('close', {stream: this.#id}).catch(() => {});
      setTimeout(() => this.#end(code), 0);
    }
  };
  window.addEventListener('message', event => {
    const m = event.data;
    if (event.source !== window.parent || m?.dashledge !== 1 || m.type !== 'icue-socket') return;
    const socket = sockets.get(m.stream);
    if (socket) return socket._take(m);
    const list = early.get(m.stream) || [];
    if (list.length < 256) list.push(m);
    early.set(m.stream, list);
  });

  // ---- localStorage ----
  // Read whole before the widget starts, because it reads it without waiting, and written
  // back a moment after each change. sessionStorage lasts as long as the frame.
  function storage(values, changed) {
    const api = {
      getItem: key => values.has(String(key)) ? values.get(String(key)) : null,
      setItem: (key, value) => { values.set(String(key), String(value)); changed(String(key), String(value)); },
      removeItem: key => { if (values.delete(String(key))) changed(String(key), null); },
      clear: () => { values.clear(); changed(null); },
      key: index => [...values.keys()][index] ?? null,
    };
    return new Proxy(api, {
      get: (_, key) => key === 'length' ? values.size : typeof key === 'symbol' ? undefined : Object.hasOwn(api, key) ? api[key] : values.get(key),
      set: (_, key, value) => { api.setItem(key, value); return true; },
      deleteProperty: (_, key) => { api.removeItem(key); return true; },
      has: (_, key) => key in api || values.has(key),
      ownKeys: () => [...values.keys()],
      getOwnPropertyDescriptor: (_, key) => values.has(key) ? {value: values.get(key), writable: true, enumerable: true, configurable: true} : undefined,
    });
  }
  const kept = new Map();
  let changes = {}, clear = false, writing = 0;
  function write() {
    clearTimeout(writing);
    writing = 0;
    const args = {changes, clear};
    if (!clear && !Object.keys(changes).length) return;
    changes = {}; clear = false;
    ask('write', args).catch(error => console.warn('Dashledge:', error.message));
  }
  const put = (name, value) => { try { Object.defineProperty(window, name, {value, configurable: true, writable: true}); } catch {} };
  put('localStorage', storage(kept, (key, value) => {
    if (key === null) { changes = {}; clear = true; } else changes[key] = value;
    writing ||= setTimeout(write, 400);
  }));
  put('sessionStorage', storage(new Map(), () => {}));
  window.addEventListener('blur', write);
  window.addEventListener('pagehide', write);
  let cookies = '';
  try { Object.defineProperty(document, 'cookie', {get: () => cookies, set: () => {}, configurable: true}); } catch {}

  // ---- Pictures, sound and video from other sites ----
  // The frame's policy blocks them, so each is fetched like any request and shown from bytes.
  const pictures = new Map(), shown = new WeakMap();
  const remote = value => {
    const text = String(value ?? '').trim();
    if (!/^(https?:)?\/\//i.test(text)) return null;
    try { const url = new URL(text, 'https://x.invalid'); return own(url) ? null : url.href; } catch { return null; }
  };
  function picture(url) {
    if (!pictures.has(url)) {
      const got = window.fetch(url).then(async reply => {
        if (!reply.ok) throw new Error('HTTP ' + reply.status);
        return URL.createObjectURL(await reply.blob());
      });
      got.catch(() => pictures.delete(url));
      pictures.set(url, got);
      // A camera or map can name thousands over a day: keep the latest.
      if (pictures.size > 96) {
        const [oldest, was] = pictures.entries().next().value;
        pictures.delete(oldest);
        was.then(blob => setTimeout(() => URL.revokeObjectURL(blob), 30000), () => {});
      }
    }
    return pictures.get(url);
  }
  function swap(type) {
    const real = Object.getOwnPropertyDescriptor(type.prototype, 'src');
    Object.defineProperty(type.prototype, 'src', {...real,
      get() { return shown.get(this) ?? real.get.call(this); },
      set(value) {
        const url = remote(value);
        if (!url) { shown.delete(this); real.set.call(this, value); return; }
        shown.set(this, url);
        picture(url).then(blob => { if (shown.get(this) === url) real.set.call(this, blob); },
          () => { if (shown.get(this) === url) this.dispatchEvent(new Event('error')); });
      }});
  }
  swap(HTMLImageElement);
  swap(HTMLMediaElement);
  const setAttribute = Element.prototype.setAttribute;
  Element.prototype.setAttribute = function (name, value) {
    if (String(name).toLowerCase() === 'src' && (this instanceof HTMLImageElement || this instanceof HTMLMediaElement) && remote(value)) { this.src = value; return; }
    setAttribute.call(this, name, value);
  };
  // `url(https://…)` in a style set from code or markup.
  const inStyle = /url\(\s*(["']?)((?:https?:)?\/\/[^"')]+)\1\s*\)/gi;
  const styled = new WeakMap();
  function restyle(style, name, text, set) {
    const wanted = [...String(text).matchAll(inStyle)].map(m => remote(m[2])).filter(Boolean);
    if (!wanted.length) return false;
    const key = {}, latest = styled.get(style) || {};
    latest[name] = key;
    styled.set(style, latest);
    Promise.all(wanted.map(url => picture(url).catch(() => ''))).then(blobs => {
      if (styled.get(style)[name] !== key) return;
      let at = 0;
      set(String(text).replace(inStyle, (all, _, url) => remote(url) ? (blobs[at++] ? `url("${blobs[at - 1]}")` : 'none') : all));
    });
    return true;
  }
  const setProperty = CSSStyleDeclaration.prototype.setProperty;
  CSSStyleDeclaration.prototype.setProperty = function (name, value, priority) {
    const run = text => setProperty.call(this, name, text, priority ?? '');
    if (!restyle(this, name, value, run)) { const latest = styled.get(this); if (latest) delete latest[name]; run(value); }
  };
  for (const [prop, name] of [['background', 'background'], ['backgroundImage', 'background-image'], ['maskImage', 'mask-image'], ['borderImage', 'border-image']]) {
    const real = Object.getOwnPropertyDescriptor(CSSStyleDeclaration.prototype, prop);
    const get = real?.get ?? function () { return this.getPropertyValue(name); };
    try { Object.defineProperty(CSSStyleDeclaration.prototype, prop, {configurable: true, enumerable: true, get, set(value) { this.setProperty(name, value === null ? '' : value); }}); } catch {}
  }

  // ---- Markup the widget adds ----
  // An `onclick` in markup can't run here. When the widget's own code wrote it, the importer
  // listed the functions it calls, and only a call to one of those, with plain values, is
  // carried out. Markup from a feed or a server can't name anything else.
  const plain = text => {
    const t = text.trim();
    if (/^-?\d+(\.\d+)?$/.test(t)) return {value: Number(t)};
    if (/^(true|false|null)$/.test(t)) return {value: JSON.parse(t)};
    const quoted = /^(['"`])((?:\\.|(?!\1)[^\\])*)\1$/s.exec(t);
    if (quoted && !(quoted[1] === '`' && quoted[2].includes('${'))) return {value: quoted[2].replace(/\\(.)/gs, (_, c) => ({n: '\n', t: '\t'})[c] ?? c)};
    const path = /^(this|event)((?:\.[A-Za-z_$][\w$]*){0,4})$/.exec(t);
    return path ? {root: path[1], path: path[2].split('.').slice(1)} : null;
  };
  const split = (text, mark) => {
    const out = [''];
    let quote = '', depth = 0;
    for (let i = 0; i < text.length; i++) {
      const c = text[i];
      if (quote) { if (c === '\\') { out[out.length - 1] += c + (text[++i] ?? ''); continue; } if (c === quote) quote = ''; }
      else if ('\'"`'.includes(c)) quote = c;
      else if ('([{'.includes(c)) depth++;
      else if (')]}'.includes(c)) depth--;
      else if (c === mark && !depth) { out.push(''); continue; }
      out[out.length - 1] += c;
    }
    return out.filter(part => part.trim());
  };
  function steps(code) {
    const list = [];
    for (const part of split(code, ';')) {
      const text = part.trim().replace(/^return\s+/, '');
      const run = /^((?:window\.)?[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*){0,4})\((.*)\)$/s.exec(text);
      const own = run && run[1].replace(/^window\./, '');
      if (run && /^event\.(stopPropagation|preventDefault)$/.test(own)) { list.push(event => event[own.slice(6)]()); continue; }
      if (run && Object.hasOwn(window.__icueCalls || {}, own)) {
        const args = split(run[2], ',').map(plain);
        if (args.includes(null)) return null;
        list.push((event, node) => window.__icueCalls[own].apply(node, args.map(a => a.root ? a.path.reduce((v, k) => v?.[k], a.root === 'this' ? node : event) : a.value)));
        continue;
      }
      // onerror="this.style.display='none'"
      const hide = /^this\.(?:style\.(display|visibility|opacity)|(hidden))\s*=\s*(.+)$/.exec(text), value = hide && plain(hide[3]);
      if (value && 'value' in value) { list.push((_, node) => { if (hide[1]) node.style[hide[1]] = value.value; else node.hidden = !!value.value; }); continue; }
      return text ? null : list;
    }
    return list;
  }
  // WebKit gives a style's properties no setter to replace, so what a script set is read back.
  function backgrounds(element) {
    for (const name of ['background-image', 'mask-image', 'border-image-source']) {
      const text = element.style?.getPropertyValue(name);
      if (text?.includes('//') && [...text.matchAll(inStyle)].some(m => remote(m[2]))) element.style.setProperty(name, text);
    }
  }
  function adopt(node) {
    if (node.nodeType !== 1) return;
    for (const element of [node, ...node.querySelectorAll('*')]) {
      for (const {name, value} of [...element.attributes]) {
        if (!name.startsWith('on')) continue;
        element.removeAttribute(name);
        const run = steps(value);
        if (run) element.addEventListener(name.slice(2), function (event) { for (const step of run) call(step, event, this); });
      }
      if ((element instanceof HTMLImageElement || element instanceof HTMLMediaElement) && !shown.has(element)) {
        const url = remote(element.getAttribute('src'));
        if (url) { element.removeAttribute('src'); element.src = url; }
      }
      if (element.hasAttribute('style')) backgrounds(element);
      // A slider follows a finger on the Edge.
      if (element instanceof HTMLInputElement && element.type === 'range') element.dataset.edgeRange = '';
    }
  }
  new MutationObserver(records => {
    for (const record of records) {
      if (record.type === 'attributes') backgrounds(record.target);
      else for (const node of record.addedNodes) adopt(node);
    }
  }).observe(document, {childList: true, subtree: true, attributes: true, attributeFilter: ['style']});
  // Markup asks for its pictures before they can be swapped; that first refusal isn't theirs.
  window.addEventListener('error', event => {
    const node = event.target;
    if ((node instanceof HTMLImageElement || node instanceof HTMLMediaElement) && !shown.has(node) && remote(node.getAttribute('src'))) event.stopImmediatePropagation();
  }, true);

  // ---- Links ----
  // As in iCUE, a page opens in the browser. The bridge allows one per tap.
  const openPage = url => { ask('link', {url: new URL(String(url), here()).href}).catch(() => {}); };
  window.open = url => { if (url) openPage(url); return null; };
  document.addEventListener('click', event => {
    const link = event.target?.closest?.('a[href]');
    if (!link || event.defaultPrevented) return;
    const href = link.getAttribute('href');
    if (href.startsWith('#') || /^javascript:/i.test(href)) return;
    event.preventDefault();
    if (/^https?:/i.test(link.href) && !own(new URL(link.href))) openPage(link.href);
  });

  // ---- iCUE ----
  const language = () => {
    const [main, region = ''] = (navigator.language || 'en').split('-');
    const code = main === 'zh' ? (/tw|hk|hant/i.test(region) ? 'zh_TW' : 'zh_CN') : main;
    return env.translations?.[code] ? code : 'en';
  };
  const word = key => env.translations?.[language()]?.translation?.[key] ?? env.translations?.en?.translation?.[key] ?? String(key);
  const fahrenheit = () => /-(US|BS|BZ|KY|LR|PW)\b/i.test(navigator.language || '');
  window.iCUE = {iCUELanguage: language(), fpsLimit: 30, isPreview: false,
    defaultTemperatureUnit: () => fahrenheit() ? '°F' : '°C',
    // A promise, as every call into iCUE is; its date helper passes a time zone and a locale.
    formatUserLocaleDate: async (timeZone, locale) => {
      try { return new Date().toLocaleDateString(locale || undefined, {timeZone: timeZone || undefined}); } catch { return new Date().toLocaleDateString(); }
    }};
  window.device = {deviceId: env.device};
  window.tr = async key => word(key);
  window.iCUE_initialized = false;
  window.icueEvents = window.icueEvents || {};

  // A Qt signal, as iCUE's plugins have them.
  const signal = () => {
    const listeners = new Set();
    const emit = (...args) => { for (const listener of [...listeners]) call(listener, ...args); };
    return Object.assign(emit, {connect: fn => { if (typeof fn === 'function') listeners.add(fn); }, disconnect: fn => { if (fn) listeners.delete(fn); else listeners.clear(); }});
  };
  // `getX(requestId, …)`: the value comes back on asyncResponse. A getter called without an
  // ID, as some widgets do, also gets it as the return value.
  const plugin = (methods, signals, more = {}) => {
    const object = {asyncResponse: signal(), ...Object.fromEntries(signals.map(name => [name, signal()])), ...more};
    for (const [name, read] of Object.entries(methods)) object[name] = (id, ...args) => {
      const value = read(...args);
      Promise.resolve(value).then(v => object.asyncResponse(id, v));
      return value;
    };
    return object;
  };
  const visible = () => !document.hidden;
  const every = (ms, run) => { const next = async () => { if (visible()) await run().catch(() => {}); setTimeout(next, ms); }; setTimeout(next, ms); };
  const has = name => env.plugins.includes(name);

  // Sensors
  const sensors = new Map();
  const reading = s => {
    const warm = s.type === 'temperature' && fahrenheit() !== (s.units === '°F');
    const value = !warm ? s.value : s.units === '°F' ? (s.value - 32) / 1.8 : s.value * 1.8 + 32;
    return {value: String(Math.round(value * 100) / 100), units: s.type === 'temperature' ? (fahrenheit() ? '°F' : '°C') : s.units};
  };
  const defaultSensor = (type = '', part = '') => {
    const list = [...sensors.values()];
    return (list.find(s => s.type === type && s.part === part) || list.find(s => s.type === type) || list[0])?.id ?? '';
  };
  const about = (id, read, none = '') => { const s = sensors.get(id); return s ? read(s) : none; };
  const sensorPlugin = plugin({
    getSensorValue: id => about(id, s => reading(s).value),
    getSensorUnits: id => about(id, s => reading(s).units),
    getSensorName: id => about(id, s => s.name),
    getSensorDeviceName: id => about(id, s => s.device),
    getSensorType: id => about(id, s => s.type),
    getSensorKind: id => about(id, s => s.part),
    getAllSensorIds: () => [...sensors.keys()],
    sensorIsConnected: id => sensors.has(id),
    getDefaultSensorId: defaultSensor,
  }, ['sensorAdded', 'sensorRemoved', 'sensorDataChanged', 'sensorValueChanged', 'sensorUnitsChanged'], {getDefaultSensorIdBlock: defaultSensor});
  async function readSensors() {
    const list = await ask('sensors'), seen = new Set();
    for (const s of list) {
      const before = sensors.get(s.id);
      seen.add(s.id);
      sensors.set(s.id, s);
      if (!before) sensorPlugin.sensorAdded(s.id);
      else if (before.value !== s.value) { sensorPlugin.sensorValueChanged(s.id, reading(s).value); sensorPlugin.sensorDataChanged(s.id); }
    }
    for (const id of [...sensors.keys()]) if (!seen.has(id)) { sensors.delete(id); sensorPlugin.sensorRemoved(id); }
    // The same list fills the sensor pickers in this placement's settings.
    const ids = list.map(s => s.id).join();
    if (ids === readSensors.offered) return;
    readSensors.offered = ids;
    const options = list.map(s => ({value: s.id, label: s.name, detail: s.type, group: s.device}));
    for (const p of env.properties) if (p.type.startsWith('sensors-') && p.setting) host.settings.offer(p.setting, options).catch(() => {});
  }

  // Media
  const media = {title: '', artist: '', album: '', cover: '', playing: false};
  const mediaPlugin = plugin({getSongName: () => media.title, getArtist: () => media.artist, getAlbum: () => media.album, getThumbnail: () => media.cover, getIsPlaying: () => media.playing},
    ['songNameChanged', 'artistChanged', 'albumChanged', 'thumbnailChanged', 'isPlayingChanged']);
  for (const [name, key] of [['songName', 'title'], ['artist', 'artist'], ['album', 'album'], ['thumbnail', 'cover'], ['isPlaying', 'playing']])
    Object.defineProperty(mediaPlugin, name, {get: () => media[key], enumerable: true});
  async function readMedia() {
    const next = await ask('media');
    for (const [key, changed] of [['title', 'songNameChanged'], ['artist', 'artistChanged'], ['album', 'albumChanged'], ['cover', 'thumbnailChanged'], ['playing', 'isPlayingChanged']])
      if (media[key] !== next[key]) { media[key] = next[key]; mediaPlugin[changed](next[key]); }
  }
  for (const [name, action] of [['triggerPlayPause', 'playPause'], ['triggerNextTrack', 'next'], ['triggerPreviousTrack', 'previous']])
    mediaPlugin[name] = () => { ask('control', {action}).then(() => setTimeout(() => readMedia().catch(() => {}), 350)).catch(() => {}); };

  // Files
  const filePlugin = plugin({}, ['fileChanged', 'fileContentDiff', 'fileAdded', 'fileRemoved']);
  const watched = new Map();
  async function look(path, state) {
    const now = await ask('read', {path}).catch(() => null);
    if (!now || watched.get(path) !== state) return;
    if (typeof now.content === 'string') {
      if (state.content === now.content) return;
      const before = (state.content ?? '').split(/\r?\n/), after = now.content.split(/\r?\n/), first = state.content === undefined;
      state.content = now.content;
      filePlugin.fileChanged(now.path, now.content);
      if (!first) filePlugin.fileContentDiff(now.path, after.filter(l => !before.includes(l)), before.filter(l => !after.includes(l)));
      return;
    }
    const files = now.files || {}, old = state.files || {};
    state.files = files;
    for (const [name, content] of Object.entries(files)) if (!(name in old)) filePlugin.fileAdded(name, content); else if (old[name] !== content) filePlugin.fileChanged(name, content);
    for (const name of Object.keys(old)) if (!(name in files)) filePlugin.fileRemoved(name);
  }
  filePlugin.watchPath = path => { if (watched.size >= 16 || watched.has(path)) return; const state = {}; watched.set(path, state); look(path, state); };
  filePlugin.unwatchPath = path => { watched.delete(path); };
  filePlugin.clearPaths = () => watched.clear();

  // Plugins with nothing behind them here answer as iCUE does when there's nothing to report,
  // so a widget shows its empty state instead of failing.
  const all = {
    Sensorsdataprovider: () => sensorPlugin,
    Mediadataprovider: () => mediaPlugin,
    Filesystemprovider: () => filePlugin,
    Linkprovider: () => ({open: openPage}),
    Fpsdataprovider: () => Object.assign(plugin({getCurrentFps: () => 0, getFpsAvailable: () => false, getCurrentProcess: () => ''}, ['fpsUpdated', 'fpsAvailabilityChanged', 'currentProcessChanged']), {currentFps: 0, fpsAvailable: false, currentProcess: ''}),
    Notificationsprovider: () => Object.assign(plugin({}, ['notificationCountChanged']), {getNotificationCount(id) { if (id !== undefined) Promise.resolve().then(() => this.asyncResponse(id, 0)); return 0; }}),
    Deviceactionprovider: () => ({initDevice() {}, dialTriggered: signal()}),
  };
  window.plugins = window.plugins || {};
  for (const name of env.plugins) {
    if (!Object.hasOwn(all, name)) continue;
    window.plugins[name] = all[name]();
    window['plugin' + name + '_initialized'] = false;
    window['plugin' + name + 'Events'] = window['plugin' + name + 'Events'] || {};
  }

  // ---- Settings ----
  const PALETTE = ['#b7e08f', '#6fc7ff', '#ff9f6b', '#d9a6ff', '#ffd76b', '#7be0c3', '#ff8fa3', '#a3b1ff'];
  // An expression from a setting: real code, moved to its own file at import.
  const work = async (p, what) => {
    const run = window.__icueExpressions?.[p.name + '.' + what]; // Loaded after this file.
    if (typeof run !== 'function') return undefined;
    const later = window.tr;
    window.tr = word; // In a setting `tr()` answers at once.
    try { return await run(); } catch (error) { console.warn('Dashledge: ' + p.name, error); return undefined; } finally { window.tr = later; }
  };
  const lists = new Map();
  const hash = text => { let h = 5381; for (const c of text) h = (h * 33 ^ c.codePointAt(0)) >>> 0; return 'v' + h.toString(36); };
  const keyOf = item => item && typeof item === 'object' ? item.key ?? item.id ?? item.value : item;
  async function listOf(p) {
    if (!lists.has(p.name)) {
      const raw = await work(p, 'values') ?? [], items = Array.isArray(raw) ? raw : Object.entries(raw).map(([key, value]) => ({key, value}));
      const map = new Map();
      for (const item of items.slice(0, 512)) {
        const key = keyOf(item), text = String(key ?? '');
        map.set(/^[A-Za-z0-9._:@/-]{1,128}$/.test(text) ? text : hash(text), {key, label: String((typeof item === 'object' && (item.value ?? item.label ?? item.name)) || key)});
      }
      lists.set(p.name, map);
      host.settings.offer(p.setting, [...map].map(([value, {label}]) => ({value, label}))).catch(() => {});
    }
    return lists.get(p.name);
  }
  const found = new Map();
  async function valueOf(p, settings) {
    const value = settings[p.setting], untouched = JSON.stringify(value) === JSON.stringify(p.fallback);
    const start = async () => 'default' in p && p.default !== '' ? await work(p, 'default') : undefined;
    switch (p.type) {
      case 'media-selector': return value ? pictureSetting(value) : undefined;
      case 'sensors-combobox': return value || await start() || defaultSensor();
      case 'sensors-factory': {
        const chosen = Array.isArray(value) && value[0] === '*' ? [...sensors.keys()].slice(0, 8) : value || [];
        const first = chosen.length ? chosen : [].concat(await start() ?? []).map(s => s?.sensorId ?? s).filter(Boolean);
        return first.map((sensorId, i) => ({sensorId, color: PALETTE[i % PALETTE.length]}));
      }
      case 'search-combobox': {
        const pick = async (run, ...args) => { let v = await run; if (typeof v === 'function') v = await v(...args); return Array.isArray(v) ? v[0] : v; };
        if (!value) return keyOf(await soon(pick(start()), 6000, '')) ?? '';
        if (!found.has(value)) {
          const best = keyOf(await soon(pick(work(p, 'values'), value), 8000, undefined));
          if (best === undefined) return '';
          found.set(value, best);
        }
        return found.get(value);
      }
      case 'combobox': case 'tab-buttons': {
        if (p.keys) return untouched && 'default' in p ? await start() ?? p.keys[value] : p.keys[value];
        const list = await listOf(p);
        return value && list.has(value) ? list.get(value).key : await start() ?? list.values().next().value?.key;
      }
      case 'textfield': case 'text':
        // A key's stand-in, unless the person lets this widget read the key itself.
        if (/^dls_[0-9a-f]{32}$/.test(value)) return await ask('key', {name: value}).catch(() => null) ?? value;
        return untouched && 'default' in p ? await start() ?? value : value;
      default: return untouched && 'default' in p ? await start() ?? value : value ?? (p.unsupported ? await start() : undefined);
    }
  }
  // A picture as iCUE describes one, sized to fill the widget and centred.
  const pictureSetting = id => new Promise(done => {
    const image = new Image(), pathToAsset = '/page-wallpaper/' + id + '#picture.png';
    image.onerror = () => done(undefined);
    image.onload = () => {
      const w = image.naturalWidth, h = image.naturalHeight, fit = Math.min(innerWidth / w, innerHeight / h) || 1, scale = Math.max(innerWidth / w, innerHeight / h) / fit;
      done({pathToAsset, baseWidth: w, baseHeight: h, scale, angle: 0, positionX: (innerWidth / fit - w * scale) / 2, positionY: (innerHeight / fit - h * scale) / 2});
    };
    image.src = pathToAsset;
  });
  async function settle(settings) {
    const values = await Promise.all(env.properties.map(p => valueOf(p, settings)));
    let changed = false;
    env.properties.forEach((p, i) => {
      if (JSON.stringify(window[p.name]) === JSON.stringify(values[i]) && p.name in window) return;
      window[p.name] = values[i];
      changed = true;
    });
    return changed;
  }

  // iCUE's helper for a chosen picture, for widgets that load it from iCUE's own folder
  // instead of carrying a copy. A widget's own class of that name takes its place.
  window.MediaViewer = class MediaViewer {
    constructor({container, onMediaLoaded = () => {}, onMediaError = () => {}} = {}) {
      if (!container) throw new Error('MediaViewer: container is required');
      Object.assign(this, {container, onMediaLoaded, onMediaError, mediaElement: null, currentMediaPath: null});
    }
    loadMedia(params = {}) {
      const path = params.path || params.pathToAsset;
      if (!path) return this.clear();
      if (path !== this.currentMediaPath) {
        this.clear();
        const video = /\.(mp4|webm|ogg|mov|avi|mkv)$/i.test(path), media = document.createElement(video ? 'video' : 'img');
        if (video) Object.assign(media, {autoplay: true, loop: true, muted: true, playsInline: true});
        media.addEventListener(video ? 'loadeddata' : 'load', () => this.onMediaLoaded(media));
        media.addEventListener('error', () => this.onMediaError(new Error('Failed to load media')));
        media.style.cssText = 'position:absolute;left:0;top:0;max-width:none;max-height:none;transform-origin:0 0';
        media.src = path;
        this.container.append(media);
        this.container.style.visibility = 'visible';
        this.mediaElement = media;
        this.currentMediaPath = path;
      }
      // Position and scale are in the picture's own pixels, against the size that fits.
      const {baseWidth: w = 100, baseHeight: h = 100, scale = 1, positionX = 0, positionY = 0, angle = 0} = params;
      const fit = Math.min(this.container.clientWidth / w, this.container.clientHeight / h);
      this.mediaElement.style.transform = `translate(${positionX * fit}px,${positionY * fit}px) scale(${scale * fit}) translate(${w / 2}px,${h / 2}px) rotate(${angle}deg) translate(${-w / 2}px,${-h / 2}px)`;
    }
    clear() {
      this.mediaElement?.remove();
      this.mediaElement = this.currentMediaPath = null;
      this.container.style.visibility = 'hidden';
    }
    destroy() { this.clear(); }
  };

  // ---- Start ----
  // The widget's scripts are held (`type="text/icue"`) until its settings, storage and first
  // readings are here, because it reads them without waiting. While they run the page says it
  // is still loading, and the events that follow a load come after them, as they would.
  let state = 'loading', started = false;
  const held = {DOMContentLoaded: [], load: []};
  Object.defineProperty(document, 'readyState', {get: () => state, configurable: true});
  for (const target of [document, window]) {
    const add = target.addEventListener;
    target.addEventListener = function (type, listener, ...rest) {
      if (!started && Object.hasOwn(held, type) && listener) { held[type].push([this ?? target, listener]); return; }
      add.call(this ?? target, type, listener, ...rest);
    };
  }
  const release = type => {
    const event = new Event(type);
    for (const [target, listener] of held[type].splice(0)) call(typeof listener === 'function' ? listener.bind(target) : listener.handleEvent?.bind(listener), event);
  };
  const run = holder => new Promise(done => {
    const script = document.createElement('script');
    for (const {name, value} of holder.attributes) if (name !== 'type' && !name.startsWith('data-icue')) setAttribute.call(script, name, value);
    if (holder.hasAttribute('data-icue-module')) script.type = 'module';
    script.async = false;
    script.onload = script.onerror = done;
    script.src = holder.dataset.icueSrc;
    holder.replaceWith(script);
  });
  function listen() {
    for (const element of document.querySelectorAll('[data-icue-on]')) for (const index of element.dataset.icueOn.split(' ')) {
      const [type, handler] = window.__icueHandlers?.[index] || [];
      if (!type) continue;
      if (element === document.body && type === 'load') held.load.push([window, handler]);
      else (element === document.body && ['resize', 'message', 'blur', 'focus'].includes(type) ? window : element)
        .addEventListener(type, function (event) { if (handler.call(this, event) === false) event.preventDefault(); });
    }
  }
  async function start(first) {
    document.querySelectorAll('input[type=range]').forEach(input => { input.dataset.edgeRange = ''; });
    window.uniqueId = first.placement || env.id;
    const modules = Promise.all(env.modules.map(async path => { window[path.split('/').pop().replace(/\.m?js$/, '')] = await import(new URL(path, here()).href); }));
    await Promise.all([
      soon(ask('storage').then(saved => { for (const [k, v] of Object.entries(saved || {})) kept.set(k, v); }), 3000),
      soon(modules, 5000),
      has('Sensorsdataprovider') && soon(readSensors(), 3000),
    ]);
    await settle(first.settings || {});
    listen();
    for (const holder of document.querySelectorAll('script[type="text/icue"]')) await soon(run(holder), 15000);
    state = 'interactive';
    release('DOMContentLoaded');
    state = 'complete';
    release('load');
    call(window.onload?.bind(window), new Event('load'));
    started = true;
    for (const name of env.plugins) if (window.plugins[name]) {
      window['plugin' + name + '_initialized'] = true;
      call(window['plugin' + name + 'Events']?.onInitialized);
    }
    window.iCUE_initialized = true;
    call(window.icueEvents?.onICUEInitialized);
    call(window.icueEvents?.onDataUpdated);
    if (has('Sensorsdataprovider')) every(2000, readSensors);
    if (has('Mediadataprovider')) { readMedia().catch(() => {}); every(2000, readMedia); }
    if (has('Filesystemprovider')) every(2000, () => Promise.all([...watched].map(([path, s]) => look(path, s))));
    host.settings.onRefresh(() => { lists.clear(); readSensors.offered = ''; for (const p of env.properties) if (p.setting && 'values' in p && p.type !== 'search-combobox') listOf(p); if (has('Sensorsdataprovider')) readSensors().catch(() => {}); });
    let last = JSON.stringify(first.settings);
    host.subscribe(async next => {
      const now = JSON.stringify(next.settings);
      if (now === last) return;
      last = now;
      if (await settle(next.settings || {})) call(window.icueEvents?.onDataUpdated);
    });
  }
  const loaded = new Promise(done => EventTarget.prototype.addEventListener.call(window, 'load', done, {once: true}));
  const known = new Promise(done => { const stop = host.subscribe(s => { if (s.instanceID) { done(s); setTimeout(() => stop?.(), 0); } }); });
  Promise.all([known, loaded]).then(([first]) => start(first)).catch(error => console.error('Dashledge:', error));
})();
