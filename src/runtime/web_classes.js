// The web platform's classes, for `web_api.js`, which takes the function this
// defines and calls it once. See `web_api.rs`.
//
// Loaded on first use, so a package may have run before it. `stringify` writes the
// bodies of requests, and is handed in as it was before any package did.
globalThis.__albedo_web_classes = function (host, stringify, parse, randomBytes, addTimer, put) {
  'use strict';

  var P = Promise;
  var defineProperty = Object.defineProperty;
  var hasOwn = Object.prototype.hasOwnProperty;
  var U8 = Uint8Array;
  var isView = ArrayBuffer.isView;

  // Set by the classes' static blocks: the ways in that app code does not get.
  var dispatchTo, abortNow, followAbort, paramsOf, reloadParams, rawHeaders, hold, incoming, formEntries;
  var isRequest = function () { return null; };
  var isHeaders = function () { return false; };
  var isParams = function () { return false; };
  var isForm = function () { return false; };
  var blobBytes = function () { return null; };
  var heldIn = null;
  var makeResponse = null;
  var outgoing = null;

  var text = function (value) { return String(value).toWellFormed(); };
  var bytesOf = function (value, what) {
    if (isView(value)) { return new U8(value.buffer, value.byteOffset, value.byteLength); }
    if (value instanceof ArrayBuffer) { return new U8(value); }
    throw new TypeError(what + ' must be an ArrayBuffer or a view of one');
  };

  // A body's bytes, handed to the host a word at a time and then the odd ones: it
  // reads them one element per call.
  var whole = function (read, bytes, extra) {
    var own = bytes.byteOffset % 4 === 0 ? bytes : bytes.slice();
    var words = own.length >> 2;
    return read(new Uint32Array(own.buffer, own.byteOffset, words), own.subarray(words * 4), extra);
  };
  // A body is held as text, as the bytes it is, or as `null`; with it, the
  // content type its kind implies.
  var holdBody = function (body) {
    if (body === undefined || body === null) { return [null, null]; }
    if (typeof body === 'string') { return [body, null]; }
    if (isParams(body)) { return [body.toString(), 'application/x-www-form-urlencoded;charset=UTF-8']; }
    if (isView(body) || body instanceof ArrayBuffer) { return [bytesOf(body, 'the body').slice(), null]; }
    var blob = blobBytes(body);
    if (blob !== null) { return [blob, body.type === '' ? null : body.type]; }
    if (isForm(body)) { return formBytes(body); }
    if (typeof body !== 'object') { return [String(body), null]; }
    if (typeof ReadableStream !== 'undefined' && body instanceof ReadableStream || typeof body.getReader === 'function') {
      throw new TypeError('fetch(): a stream cannot be sent from server code; send its text or its bytes');
    }
    // Not the platform's rule, which sends "[object Object]".
    return [stringify(body), null];
  };
  // A held body as the journal and the wire carry it. `mark` is what a replay
  // must reproduce: the text itself, or a hash of the bytes.
  var onWire = function (held) {
    if (held === null || typeof held === 'string') { return { body: held, b64: false, mark: held === null ? '' : held }; }
    var wire = whole(host.wire, held);
    return { body: wire[0], b64: wire[1] !== '', mark: wire[1] === '' ? wire[0] : wire[1] };
  };
  var offWire = function (record) { return record.b64 === true ? host.unbase64(record.body) : record.body; };
  var asBytes = function (held) {
    return held === null ? new U8(0) : typeof held === 'string' ? host.encode(held) : held.slice();
  };
  var asText = function (held) { return held === null ? '' : typeof held === 'string' ? held : whole(host.decode, held); };

  var headerPairs = function (source) {
    var out = [];
    if (source === undefined || source === null) { return out; }
    if (isHeaders(source) || typeof source[Symbol.iterator] === 'function') {
      for (var pair of source) { out.push([String(pair[0]), String(pair[1])]); }
    } else if (typeof source.forEach === 'function') {
      source.forEach(function (value, name) { out.push([String(name), String(value)]); });
    } else {
      for (var name in source) {
        if (hasOwn.call(source, name)) { out.push([String(name), String(source[name])]); }
      }
    }
    return out;
  };

  // What one `fetch(input, init)`, or `new Request(input, init)`, asks for.
  var describe = function (input, init) {
    var options = init === undefined || init === null ? {} : init;
    var base = isRequest(input);
    var url = base === null ? String(input) : base.url;
    var method = options.method !== undefined ? options.method : base === null ? 'GET' : base.method;
    var headers = options.headers !== undefined ? headerPairs(options.headers) : base === null ? [] : headerPairs(base.headers);
    var body = options.body !== undefined ? holdBody(options.body) : [base === null ? null : base.body, null];
    if (body[1] !== null && !headers.some(function (pair) { return pair[0].toLowerCase() === 'content-type'; })) {
      headers.push(['content-type', body[1]]);
    }
    var signal = options.signal !== undefined ? options.signal : base === null ? null : base.signal;
    return {
      url: url,
      method: method ? String(method).toUpperCase() : 'GET',
      headers: headers,
      body: body[0],
      aborted: signal !== null && signal !== undefined && signal.aborted === true ? { reason: signal.reason } : null
    };
  };
  var request = function (input, init) {
    var asked = describe(input, init);
    var wire = onWire(asked.body);
    asked.body = wire.body;
    asked.b64 = wire.b64;
    asked.mark = wire.mark;
    return asked;
  };

  var CODES = {
    InvalidCharacterError: 5, NotSupportedError: 9, SyntaxError: 12, InvalidAccessError: 15,
    AbortError: 20, QuotaExceededError: 22, TimeoutError: 23, DataCloneError: 25
  };
  class DOMException extends Error {
    #name;
    constructor(message, name) {
      super(message === undefined ? '' : String(message));
      this.#name = name === undefined ? 'Error' : String(name);
    }
    get name() { return this.#name; }
    get code() { return hasOwn.call(CODES, this.#name) ? CODES[this.#name] : 0; }
  }

  // ── events ──
  class Event {
    #type; #target = null; #prevented = false; #cancelable;
    static { dispatchTo = function (event, target) { event.#target = target; }; }
    constructor(type, init) {
      this.#type = String(type);
      this.#cancelable = !!(init && init.cancelable);
      this.timeStamp = 0;
    }
    get type() { return this.#type; }
    get target() { return this.#target; }
    get currentTarget() { return this.#target; }
    get cancelable() { return this.#cancelable; }
    get defaultPrevented() { return this.#prevented; }
    preventDefault() { if (this.#cancelable) { this.#prevented = true; } }
    stopPropagation() {}
    stopImmediatePropagation() {}
  }
  class CustomEvent extends Event {
    #detail;
    constructor(type, init) {
      super(type, init);
      this.#detail = init && init.detail !== undefined ? init.detail : null;
    }
    get detail() { return this.#detail; }
  }
  class EventTarget {
    #listeners = [];
    addEventListener(type, listener, options) {
      if (listener === null || listener === undefined) { return; }
      var name = String(type);
      if (this.#listeners.some(function (held) { return held.type === name && held.listener === listener; })) { return; }
      this.#listeners.push({ type: name, listener: listener, once: !!(options && options.once) });
    }
    removeEventListener(type, listener) {
      var name = String(type);
      this.#listeners = this.#listeners.filter(function (held) { return held.type !== name || held.listener !== listener; });
    }
    dispatchEvent(event) {
      dispatchTo(event, this);
      var heard = this.#listeners.filter(function (held) { return held.type === event.type; });
      for (var held of heard) {
        if (held.once) { this.removeEventListener(held.type, held.listener); }
        try {
          if (typeof held.listener === 'function') { held.listener.call(this, event); }
          else { held.listener.handleEvent(event); }
        } catch (err) {
          // One listener's failure does not stop the others.
          P.reject(err);
        }
      }
      return !event.defaultPrevented;
    }
  }

  // ── abort ──
  var internal = {};
  class AbortSignal extends EventTarget {
    #aborted = false; #reason = undefined; #onabort = null; #heard = [];
    static {
      abortNow = function (signal, reason) {
        if (signal.#aborted) { return; }
        signal.#aborted = true;
        signal.#reason = reason === undefined ? new DOMException('This operation was aborted', 'AbortError') : reason;
        var followers = signal.#heard;
        signal.#heard = [];
        var event = new Event('abort');
        if (typeof signal.#onabort === 'function') {
          try { dispatchTo(event, signal); signal.#onabort.call(signal, event); } catch (err) { P.reject(err); }
        }
        signal.dispatchEvent(event);
        for (var follower of followers) { abortNow(follower, signal.#reason); }
      };
      followAbort = function (source, signal) { source.#heard.push(signal); };
    }
    constructor(key) {
      if (key !== internal) { throw new TypeError('Illegal constructor'); }
      super();
    }
    get aborted() { return this.#aborted; }
    get reason() { return this.#reason; }
    get onabort() { return this.#onabort; }
    set onabort(listener) { this.#onabort = listener; }
    throwIfAborted() { if (this.#aborted) { throw this.#reason; } }
    static abort(reason) {
      var signal = new AbortSignal(internal);
      abortNow(signal, reason);
      return signal;
    }
    static timeout(ms) {
      var signal = new AbortSignal(internal);
      addTimer('AbortSignal.timeout', function () {
        abortNow(signal, new DOMException('The operation timed out', 'TimeoutError'));
      }, ms, [], false);
      return signal;
    }
    static any(signals) {
      var all = Array.from(signals);
      var signal = new AbortSignal(internal);
      for (var source of all) {
        if (source.aborted) { abortNow(signal, source.reason); return signal; }
      }
      for (var live of all) { followAbort(live, signal); }
      return signal;
    }
  }
  class AbortController {
    #signal = new AbortSignal(internal);
    get signal() { return this.#signal; }
    abort(reason) { abortNow(this.#signal, reason); }
  }

  // ── URLs, parsed by the host ──
  class URLSearchParams {
    #pairs = []; #changed = null;
    static {
      isParams = function (value) { return typeof value === 'object' && value !== null && #pairs in value; };
      paramsOf = function (query, changed) {
        var params = new URLSearchParams(query);
        params.#changed = changed;
        return params;
      };
      reloadParams = function (params, query) { params.#pairs = params.#parse(query); };
    }
    constructor(init) {
      if (init === undefined || init === null) { return; }
      if (typeof init === 'object' || typeof init === 'function') {
        if (typeof init[Symbol.iterator] === 'function') {
          for (var pair of init) {
            var entry = Array.from(pair);
            if (entry.length !== 2) { throw new TypeError('URLSearchParams: each entry must be a [name, value] pair'); }
            this.#pairs.push([text(entry[0]), text(entry[1])]);
          }
        } else {
          for (var name of Object.keys(init)) { this.#pairs.push([text(name), text(init[name])]); }
        }
      } else {
        this.#pairs = this.#parse(text(init));
      }
    }
    #parse(query) {
      var flat = host.form_parse(query.charAt(0) === '?' ? query.slice(1) : query);
      var pairs = [];
      for (var i = 0; i < flat.length; i += 2) { pairs.push([flat[i], flat[i + 1]]); }
      return pairs;
    }
    #touch() { if (this.#changed !== null) { this.#changed(this.toString()); } }
    get size() { return this.#pairs.length; }
    append(name, value) { this.#pairs.push([text(name), text(value)]); this.#touch(); }
    delete(name, value) {
      var key = text(name);
      var only = value === undefined ? null : text(value);
      this.#pairs = this.#pairs.filter(function (pair) { return pair[0] !== key || (only !== null && pair[1] !== only); });
      this.#touch();
    }
    get(name) {
      var key = text(name);
      for (var pair of this.#pairs) { if (pair[0] === key) { return pair[1]; } }
      return null;
    }
    getAll(name) {
      var key = text(name);
      return this.#pairs.filter(function (pair) { return pair[0] === key; }).map(function (pair) { return pair[1]; });
    }
    has(name, value) {
      var key = text(name);
      return this.#pairs.some(function (pair) { return pair[0] === key && (value === undefined || pair[1] === text(value)); });
    }
    set(name, value) {
      var key = text(name);
      var fresh = text(value);
      var placed = false;
      this.#pairs = this.#pairs.filter(function (pair) {
        if (pair[0] !== key) { return true; }
        if (placed) { return false; }
        placed = true;
        pair[1] = fresh;
        return true;
      });
      if (!placed) { this.#pairs.push([key, fresh]); }
      this.#touch();
    }
    sort() {
      this.#pairs.sort(function (a, b) { return a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0; });
      this.#touch();
    }
    forEach(callback, self) { for (var pair of this) { callback.call(self, pair[1], pair[0], this); } }
    *entries() { for (var i = 0; i < this.#pairs.length; i++) { yield [this.#pairs[i][0], this.#pairs[i][1]]; } }
    *keys() { for (var pair of this) { yield pair[0]; } }
    *values() { for (var pair of this) { yield pair[1]; } }
    [Symbol.iterator]() { return this.entries(); }
    toString() {
      var flat = [];
      for (var pair of this.#pairs) { flat.push(pair[0], pair[1]); }
      return host.form_serialize(flat);
    }
  }

  // href, origin, protocol, username, password, host, hostname, port, pathname, search, hash
  class URL {
    #parts; #params = null;
    static #of(url, base) {
      return host.url_parse(text(url), base === undefined ? '' : text(base), base !== undefined);
    }
    constructor(url, base) {
      var parts = URL.#of(url, base);
      if (!parts) {
        var error = new TypeError('Invalid URL');
        error.code = 'ERR_INVALID_URL';
        error.input = String(url);
        throw error;
      }
      this.#parts = parts;
    }
    static canParse(url, base) { return !!URL.#of(url, base); }
    static parse(url, base) { return URL.canParse(url, base) ? new URL(url, base) : null; }
    #set(name, value) {
      var parts = host.url_set(this.#parts[0], name, text(value));
      if (parts) { this.#parts = parts; }
      return !!parts;
    }
    #reload() { if (this.#params !== null) { reloadParams(this.#params, this.#parts[9]); } }
    get href() { return this.#parts[0]; }
    set href(value) {
      if (!this.#set('href', value)) { throw new TypeError('Invalid URL'); }
      this.#reload();
    }
    get origin() { return this.#parts[1]; }
    get protocol() { return this.#parts[2]; }
    set protocol(value) { this.#set('protocol', value); }
    get username() { return this.#parts[3]; }
    set username(value) { this.#set('username', value); }
    get password() { return this.#parts[4]; }
    set password(value) { this.#set('password', value); }
    get host() { return this.#parts[5]; }
    set host(value) { this.#set('host', value); }
    get hostname() { return this.#parts[6]; }
    set hostname(value) { this.#set('hostname', value); }
    get port() { return this.#parts[7]; }
    set port(value) { this.#set('port', value); }
    get pathname() { return this.#parts[8]; }
    set pathname(value) { this.#set('pathname', value); }
    get search() { return this.#parts[9]; }
    set search(value) { this.#set('search', value); this.#reload(); }
    get hash() { return this.#parts[10]; }
    set hash(value) { this.#set('hash', value); }
    get searchParams() {
      if (this.#params === null) {
        var url = this;
        this.#params = paramsOf(this.#parts[9], function (query) { url.#set('search', query); });
      }
      return this.#params;
    }
    toString() { return this.#parts[0]; }
    toJSON() { return this.#parts[0]; }
  }

  // ── fetch's own classes ──
  var TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  class Headers {
    #values = new Map();
    static {
      isHeaders = function (value) { return typeof value === 'object' && value !== null && #values in value; };
      // An answer's own headers are what they are: held, never judged.
      rawHeaders = function (record) {
        var headers = new Headers();
        for (var name of Object.keys(record || {})) { headers.#values.set(name.toLowerCase(), [String(record[name])]); }
        return headers;
      };
    }
    constructor(init) { for (var pair of headerPairs(init)) { this.append(pair[0], pair[1]); } }
    #name(name) {
      var key = String(name);
      if (!TOKEN.test(key)) { throw new TypeError("Headers: '" + key + "' is not a valid header name"); }
      return key.toLowerCase();
    }
    #value(value) {
      var held = String(value).replace(/^[\t\n\r ]+|[\t\n\r ]+$/g, '');
      if (/[\0\r\n]/.test(held)) { throw new TypeError('Headers: a header value cannot hold a line break'); }
      return held;
    }
    append(name, value) {
      var key = this.#name(name);
      var held = this.#value(value);
      if (this.#values.has(key)) { this.#values.get(key).push(held); } else { this.#values.set(key, [held]); }
    }
    delete(name) { this.#values.delete(this.#name(name)); }
    get(name) {
      var held = this.#values.get(this.#name(name));
      return held === undefined ? null : held.join(', ');
    }
    getSetCookie() { return (this.#values.get('set-cookie') || []).slice(); }
    has(name) { return this.#values.has(this.#name(name)); }
    set(name, value) { this.#values.set(this.#name(name), [this.#value(value)]); }
    forEach(callback, self) { for (var pair of this) { callback.call(self, pair[1], pair[0], this); } }
    *entries() {
      for (var name of Array.from(this.#values.keys()).sort()) {
        var held = this.#values.get(name);
        if (held === undefined) { continue; }
        if (name === 'set-cookie') { for (var cookie of held) { yield [name, cookie]; } }
        else { yield [name, held.join(', ')]; }
      }
    }
    *keys() { for (var pair of this) { yield pair[0]; } }
    *values() { for (var pair of this) { yield pair[1]; } }
    [Symbol.iterator]() { return this.entries(); }
  }

  var settle = function (read) { return new P(function (resolve) { resolve(read()); }); };

  // ── files and forms ──
  class Blob {
    #bytes; #type;
    static { blobBytes = function (value) { return typeof value === 'object' && value !== null && #bytes in value ? value.#bytes : null; }; }
    constructor(parts, options) {
      var held = [];
      var size = 0;
      for (var part of parts === undefined ? [] : parts) {
        var blob = blobBytes(part);
        var bytes = blob !== null ? blob
          : isView(part) || part instanceof ArrayBuffer ? bytesOf(part, 'a part')
          : host.encode(text(part));
        held.push(bytes);
        size += bytes.length;
      }
      this.#bytes = new U8(size);
      var at = 0;
      for (var piece of held) { this.#bytes.set(piece, at); at += piece.length; }
      var type = options && options.type !== undefined ? String(options.type) : '';
      this.#type = /^[\x20-\x7e]*$/.test(type) ? type.toLowerCase() : '';
    }
    get size() { return this.#bytes.length; }
    get type() { return this.#type; }
    slice(start, end, type) { return new Blob([this.#bytes.slice(start, end)], { type: type === undefined ? '' : type }); }
    text() { var held = this.#bytes; return settle(function () { return asText(held); }); }
    arrayBuffer() { var held = this.#bytes; return settle(function () { return held.slice().buffer; }); }
    bytes() { var held = this.#bytes; return settle(function () { return held.slice(); }); }
    stream() { throw new DOMException('Blob.stream() is not supported in server code; read arrayBuffer()', 'NotSupportedError'); }
    get [Symbol.toStringTag]() { return 'Blob'; }
  }
  class File extends Blob {
    #name; #modified;
    constructor(parts, name, options) {
      super(parts, options);
      this.#name = text(name);
      this.#modified = options && options.lastModified !== undefined ? Math.trunc(Number(options.lastModified)) : Date.now();
    }
    get name() { return this.#name; }
    get lastModified() { return this.#modified; }
    get webkitRelativePath() { return ''; }
    get [Symbol.toStringTag]() { return 'File'; }
  }
  class FormData {
    #entries = [];
    static {
      isForm = function (value) { return typeof value === 'object' && value !== null && #entries in value; };
      formEntries = function (form) { return form.#entries; };
    }
    constructor(form) {
      if (form !== undefined) { throw new TypeError('FormData: there is no <form> element to read in server code'); }
    }
    #entry(name, value, filename) {
      if (blobBytes(value) === null) { return [text(name), text(value)]; }
      if (filename === undefined && value instanceof File) { return [text(name), value]; }
      return [text(name), new File([value], filename === undefined ? 'blob' : filename, { type: value.type })];
    }
    append(name, value, filename) { this.#entries.push(this.#entry(name, value, filename)); }
    set(name, value, filename) {
      var fresh = this.#entry(name, value, filename);
      var at = this.#entries.findIndex(function (held) { return held[0] === fresh[0]; });
      if (at < 0) { this.#entries.push(fresh); return; }
      this.#entries[at] = fresh;
      this.#entries = this.#entries.filter(function (held, i) { return i <= at || held[0] !== fresh[0]; });
    }
    delete(name) { var key = text(name); this.#entries = this.#entries.filter(function (held) { return held[0] !== key; }); }
    get(name) { var all = this.getAll(name); return all.length === 0 ? null : all[0]; }
    getAll(name) {
      var key = text(name);
      return this.#entries.filter(function (held) { return held[0] === key; }).map(function (held) { return held[1]; });
    }
    has(name) { return this.getAll(name).length > 0; }
    forEach(callback, self) { for (var pair of this) { callback.call(self, pair[1], pair[0], this); } }
    *entries() { for (var i = 0; i < this.#entries.length; i++) { yield [this.#entries[i][0], this.#entries[i][1]]; } }
    *keys() { for (var pair of this) { yield pair[0]; } }
    *values() { for (var pair of this) { yield pair[1]; } }
    [Symbol.iterator]() { return this.entries(); }
    get [Symbol.toStringTag]() { return 'FormData'; }
  }
  var quoted = function (value) { return value.replace(/\r\n|\r|\n/g, '%0D%0A').replace(/"/g, '%22'); };
  var formBytes = function (form) {
    // From the run's own stream, so a replay writes the same body.
    var boundary = '----albedo';
    for (var byte of randomBytes(16)) { boundary += (byte + 256).toString(16).slice(1); }
    var parts = [];
    for (var entry of formEntries(form)) {
      var head = '--' + boundary + '\r\nContent-Disposition: form-data; name="' + quoted(entry[0]) + '"';
      if (typeof entry[1] === 'string') {
        parts.push(head + '\r\n\r\n' + entry[1].replace(/\r\n|\r|\n/g, '\r\n') + '\r\n');
      } else {
        parts.push(head + '; filename="' + quoted(entry[1].name) + '"\r\nContent-Type: '
          + (entry[1].type || 'application/octet-stream') + '\r\n\r\n', entry[1], '\r\n');
      }
    }
    parts.push('--' + boundary + '--\r\n');
    return [blobBytes(new Blob(parts)), 'multipart/form-data; boundary=' + boundary];
  };
  var readForm = function (held, type) {
    var form = new FormData();
    if (/^application\/x-www-form-urlencoded/i.test(type)) {
      new URLSearchParams(asText(held)).forEach(function (value, name) { form.append(name, value); });
      return form;
    }
    var parts = whole(host.multipart, asBytes(held), type);
    if (typeof parts === 'string') { throw new TypeError('formData(): ' + parts); }
    for (var part of parts) {
      form.append(part[0], part[1] === null ? asText(part[3]) : new File([part[3]], part[1], { type: part[2] }));
    }
    return form;
  };

  // What a request and an answer both are. There are no streams: a body is whole
  // before the code that reads it runs, and can be read again.
  class Body {
    #held = null;
    static {
      hold = function (target, held) { target.#held = held; };
      heldIn = function (target) { return target.#held; };
    }
    get body() { return null; }
    get bodyUsed() { return false; }
    text() { var held = this.#held; return settle(function () { return asText(held); }); }
    json() { var held = this.#held; return settle(function () { return parse(asText(held)); }); }
    arrayBuffer() { var held = this.#held; return settle(function () { return asBytes(held).buffer; }); }
    bytes() { var held = this.#held; return settle(function () { return asBytes(held); }); }
    blob() {
      var held = this.#held;
      var type = this.headers.get('content-type');
      return settle(function () { return new Blob([asBytes(held)], { type: type === null ? '' : type }); });
    }
    formData() {
      var held = this.#held;
      var type = this.headers.get('content-type');
      return settle(function () { return readForm(held, type === null ? '' : type); });
    }
  }

  class Request extends Body {
    #url; #method; #headers; #signal;
    static {
      isRequest = function (value) { return typeof value === 'object' && value !== null && #url in value ? value.#plain() : null; };
      // The request a visitor sent, as the host describes it.
      incoming = function (record) {
        var made = new Request(record.url);
        made.#method = record.method;
        made.#headers = rawHeaders(record.headers);
        hold(made, offWire(record));
        return made;
      };
    }
    constructor(input, init) {
      super();
      var asked = describe(input, init);
      this.#url = new URL(asked.url).href;
      this.#method = asked.method;
      this.#headers = new Headers(asked.headers);
      if (asked.body !== null && (this.#method === 'GET' || this.#method === 'HEAD')) {
        throw new TypeError('Request with GET/HEAD method cannot have body.');
      }
      hold(this, asked.body);
      var from = isRequest(input);
      var signal = init && init.signal !== undefined ? init.signal : from === null ? null : from.signal;
      this.#signal = signal === null ? new AbortController().signal : signal;
    }
    #plain() { return { url: this.#url, method: this.#method, headers: this.#headers, body: heldIn(this), signal: this.#signal }; }
    get url() { return this.#url; }
    get method() { return this.#method; }
    get headers() { return this.#headers; }
    get signal() { return this.#signal; }
    clone() { return new Request(this); }
  }

  class Response extends Body {
    #status; #statusText; #headers; #url = '';
    static {
      makeResponse = function (record) {
        var response = new Response(null);
        response.#status = record.status;
        response.#headers = rawHeaders(record.headers);
        response.#url = record.url;
        hold(response, offWire(record));
        return response;
      };
      // An endpoint's answer, for the host to send; `null` when it is not one.
      outgoing = function (value) {
        if (typeof value !== 'object' || value === null || !(#status in value)) { return null; }
        var wire = onWire(heldIn(value));
        return { __proto__: null, status: value.#status, headers: Array.from(value.#headers), body: wire.body, b64: wire.b64 };
      };
    }
    constructor(body, init) {
      super();
      var options = init === undefined || init === null ? {} : init;
      var status = options.status === undefined ? 200 : Number(options.status);
      if (!(status >= 200 && status <= 599)) { throw new RangeError('Response: status must be between 200 and 599'); }
      var held = holdBody(body);
      if (held[0] !== null && (status === 204 || status === 205 || status === 304)) {
        throw new TypeError('Response: a ' + status + ' answer cannot have a body');
      }
      this.#status = status;
      this.#statusText = options.statusText === undefined ? '' : String(options.statusText);
      this.#headers = new Headers(options.headers);
      hold(this, held[0]);
      var type = held[1] !== null ? held[1] : typeof body === 'string' ? 'text/plain;charset=UTF-8' : null;
      if (type !== null && !this.#headers.has('content-type')) { this.#headers.set('content-type', type); }
    }
    static json(data, init) {
      var response = new Response(stringify(data), init);
      if (!(init && init.headers && new Headers(init.headers).has('content-type'))) {
        response.headers.set('content-type', 'application/json');
      }
      return response;
    }
    // A path is allowed as well as a whole URL.
    static redirect(url, status) {
      var code = status === undefined ? 302 : Number(status);
      if ([301, 302, 303, 307, 308].indexOf(code) < 0) { throw new RangeError('Response.redirect: ' + code + ' is not a redirect'); }
      var to = String(url);
      return new Response(null, { status: code, headers: { location: to.charAt(0) === '/' ? to : new URL(to).href } });
    }
    get status() { return this.#status; }
    get statusText() { return this.#statusText; }
    get ok() { return this.#status >= 200 && this.#status < 300; }
    get headers() { return this.#headers; }
    get url() { return this.#url; }
    get type() { return 'default'; }
    get redirected() { return false; }
    clone() {
      var copy = new Response(null);
      copy.#status = this.#status;
      copy.#statusText = this.#statusText;
      copy.#headers = new Headers(this.#headers);
      copy.#url = this.#url;
      hold(copy, heldIn(this));
      return copy;
    }
  }

  // Here so that a client which only holds the constructor can be built. A
  // connection outlives any pass, so opening one is refused.
  class WebSocket extends EventTarget {
    static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3;
    constructor(url) {
      super();
      throw new DOMException('WebSocket: server code cannot hold a connection open, so ' + String(url)
        + ' was not opened. Connect from the browser, or call the service over fetch().', 'NotSupportedError');
    }
  }

  // The older way to ask, over the same `fetch`: some clients' browser builds
  // know no other. A request is always asynchronous.
  class XMLHttpRequest extends EventTarget {
    static UNSENT = 0; static OPENED = 1; static HEADERS_RECEIVED = 2; static LOADING = 3; static DONE = 4;
    #asked = null; #answer = null; #body = null; #state = 0; #going = null;
    responseType = ''; timeout = 0; withCredentials = false; upload = new EventTarget();
    onreadystatechange = null; onload = null; onerror = null; onabort = null; ontimeout = null; onloadend = null;
    #move(state) { this.#state = state; this.#tell('readystatechange'); }
    #tell(type) {
      var event = new Event(type);
      var own = this['on' + type];
      if (typeof own === 'function') {
        try { dispatchTo(event, this); own.call(this, event); } catch (err) { P.reject(err); }
      }
      this.dispatchEvent(event);
    }
    #end(type) { this.#going = null; this.#move(4); this.#tell(type); this.#tell('loadend'); }
    #stop(type) { var going = this.#going; this.#end(type); going.abort(); }
    open(method, url, isAsync) {
      if (isAsync === false) { throw new DOMException('XMLHttpRequest: server code cannot make a request that blocks', 'NotSupportedError'); }
      this.#asked = { method: String(method), url: String(url), headers: new Headers() };
      this.#answer = null;
      this.#body = null;
      this.#move(1);
    }
    setRequestHeader(name, value) {
      if (this.#state !== 1) { throw new DOMException('XMLHttpRequest: open() it first', 'InvalidStateError'); }
      this.#asked.headers.append(name, value);
    }
    send(body) {
      if (this.#state !== 1 || this.#going !== null) { throw new DOMException('XMLHttpRequest: open() it first', 'InvalidStateError'); }
      var asked = this.#asked;
      var going = new AbortController();
      this.#going = going;
      if (this.timeout > 0) {
        addTimer('XMLHttpRequest.timeout', () => { if (this.#going === going) { this.#stop('timeout'); } }, this.timeout, [], false);
      }
      var bare = body === undefined || body === null || /^(get|head)$/i.test(asked.method);
      globalThis.fetch(asked.url, { method: asked.method, headers: asked.headers, body: bare ? undefined : body, signal: going.signal })
        .then((answer) => answer.arrayBuffer().then((bytes) => {
          if (this.#going !== going) { return; }
          this.#answer = answer;
          this.#move(2);
          this.#body = bytes;
          this.#end('load');
        }), () => { if (this.#going === going) { this.#end('error'); } });
    }
    abort() { if (this.#going !== null) { this.#stop('abort'); } }
    get readyState() { return this.#state; }
    get status() { return this.#answer === null ? 0 : this.#answer.status; }
    get statusText() { return this.#answer === null ? '' : this.#answer.statusText; }
    get responseURL() { return this.#answer === null ? '' : this.#answer.url; }
    get responseText() { return this.#body === null ? '' : asText(new U8(this.#body)); }
    get response() {
      if (this.responseType === '' || this.responseType === 'text') { return this.responseText; }
      if (this.#body === null) { return null; }
      if (this.responseType === 'arraybuffer') { return this.#body; }
      if (this.responseType === 'blob') {
        var type = this.getResponseHeader('content-type');
        return new Blob([this.#body], { type: type === null ? '' : type });
      }
      try { return parse(this.responseText); } catch (_err) { return null; }
    }
    getResponseHeader(name) { return this.#answer === null ? null : this.#answer.headers.get(name); }
    getAllResponseHeaders() {
      return this.#answer === null ? '' : Array.from(this.#answer.headers, function (pair) { return pair[0] + ': ' + pair[1] + '\r\n'; }).join('');
    }
  }

  // ── base64 ──
  var ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  var btoa = function btoa(data) {
    var s = String(data);
    var out = '';
    for (var i = 0; i < s.length; i += 3) {
      var a = s.charCodeAt(i);
      var b = i + 1 < s.length ? s.charCodeAt(i + 1) : 0;
      var c = i + 2 < s.length ? s.charCodeAt(i + 2) : 0;
      if (a > 255 || b > 255 || c > 255) {
        throw new DOMException('btoa: the string holds a character outside Latin-1', 'InvalidCharacterError');
      }
      out += ALPHABET[a >> 2] + ALPHABET[(a & 3) << 4 | b >> 4]
        + (i + 1 < s.length ? ALPHABET[(b & 15) << 2 | c >> 6] : '=')
        + (i + 2 < s.length ? ALPHABET[c & 63] : '=');
    }
    return out;
  };
  var atob = function atob(data) {
    var s = String(data).replace(/[\t\n\f\r ]+/g, '');
    if (s.length % 4 === 0) { s = s.replace(/={1,2}$/, ''); }
    if (s.length % 4 === 1 || /[^A-Za-z0-9+/]/.test(s)) {
      throw new DOMException('atob: the string is not valid base64', 'InvalidCharacterError');
    }
    var out = '';
    var held = 0;
    var bits = 0;
    for (var i = 0; i < s.length; i++) {
      held = (held << 6 | ALPHABET.indexOf(s[i])) & 0xffffff;
      bits += 6;
      if (bits >= 8) { bits -= 8; out += String.fromCharCode(held >> bits & 255); }
    }
    return out;
  };

  // ── crypto ──
  var keys = new WeakMap();
  class CryptoKey {
    constructor(key) { if (key !== internal) { throw new TypeError('Illegal constructor'); } }
    get type() { return keys.get(this).type; }
    get extractable() { return keys.get(this).extractable; }
    get algorithm() { return keys.get(this).algorithm; }
    get usages() { return keys.get(this).usages.slice(); }
  }
  var unsupported = function (what) {
    return new DOMException('crypto.subtle: ' + what + ' is not supported in server code', 'NotSupportedError');
  };
  var named = function (algorithm) {
    return String(typeof algorithm === 'string' ? algorithm : algorithm && algorithm.name).toUpperCase();
  };
  var HASHES = { 'SHA-256': true, 'SHA-384': true, 'SHA-512': true };
  var hashOf = function (algorithm) {
    var hash = named(algorithm);
    if (!hasOwn.call(HASHES, hash)) { throw unsupported(hash); }
    return hash;
  };
  var fromUrl64 = function (value) {
    var raw = atob(String(value).replace(/-/g, '+').replace(/_/g, '/'));
    var out = new U8(raw.length);
    for (var i = 0; i < raw.length; i++) { out[i] = raw.charCodeAt(i); }
    return out;
  };
  var usable = function (key, algorithm, usage) {
    var held = keys.get(key);
    if (held === undefined) { throw new TypeError('crypto.subtle: that is not a CryptoKey'); }
    if (held.algorithm.name.toUpperCase() !== named(algorithm) || held.usages.indexOf(usage) < 0) {
      throw new DOMException('crypto.subtle: this key cannot ' + usage + ' with ' + named(algorithm), 'InvalidAccessError');
    }
    return held;
  };
  var importKey = function (format, data, algorithm, extractable, usages) {
    var name = named(algorithm);
    var jwk = format === 'jwk' ? data : null;
    var held = { extractable: !!extractable, usages: Array.from(usages) };
    if (name === 'HMAC') {
      if (format !== 'raw' && (jwk === null || jwk.kty !== 'oct')) { throw unsupported('an HMAC key in this format'); }
      held.type = 'secret';
      held.secret = jwk === null ? new U8(bytesOf(data, 'the key')) : fromUrl64(jwk.k);
      held.algorithm = { name: 'HMAC', hash: { name: hashOf(algorithm.hash) }, length: held.secret.length * 8 };
    } else if (name === 'RSASSA-PKCS1-V1_5' && jwk !== null && jwk.kty === 'RSA' && jwk.d === undefined) {
      held.type = 'public';
      held.first = fromUrl64(jwk.n);
      held.second = fromUrl64(jwk.e);
      held.algorithm = { name: 'RSASSA-PKCS1-v1_5', hash: { name: hashOf(algorithm.hash) } };
    } else if (name === 'ECDSA' && jwk !== null && jwk.kty === 'EC' && jwk.crv === 'P-256' && jwk.d === undefined) {
      held.type = 'public';
      held.first = fromUrl64(jwk.x);
      held.second = fromUrl64(jwk.y);
      held.algorithm = { name: 'ECDSA', namedCurve: 'P-256' };
    } else {
      throw unsupported('importing this ' + name + ' key');
    }
    var key = new CryptoKey(internal);
    keys.set(key, held);
    return key;
  };
  class SubtleCrypto {
    constructor(key) { if (key !== internal) { throw new TypeError('Illegal constructor'); } }
    digest(algorithm, data) {
      return settle(function () { return whole(host.digest, bytesOf(data, 'the data'), hashOf(algorithm)).buffer; });
    }
    importKey(format, data, algorithm, extractable, usages) {
      return settle(function () { return importKey(format, data, algorithm, extractable, usages); });
    }
    sign(algorithm, key, data) {
      return settle(function () {
        var held = usable(key, algorithm, 'sign');
        if (held.type !== 'secret') { throw unsupported('signing with ' + held.algorithm.name); }
        return host.hmac(held.algorithm.hash.name, held.secret, bytesOf(data, 'the data')).buffer;
      });
    }
    verify(algorithm, key, signature, data) {
      return settle(function () {
        var held = usable(key, algorithm, 'verify');
        var mark = bytesOf(signature, 'the signature');
        var message = bytesOf(data, 'the data');
        if (held.type === 'secret') {
          return host.hmac_verify(held.algorithm.hash.name, held.secret, mark, message);
        }
        var kind = held.algorithm.name === 'ECDSA' ? 'ECDSA' : 'RSA';
        var hash = kind === 'RSA' ? held.algorithm.hash.name : hashOf(algorithm.hash);
        if (kind === 'ECDSA' && hash !== 'SHA-256') { throw unsupported('ECDSA with ' + hash); }
        return host.verify(kind + ' ' + hash, held.first, held.second, mark, message);
      });
    }
  }
  for (let what of ['encrypt', 'decrypt', 'generateKey', 'deriveKey', 'deriveBits', 'exportKey', 'wrapKey', 'unwrapKey']) {
    put(SubtleCrypto.prototype, what, function () { return P.reject(unsupported(what)); });
  }
  var HEX = [];
  for (var n = 0; n < 256; n++) { HEX.push((n + 256).toString(16).slice(1)); }
  var subtle = new SubtleCrypto(internal);
  class Crypto {
    constructor(key) { if (key !== internal) { throw new TypeError('Illegal constructor'); } }
    get subtle() { return subtle; }
    getRandomValues(view) {
      if (!isView(view) || view instanceof DataView || view instanceof Float32Array || view instanceof Float64Array) {
        throw new TypeError('crypto.getRandomValues: the argument must be an integer typed array');
      }
      if (view.byteLength > 65536) {
        throw new DOMException('crypto.getRandomValues: at most 65536 bytes at a time', 'QuotaExceededError');
      }
      bytesOf(view).set(randomBytes(view.byteLength));
      return view;
    }
    randomUUID() {
      var b = randomBytes(16);
      b[6] = b[6] & 15 | 64;
      b[8] = b[8] & 63 | 128;
      var out = '';
      for (var i = 0; i < 16; i++) { out += (i === 4 || i === 6 || i === 8 || i === 10 ? '-' : '') + HEX[b[i]]; }
      return out;
    }
  }

  // ── structuredClone ──
  var structuredClone = function structuredClone(value) {
    var seen = new Map();
    var copy = function (from) {
      if (typeof from === 'function' || typeof from === 'symbol') {
        throw new DOMException(String(from) + ' could not be cloned.', 'DataCloneError');
      }
      if (typeof from !== 'object' || from === null) { return from; }
      if (seen.has(from)) { return seen.get(from); }
      var keep = function (made) { seen.set(from, made); return made; };
      if (from instanceof Date) { return keep(new Date(from.getTime())); }
      if (from instanceof RegExp) { return keep(new RegExp(from.source, from.flags)); }
      if (from instanceof ArrayBuffer) { return keep(from.slice(0)); }
      if (isView(from)) {
        var buffer = copy(from.buffer);
        return keep(new from.constructor(buffer, from.byteOffset, from instanceof DataView ? from.byteLength : from.length));
      }
      if (from instanceof Map) {
        var map = keep(new Map());
        from.forEach(function (held, key) { map.set(copy(key), copy(held)); });
        return map;
      }
      if (from instanceof Set) {
        var set = keep(new Set());
        from.forEach(function (held) { set.add(copy(held)); });
        return set;
      }
      if (from instanceof Error) {
        var error = keep(Object.create(Object.getPrototypeOf(from)));
        put(error, 'message', from.message);
        put(error, 'stack', from.stack);
        return error;
      }
      if (from instanceof P || from instanceof WeakMap || from instanceof WeakSet) {
        throw new DOMException('This object could not be cloned.', 'DataCloneError');
      }
      var made = keep(Array.isArray(from) ? new Array(from.length) : {});
      for (var key of Object.keys(from)) {
        defineProperty(made, key, { value: copy(from[key]), writable: true, enumerable: true, configurable: true });
      }
      return made;
    };
    return copy(value);
  };

  return { request: request, response: makeResponse, incoming: incoming, outgoing: outgoing, globals: {
    DOMException: DOMException, Event: Event, CustomEvent: CustomEvent, EventTarget: EventTarget,
    AbortSignal: AbortSignal, AbortController: AbortController,
    URL: URL, URLSearchParams: URLSearchParams, WebSocket: WebSocket, XMLHttpRequest: XMLHttpRequest,
    Headers: Headers, Request: Request, Response: Response, Blob: Blob, File: File, FormData: FormData,
    atob: atob, btoa: btoa, structuredClone: structuredClone,
    crypto: new Crypto(internal), Crypto: Crypto, CryptoKey: CryptoKey, SubtleCrypto: SubtleCrypto
  } };
};
