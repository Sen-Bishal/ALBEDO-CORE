// The web platform, as server code sees it. See `web_api.rs` for the contract.
//
// Runs as a script and as a strict module (the prelude is replayed as bytecode),
// and in a realm with no host object (the prelude's own equivalence test).
(function (g) {
  'use strict';
  if (typeof g.__albedo_web !== 'undefined') { return; }

  var host = g.__albedo_web_host;
  delete g.__albedo_web_host;
  // Absent in the realm a React island renders in.
  var S = g.__albedo_sealed;

  // Taken before any package runs.
  var P = Promise;
  var stringify = JSON.stringify;
  var parse = JSON.parse;
  var NativeDate = Date;
  var nativeNow = Date.now;
  var nativeRandom = Math.random;
  var construct = Reflect.construct;
  var defineProperty = Object.defineProperty;

  var fix = function (name, value) {
    defineProperty(g, name, { value: value, writable: false, enumerable: false, configurable: false });
  };
  var put = function (target, name, value) {
    defineProperty(target, name, { value: value, writable: true, enumerable: false, configurable: true });
  };

  // ── the pass ──────────────────────────────────────────────────────────
  //
  // A body that calls out runs again from the top for every answer it waits on,
  // and must ask for the same things each time. So while one is open the clock
  // stands still and random values come from the run's own seeded stream.
  var pass = null;

  // A package's top level runs in the pass that first loads it and in no later
  // one, so what it draws must not move the body's own clock or stream.
  var loading = function () { return S !== undefined && S.originDepth() > 0; };
  var inPass = function () { return pass !== null && !loading(); };

  // A loop that waits on the clock must still end: past this many reads the
  // clock creeps forward with them.
  var BUSY_READS = 10000;
  var now = function () {
    if (!inPass()) { return nativeNow(); }
    pass.reads = pass.reads + 1;
    var creep = pass.reads > BUSY_READS ? Math.floor((pass.reads - BUSY_READS) / 1000) : 0;
    return pass.base + pass.skew + creep;
  };

  var ClockDate = function Date(_year, _month, _day, _hours, _minutes, _seconds, _ms) {
    if (new.target === undefined) { return new NativeDate(now()).toString(); }
    var target = new.target === ClockDate ? NativeDate : new.target;
    return construct(NativeDate, arguments.length === 0 ? [now()] : arguments, target);
  };
  defineProperty(ClockDate, 'prototype', {
    value: NativeDate.prototype, writable: false, enumerable: false, configurable: false
  });
  put(NativeDate.prototype, 'constructor', ClockDate);
  put(ClockDate, 'now', now);
  put(ClockDate, 'parse', NativeDate.parse);
  put(ClockDate, 'UTC', NativeDate.UTC);
  put(g, 'Date', ClockDate);

  put(Math, 'random', function random() {
    return host !== undefined && inPass() ? host.random() : nativeRandom();
  });
  var randomBytes = function (length) { return host.bytes(length, inPass()); };

  // FNV-1a-32, as the journal's other digests. A consistency check.
  var digest = function (s) {
    var h = 2166136261;
    for (var i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
    return (h >>> 0).toString(16);
  };

  // ── timers ────────────────────────────────────────────────────────────
  //
  // A timer belongs to the pass that set it, and fires only when the body can go
  // no further without it. Nothing waits here: a real delay is a journal step the
  // host sleeps through with the engine released.
  var SHORT_WAIT = 4;
  var lastTimer = 0;
  var addTimer = function (name, fn, delay, args, every) {
    if (typeof fn !== 'function') { throw new TypeError(name + ': the callback must be a function'); }
    lastTimer = lastTimer + 1;
    if (inPass()) {
      var ms = Number(delay);
      ms = ms > 0 ? Math.min(Math.trunc(ms), 2147483647) : 0;
      if (every && ms < 1) { ms = 1; }
      pass.timers.push({ from: name, id: lastTimer, due: pass.base + pass.skew + ms, ms: ms, fn: fn, args: args, every: every });
    }
    return lastTimer;
  };
  var clearTimer = function (id) {
    if (pass === null) { return; }
    for (var i = 0; i < pass.timers.length; i++) {
      if (pass.timers[i].id === Number(id)) { pass.timers.splice(i, 1); return; }
    }
  };
  put(g, 'setTimeout', function setTimeout(fn, delay, ...args) { return addTimer('setTimeout', fn, delay, args, false); });
  put(g, 'setInterval', function setInterval(fn, delay, ...args) { return addTimer('setInterval', fn, delay, args, true); });
  put(g, 'clearTimeout', function clearTimeout(id) { clearTimer(id); });
  put(g, 'clearInterval', function clearInterval(id) { clearTimer(id); });

  // Fires the next timer. `false` when there is none, or when the body has to be
  // suspended first: on an answer already on its way, or on the wait itself.
  var tick = function (mine) {
    if (mine.failure !== null || mine.bound === null || mine.bound.busy() || mine.timers.length === 0) {
      return false;
    }
    var at = 0;
    for (var i = 1; i < mine.timers.length; i++) {
      if (mine.timers[i].due < mine.timers[at].due) { at = i; }
    }
    var timer = mine.timers[at];
    var wait = timer.due - (mine.base + mine.skew);
    if (wait > SHORT_WAIT) {
      var step = mine.bound.step();
      var asked = digest('t\n' + timer.ms);
      var recorded = step < mine.bound.journal.length ? mine.bound.journal[step] : null;
      if (!recorded) {
        mine.bound.stage({ __proto__: null, k: 't', step: step, ms: wait, digest: asked });
        return false;
      }
      if (recorded.k !== 't' || recorded.d !== asked) {
        mine.failure = 'albedo: it waited on a different timer at step ' + step
          + ' when it re-ran. Code that calls out must do the same things in the same order every time it runs.';
        return false;
      }
    }
    if (wait > 0) { mine.skew = mine.skew + wait; }
    if (timer.every) { timer.due = timer.due + timer.ms; } else { mine.timers.splice(at, 1); }
    try {
      timer.fn.apply(undefined, timer.args);
    } catch (err) {
      // Nothing can catch what a timer throws, and what was to follow it never
      // will, so the pass ends here and says why.
      mine.failure = 'albedo: a ' + timer.from + ' callback failed: '
        + (err !== null && typeof err === 'object' && typeof err.message === 'string' ? err.message : String(err));
      return false;
    }
    return true;
  };

  // ── the request ───────────────────────────────────────────────────────
  var scoped = function (name) {
    if (!inPass() || pass.scope === null) {
      throw new Error('albedo: ' + name + ' is known only while a request is being answered: in a page, '
        + 'an action, a middleware or an endpoint, and not at the top level of a module');
    }
    return pass;
  };
  var TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  var ATTRIBUTE = /^[\x20-\x3a\x3c-\x7e]*$/;
  var SAME_SITE = { __proto__: null, lax: 'Lax', strict: 'Strict', none: 'None' };
  var decodeCookie = function (value) {
    try { return decodeURIComponent(value); } catch (_err) { return value; }
  };
  var cookieLine = function (name, value, options) {
    if (typeof name !== 'string' || !TOKEN.test(name)) {
      throw new TypeError('cookies.set(name, value): that is not a cookie name');
    }
    var line = name + '=' + encodeURIComponent(value);
    var add = function (key, given) {
      var text = String(given);
      if (!ATTRIBUTE.test(text)) { throw new TypeError('cookies.set: ' + key + ' holds a character a cookie cannot carry'); }
      line = line + '; ' + key + '=' + text;
    };
    add('Path', options.path === undefined ? '/' : options.path);
    if (options.domain !== undefined) { add('Domain', options.domain); }
    if (options.maxAge !== undefined) {
      var age = Math.trunc(Number(options.maxAge));
      if (!Number.isFinite(age)) { throw new TypeError('cookies.set: maxAge is a number of seconds'); }
      add('Max-Age', age);
    }
    if (options.expires !== undefined) { add('Expires', new NativeDate(options.expires).toUTCString()); }
    var site = SAME_SITE[String(options.sameSite === undefined ? 'lax' : options.sameSite).toLowerCase()];
    if (site === undefined) { throw new TypeError('cookies.set: sameSite is "lax", "strict" or "none"'); }
    add('SameSite', site);
    if (options.httpOnly !== false) { line = line + '; HttpOnly'; }
    if (options.secure !== false) { line = line + '; Secure'; }
    return line;
  };
  var setCookie = function (name, value, options) {
    var mine = scoped('cookies');
    if (mine.scope.write !== true) {
      throw new Error('albedo: a page has already started to answer, so it cannot set a cookie. '
        + 'Set it in an action, an endpoint or a middleware');
    }
    var line = cookieLine(name, value, options);
    mine.lines = mine.lines.filter(function (kept) { return kept.slice(0, name.length + 1) !== name + '='; });
    mine.lines.push(line);
  };
  put(g, 'cookies', Object.freeze({
    get: function get(name) {
      var held = scoped('cookies').cookies[name];
      return held === undefined ? null : held;
    },
    getAll: function getAll() {
      var held = scoped('cookies').cookies;
      return Object.keys(held).map(function (name) { return { name: name, value: held[name] }; });
    },
    set: function set(name, value, options) {
      setCookie(name, String(value), options === undefined || options === null ? {} : options);
      pass.cookies[name] = String(value);
    },
    delete: function (name, options) {
      var given = options === undefined || options === null ? {} : options;
      setCookie(name, '', { path: given.path, domain: given.domain, maxAge: 0 });
      delete pass.cookies[name];
    }
  }));
  put(g, 'accessToken', function accessToken() { return scoped('accessToken()').scope.token; });

  // Called by the host around one pass of a body. A pass left open by a run that
  // was cut short is replaced, never resumed.
  fix('__ALBEDO_WEB_PASS', function (base, scopeJson) {
    var scope = typeof scopeJson === 'string' ? parse(scopeJson) : null;
    var mine = { base: base, skew: 0, reads: 0, timers: [], bound: null, failure: null, scope: scope, cookies: { __proto__: null }, lines: [] };
    if (scope !== null) {
      for (var name in scope.cookies) { mine.cookies[name] = decodeCookie(scope.cookies[name]); }
    }
    pass = mine;
    return Object.freeze({
      // `{ fetch, step, journal, stage, busy }`, from the pass's prologue.
      bind: function (bound) { mine.bound = bound; },
      tick: function () { return tick(mine); },
      failure: function () { return mine.failure === null ? '' : mine.failure; },
      // How many `setTimeout`s the body left behind when it finished.
      unfired: function () {
        return mine.timers.filter(function (timer) { return timer.from === 'setTimeout'; }).length;
      },
      // The `Set-Cookie` lines the body asked for.
      cookies: function () { return mine.lines; },
      close: function () { if (pass === mine) { pass = null; } }
    });
  });

  // The realm's own `fetch`. A package may take it at load and call it later, so
  // it finds the running pass when called.
  var fetch = function fetch(input, init) {
    if (pass !== null && pass.bound !== null) { return pass.bound.fetch(input, init); }
    return P.reject(new TypeError('fetch() can be called while a page renders, or from an action, '
      + 'a middleware, an endpoint or a job, and not at the top level of a module'));
  };
  g.fetch = fetch;
  if (typeof g.self === 'undefined') { put(g, 'self', g); }

  // ── the classes ───────────────────────────────────────────────────────
  //
  // `web_classes.js`, loaded the first time anything touches one: the realm is
  // rebuilt per request, and most requests never do.
  var classes = null;
  var build = function () {
    if (classes === null) {
      var native = host.classes();
      var make = g.__albedo_web_classes;
      delete g.__albedo_web_classes;
      classes = make(native, stringify, parse, randomBytes, addTimer, put);
    }
    return classes;
  };
  fix('__albedo_web', Object.freeze({
    fetch: fetch,
    // What one `fetch(input, init)` asks for.
    request: function (input, init) { return build().request(input, init); },
    // The `Response` a recorded answer replays as.
    response: function (record) { return build().response(record); },
    // An endpoint's `Request`, and its answer as the host sends it.
    incoming: function (record) { return build().incoming(record); },
    outgoing: function (value) { return build().outgoing(value); }
  }));

  for (let name of ['DOMException', 'Event', 'CustomEvent', 'EventTarget', 'AbortSignal', 'AbortController',
    'URL', 'URLSearchParams', 'WebSocket', 'XMLHttpRequest', 'Headers', 'Request', 'Response',
    'Blob', 'File', 'FormData', 'atob', 'btoa', 'structuredClone',
    'crypto', 'Crypto', 'CryptoKey', 'SubtleCrypto']) {
    defineProperty(g, name, {
      enumerable: false,
      configurable: true,
      get: function () { var value = build().globals[name]; put(g, name, value); return value; },
      set: function (value) { put(g, name, value); }
    });
  }
})(globalThis);
