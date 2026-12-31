//! A browser component without React, following shared values: the compiled
//! script, the client runtime and the live store that ship, over a small DOM.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use dom_render_compiler::runtime::quickjs_engine::{
    build_live_runtime_script, compile_client_island_module,
};
use rquickjs::{CatchResultExt, Context, Runtime};

const CLIENT_RUNTIME: &str = include_str!("../assets/albedo-client.js");

const DOM: &str = r#"
var said = [];
globalThis.console = { error: function () { said.push([].map.call(arguments, function (e) { return String(e && e.message || e); }).join(' ')); } };
var tasks = [];
globalThis.queueMicrotask = function (fn) { tasks.push(fn); };
globalThis.setTimeout = function (fn) { tasks.push(fn); };
function settle() { while (tasks.length) { tasks.shift()(); } }
function node(type, tag) {
  var n = { nodeType: type, childNodes: [], parentNode: null, attrs: {}, on: {} };
  if (tag) { n.tagName = n.nodeName = tag.toUpperCase(); }
  function next(only) {
    var all = n.parentNode ? n.parentNode.childNodes : [];
    for (var i = all.indexOf(n) + 1; i > 0 && i < all.length; i++) {
      if (!only || all[i].nodeType === 1) { return all[i]; }
    }
    return null;
  }
  Object.defineProperty(n, 'firstChild', { get: function () { return n.childNodes[0] || null; } });
  Object.defineProperty(n, 'nextSibling', { get: function () { return next(false); } });
  Object.defineProperty(n, 'nextElementSibling', { get: function () { return next(true); } });
  Object.defineProperty(n, 'textContent', { get: function () {
    return n.nodeType === 3 ? n.nodeValue : n.childNodes.map(function (c) { return c.textContent; }).join(''); } });
  function out(c) { if (c.parentNode) { c.parentNode.childNodes.splice(c.parentNode.childNodes.indexOf(c), 1); c.parentNode = null; } }
  n.appendChild = function (c) { return n.insertBefore(c, null); };
  n.insertBefore = function (c, ref) {
    out(c);
    n.childNodes.splice(ref ? n.childNodes.indexOf(ref) : n.childNodes.length, 0, c);
    c.parentNode = n; return c;
  };
  n.removeChild = function (c) { out(c); return c; };
  n.setAttribute = function (k, v) { n.attrs[k] = String(v); };
  n.removeAttribute = function (k) { delete n.attrs[k]; };
  n.getAttribute = function (k) { return k in n.attrs ? n.attrs[k] : null; };
  n.addEventListener = function (t, f) { n.on[t] = f; };
  n.removeEventListener = function (t) { delete n.on[t]; };
  n.click = function () { n.on.click({ type: 'click', target: n }); settle(); };
  return n;
}
globalThis.document = {
  createElement: function (tag) { return node(1, tag); },
  createTextNode: function (text) { var n = node(3); n.nodeValue = String(text); return n; }
};
function el(tag, attrs, kids) {
  var n = node(1, tag);
  Object.keys(attrs || {}).forEach(function (k) { n.setAttribute(k, attrs[k]); });
  (kids || []).forEach(function (k) { n.appendChild(typeof k === 'string' ? document.createTextNode(k) : k); });
  return n;
}
function html(n) {
  if (n.nodeType === 3) { return n.nodeValue; }
  return '<' + n.tagName.toLowerCase() + '>' + n.childNodes.map(html).join('') + '</' + n.tagName.toLowerCase() + '>';
}
// What the server puts after an island's root.
function data(shared, topics) {
  return el('script', { 'data-albedo-live': '' }, [JSON.stringify({ topics: topics || {}, shared: shared })]);
}
function wake(root, props) {
  __ALBEDO_HYDRATE_ISLAND({ component_id: 7, module_path: 'components/x', props: props || {}, target: root });
  settle();
}
function send(slot, message) { __albedo_live.set(slot, JSON.stringify(message)); settle(); }
"#;

/// The JSON of `steps`, run where the island `source` is loaded.
fn run(source: &str, steps: &str) -> serde_json::Value {
    let island = compile_client_island_module("components/x.tsx", source, 7).expect("compiles");
    let runtime = Runtime::new().unwrap();
    let context = Context::full(&runtime).unwrap();
    let out: String = context.with(|ctx| {
        for script in [DOM, CLIENT_RUNTIME, &build_live_runtime_script(), &island] {
            ctx.eval::<(), _>(script).catch(&ctx).expect("loads");
        }
        ctx.eval(format!("(function () {{ {steps} }})()"))
            .catch(&ctx)
            .unwrap_or_else(|err| panic!("{err}\n{island}"))
    });
    serde_json::from_str(&out).unwrap()
}

const TEXT: &str = r#"
import { useEffect, useState } from "react";
import { useSharedSlot } from "albedo";
export default function Total({ of }) {
  const [c, set] = useState(1);
  const n = useSharedSlot("total");
  useEffect(() => {}, []);
  return <button onClick={() => set(c + 1)}>{of} now {n || 0} and {c}</button>;
}
"#;

#[test]
fn text_follows_a_shared_value_and_its_own_state() {
    let got = run(
        TEXT,
        r#"
        var root = el('button', { 'data-albedo-island': '7' }, ['a now 7 and 1']);
        var body = el('div', {}, [root, data({ total: { slot: 5, v: 1, value: 7 } })]);
        wake(root, { of: 'a' });
        var log = [root.textContent, body.childNodes[0] === root];
        send(5, { v: 2, all: 9 }); log.push(root.textContent);
        root.click(); log.push(root.textContent);
        send(5, { v: 3, all: 11 }); log.push(root.textContent);
        // An older one does not win.
        send(5, { v: 2, all: 1 }); log.push(root.textContent, said.length);
        return JSON.stringify(log);
    "#,
    );
    assert_eq!(
        got,
        serde_json::json!([
            "a now 7 and 1",
            true,
            "a now 9 and 1",
            "a now 9 and 2",
            "a now 11 and 2",
            "a now 11 and 2",
            0
        ])
    );
}

#[test]
fn two_of_one_component_follow_one_value_until_each_ends() {
    let got = run(
        TEXT,
        r#"
        var one = el('button', { 'data-albedo-island': '7' }, ['a now 7 and 1']);
        var two = el('button', { 'data-albedo-island': '7', 'data-albedo-copy': '2' }, ['b now 7 and 1']);
        var seed = { total: { slot: 5, v: 1, value: 7 } };
        el('div', {}, [one, data(seed), two, data(seed)]);
        wake(one, { of: 'a' }); wake(two, { of: 'b' });
        send(5, { v: 2, all: 8 });
        var log = [one.textContent, two.textContent];
        __albedoClient.disposeRoot(one);
        send(5, { v: 3, all: 9 });
        log.push(one.textContent, two.textContent, said.length);
        return JSON.stringify(log);
    "#,
    );
    assert_eq!(
        got,
        serde_json::json!([
            "a now 8 and 1",
            "b now 8 and 1",
            "a now 8 and 1",
            "b now 9 and 1",
            0
        ])
    );
}

#[test]
fn an_island_that_wakes_late_adopts_its_markup_then_catches_up() {
    let got = run(
        TEXT,
        r#"
        var root = el('button', { 'data-albedo-island': '7' }, ['a now 7 and 1']);
        el('div', {}, [root, data({ total: { slot: 5, v: 1, value: 7 } })]);
        // The lane is open before the island is awake.
        send(5, { v: 2, all: 40 });
        wake(root, { of: 'a' });
        return JSON.stringify([root.textContent, said.length]);
    "#,
    );
    assert_eq!(got, serde_json::json!(["a now 40 and 1", 0]));
}

#[test]
fn a_list_follows_splices_and_whole_values() {
    let got = run(
        r#"
import { useEffect } from "react";
import { useSharedSlot } from "albedo";
function useRows() { return useSharedSlot("list") || []; }
export default function List() {
  const rows = useSharedSlot("list") || [];
  useEffect(() => {}, []);
  return <ul>{rows.map((r) => <li key={r.id}>{r.id}</li>)}</ul>;
}
"#,
        r#"
        var root = el('ul', { 'data-albedo-island': '7', 'data-albedo-list-slot': 'list' }, [el('li', {}, ['1'])]);
        el('div', {}, [root, data({ list: { slot: 6, v: 1, value: [{ id: 1 }] } })]);
        wake(root);
        var log = [html(root)];
        send(6, { v: 2, from: 1, at: 1, del: 0, rows: [{ id: 2 }, { id: 3 }] }); log.push(html(root));
        send(6, { v: 3, from: 2, at: 0, del: 1, rows: [] }); log.push(html(root));
        send(6, { v: 4, all: [] }); log.push(html(root));
        send(6, { v: 5, all: null }); log.push(html(root), said.length);
        return JSON.stringify(log);
    "#,
    );
    assert_eq!(
        got,
        serde_json::json!([
            "<ul><li>1</li></ul>",
            "<ul><li>1</li><li>2</li><li>3</li></ul>",
            "<ul><li>2</li><li>3</li></ul>",
            "<ul></ul>",
            "<ul></ul>",
            0
        ])
    );
}

const QUIET: &str = r#"
import { useEffect } from "react";
import { useSharedSlot } from "albedo";
export default function Quiet() {
  const n = useSharedSlot("total");
  useEffect(() => {}, []);
  return n ? <em>{n} said</em> : null;
}
"#;

#[test]
fn one_that_draws_nothing_yet_appears_in_its_place() {
    let got = run(
        QUIET,
        r#"
        var root = el('div', { 'data-albedo-island': '7', 'data-albedo-held': '' });
        var body = el('div', {}, [root, data({ total: { slot: 5, v: 0, value: null } }), el('p')]);
        wake(root);
        var log = [html(body)];
        send(5, { v: 2, all: 3 }); log.push(html(root));
        send(5, { v: 3, all: 0 }); log.push(html(root), said.length);
        return JSON.stringify(log.slice(1));
    "#,
    );
    assert_eq!(
        got,
        serde_json::json!(["<div><em>3 said</em></div>", "<div></div>", 0])
    );
}

#[test]
fn one_that_goes_and_comes_back_does_so_in_its_place() {
    let got = run(
        QUIET,
        r#"
        var root = el('em', { 'data-albedo-island': '7' }, ['3 said']);
        var body = el('div', {}, [root, data({ total: { slot: 5, v: 1, value: 3 } }), el('p')]);
        wake(root);
        send(5, { v: 2, all: 0 });
        var log = [body.childNodes.map(function (n) { return n.tagName; }).join()];
        send(5, { v: 3, all: 4 });
        log.push(body.childNodes.map(function (n) { return n.tagName; }).join(), body.childNodes[0].textContent);
        return JSON.stringify(log);
    "#,
    );
    assert_eq!(
        got,
        serde_json::json!(["SCRIPT,P", "EM,SCRIPT,P", "4 said"])
    );
}

/// The server draws `{flag}` alone as its word and an object as JSON; the browser
/// drew nothing and `[object Object]`.
#[test]
fn a_value_alone_reads_the_same_from_both() {
    let got = run(
        r#"
import { useEffect } from "react";
import { useSharedSlot } from "albedo";
export default function Flag() {
  const v = useSharedSlot("flag");
  useEffect(() => {}, []);
  return <b>{v}</b>;
}
"#,
        r#"
        var root = el('b', { 'data-albedo-island': '7' }, ['true']);
        el('div', {}, [root, data({ flag: { slot: 5, v: 1, value: true } })]);
        wake(root);
        var log = [root.textContent];
        send(5, { v: 2, all: { a: 1 } }); log.push(root.textContent, said.length);
        return JSON.stringify(log);
    "#,
    );
    assert_eq!(got, serde_json::json!(["true", "{\"a\":1}", 0]));
}

/// A read no component of the page makes: the island runs, and says so once.
#[test]
fn a_read_the_page_was_not_given_is_named_and_empty() {
    let got = run(
        TEXT,
        r#"
        var root = el('button', { 'data-albedo-island': '7' }, ['a now 0 and 1']);
        el('div', {}, [root]);
        wake(root, { of: 'a' });
        root.click(); root.click();
        return JSON.stringify([root.textContent, said.length, said[0].indexOf('"total"') > 0]);
    "#,
    );
    assert_eq!(got[0], "a now 0 and 3");
    assert_eq!(got[1], 1);
    assert_eq!(got[2], true);
}

/// Two components of one page may give one name to different reads of a source.
#[test]
fn a_declared_source_is_found_by_what_is_read() {
    let source = r#"
import { useEffect } from "react";
import { useSharedSlot } from "albedo";
import { ops } from "albedo/sources";
export default function Status({ params }) {
  const status = useSharedSlot(ops.status({ id: params.id }));
  useEffect(() => {}, []);
  return <b>{status.state}</b>;
}
"#;
    let island = compile_client_island_module("components/x.tsx", source, 7).expect("compiles");
    let at = island.find("__albedo_topic(\"").expect("looked up") + "__albedo_topic(".len();
    let read = &island[at..at + island[at..].find("\")").unwrap() + 1];
    assert_ne!(read, "\"status\"", "{island}");
    let got = run(
        source,
        &format!(
            r#"
        var root = el('b', {{ 'data-albedo-island': '7' }}, ['up']);
        var topics = {{}}; topics[{read}] = 'aperture:ops:1';
        el('div', {{}}, [root, data({{ 'aperture:ops:1': {{ slot: 5, v: 1, value: {{ state: 'up' }} }} }}, topics)]);
        wake(root, {{ params: {{ id: '1' }} }});
        send(5, {{ v: 2, all: {{ state: 'down' }} }});
        return JSON.stringify([root.textContent, said.length]);
    "#
        ),
    );
    assert_eq!(got, serde_json::json!(["down", 0]));
}
