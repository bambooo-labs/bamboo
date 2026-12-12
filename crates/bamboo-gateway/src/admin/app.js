// SPDX-License-Identifier: Elastic-2.0
// Bamboo admin console. Plain JavaScript, no dependencies, no build step.
// Every value from the server is written with textContent, never as HTML,
// so stored memory text cannot run in the page.
'use strict';

/* ---------- state ---------- */

const S = {
  token: null,
  session: null,
  overview: null,
  partitions: [],
  timer: null,
  traffic: [],
  lastCompleted: null,
  lastAt: null,
};
try { S.token = sessionStorage.getItem('bamboo_admin_token'); } catch (_) { /* private mode */ }

/* ---------- DOM helpers ---------- */

function h(tag, attrs, ...kids) {
  const el = document.createElement(tag);
  setAttrs(el, attrs);
  append(el, kids);
  return el;
}
const SVG = 'http://www.w3.org/2000/svg';
function s(tag, attrs, ...kids) {
  const el = document.createElementNS(SVG, tag);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  append(el, kids);
  return el;
}
function setAttrs(el, attrs) {
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k.startsWith('on') && typeof v === 'function') el.addEventListener(k.slice(2), v);
    else if (k === 'class') el.className = v;
    else if (k === 'value' || k === 'checked' || k === 'disabled' || k === 'selected') el[k] = v;
    else el.setAttribute(k, v === true ? '' : String(v));
  }
}
function append(el, kids) {
  for (const k of kids.flat(Infinity)) {
    if (k === null || k === undefined || k === false) continue;
    el.append(k instanceof Node ? k : document.createTextNode(String(k)));
  }
}
const $ = (sel, root = document) => root.querySelector(sel);
/** Replace an element's children; skips null and flattens arrays (the DOM's replaceChildren would print "null"). */
function fill(el, ...kids) { el.replaceChildren(); append(el, kids); return el; }

/* ---------- formatting ---------- */

const nf = new Intl.NumberFormat();
function num(n) { return n === null || n === undefined ? '–' : nf.format(n); }
function when(iso) {
  if (!iso) return '–';
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return String(iso);
  return d.toLocaleString(undefined, { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}
function ago(iso) {
  const d = new Date(iso);
  const sec = Math.round((Date.now() - d.getTime()) / 1000);
  if (!Number.isFinite(sec)) return '';
  if (sec < 60) return 'just now';
  if (sec < 3600) return Math.round(sec / 60) + ' min ago';
  if (sec < 86400) return Math.round(sec / 3600) + ' h ago';
  return Math.round(sec / 86400) + ' d ago';
}
function timeCell(iso) { return h('span', { class: 'nowrap', title: iso || '' }, when(iso)); }
function duration(secs) {
  const d = Math.floor(secs / 86400), hr = Math.floor(secs % 86400 / 3600), m = Math.floor(secs % 3600 / 60);
  if (d) return `${d} d ${hr} h`;
  if (hr) return `${hr} h ${m} min`;
  return `${m} min`;
}
function short(id) { return id ? String(id).slice(-12) : ''; }
function toIso(local) { return local ? new Date(local).toISOString() : undefined; }
function badge(text, kind) { return h('span', { class: 'badge' + (kind ? ' ' + kind : '') }, text); }
function visBadge(v) {
  if (!v) return badge('private');
  if (v === 'company') return badge('company', 'info');
  if (String(v).startsWith('team:')) return badge(v, 'green');
  return badge(v);
}
function chips(list) { return h('span', { class: 'chips' }, (list || []).map(x => badge(x))); }

/* ---------- API ---------- */

async function api(path, opts = {}) {
  const headers = { accept: 'application/json' };
  if (opts.body !== undefined) headers['content-type'] = 'application/json';
  if (S.token) headers.authorization = 'Bearer ' + S.token;
  const r = await fetch(path, {
    method: opts.method || 'GET',
    headers,
    body: opts.body === undefined ? undefined : JSON.stringify(opts.body),
    cache: 'no-store',
  });
  const text = await r.text();
  let data = null;
  if (opts.text) data = text;
  else { try { data = text ? JSON.parse(text) : null; } catch (_) { data = null; } }
  if (!r.ok) {
    const err = data && data.error;
    const e = new Error(err ? `${err.code}: ${err.message}` : `HTTP ${r.status} ${text.slice(0, 200)}`);
    e.status = r.status;
    e.code = err && err.code;
    throw e;
  }
  return data;
}

function objects(r) {
  return (r.rows || []).map(row => Object.fromEntries((r.columns || []).map((c, i) => [c, row[i]])));
}

/** Run Cypher; reads fan out to every partition by default. */
async function cypher(query, params = {}, opts = {}) {
  const body = { query, params, partitions: opts.partitions || S.partitions };
  if (opts.temporal) body.temporal = opts.temporal;
  if (opts.as_of) body.as_of = opts.as_of;
  const r = await api('/v1/cypher', { method: 'POST', body });
  return Object.assign(r, { objs: objects(r) });
}

/** Run a write in each partition in turn (membership and indexes live per partition). */
async function writeAll(query, params = {}) {
  let last = null;
  for (const p of S.partitions) last = await cypher(query, params, { partitions: [p] });
  return last;
}

/* ---------- feedback ---------- */

function toast(msg, bad) {
  let box = $('.toasts');
  if (!box) { box = h('div', { class: 'toasts', role: 'status' }); document.body.append(box); }
  const t = h('div', { class: 'toast' + (bad ? ' bad' : '') }, msg);
  box.append(t);
  setTimeout(() => t.remove(), bad ? 7000 : 3500);
}
function fail(e) { console.error(e); toast(e.message || String(e), true); }
function errorBox(e) { return h('div', { class: 'notice bad' }, e.message || String(e)); }
function loading(text) { return h('div', { class: 'loading' }, h('span', { class: 'spin' }), ' ', text || 'Loading…'); }

function copyButton(text, label) {
  return h('button', {
    class: 'sm', type: 'button', title: 'Copy',
    onclick: async (ev) => {
      ev.stopPropagation();
      try { await navigator.clipboard.writeText(text); toast('Copied'); } catch (_) { toast('Copy failed: select and copy by hand', true); }
    },
  }, label || 'Copy');
}
function copyLine(text) { return h('div', { class: 'copy' }, h('code', { title: text }, text), copyButton(text)); }

function modal(build) {
  const scrim = h('div', { class: 'scrim' });
  const box = h('div', { class: 'box', role: 'dialog', 'aria-modal': 'true' });
  const wrap = h('div', { class: 'modal' }, box);
  const close = () => { scrim.remove(); wrap.remove(); document.removeEventListener('keydown', onKey); };
  const onKey = (e) => { if (e.key === 'Escape') close(); };
  wrap.addEventListener('mousedown', (e) => { if (e.target === wrap) close(); });
  document.addEventListener('keydown', onKey);
  append(box, [build(close)]);
  document.body.append(scrim, wrap);
  const first = box.querySelector('input, textarea, select, button.primary');
  if (first) first.focus();
  return close;
}

/** Ask before acting. With `word`, the person types it to confirm. */
function confirmAction({ title, body, word, label, danger }) {
  return new Promise((resolve) => {
    modal((close) => {
      const input = word ? h('input', { placeholder: word, 'aria-label': `Type ${word} to confirm` }) : null;
      const go = h('button', { class: danger ? 'danger solid' : 'primary', disabled: !!word }, label || 'Confirm');
      if (input) input.addEventListener('input', () => { go.disabled = input.value.trim() !== word; });
      go.addEventListener('click', () => { close(); resolve(true); });
      return h('div', { class: 'form' },
        h('h2', null, title),
        body ? h('div', null, body) : null,
        word ? h('label', { class: 'field' }, `Type “${word}” to confirm`, input) : null,
        h('div', { class: 'row end' }, h('button', { onclick: () => { close(); resolve(false); } }, 'Cancel'), go));
    });
  });
}

let drawerClose = null;
function drawer(title, body, foot) {
  if (drawerClose) drawerClose();
  const scrim = h('div', { class: 'scrim' });
  const el = h('aside', { class: 'drawer', role: 'dialog', 'aria-label': 'Details' },
    h('div', { class: 'drawer-head' }, h('div', null, title), h('button', { class: 'ghost', 'aria-label': 'Close', onclick: () => close() }, '✕')),
    h('div', { class: 'drawer-body' }, body),
    foot ? h('div', { class: 'drawer-foot' }, foot) : null);
  const onKey = (e) => { if (e.key === 'Escape') close(); };
  function close() { scrim.remove(); el.remove(); document.removeEventListener('keydown', onKey); drawerClose = null; }
  scrim.addEventListener('click', close);
  document.addEventListener('keydown', onKey);
  document.body.append(scrim, el);
  drawerClose = close;
  return { el, close, body: $('.drawer-body', el) };
}

function download(name, type, text) {
  const url = URL.createObjectURL(new Blob([text], { type }));
  const a = h('a', { href: url, download: name });
  document.body.append(a);
  a.click();
  a.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

function table(cols, rows, opts = {}) {
  if (!rows.length) return h('div', { class: 'empty' }, opts.empty || 'Nothing here yet.');
  return h('div', { class: 'table-wrap' }, h('table', null,
    h('thead', null, h('tr', null, cols.map(c => h('th', { class: c.num ? 'num' : null }, c.label)))),
    h('tbody', null, rows.map(r => h('tr', {
      class: opts.onRow ? 'click' : null,
      tabindex: opts.onRow ? '0' : null,
      onclick: opts.onRow ? () => opts.onRow(r) : null,
      onkeydown: opts.onRow ? (e) => { if (e.key === 'Enter') opts.onRow(r); } : null,
    }, cols.map(c => h('td', { class: c.num ? 'num' : null }, c.cell(r))))))));
}

/* ---------- sign-in ---------- */

const LOGO = () => h('span', { class: 'logo' }, s('svg', { viewBox: '0 0 24 24', fill: 'none', stroke: '#fff', 'stroke-width': '2.4', 'stroke-linecap': 'round' },
  s('path', { d: 'M8 3v18M16 3v18M8 9l-3-2M16 15l3-2M8 15l-3 2' })));

function signIn(message) {
  stopTimer();
  const user = h('input', { autocomplete: 'username', required: true, 'aria-label': 'Username' });
  const pass = h('input', { type: 'password', autocomplete: 'current-password', required: true, 'aria-label': 'Password' });
  const go = h('button', { class: 'primary', type: 'submit' }, 'Sign in');
  const note = h('div', null, message ? h('div', { class: 'notice warn' }, message) : null);
  const form = h('form', {
    class: 'form',
    onsubmit: async (e) => {
      e.preventDefault();
      go.disabled = true;
      try {
        await api('/v1/auth/login', { method: 'POST', body: { username: user.value.trim(), password: pass.value } });
        forgetToken();
        boot();
      } catch (err) {
        pass.value = '';
        go.disabled = false;
        const text = err.status === 401 ? 'That username and password were not accepted.'
          : err.status === 429 ? 'Too many tries from this address. Wait a moment and try again.' : (err.message || String(err));
        fill(note, h('div', { class: 'notice warn' }, text));
        pass.focus();
      }
    },
  },
  h('label', { class: 'field' }, 'Username', user),
  h('label', { class: 'field' }, 'Password', pass),
  go);
  const token = h('input', { type: 'password', autocomplete: 'off', placeholder: 'bmb_…', 'aria-label': 'Admin token' });
  const tokenForm = h('form', {
    class: 'form',
    onsubmit: (e) => {
      e.preventDefault();
      S.token = token.value.trim() || null;
      try { if (S.token) sessionStorage.setItem('bamboo_admin_token', S.token); } catch (_) { /* ignore */ }
      boot();
    },
  },
  h('p', { class: 'muted' }, 'Paste an administrator token, made on the server with:'),
  copyLine('bamboo token create ops --admin'),
  h('p', { class: 'muted small' }, 'The token is kept only in this browser tab and sent only to this server.'),
  h('label', { class: 'field' }, 'Admin token', token),
  h('button', { type: 'submit' }, 'Sign in with the token'));
  fill($('#app'), h('div', { class: 'signin' }, h('div', { class: 'card' },
    h('div', { class: 'brand' }, LOGO(), h('div', null, 'Bamboo', h('small', null, 'Admin console'))),
    note,
    h('p', { class: 'muted' }, 'Sign in with your username and password.'),
    form,
    h('details', { class: 'section' }, h('summary', null, 'Use an administrator token instead'), tokenForm))));
  user.focus();
}

function forgetToken() {
  S.token = null;
  try { sessionStorage.removeItem('bamboo_admin_token'); } catch (_) { /* ignore */ }
}

async function signOut() {
  if (S.session) {
    try { await api('/v1/auth/logout', { method: 'POST' }); } catch (e) { console.error(e); }
  }
  S.session = null;
  S.auditVerify = null;
  forgetToken();
  boot();
}

/* ---------- shell and routing ---------- */

const PAGES = [
  ['overview', 'Overview', 'Memory'],
  ['memories', 'Memories', 'Memory'],
  ['graph', 'Graph', 'Memory'],
  ['knows', 'Who knows what', 'Memory'],
  ['review', 'Review', 'Memory'],
  ['access', 'Access', 'Administration'],
  ['people', 'People', 'Administration'],
  ['audit', 'Audit', 'Administration'],
  ['maintenance', 'Maintenance', 'Administration'],
  ['query', 'Query', 'Administration'],
];

/* Line icons (24 × 24, stroked). */
const ICONS = {
  knows: [['circle', { cx: 8, cy: 8, r: 3 }], ['path', { d: 'M2.5 19a5.5 5.5 0 0 1 11 0M14 6h7M14 10h7M16 14h5' }]],
  overview: [['path', { d: 'M3 10.5 12 3l9 7.5V20a1 1 0 0 1-1 1h-5v-6H9v6H4a1 1 0 0 1-1-1z' }]],
  memories: [['path', { d: 'M6 3h9l4 4v14H6zM14 3v5h5M9 13h7M9 17h5' }]],
  graph: [['circle', { cx: 6, cy: 7, r: 2.5 }], ['circle', { cx: 18, cy: 6, r: 2.5 }], ['circle', { cx: 12, cy: 18, r: 2.5 }], ['path', { d: 'M7.2 9.2l3.6 6.6M16.8 8.2l-3.6 7.6M8.5 6.8h7' }]],
  review: [['path', { d: 'M12 3v18M7 21h10M5 7h14M5 7l-3 6a3 3 0 0 0 6 0zM19 7l-3 6a3 3 0 0 0 6 0z' }]],
  access: [['circle', { cx: 8, cy: 15, r: 4 }], ['path', { d: 'M10.8 12.2 20 3M16 7l3 3M14 9l2 2' }]],
  people: [['circle', { cx: 9, cy: 8, r: 3.5 }], ['path', { d: 'M3 20a6 6 0 0 1 12 0M15.5 4.6a3.5 3.5 0 0 1 0 6.8M17.5 14.3A6 6 0 0 1 21 20' }]],
  audit: [['path', { d: 'M9 3h6v3H9zM7 4.5H5V21h14V4.5h-2M8 11h8M8 15h6' }]],
  maintenance: [['path', { d: 'M14.7 6.3a4 4 0 0 0-5.4 5.2L3 17.8V21h3.2l6.3-6.3a4 4 0 0 0 5.2-5.4l-2.6 2.6-2.4-.6-.6-2.4z' }]],
  query: [['rect', { x: 3, y: 4, width: 18, height: 16, rx: 2 }], ['path', { d: 'M7 9l3 3-3 3M13 15h4' }]],
  search: [['circle', { cx: 11, cy: 11, r: 7 }], ['path', { d: 'M20 20l-4-4' }]],
  sun: [['circle', { cx: 12, cy: 12, r: 4 }], ['path', { d: 'M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4' }]],
  moon: [['path', { d: 'M20 14.5A8 8 0 0 1 9.5 4 8 8 0 1 0 20 14.5z' }]],
  auto: [['rect', { x: 3, y: 4, width: 18, height: 12, rx: 2 }], ['path', { d: 'M8 20h8M12 16v4' }]],
  plus: [['path', { d: 'M12 5v14M5 12h14' }]],
  minus: [['path', { d: 'M5 12h14' }]],
  fit: [['path', { d: 'M4 9V4h5M20 9V4h-5M4 15v5h5M20 15v5h-5' }]],
  reload: [['path', { d: 'M20 11a8 8 0 1 0-2.3 5.7M20 4v7h-7' }]],
};
function icon(name) { return s('svg', { class: 'icon', viewBox: '0 0 24 24', 'aria-hidden': 'true' }, (ICONS[name] || []).map(([t, a]) => s(t, a))); }

/* ---------- theme ---------- */

function theme() { try { return localStorage.getItem('bamboo_admin_theme') || 'system'; } catch (_) { return 'system'; } }
function applyTheme(t) {
  if (t === 'light' || t === 'dark') document.documentElement.dataset.theme = t;
  else delete document.documentElement.dataset.theme;
  try { localStorage.setItem('bamboo_admin_theme', t); } catch (_) { /* storage off */ }
  for (const b of document.querySelectorAll('.theme button')) b.classList.toggle('on', b.dataset.t === t);
}
applyTheme(theme());
function themeSwitch() {
  return h('div', { class: 'theme', role: 'group', 'aria-label': 'Theme' },
    [['light', 'sun', 'Light'], ['dark', 'moon', 'Dark'], ['system', 'auto', 'Match the system']].map(([t, i, label]) =>
      h('button', { type: 'button', 'data-t': t, title: label, 'aria-label': label, class: theme() === t ? 'on' : null, onclick: () => applyTheme(t) }, icon(i))));
}

async function boot() {
  fill($('#app'), loading('Connecting to Bamboo…'));
  let me = null;
  try { me = await api('/v1/auth/me'); } catch (e) { if (e.status === 401) return signIn(S.token ? 'That token was not accepted.' : null); }
  // Auditors and other people who are not administrators get the Audit page
  // only, once they have signed in or given a token; an anonymous caller who
  // is not an administrator is asked to sign in.
  const known = me && me.principal && (S.token || me.session);
  if (known && !me.admin) return bootLimited(me);
  try {
    S.overview = await api('/v1/admin/overview');
  } catch (e) {
    if (e.status === 401) return signIn(S.token ? 'That token was not accepted.' : null);
    if (e.status === 403) {
      if (known) return bootLimited(me);
      if (S.token) return signIn('That token is not an administrator token.');
      try { await api('/v1/auth/logout', { method: 'POST' }); } catch (_) { /* already gone */ }
      return signIn('Sign in to use the console.');
    }
    fill($('#app'), h('div', { class: 'signin' }, h('div', { class: 'card' },
      h('h2', null, 'Bamboo is not answering'), errorBox(e), h('button', { onclick: boot }, 'Try again'))));
    return;
  }
  S.partitions = S.overview.health.partitions || [];
  S.me = null;
  S.session = null;
  if (!S.token) {
    S.session = (me && me.session) || null;
  }
  renderShell();
  route();
}

function bootLimited(me) {
  S.overview = null;
  S.me = me;
  S.session = me.session || null;
  S.partitions = ['*'];
  renderShell();
  route();
}

function navCount(id) {
  const c = (S.overview && S.overview.counts) || {};
  if (id === 'memories' && c.current_facts !== null && c.current_facts !== undefined) return h('span', { class: 'count' }, num(c.current_facts));
  if (id === 'review' && c.conflicts) return h('span', { class: 'count alert' }, num(c.conflicts));
  if (id === 'access' && c.tokens !== null && c.tokens !== undefined) return h('span', { class: 'count' }, num(c.tokens));
  return null;
}

/** Pages this caller can use: administrators see all, anyone else only Audit. */
function pages() { return S.overview ? PAGES : PAGES.filter(([p]) => p === 'audit'); }

function renderShell() {
  const o = S.overview;
  const who = o ? o.caller.principal : S.me.principal;
  const roleName = o ? (o.caller.admin ? 'Administrator' : 'Member') : ({ auditor: 'Auditor', admin: 'Administrator' }[S.me.role] || 'Member');
  const nav = h('nav', { class: 'nav', 'aria-label': 'Sections' });
  let group = null;
  for (const [id, label, g] of pages()) {
    if (g !== group) { group = g; nav.append(h('div', { class: 'nav-label' }, g)); }
    nav.append(h('a', { href: '#/' + id, 'data-page': id }, icon(id), h('span', null, label), navCount(id)));
  }
  const quick = h('input', { type: 'search', placeholder: 'Search memories', 'aria-label': 'Search memories', id: 'quick' });
  quick.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && quick.value.trim()) { location.hash = '#/memories?q=' + encodeURIComponent(quick.value.trim()); quick.value = ''; quick.blur(); }
  });
  fill($('#app'), h('div', { class: 'shell' },
    h('aside', { class: 'side' },
      h('div', { class: 'brand' }, LOGO(), h('div', null, 'Bamboo', h('small', null, 'Admin console'))),
      o ? h('label', { class: 'quick' }, icon('search'), quick, h('kbd', null, '/')) : null,
      nav,
      h('div', { class: 'side-foot' },
        h('div', { class: 'who' }, h('span', { class: 'avatar' }, String(who || '?').slice(0, 1)),
          h('div', null, who, h('div', { class: 'small muted' }, roleName))),
        h('div', { class: 'row section' }, h('span', { class: 'small' }, o ? `v${o.server.version} · ${o.server.role}` : ''), h('span', { class: 'spacer' }), themeSwitch()),
        S.token || S.session ? h('button', { class: 'link small section', onclick: signOut }, 'Sign out') : null)),
    h('main', { class: 'main', id: 'main' })));
}
document.addEventListener('keydown', (e) => {
  const tag = (e.target && e.target.tagName) || '';
  if (e.key === '/' && !/INPUT|TEXTAREA|SELECT/.test(tag) && $('#quick')) { e.preventDefault(); $('#quick').focus(); }
});

function refreshNav() {
  for (const a of document.querySelectorAll('.nav a')) {
    const id = a.dataset.page;
    const old = a.querySelector('.count');
    if (old) old.remove();
    const c = navCount(id);
    if (c) a.append(c);
  }
}

function stopTimer() { if (S.timer) { clearInterval(S.timer); S.timer = null; } }

function route() {
  stopTimer();
  if (S.cleanup) { S.cleanup(); S.cleanup = null; }
  if (drawerClose) drawerClose();
  const [path, query] = (location.hash.replace(/^#\/?/, '') || 'overview').split('?');
  const id = pages().some(([p]) => p === path) ? path : pages()[0][0];
  for (const a of document.querySelectorAll('.nav a')) a.classList.toggle('active', a.dataset.page === id);
  const main = $('#main');
  if (!main) return;
  fill(main, loading());
  S.page = PAGES.find(([p]) => p === id);
  document.title = `${S.page[1]} · Bamboo admin`;
  const params = new URLSearchParams(query || '');
  Promise.resolve(VIEWS[id](main, params)).catch((e) => fill(main, errorBox(e)));
}
window.addEventListener('hashchange', () => { if ($('#main')) route(); });

function header(title, sub, ...actions) {
  const crumbs = h('div', { class: 'crumbs' }, h('span', null, 'Bamboo'), h('span', { class: 'sep' }, '›'),
    h('span', null, S.page ? S.page[2] : 'Admin'), h('span', { class: 'sep' }, '›'), h('span', { class: 'here' }, title));
  return h('div', { class: 'top' },
    h('div', null, crumbs, h('h1', null, title), sub ? h('div', { class: 'sub' }, sub) : null),
    h('div', { class: 'row' }, actions));
}

/* ---------- Overview ---------- */

function sparkline(points) {
  const w = 600, ht = 70, max = Math.max(1, ...points);
  const step = points.length > 1 ? w / (points.length - 1) : w;
  const xy = points.map((p, i) => [i * step, ht - 4 - (p / max) * (ht - 10)]);
  const line = xy.map(([x, y], i) => `${i ? 'L' : 'M'}${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
  const area = xy.length ? `${line} L${xy[xy.length - 1][0].toFixed(1)},${ht} L0,${ht} Z` : '';
  return s('svg', { class: 'spark', viewBox: `0 0 ${w} ${ht}`, preserveAspectRatio: 'none', role: 'img', 'aria-label': 'Requests per second' },
    s('path', { class: 'area', d: area }), s('path', { class: 'line', d: line }));
}

function sampleTraffic(o) {
  const now = Date.now(), done = o.metrics.completed;
  if (S.lastCompleted !== null && now > S.lastAt) {
    S.traffic.push(Math.max(0, (done - S.lastCompleted) / ((now - S.lastAt) / 1000)));
    if (S.traffic.length > 60) S.traffic.shift();
  }
  S.lastCompleted = done;
  S.lastAt = now;
}

async function viewOverview(main) {
  const o = S.overview = await api('/v1/admin/overview');
  sampleTraffic(o);
  refreshNav();
  const c = o.counts;
  const stat = (label, value, hint, alert, href) => h(href ? 'a' : 'div', { class: 'card stat' + (alert ? ' alert' : ''), href: href || null },
    h('div', { class: 'label' }, label), h('div', { class: 'value' }, num(value)), hint ? h('div', { class: 'hint' }, hint) : null);
  const superseded = c.facts !== null && c.current_facts !== null ? c.facts - c.current_facts : null;

  const notices = [];
  if (o.server.anonymous_admin) notices.push(h('div', { class: 'notice' }, 'Single-user mode: anyone on this computer is an administrator without a token. To share Bamboo, start it with ', h('code', null, '--require-token'), ' and give each person or AI its own token.'));
  if (!o.server.embedding) notices.push(h('div', { class: 'notice warn' }, 'Search by meaning is off: recall uses keywords and the graph. Turn it on by starting Bamboo with ', h('code', null, 'BAMBOO_EMBEDDING_URL=ollama'), ' (or openai), then run ', h('code', null, 'bamboo reembed'), ' once.'));
  for (const err of c.errors || []) notices.push(h('div', { class: 'notice warn' }, 'A count could not be read: ', err));

  const trafficBody = h('div');
  const drawTraffic = () => {
    const m = S.overview.metrics;
    const errors = Object.entries(m.errors || {});
    const totalErr = errors.reduce((a, [, n]) => a + n, 0);
    fill(trafficBody,
      S.traffic.length > 1 ? sparkline(S.traffic) : h('div', { class: 'muted small' }, 'Collecting… the chart fills in every 5 seconds while this page is open.'),
      h('div', { class: 'grid g3' },
        h('div', { class: 'stat' }, h('div', { class: 'label' }, 'Reads'), h('div', { class: 'value' }, num(m.reads))),
        h('div', { class: 'stat' }, h('div', { class: 'label' }, 'Writes'), h('div', { class: 'value' }, num(m.writes))),
        h('div', { class: 'stat' }, h('div', { class: 'label' }, 'Avg latency'), h('div', { class: 'value' }, (m.avg_latency_ms || 0).toFixed(1), h('span', { class: 'muted small' }, ' ms')))),
      h('h3', null, `Errors (${num(totalErr)})`),
      errors.length ? h('div', { class: 'chips' }, errors.map(([code, n]) => badge(`${code} ${num(n)}`, code === 'UNAUTHENTICATED' || code === 'FORBIDDEN' ? 'warn' : 'bad'))) : h('div', { class: 'muted small' }, 'No errors since the server started.'));
  };
  drawTraffic();

  const sv = o.server;
  const serverCard = h('div', { class: 'card' }, h('h2', null, 'Server'),
    h('dl', { class: 'kv' },
      h('dt', null, 'Status'), h('dd', null, h('span', { class: 'dot ' + (o.health.status === 'ok' ? 'ok' : 'bad') }), ' ', o.health.status),
      h('dt', null, 'Version'), h('dd', null, `${sv.version} (${sv.role})`),
      h('dt', null, 'Up for'), h('dd', null, duration(o.uptime_seconds), h('span', { class: 'muted small' }, ` · since ${when(sv.started_at)}`)),
      h('dt', null, 'Partitions'), h('dd', null, chips(o.health.partitions)),
      h('dt', null, 'Storage'), h('dd', null, h('code', null, sv.storage || '–')),
      h('dt', null, 'Embeddings'), h('dd', null, sv.embedding ? sv.embedding : badge('off', 'warn')),
      h('dt', null, 'Access'), h('dd', null, sv.allow_anonymous ? (sv.anonymous_admin ? badge('single-user (no token)', 'warn') : badge('anonymous, not admin')) : badge('token required', 'green')),
      h('dt', null, 'MCP URL'), h('dd', null, copyLine(sv.mcp_url)),
      h('dt', null, 'HTTP API'), h('dd', null, h('code', null, sv.http_url))));

  const subjects = h('div', null, loading());
  const activity = h('div', null, loading());

  fill(main,
    header('Overview', `Bamboo ${sv.version} · ${sv.role} · up ${duration(o.uptime_seconds)}`,
      h('span', { class: 'muted small' }, h('span', { class: 'dot ok' }), ' live')),
    notices.length ? h('div', { class: 'grid' }, notices) : null,
    h('div', { class: 'grid g6' },
      stat('Current memories', c.current_facts, 'what recall returns', false, '#/memories'),
      stat('Superseded', superseded, 'kept for history'),
      stat('Subjects', c.entities, 'people, services, topics'),
      stat('Sources', c.sources, 'tickets, URLs, chats'),
      stat('Open conflicts', c.conflicts, c.conflicts ? 'need a decision' : 'all clear', !!c.conflicts, '#/review'),
      stat('Active tokens', c.tokens, 'people and apps', false, '#/access')),
    h('div', { class: 'grid g2' },
      h('div', { class: 'card' }, h('h2', null, 'Traffic'), trafficBody),
      serverCard),
    h('div', { class: 'grid g2' },
      h('div', { class: 'card' }, h('div', { class: 'row' }, h('h2', null, 'Most remembered subjects'), h('span', { class: 'spacer' }), h('a', { href: '#/graph', class: 'small' }, 'See how they connect →')), subjects),
      h('div', { class: 'card pad0' }, h('div', { class: 'card-head' }, h('h2', null, 'Recent activity'), h('a', { href: '#/audit' }, 'Audit trail →')), activity)));

  cypher('MATCH (f:Fact)-[:ABOUT]->(e:Entity) RETURN e.name AS name, count(f) AS n ORDER BY n DESC LIMIT 8', {}, { temporal: 'current' })
    .then((r) => {
      const rows = mergeCounts(r.objs);
      const max = Math.max(1, ...rows.map(x => x.n));
      fill(subjects, rows.length ? h('div', { class: 'bars' }, rows.map(x => h('div', { class: 'bar' },
        h('a', { href: '#/memories?subject=' + encodeURIComponent(x.name) }, x.name), h('span', { class: 'muted' }, num(x.n)),
        h('div', { class: 'track' }, h('div', { class: 'fill', 'data-w': x.n / max }))))) : h('div', { class: 'empty' }, 'No subjects yet. Memories saved with “about” show up here.'));
      for (const f of subjects.querySelectorAll('.fill')) f.style.width = (Number(f.dataset.w) * 100).toFixed(1) + '%';
    }).catch(e => fill(subjects, errorBox(e)));

  audit({ limit: 8 }).then((rows) => fill(activity, auditTable(rows, true)))
    .catch(e => fill(activity, h('div', { class: 'card' }, errorBox(e))));

  S.timer = setInterval(async () => {
    try {
      S.overview = await api('/v1/admin/overview');
      sampleTraffic(S.overview);
      drawTraffic();
      refreshNav();
    } catch (_) { /* keep the last view */ }
  }, 5000);
}

function mergeCounts(rows) {
  const m = new Map();
  for (const r of rows) m.set(r.name, (m.get(r.name) || 0) + (r.n || 0));
  return [...m.entries()].map(([name, n]) => ({ name, n })).sort((a, b) => b.n - a.n).slice(0, 8);
}

/* ---------- Memories ---------- */

function statusOf(f) {
  if (!f.valid_to) return badge('current', 'green');
  return new Date(f.valid_to) > new Date() ? badge('ends ' + when(f.valid_to), 'warn') : badge('superseded');
}

function memorySettings() { return (S.overview && S.overview.memory) || {}; }

/** `memory.confirmations` for `ids`: a map from id to its row (empty when the call fails). */
async function confirmationsOf(ids) {
  const out = {};
  if (!ids.length) return out;
  try {
    const r = await cypher('CALL memory.confirmations($ids) YIELD id, confirmations, contributors, last_confirmed, stale RETURN id, confirmations, contributors, last_confirmed, stale', { ids });
    for (const c of r.objs) out[c.id] = c;
  } catch (e) { console.warn('confirmations unavailable', e); }
  return out;
}

function contributorsTitle(c) {
  return (c.contributors || []).map(p => `${p.principal} · ${when(p.first_at)}`).join('\n');
}

/** "Confirmed by N" (when more than one person) and a stale badge. */
function confirmBadges(c) {
  if (!c) return null;
  const n = Number(c.confirmations) || 0;
  return h('span', { class: 'chips' },
    n > 1 ? h('span', { class: 'badge green', title: contributorsTitle(c) }, `Confirmed by ${n}`) : null,
    c.stale ? h('span', { class: 'badge warn', title: 'Nobody has written or confirmed it since ' + when(c.last_confirmed) }, 'stale') : null);
}

async function viewMemories(main, params) {
  const st = {
    mode: params.get('mode') || 'browse',
    q: params.get('q') || '',
    subject: params.get('subject') || '',
    owner: params.get('owner') || '',
    vis: params.get('vis') || '',
    team: params.get('team') || '',
    history: params.get('history') === '1',
    stale: params.get('stale') === '1',
    asOf: params.get('as_of') || '',
    skip: 0,
  };
  const staleDays = Number(memorySettings().stale_after_days) || 0;
  const onlyStale = h('input', { type: 'checkbox', checked: st.stale && staleDays > 0 });
  const results = h('div');
  const more = h('div', { class: 'row end hidden' });
  const qInput = h('input', { type: 'search', placeholder: 'Words in the memory…', value: st.q, 'aria-label': 'Search memories' });
  const subj = h('input', { placeholder: 'e.g. checkout-api', value: st.subject });
  const owner = h('input', { placeholder: 'principal', value: st.owner });
  const vis = h('select', null, ['', 'private', 'team', 'company'].map(v => h('option', { value: v, selected: v === st.vis }, v || 'any')));
  const hist = h('input', { type: 'checkbox', checked: st.history });
  const asOf = h('input', { type: 'datetime-local', value: st.asOf });
  const k = h('select', null, [10, 20, 50].map(n => h('option', { value: n, selected: n === 20 }, n)));
  const modeTabs = h('div', { class: 'tabs', role: 'tablist' });
  const browseFilters = h('div', { class: 'form cols' },
    h('label', { class: 'field' }, 'About (subject)', subj),
    h('label', { class: 'field' }, 'Owner', owner),
    h('label', { class: 'field' }, 'Visibility', vis),
    h('label', { class: 'field' }, 'As of (time travel)', asOf),
    h('label', { class: 'check' }, hist, 'Include superseded'),
    staleDays > 0 ? h('label', { class: 'check', title: `Nobody has written or confirmed them for ${staleDays} days` }, onlyStale, 'Only stale') : null);
  const recallFilters = h('div', { class: 'form cols' },
    h('label', { class: 'field' }, 'Facts', k),
    h('label', { class: 'field' }, 'As of (time travel)', asOf.cloneNode()));

  const setMode = (m) => {
    st.mode = m;
    for (const b of modeTabs.children) b.classList.toggle('on', b.dataset.mode === m);
    browseFilters.classList.toggle('hidden', m !== 'browse');
    recallFilters.classList.toggle('hidden', m !== 'recall');
    qInput.placeholder = m === 'recall' ? 'Ask the way an agent would: “why did checkout fail?”' : 'Words in the memory…';
  };
  modeTabs.append(
    h('button', { 'data-mode': 'browse', role: 'tab', onclick: () => { setMode('browse'); run(); } }, 'Browse'),
    h('button', { 'data-mode': 'recall', role: 'tab', onclick: () => { setMode('recall'); if (qInput.value.trim()) run(); else fill(results, h('div', { class: 'empty' }, 'Type a question to see what an agent would recall.')); } }, 'Recall test'));

  async function run(append) {
    if (!append) st.skip = 0;
    st.q = qInput.value.trim();
    if (!append) fill(results, loading());
    try {
      if (st.mode === 'recall') return await runRecall();
      await runBrowse(append);
    } catch (e) { fill(results, errorBox(e)); }
  }

  async function runStale() {
    more.classList.add('hidden');
    const r = await cypher('CALL memory.stale({limit: 200}) YIELD id, text, owner, created_at, confirmations, contributors, last_confirmed, stale RETURN id, text, owner, created_at, confirmations, contributors, last_confirmed, stale');
    fill(results, table([
      { label: 'Memory', cell: f => h('div', { class: 'clip' }, f.text) },
      { label: 'Owner', cell: f => f.owner || '–' },
      { label: 'Last confirmed', cell: f => timeCell(f.last_confirmed) },
      { label: 'Confirmed', cell: confirmBadges },
    ], r.objs, { onRow: f => openFact(f.id, run), empty: `No memory has gone ${staleDays} days without being written or confirmed.` }));
  }

  async function runBrowse(appendRows) {
    if (onlyStale.checked) return runStale();
    const limit = 50;
    const conds = [];
    const p = { skip: st.skip, limit };
    if (st.q) { conds.push('toLower(f.text) CONTAINS toLower($q)'); p.q = st.q; }
    if (owner.value.trim()) { conds.push('f.owner = $owner'); p.owner = owner.value.trim(); }
    if (st.team) { conds.push('f.visibility = $team'); p.team = 'team:' + st.team; }
    if (vis.value === 'team') conds.push("f.visibility STARTS WITH 'team:'");
    else if (vis.value) { conds.push('f.visibility = $vis'); p.vis = vis.value; }
    const subject = subj.value.trim();
    let q = subject ? 'MATCH (f:Fact)-[:ABOUT]->(s:Entity) WHERE toLower(s.name) CONTAINS toLower($subject)' : 'MATCH (f:Fact)';
    if (subject) p.subject = subject;
    if (conds.length) q += (subject ? ' AND ' : ' WHERE ') + conds.join(' AND ');
    q += ' WITH DISTINCT f OPTIONAL MATCH (f)-[:ABOUT]->(e:Entity) WITH f, collect(DISTINCT e.name) AS about' +
      ' RETURN id(f) AS id, f.text AS text, f.visibility AS visibility, f.owner AS owner, f.valid_from AS valid_from, f.valid_to AS valid_to, about,' +
      ' coalesce(f.updated_by, f.owner) AS changed_by, coalesce(f.updated_at, f.created_at) AS changed_at' +
      ' ORDER BY valid_from DESC SKIP $skip LIMIT $limit';
    const opts = { temporal: hist.checked ? 'all' : 'current' };
    if (asOf.value) opts.as_of = toIso(asOf.value);
    const r = await cypher(q, p, opts);
    const rows = r.objs.sort((a, b) => String(b.valid_from).localeCompare(String(a.valid_from)));
    const conf = await confirmationsOf(rows.map(f => f.id));
    const tbl = table([
      { label: 'Memory', cell: f => h('div', { class: 'clip' }, f.text) },
      { label: 'About', cell: f => chips(f.about) },
      { label: 'Visibility', cell: f => visBadge(f.visibility) },
      { label: 'Owner', cell: f => f.owner || '–' },
      { label: 'Saved', cell: f => timeCell(f.valid_from) },
      { label: 'Last changed by', cell: f => h('span', { class: 'nowrap', title: f.changed_at || '' }, f.changed_by || '–', f.changed_at ? h('span', { class: 'muted' }, ' · ' + ago(f.changed_at)) : null) },
      { label: 'Status', cell: f => h('span', { class: 'chips' }, statusOf(f), confirmBadges(conf[f.id])) },
    ], rows, { onRow: f => openFact(f.id, run), empty: 'No memories match.' });
    if (appendRows && rows.length) {
      const body = results.querySelector('tbody');
      const newBody = tbl.querySelector && tbl.querySelector('tbody');
      if (body && newBody) body.append(...newBody.children);
    } else {
      fill(results, tbl);
    }
    more.classList.toggle('hidden', rows.length < limit);
  }

  async function runRecall() {
    more.classList.add('hidden');
    if (!st.q) { fill(results, h('div', { class: 'empty' }, 'Type a question to see what an agent would recall.')); return; }
    const body = { query: st.q, k: Number(k.value), partitions: S.partitions };
    const at = recallFilters.querySelector('input').value;
    if (at) body.as_of = toIso(at);
    const r = await api('/v1/recall', { method: 'POST', body });
    const block = h('div', { class: 'drawer-body hidden' }, h('pre', null, r.context));
    fill(results,
      h('div', { class: 'card-head' }, h('span', { class: 'muted small' }, `${r.facts.length} facts · about ${num(r.tokens)} tokens in the prompt`),
        h('button', { class: 'sm', onclick: () => block.classList.toggle('hidden') }, 'What the agent sees')),
      block,
      table([
        { label: '#', cell: f => `[${f.n}]` },
        { label: 'Memory', cell: f => h('div', { class: 'clip' }, f.text) },
        { label: 'Found by', cell: f => h('span', { class: 'chips' }, (f.via || []).map(v => badge(v, v === 'vector' ? 'info' : v === 'bm25' ? 'green' : null))) },
        { label: 'Score', num: true, cell: f => (f.score || 0).toFixed(3) },
        { label: 'About', cell: f => chips(f.entities) },
        { label: 'Saved', cell: f => timeCell(f.valid_from) },
      ], r.facts, { onRow: f => openFact(f.id, run), empty: 'Nothing would be recalled for this question.' }));
  }

  const form = h('form', { class: 'search', onsubmit: (e) => { e.preventDefault(); run(); } },
    qInput, h('button', { class: 'primary', type: 'submit' }, 'Search'));
  more.append(h('button', { onclick: () => { st.skip += 50; run(true); } }, 'Load more'));
  for (const el of [vis, hist, asOf, onlyStale]) el.addEventListener('change', () => run());

  fill(main,
    header('Memories', 'Browse, search and correct what your agents remember.',
      isAdmin() ? h('button', { onclick: () => restrictedList(run) }, 'Restricted') : null,
      h('button', { class: 'primary', onclick: () => addMemory(run) }, '+ Add memory')),
    h('div', { class: 'card' }, h('div', { class: 'form' }, h('div', { class: 'row' }, modeTabs), form, browseFilters, recallFilters)),
    h('div', { class: 'card pad0 section' }, results),
    more);
  setMode(st.mode);
  run();
}

function memoryForm(init) {
  const text = h('textarea', { rows: 4, required: true, value: init.text || '' });
  const about = h('input', { placeholder: 'checkout-api, Alex', value: (init.about || []).join(', ') });
  const source = h('input', { placeholder: 'ticket://INC-1234 or a URL', value: init.source || '' });
  const orgMode = !!memorySettings().organisation_mode;
  const vis = h('input', { value: init.visibility || '', placeholder: orgMode ? 'company (organisation mode)' : 'private', list: 'vis-options' });
  const list = h('datalist', { id: 'vis-options' }, ['private', 'company', 'team:'].map(v => h('option', { value: v })));
  return {
    fields: [
      h('label', { class: 'field' }, 'Memory (one self-contained fact)', text),
      h('label', { class: 'field' }, 'About (comma-separated)', about),
      h('label', { class: 'field' }, 'Source', source),
      h('label', { class: 'field' }, `Visibility (private, team:<id> or company; empty: ${orgMode ? 'company' : 'private'})`, vis, list),
    ],
    body() {
      const b = { text: text.value.trim() };
      const a = about.value.split(',').map(x => x.trim()).filter(Boolean);
      if (a.length) b.about = a;
      if (source.value.trim()) b.source = source.value.trim();
      if (vis.value.trim()) b.visibility = vis.value.trim();
      return b;
    },
  };
}

function addMemory(after) {
  modal((close) => {
    const f = memoryForm({});
    const save = h('button', { class: 'primary', type: 'submit' }, 'Save memory');
    return h('form', {
      class: 'form',
      onsubmit: async (e) => {
        e.preventDefault();
        const body = f.body();
        if (!body.text) return toast('Write the memory first', true);
        save.disabled = true;
        try {
          const r = await api('/v1/remember', { method: 'POST', body: Object.assign(body, S.partitions.length === 1 ? { partition: S.partitions[0] } : {}) });
          toast(r.deduplicated ? 'Already remembered' : 'Saved');
          close();
          if (after) after();
        } catch (err) { fail(err); save.disabled = false; }
      },
    }, h('h2', null, 'Add a memory'), f.fields, h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), save));
  });
}

/* For a write action (WRITE_ACTIONS), what it did to one object comes from
   the created / updated / deleted lists. Any other action (sign_in,
   token_created, share, ...) is shown by its label, in plain words. */
function cap(t) { return t ? t[0].toUpperCase() + t.slice(1) : t; }

/* One list for a memory: its audit entries and its versions (the
   SUPERSEDES chain), newest first. Each event: { at, what, who, owner, link, now }.
   `sup` is the SUPERSEDES edge that closed this version, if any: its owner
   replaced it, and the audit entry that created it is that replacement. */
function factTimeline(id, f, newer, older, sup, trail) {
  const ev = [];
  const byTime = (a, b) => String(a.valid_from).localeCompare(String(b.valid_from));
  newer = newer.filter(x => x.id !== id).sort(byTime);
  older = older.filter(x => x.id !== id).sort(byTime).reverse();
  let created = false;
  let replacedBy = null;
  for (const x of trail) {
    const has = (k) => (x[k] || []).includes(id);
    if (!WRITE_ACTIONS.has(x.action)) { ev.push({ at: x.at, what: actionLabel(x.action), who: x.actor }); continue; }
    if (has('created')) {
      created = true;
      ev.push({ at: x.at, what: older.length ? 'replaced an older version' : 'created', who: x.actor, link: older[0] });
    } else if (has('deleted')) {
      ev.push({ at: x.at, what: 'deleted', who: x.actor });
    } else if (has('updated') && sup && (x.created || []).includes(sup.edge)) {
      replacedBy = x.actor;
    } else if (has('updated')) {
      ev.push({ at: x.at, what: x.action === 'consolidate' ? 'edited by consolidation' : 'edited', who: x.actor });
    }
  }
  // Without the creating audit entry the creator is unknown: show the owner.
  if (!created) ev.push({ at: f.created_at || f.valid_from, what: older.length ? 'replaced an older version' : 'created', owner: f.owner, link: older[0] });
  if (f.valid_to) {
    const next = (sup && newer.find(n => n.id === sup.id)) || newer[0];
    ev.push(next
      ? { at: f.valid_to, what: 'replaced by a newer version', who: replacedBy || (sup && sup.by) || null, link: next }
      : { at: f.valid_to, what: 'stopped being true', who: replacedBy });
  }
  // The direct neighbours are linked from the replace events above.
  newer.forEach((n, i) => { if (i > 0 || !f.valid_to) ev.push({ at: n.valid_from, what: 'newer version', who: n.owner, link: n, now: i === newer.length - 1 && !n.valid_to }); });
  older.forEach((o, i) => { if (i > 0) ev.push({ at: o.valid_from, what: 'earlier version', who: o.owner, link: o }); });
  const t = (x) => Date.parse(x) || 0;
  ev.sort((a, b) => t(b.at) - t(a.at));
  if (!f.valid_to && ev.length) ev[0].now = true;
  return ev;
}

function timelineList(events, open) {
  if (!events.length) return h('div', { class: 'muted small' }, 'Nothing recorded yet.');
  return h('ul', { class: 'timeline' }, events.map(e => h('li', { class: e.now ? 'now' : null },
    h('div', null, h('b', null, cap(e.what)), e.who ? h('span', null, ' by ', e.who) : null, e.owner ? h('span', { class: 'muted' }, ' · owner ', e.owner) : null),
    h('div', { class: 'small muted', title: e.at || '' }, e.at ? when(e.at) : 'time not recorded'),
    e.link ? h('button', { class: 'link', onclick: () => open(e.link.id) }, clip(e.link.text, 140)) : null)));
}

async function openFact(id, after) {
  const d = drawer(h('div', null, h('div', { class: 'muted small' }, 'Memory'), h('code', null, id)), loading());
  try {
    const [main, newer, older, sup, conflicts, trail] = await Promise.all([
      cypher('MATCH (f:Fact) WHERE id(f) = $id OPTIONAL MATCH (f)-[:ABOUT]->(e:Entity) OPTIONAL MATCH (f)-[:FROM]->(s:Episode) ' +
        'RETURN f.text AS text, f.visibility AS visibility, f.owner AS owner, f.valid_from AS valid_from, f.valid_to AS valid_to, f.confidence AS confidence, ' +
        'f.created_at AS created_at, f.updated_by AS updated_by, f.updated_at AS updated_at, ' +
        'collect(DISTINCT e.name) AS about, collect(DISTINCT s.source_uri) AS sources', { id }, { temporal: 'all' }),
      cypher('MATCH (n:Fact)-[:SUPERSEDES*1..3]->(f:Fact) WHERE id(f) = $id RETURN DISTINCT id(n) AS id, n.text AS text, n.owner AS owner, n.valid_from AS valid_from, n.valid_to AS valid_to', { id }, { temporal: 'all' }),
      cypher('MATCH (f:Fact)-[:SUPERSEDES*1..3]->(o:Fact) WHERE id(f) = $id RETURN DISTINCT id(o) AS id, o.text AS text, o.owner AS owner, o.valid_from AS valid_from, o.valid_to AS valid_to', { id }, { temporal: 'all' }),
      cypher('MATCH (n:Fact)-[r:SUPERSEDES]->(f:Fact) WHERE id(f) = $id RETURN id(n) AS id, id(r) AS edge, r.owner AS by', { id }, { temporal: 'all' }),
      cypher('MATCH (f:Fact)-[r:CONFLICTS_WITH]-(o:Fact) WHERE id(f) = $id RETURN id(o) AS id, o.text AS text, r.similarity AS similarity, r.reason AS reason', { id }, { temporal: 'all' }),
      audit({ object: id, limit: 50 }).catch(() => []),
    ]);
    const f = main.objs[0];
    const [access, conf] = await Promise.all([sharesOf(id), f ? confirmationsOf([id]) : {}]);
    const c = conf[id];
    if (!f) {
      // Administrators see that a restricted memory exists and who can read it, never its text.
      if (access && access.row.restricted) { fill(d.body, restrictedNotice(), whoCanSee(id, access, null, () => openFact(id, after))); return; }
      fill(d.body, h('div', { class: 'empty' }, 'This id is not a memory you can see (it may be a subject, a source or a link).'));
      return;
    }
    const reopen = () => openFact(id, after);
    const events = factTimeline(id, f, newer.objs, older.objs, sup.objs[0], trail);
    fill(d.body,
      h('p', { class: 'fact-text' }, f.text),
      h('div', { class: 'row' }, statusOf(f), visBadge(f.visibility), confirmBadges(c), f.confidence !== null && f.confidence < 1 ? badge(`confidence ${f.confidence}`, 'warn') : null),
      h('h3', null, 'Details'),
      h('dl', { class: 'kv' },
        h('dt', null, 'Id'), h('dd', null, copyLine(id)),
        h('dt', null, 'Owner'), h('dd', null, f.owner || '–'),
        h('dt', null, 'Last changed'), h('dd', null, f.updated_by || f.owner || '–', ' · ', timeCell(f.updated_at || f.created_at)),
        h('dt', null, 'Valid from'), h('dd', null, timeCell(f.valid_from)),
        h('dt', null, 'Valid to'), h('dd', null, f.valid_to ? timeCell(f.valid_to) : 'still true'),
        h('dt', null, 'About'), h('dd', null, f.about.length ? chips(f.about) : '–'),
        h('dt', null, 'Sources'), h('dd', null, f.sources.length ? f.sources.map(x => h('div', null, h('code', null, x))) : '–')),
      access ? whoCanSee(id, access, f, reopen) : null,
      c ? [h('h3', null, Number(c.confirmations) > 1 ? `Confirmed by ${c.confirmations}` : 'Confirmed by its author only'),
        h('ul', { class: 'plain' }, (c.contributors || []).map(p => h('li', null, h('b', null, p.principal), h('span', { class: 'muted small' },
          ' · first ' + when(p.first_at), p.last_at !== p.first_at ? ' · last ' + when(p.last_at) : '')))),
        c.stale ? h('p', { class: 'notice warn' }, 'Stale: nobody has written or confirmed it since ', when(c.last_confirmed), '.') : null] : null,
      h('h3', null, 'History'), timelineList(events, (vid) => openFact(vid, after)),
      conflicts.objs.length ? [h('h3', null, 'Conflicts'), conflicts.objs.map(c => h('div', { class: 'notice warn' },
        h('button', { class: 'link', onclick: () => openFact(c.id, after) }, c.text),
        h('div', { class: 'small muted' }, `${c.reason || ''}${c.similarity ? ' · similarity ' + Number(c.similarity).toFixed(2) : ''}`)))] : null,
      trail.length ? null : h('p', { class: 'muted small' }, 'No audit entries you can see for this memory; the history above comes from its stored versions.'));
    const foot = $('.drawer-foot', d.el) || h('div', { class: 'drawer-foot' });
    fill(foot,
      f.valid_to ? null : h('button', { class: 'primary', onclick: () => replaceFact(id, f, after) }, 'Replace with a new version'),
      access ? h('button', { onclick: () => shareFact(id, access, reopen) }, 'Share') : null,
      f.valid_to || !c ? null : h('button', { onclick: () => confirmFact(id, reopen) }, 'Confirm it is still true'),
      h('button', { onclick: () => { location.hash = '#/query?q=' + encodeURIComponent(`MATCH (f:Fact) WHERE id(f) = $id RETURN f, f.visibility, f.owner, f.valid_from, f.valid_to`) + '&p=' + encodeURIComponent(JSON.stringify({ id })); } }, 'Open in Query'),
      h('span', { class: 'spacer' }),
      h('button', { class: 'danger', onclick: () => deleteFact(id, f, d, after) }, 'Delete'));
    if (!foot.parentNode) d.el.append(foot);
  } catch (e) { fill(d.body, errorBox(e)); }
}

/* ---------- sharing ---------- */

function myName() { return S.me ? S.me.principal : (S.overview && S.overview.caller ? S.overview.caller.principal : null); }
function isAdmin() { return !!((S.overview && S.overview.caller && S.overview.caller.admin) || (S.me && S.me.role === 'admin')); }

/** `memory.shares` for `id`, from the partition that holds it: { p, row } or null. */
async function sharesOf(id) {
  for (const p of S.partitions) {
    try {
      const r = await cypher('CALL memory.shares($id) YIELD owner, visibility, restricted, shares RETURN owner, visibility, restricted, shares', { id }, { partitions: [p] });
      if (r.objs[0]) return { p, row: r.objs[0] };
    } catch (e) { if (e.code !== 'NOT_FOUND') throw e; }
  }
  return null;
}

function restrictedNotice() {
  return h('div', { class: 'notice warn' }, h('b', null, 'Restricted memory. '),
    'Only its owner and the people named below can read it, by its id. It never appears in lists, recall or search, and every read is recorded in the audit trail.');
}

const RIGHTS = { read: 'can read', edit: 'can edit' };

/** The "Who can see this" panel: owner, visibility, teams, named people with their rights, restricted flag. */
function whoCanSee(id, access, f, reload) {
  const a = access.row;
  const me = myName();
  const vis = a.visibility || 'private';
  const scope = a.restricted ? 'Not used while restricted'
    : vis === 'company' ? 'Everyone with company access'
      : vis.startsWith('team:') ? `Members of team ${vis.slice(5)} and its sub-teams`
        : 'Only the owner';
  const people = a.shares || [];
  const canManage = a.owner === me || isAdmin() || people.some(x => x.principal === me && x.right === 'edit');
  const remove = async (who) => {
    const ok = await confirmAction({ title: `Stop sharing with ${who}?`, body: h('p', { class: 'muted' }, `${who} loses access from their next request.`), label: 'Remove' });
    if (!ok) return;
    try {
      await cypher('CALL memory.unshare($id, $who) YIELD changed RETURN changed', { id, who }, { partitions: [access.p] });
      toast(`No longer shared with ${who}`);
      reload();
    } catch (e) { fail(e); }
  };
  const restrictButton = (a.owner === me || (isAdmin() && !a.restricted))
    ? h('button', { class: 'sm', onclick: () => toggleRestricted(id, access, reload) }, a.restricted ? 'Unmark restricted' : 'Mark restricted')
    : null;
  return h('section', { class: 'who' },
    h('h3', null, 'Who can see this'),
    a.restricted && f ? restrictedNotice() : null,
    h('dl', { class: 'kv' },
      h('dt', null, 'Owner'), h('dd', null, a.owner || '–'),
      h('dt', null, 'Visibility'), h('dd', null, visBadge(vis), a.restricted ? [' ', badge('restricted', 'bad')] : null),
      h('dt', null, 'Teams'), h('dd', null, scope),
      h('dt', null, 'Named people'), h('dd', null, people.length
        ? h('ul', { class: 'share-list' }, people.map(x => h('li', null,
          h('span', null, x.principal), ' ', badge(RIGHTS[x.right] || x.right, x.right === 'edit' ? 'violet' : 'info'),
          h('span', { class: 'muted small' }, ` shared by ${x.by} `, timeCell(x.at)),
          canManage || x.principal === me ? h('button', { class: 'sm ghost', 'aria-label': `Remove ${x.principal}`, onclick: () => remove(x.principal) }, 'Remove') : null)))
        : h('span', { class: 'muted' }, 'Nobody by name'))),
    h('div', { class: 'row' },
      canManage && !(a.restricted && a.owner !== me && !people.some(x => x.principal === me)) ? h('button', { class: 'sm', onclick: () => shareFact(id, access, reload) }, 'Share…') : null,
      restrictButton));
}

function shareFact(id, access, reload) {
  modal((close) => {
    const who = h('input', { placeholder: 'username or principal', 'aria-label': 'Person', autocomplete: 'off' });
    const right = h('select', { 'aria-label': 'Right' }, h('option', { value: 'read' }, 'Can read'), h('option', { value: 'edit' }, 'Can edit (and share on)'));
    const save = h('button', { class: 'primary', type: 'submit' }, 'Share');
    return h('form', {
      class: 'form',
      onsubmit: async (e) => {
        e.preventDefault();
        const name = who.value.trim();
        if (!name) return toast('Name the person to share with', true);
        save.disabled = true;
        try {
          await cypher('CALL memory.share($id, $who, $right) YIELD changed RETURN changed', { id, who: name, right: right.value }, { partitions: [access.p] });
          toast(`Shared with ${name}`);
          close();
          reload();
        } catch (err) { fail(err); save.disabled = false; }
      },
    }, h('h2', null, 'Share this memory'),
    h('p', { class: 'muted' }, 'The person reads it wherever they read their own memories. With “can edit” they may also change its text and share it on; only the owner changes who owns it or deletes it.'),
    h('label', { class: 'field' }, 'Person', who),
    h('label', { class: 'field' }, 'Right', right),
    h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), save));
  });
}

async function toggleRestricted(id, access, reload) {
  const on = !access.row.restricted;
  const ok = await confirmAction(on ? {
    title: 'Mark this memory restricted?',
    body: [h('p', null, 'Only its owner and the people it is shared with can read it, and only by its id. It leaves lists, recall and search for everyone, its team and administrators included, and every read is recorded.'),
      access.row.owner === myName() ? null : h('p', { class: 'muted' }, 'Only the owner can unmark it.')],
    label: 'Mark restricted',
  } : {
    title: 'Unmark restricted?',
    body: h('p', null, 'It becomes visible again by its visibility and shares, in lists, recall and search.'),
    label: 'Unmark',
  });
  if (!ok) return;
  try {
    await cypher('CALL memory.restrict($id, $on) YIELD changed RETURN changed', { id, on }, { partitions: [access.p] });
    toast(on ? 'Marked restricted' : 'No longer restricted');
    reload();
  } catch (e) { fail(e); }
}

/** Administrators: which restricted memories exist and who can read them (never their text). */
async function restrictedList(after) {
  const d = drawer(h('div', null, h('div', { class: 'muted small' }, 'Memories'), h('b', null, 'Restricted')), loading());
  try {
    const r = await cypher('CALL memory.restricted() YIELD id, owner, visibility, shares RETURN id, owner, visibility, shares');
    fill(d.body,
      h('p', { class: 'muted' }, 'Restricted memories are read only by their owner and the people they are shared with. You can see that they exist and who can read them.'),
      table([
        { label: 'Id', cell: x => h('code', null, short(x.id)) },
        { label: 'Owner', cell: x => x.owner },
        { label: 'Named people', num: true, cell: x => num(x.shares) },
      ], r.objs, { empty: 'No restricted memories.', onRow: (x) => openFact(x.id, after) }));
  } catch (e) { fill(d.body, errorBox(e)); }
}

/** `memory.confirm` in the partition that holds `id`. */
async function confirmFact(id, after) {
  let done = false;
  let last = null;
  for (const p of S.partitions) {
    try {
      await cypher('CALL memory.confirm($id) YIELD id RETURN id', { id }, { partitions: [p] });
      done = true;
      break;
    } catch (e) { last = e; if (e.code !== 'NOT_FOUND') break; }
  }
  if (done) { toast('Confirmed'); after(); } else fail(last || new Error('memory not found'));
}

function replaceFact(id, f, after) {
  modal((close) => {
    const form = memoryForm({ text: f.text, about: f.about, source: f.sources[0], visibility: f.visibility });
    const save = h('button', { class: 'primary', type: 'submit' }, 'Save new version');
    return h('form', {
      class: 'form',
      onsubmit: async (e) => {
        e.preventDefault();
        const body = Object.assign(form.body(), { supersedes: id });
        if (!body.text) return toast('Write the new version first', true);
        save.disabled = true;
        try {
          const r = await api('/v1/remember', { method: 'POST', body });
          toast('New version saved; the old one stays in history');
          close();
          openFact(r.id, after);
          if (after) after();
        } catch (err) { fail(err); save.disabled = false; }
      },
    }, h('h2', null, 'Replace with a new version'),
    h('p', { class: 'muted' }, 'The current version is closed and linked to the new one. It drops out of recall but stays in history for “as of” questions.'),
    form.fields, h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), save));
  });
}

async function deleteFact(id, f, d, after) {
  const ok = await confirmAction({
    title: 'Delete this memory?',
    body: [h('p', null, h('b', null, f.text)), h('p', { class: 'muted' }, 'It is removed for good, with its links. The audit trail keeps a record that you deleted it. To correct a fact and keep its history, replace it instead.')],
    word: 'delete', label: 'Delete memory', danger: true,
  });
  if (!ok) return;
  try {
    await writeAll('MATCH (f:Fact) WHERE id(f) = $id DETACH DELETE f', { id });
    toast('Deleted');
    d.close();
    if (after) after();
  } catch (e) { fail(e); }
}

/* ---------- Review ---------- */

async function viewReview(main) {
  const conflicts = h('div', null, loading());
  const consolidation = h('div');
  const suggestions = h('div', null, loading());

  async function loadConflicts() {
    fill(conflicts, loading());
    try {
      const r = await cypher('MATCH (a:Fact)-[r:CONFLICTS_WITH]->(b:Fact) RETURN id(a) AS a, a.text AS a_text, a.valid_from AS a_from, id(b) AS b, b.text AS b_text, b.valid_from AS b_from, r.similarity AS similarity, r.reason AS reason LIMIT 200', {}, { temporal: 'current' });
      if (!r.objs.length) { fill(conflicts, h('div', { class: 'empty' }, 'No open conflicts. Consolidation flags facts that contradict each other here.')); return; }
      fill(conflicts, ...r.objs.map(c => conflictCard(c, loadConflicts)));
    } catch (e) { fill(conflicts, errorBox(e)); }
  }

  async function consolidate(dry) {
    if (!dry) {
      const ok = await confirmAction({ title: 'Run consolidation?', body: h('p', { class: 'muted' }, 'Exact duplicates are superseded by the newer copy and contradictions are flagged for review. Nothing is deleted, and every change is in the audit trail.'), label: 'Run' });
      if (!ok) return;
    }
    fill(consolidation, loading(dry ? 'Looking for duplicates and contradictions…' : 'Consolidating…'));
    try {
      const r = await writeAll(`CALL memory.consolidate({dry_run: ${dry ? 'true' : 'false'}}) YIELD action, kept, other, similarity, reason RETURN action, kept, other, similarity, reason`);
      const rows = r.objs;
      fill(consolidation,
        h('p', { class: 'muted' }, dry ? `Preview: ${rows.length} change(s) would be made.` : `Done: ${rows.length} change(s) made.`),
        table([
          { label: 'Action', cell: x => badge(x.action, x.action === 'conflict' ? 'warn' : 'green') },
          { label: 'Kept', cell: x => h('button', { class: 'link mono', onclick: () => openFact(x.kept) }, short(x.kept)) },
          { label: 'Other', cell: x => h('button', { class: 'link mono', onclick: () => openFact(x.other) }, short(x.other)) },
          { label: 'Similarity', num: true, cell: x => x.similarity === null ? '–' : Number(x.similarity).toFixed(2) },
          { label: 'Reason', cell: x => x.reason || '' },
        ], rows, { empty: 'No duplicates or contradictions found.' }));
      if (!dry) { loadConflicts(); S.overview = await api('/v1/admin/overview'); refreshNav(); }
    } catch (e) {
      fill(consolidation, e.code === 'CONFIG'
        ? h('div', { class: 'notice warn' }, 'Consolidation is off on this server. Previews work; to apply changes, set ', h('code', null, '[engine.consolidation] enabled = true'), ' and restart. ', e.message)
        : errorBox(e));
    }
  }

  async function loadSuggestions() {
    try {
      const r = await api('/v1/suggestions');
      const list = r.suggestions || [];
      fill(suggestions, table([
        { label: 'Suggested memory', cell: x => h('div', { class: 'clip' }, x.text) },
        { label: 'About', cell: x => chips(x.about) },
        { label: 'For', cell: x => x.owner },
        { label: 'Expires', cell: x => timeCell(x.expires_at) },
        { label: '', cell: x => h('div', { class: 'row' },
          x.owner === S.overview.caller.principal ? h('button', { class: 'sm primary', onclick: async () => { try { await api(`/v1/suggestions/${encodeURIComponent(x.id)}/approve`, { method: 'POST' }); toast('Approved and saved'); loadSuggestions(); } catch (e) { fail(e); } } }, 'Approve') : null,
          h('button', { class: 'sm', onclick: async () => { try { await api(`/v1/suggestions/${encodeURIComponent(x.id)}`, { method: 'DELETE' }); toast('Dismissed'); loadSuggestions(); } catch (e) { fail(e); } } }, 'Dismiss')) },
      ], list, { empty: 'No suggestions waiting for you.' }));
    } catch (e) { fill(suggestions, errorBox(e)); }
  }

  fill(main,
    header('Review', 'Decide what memory should keep when facts disagree.'),
    h('div', { class: 'card pad0' }, h('div', { class: 'card-head' }, h('h2', null, 'Conflicting facts'), h('button', { class: 'sm', onclick: loadConflicts }, 'Refresh')), h('div', { class: 'drawer-body' }, conflicts)),
    h('div', { class: 'card section' }, h('div', { class: 'row' }, h('h2', null, 'Consolidation'), h('span', { class: 'spacer' }),
      h('button', { onclick: () => consolidate(true) }, 'Preview'), h('button', { class: 'primary', onclick: () => consolidate(false) }, 'Run')),
    h('p', { class: 'muted' }, 'Finds the same fact saved twice (superseded by the newer copy) and facts that contradict each other (flagged above). It never deletes anything.'),
    consolidation),
    h('div', { class: 'card pad0 section' }, h('div', { class: 'card-head' }, h('h2', null, 'Suggested memories waiting for you')), suggestions));
  loadConflicts();
  loadSuggestions();
}

function conflictCard(c, after) {
  const side = (id, text, from, other) => h('div', { class: 'card' },
    h('div', { class: 'small muted' }, when(from)),
    h('p', { class: 'fact-text' }, text),
    h('div', { class: 'row' },
      h('button', { class: 'primary sm', onclick: () => keep(id, other, text) }, 'Keep this one'),
      h('button', { class: 'sm', onclick: () => openFact(id, after) }, 'Details')));
  async function keep(keepId, dropId, text) {
    const ok = await confirmAction({ title: 'Keep this fact?', body: [h('p', null, h('b', null, text)), h('p', { class: 'muted' }, 'The other fact is closed and linked to this one: it drops out of recall and stays in history.')], label: 'Keep it' });
    if (!ok) return;
    try {
      await writeAll('MATCH (o:Fact), (n:Fact) WHERE id(o) = $old AND id(n) = $new CALL memory.invalidate($old, $new) YIELD edge RETURN edge', { old: dropId, new: keepId });
      toast('Resolved');
      after();
    } catch (e) { fail(e); }
  }
  async function dismiss() {
    try {
      await writeAll('MATCH (a:Fact)-[r:CONFLICTS_WITH]->(b:Fact) WHERE id(a) = $a AND id(b) = $b DELETE r', { a: c.a, b: c.b });
      toast('Flag dismissed; both facts stay');
      after();
    } catch (e) { fail(e); }
  }
  return h('div', { class: 'section' },
    h('div', { class: 'row' }, badge('conflict', 'warn'), h('span', { class: 'muted small' }, `${c.reason || ''}${c.similarity !== null && c.similarity !== undefined ? ' · similarity ' + Number(c.similarity).toFixed(2) : ''}`),
      h('span', { class: 'spacer' }), h('button', { class: 'sm', onclick: dismiss }, 'Both are right: dismiss')),
    h('div', { class: 'grid g2' }, side(c.a, c.a_text, c.a_from, c.b), side(c.b, c.b_text, c.b_from, c.a)));
}

/* ---------- Access ---------- */

async function viewAccess(main) {
  const tokens = h('div', null, loading());
  const teams = h('div', null, loading());
  const showRevoked = h('input', { type: 'checkbox' });

  async function loadTokens() {
    try {
      const r = await api('/v1/admin/tokens' + (showRevoked.checked ? '?all=true' : ''));
      const list = (r.tokens || []).sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)));
      fill(tokens, table([
        { label: 'Name', cell: t => h('b', null, t.name) },
        { label: 'Acts as', cell: t => t.principal },
        { label: 'Teams', cell: t => chips(t.teams) },
        { label: 'Rights', cell: t => h('span', { class: 'chips' }, t.admin ? badge('admin', 'bad') : null, t.company ? badge('company', 'info') : null, !t.admin && !t.company ? badge('own + teams') : null) },
        { label: 'Partitions', cell: t => t.partitions.length ? chips(t.partitions) : h('span', { class: 'muted' }, 'all') },
        { label: 'Created', cell: t => timeCell(t.created_at) },
        { label: '', cell: t => t.revoked_at ? badge('revoked ' + when(t.revoked_at)) : h('button', { class: 'sm danger', onclick: () => revoke(t) }, 'Revoke') },
      ], list, { empty: 'No tokens yet. Create one for each person or app that should use Bamboo.' }));
    } catch (e) {
      fill(tokens, e.status === 409 ? h('div', { class: 'drawer-body' }, h('div', { class: 'notice' }, e.message)) : errorBox(e));
    }
  }

  async function revoke(t) {
    const ok = await confirmAction({ title: `Revoke “${t.name}”?`, body: h('p', { class: 'muted' }, `Apps using it stop working: here at once, on other gateways within 30 seconds. Memories it saved are kept.`), word: t.name, label: 'Revoke token', danger: true });
    if (!ok) return;
    try { await api('/v1/admin/tokens/' + encodeURIComponent(t.id), { method: 'DELETE' }); toast('Revoked'); loadTokens(); } catch (e) { fail(e); }
  }

  function create() {
    modal((close) => {
      const name = h('input', { required: true, placeholder: 'alex-laptop' });
      const principal = h('input', { placeholder: 'defaults to the name' });
      const teamsIn = h('input', { placeholder: 'payments, sre' });
      const parts = h('input', { placeholder: 'all' });
      const company = h('input', { type: 'checkbox' });
      const admin = h('input', { type: 'checkbox' });
      const go = h('button', { class: 'primary', type: 'submit' }, 'Create token');
      const split = (v) => v.split(',').map(x => x.trim()).filter(Boolean);
      return h('form', {
        class: 'form',
        onsubmit: async (e) => {
          e.preventDefault();
          go.disabled = true;
          try {
            const r = await api('/v1/admin/tokens', { method: 'POST', body: { name: name.value.trim(), principal: principal.value.trim() || null, teams: split(teamsIn.value), partitions: split(parts.value), company: company.checked, admin: admin.checked } });
            close();
            showToken(r);
            loadTokens();
          } catch (err) { fail(err); go.disabled = false; }
        },
      }, h('h2', null, 'New token'),
      h('label', { class: 'field' }, 'Name (unique, e.g. the person or app)', name),
      h('label', { class: 'field' }, 'Acts as principal (whose private memory it reads and writes)', principal),
      h('label', { class: 'field' }, 'Teams (comma-separated)', teamsIn),
      h('label', { class: 'field' }, 'Partitions (comma-separated; empty for all)', parts),
      h('label', { class: 'check' }, company, 'Can read and publish company memory'),
      h('label', { class: 'check' }, admin, 'Administrator (sees everything, manages tokens and teams)'),
      h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), go));
    });
  }

  function showToken(r) {
    modal((close) => h('div', { class: 'form' },
      h('h2', null, `Token for ${r.record.name}`),
      h('div', { class: 'notice warn' }, 'Copy it now: it is shown only once and stored only as a hash.'),
      copyLine(r.token),
      h('p', { class: 'muted small' }, 'Use it as ', h('code', null, 'Authorization: Bearer <token>'), ', as BAMBOO_TOKEN for bamboo mcp, recall and remember, or paste it into an app that asks for one.'),
      h('div', { class: 'row end' }, h('button', { class: 'primary', onclick: close }, 'Done'))));
  }

  async function loadTeams() {
    try {
      const [t, m] = await Promise.all([
        cypher('CALL org.teams() YIELD team, parent RETURN team, parent ORDER BY team'),
        cypher('CALL org.members() YIELD principal, team RETURN principal, team ORDER BY team, principal'),
      ]);
      const teamList = uniq(t.objs, x => x.team);
      const members = uniq(m.objs, x => x.team + '\u0000' + x.principal);
      const teamName = h('input', { placeholder: 'eng-db', required: true });
      const parent = h('select', null, h('option', { value: '' }, '(top level)'), teamList.map(x => h('option', { value: x.team }, x.team)));
      const who = h('input', { placeholder: 'principal, e.g. alex', required: true });
      const into = h('select', null, teamList.map(x => h('option', { value: x.team }, x.team)));
      fill(teams,
        h('div', { class: 'grid g2' },
          h('div', null, h('h3', null, 'Teams'), table([
            { label: 'Team', cell: x => h('b', null, x.team) },
            { label: 'Inside', cell: x => x.parent || h('span', { class: 'muted' }, 'top level') },
            { label: 'Members', num: true, cell: x => num(members.filter(y => y.team === x.team).length) },
          ], teamList, { empty: 'No teams yet.' }),
          h('form', { class: 'form cols section', onsubmit: async (e) => { e.preventDefault(); try { await writeAll('CALL org.setTeam($team, $parent) YIELD team, parent RETURN team', { team: teamName.value.trim(), parent: parent.value || null }); toast('Team saved'); loadTeams(); } catch (err) { fail(err); } } },
            h('label', { class: 'field' }, 'Team', teamName), h('label', { class: 'field' }, 'Inside', parent), h('button', { class: 'primary', type: 'submit' }, 'Create or move'))),
          h('div', null, h('h3', null, 'Members'), table([
            { label: 'Principal', cell: x => x.principal },
            { label: 'Team', cell: x => badge(x.team, 'green') },
            { label: '', cell: x => h('button', { class: 'sm danger', onclick: async () => { try { await writeAll('CALL org.removeMember($p, $t) YIELD changed RETURN changed', { p: x.principal, t: x.team }); toast('Removed'); loadTeams(); } catch (err) { fail(err); } } }, 'Remove') },
          ], members, { empty: 'No members yet. Members can read their teams’ memory.' }),
          teamList.length ? h('form', { class: 'form cols section', onsubmit: async (e) => { e.preventDefault(); try { await writeAll('CALL org.addMember($p, $t) YIELD changed RETURN changed', { p: who.value.trim(), t: into.value }); toast('Added'); loadTeams(); } catch (err) { fail(err); } } },
            h('label', { class: 'field' }, 'Principal', who), h('label', { class: 'field' }, 'Team', into), h('button', { class: 'primary', type: 'submit' }, 'Add member')) : null)),
        S.partitions.length > 1 ? h('p', { class: 'muted small' }, `Changes are applied in each of the ${S.partitions.length} partitions.`) : null);
    } catch (e) { fill(teams, errorBox(e)); }
  }

  showRevoked.addEventListener('change', loadTokens);
  fill(main,
    header('Access', 'Who and what can use this memory.', h('button', { class: 'primary', onclick: create }, '+ New token')),
    h('div', { class: 'card pad0' }, h('div', { class: 'card-head' }, h('h2', null, 'Tokens'), h('label', { class: 'check' }, showRevoked, 'Show revoked')), tokens),
    h('div', { class: 'card section' }, h('h2', null, 'Teams and members'),
      h('p', { class: 'muted' }, 'Memory saved as team:<id> is visible to the team’s members and to members of the teams inside it. Tokens can also name teams directly.'),
      teams));
  loadTokens();
  loadTeams();
}

function uniq(list, key) {
  const seen = new Set();
  return list.filter(x => { const k = key(x); if (seen.has(k)) return false; seen.add(k); return true; });
}

/* ---------- People ---------- */

const MIN_PASSWORD = 12;
const splitList = (v) => v.split(',').map(x => x.trim()).filter(Boolean);

/** Password and repeat fields; `check()` returns the password or throws. */
function passwordFields() {
  const first = h('input', { type: 'password', autocomplete: 'new-password', required: true, minlength: MIN_PASSWORD });
  const again = h('input', { type: 'password', autocomplete: 'new-password', required: true });
  return {
    fields: [h('label', { class: 'field' }, `Password (at least ${MIN_PASSWORD} characters)`, first), h('label', { class: 'field' }, 'Repeat the password', again)],
    check() {
      if ([...first.value].length < MIN_PASSWORD) throw new Error(`Passwords need at least ${MIN_PASSWORD} characters.`);
      if (first.value !== again.value) throw new Error('The two passwords do not match.');
      return first.value;
    },
  };
}

function personStatus(u) {
  if (u.disabled) return badge('disabled', 'bad');
  if (u.locked) return badge('locked', 'warn');
  return badge('active', 'green');
}

async function viewPeople(main) {
  const out = h('div', null, loading());
  let roles = ['admin', 'member', 'read-only', 'auditor'];
  const me = S.overview && S.overview.caller ? S.overview.caller.principal : null;

  async function load() {
    try {
      const r = await api('/v1/admin/users');
      if (r.roles && r.roles.length) roles = r.roles;
      const list = (r.users || []).sort((a, b) => String(a.username).localeCompare(String(b.username)));
      fill(out, table([
        { label: 'Person', cell: u => h('span', null, h('b', null, u.username), u.display_name && u.display_name !== u.username ? h('span', { class: 'muted' }, ' ' + u.display_name) : null) },
        { label: 'Role', cell: u => badge(u.role, u.role === 'admin' ? 'bad' : null) },
        { label: 'Teams', cell: u => h('span', { class: 'chips' }, (u.teams || []).map(t => badge(t, 'green')), u.company ? badge('company', 'info') : null) },
        { label: 'Status', cell: personStatus },
        { label: 'Tokens', num: true, cell: u => num(u.tokens) },
        { label: 'Added', cell: u => timeCell(u.created_at) },
      ], list, { onRow: open, empty: 'No people yet. Add one, or run bamboo user add <name> on the server.' }));
    } catch (e) { fill(out, errorBox(e)); }
  }

  function roleSelect(current) {
    return h('select', null, roles.map(r => h('option', { value: r, selected: r === current }, r)));
  }

  function add() {
    modal((close) => {
      const name = h('input', { required: true, maxlength: 32, autocomplete: 'off', placeholder: 'ana' });
      const display = h('input', { placeholder: 'defaults to the username' });
      const role = roleSelect('member');
      const teams = h('input', { placeholder: 'payments, sre' });
      const company = h('input', { type: 'checkbox' });
      const pw = passwordFields();
      const go = h('button', { class: 'primary', type: 'submit' }, 'Add person');
      return h('form', {
        class: 'form',
        onsubmit: async (e) => {
          e.preventDefault();
          go.disabled = true;
          try {
            const password = pw.check();
            await api('/v1/admin/users', { method: 'POST', body: { username: name.value.trim(), display_name: display.value.trim() || null, role: role.value, teams: splitList(teams.value), company: company.checked, password } });
            close();
            toast('Added ' + name.value.trim());
            load();
          } catch (err) { fail(err); go.disabled = false; }
        },
      }, h('h2', null, 'Add a person'),
      h('label', { class: 'field' }, 'Username (1-32 letters, digits, - _ . or @)', name),
      h('label', { class: 'field' }, 'Name shown in the console', display),
      h('label', { class: 'field' }, 'Role', role),
      h('label', { class: 'field' }, 'Teams (comma-separated)', teams),
      h('label', { class: 'check' }, company, 'Can read and publish company memory'),
      pw.fields,
      h('p', { class: 'muted small' }, 'Tell them the password yourself; Bamboo does not send it anywhere.'),
      h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), go));
    });
  }

  function open(u) {
    const self = u.username === me;
    const display = h('input', { value: u.display_name || '' });
    const role = roleSelect(u.role);
    role.disabled = self;
    const teams = h('input', { value: (u.teams || []).join(', ') });
    const company = h('input', { type: 'checkbox', checked: !!u.company });
    const save = h('button', { class: 'primary', type: 'submit' }, 'Save changes');
    const owned = h('span', { class: 'muted' }, '…');
    const tokenList = h('div', null, loading('Loading tokens…'));
    const activity = h('div', null, loading('Loading activity…'));
    const d = drawer(h('div', null, h('div', { class: 'muted small' }, 'Person'), h('b', null, u.username)), [
      h('dl', { class: 'kv' },
        h('dt', null, 'Status'), h('dd', null, personStatus(u)),
        h('dt', null, 'Active tokens'), h('dd', null, num(u.tokens)),
        h('dt', null, 'Memories owned'), h('dd', null, owned),
        h('dt', null, 'Added'), h('dd', null, when(u.created_at)),
        h('dt', null, 'Changed'), h('dd', null, when(u.updated_at))),
      h('h3', null, 'Tokens'), tokenList,
      h('h3', null, 'Recent activity'), activity,
      h('h3', null, 'Profile'),
      h('form', {
        class: 'form section',
        onsubmit: async (e) => {
          e.preventDefault();
          save.disabled = true;
          const body = { display_name: display.value.trim() || u.username, teams: splitList(teams.value), company: company.checked };
          if (!self) body.role = role.value;
          try {
            await api('/v1/admin/users/' + encodeURIComponent(u.username), { method: 'PATCH', body });
            toast('Saved');
            d.close();
            load();
          } catch (err) { fail(err); save.disabled = false; }
        },
      },
      h('label', { class: 'field' }, 'Name shown in the console', display),
      h('label', { class: 'field' }, 'Role', role),
      self ? h('p', { class: 'muted small' }, 'You cannot change your own role; ask another administrator.') : null,
      h('label', { class: 'field' }, 'Teams (comma-separated)', teams),
      h('label', { class: 'check' }, company, 'Can read and publish company memory'),
      h('div', { class: 'row end' }, save)),
    ], h('div', { class: 'row' },
      h('button', { onclick: () => resetPassword(u, d) }, 'Reset password'),
      h('button', { class: 'danger', onclick: () => revokeTokens(u, d) }, 'Revoke tokens'),
      h('span', { class: 'spacer' }),
      self ? null : u.disabled
        ? h('button', { onclick: () => setDisabled(u, false, d) }, 'Enable')
        : h('button', { class: 'danger', onclick: () => setDisabled(u, true, d) }, 'Disable')));
    personDetails(u.username, owned, tokenList, activity);
  }

  async function setDisabled(u, disabled, d) {
    if (disabled) {
      const ok = await confirmAction({ title: `Disable ${u.username}?`, body: h('p', { class: 'muted' }, 'They are signed out at once and cannot sign in. Their tokens stop working here at once and on other gateways within 30 seconds. Their memories are kept, and you can enable them again later.'), word: u.username, label: 'Disable', danger: true });
      if (!ok) return;
    }
    try {
      await api('/v1/admin/users/' + encodeURIComponent(u.username), { method: 'PATCH', body: { disabled } });
      toast(disabled ? 'Disabled' : 'Enabled');
      d.close();
      load();
    } catch (e) { fail(e); }
  }

  function resetPassword(u, d) {
    modal((close) => {
      const pw = passwordFields();
      const go = h('button', { class: 'primary', type: 'submit' }, 'Set password');
      return h('form', {
        class: 'form',
        onsubmit: async (e) => {
          e.preventDefault();
          go.disabled = true;
          try {
            const password = pw.check();
            await api('/v1/admin/users/' + encodeURIComponent(u.username) + '/password', { method: 'POST', body: { password } });
            close();
            toast('Password set');
            d.close();
            load();
          } catch (err) { fail(err); go.disabled = false; }
        },
      }, h('h2', null, `New password for ${u.username}`),
      h('p', { class: 'muted' }, 'This clears a lockout and signs them out everywhere.'),
      pw.fields,
      h('div', { class: 'row end' }, h('button', { type: 'button', onclick: close }, 'Cancel'), go));
    });
  }

  async function revokeTokens(u, d) {
    const ok = await confirmAction({ title: `Revoke every token of ${u.username}?`, body: h('p', { class: 'muted' }, 'Every token they made, and every token that acts as them, stops working: here at once, on other gateways within 30 seconds. Their memories are kept.'), word: u.username, label: 'Revoke tokens', danger: true });
    if (!ok) return;
    try {
      const r = await api('/v1/admin/users/' + encodeURIComponent(u.username) + '/tokens', { method: 'DELETE' });
      toast(`Revoked ${(r.revoked || []).length} token(s)`);
      d.close();
      load();
    } catch (e) { fail(e); }
  }

  fill(main,
    header('People', 'Who can sign in to this server with a username and password, and their roles.', h('button', { class: 'primary', onclick: add }, '+ Add person')),
    h('div', { class: 'card pad0' }, out),
    h('p', { class: 'muted small section' }, 'Roles: admin manages everything; member reads and writes within their teams; read-only only reads; auditor only reads the audit trail. Five wrong passwords in a row lock an account for 15 minutes.'));
  load();
}

/* What a person can use, owns and did: their tokens, how many current
   memories they own and their latest audit entries (any action name). */
async function personDetails(name, owned, tokenList, activity) {
  const [tokens, count, trail] = await Promise.all([
    api('/v1/admin/tokens').then(r => r.tokens || [], e => e),
    cypher('MATCH (f:Fact) WHERE f.owner = $name RETURN count(f) AS n', { name }).then(r => r.objs[0] ? r.objs[0].n : 0, e => e),
    audit({ actor: name, limit: 20 }).catch(e => e),
  ]);
  fill(owned, count instanceof Error ? '–' : h('a', { href: '#/memories?owner=' + encodeURIComponent(name) }, num(count)));
  if (tokens instanceof Error) fill(tokenList, h('div', { class: 'muted small' }, tokens.status === 409 ? tokens.message : 'Tokens could not be listed.'));
  else {
    const mine = tokens.filter(t => t.principal === name || t.owner === name)
      .sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)));
    fill(tokenList, mine.length ? h('ul', { class: 'plain' }, mine.map(t => h('li', null,
      h('b', null, t.name), t.principal !== name ? h('span', { class: 'muted' }, ' acts as ' + t.principal) : null,
      h('span', { class: 'muted small' }, ' · created ' + when(t.created_at)),
      t.admin ? [' ', badge('admin', 'bad')] : null))) : h('div', { class: 'muted small' }, 'No active tokens.'));
  }
  if (trail instanceof Error) { fill(activity, errorBox(trail)); return; }
  fill(activity, trail.length ? h('ul', { class: 'timeline' }, trail.map(x => h('li', null,
    h('div', null, h('b', null, cap(isWrite(x) ? 'wrote' : actionLabel(x.action))), ' ', auditDetails(x)),
    h('button', { class: 'link small', title: x.at, onclick: () => openAudit(x) }, when(x.at))))) : h('div', { class: 'muted small' }, 'Nothing recorded for this person yet.'));
}

/* ---------- Audit ---------- */

const AUDIT_FIELDS = 'id, at, seq, actor, action, maintenance, statement_sha256, idempotency_key, created, updated, deleted, ids_omitted, subject, detail, prev_hash, hash';

/* action → [label, badge kind, group]; actions not listed render as their own name. */
const AUDIT_ACTIONS = {
  statement: ['Write', null, 'Writes'],
  admin: ['Admin command', 'info', 'Writes'],
  sign_in: ['Signed in', 'green', 'Sign-in'],
  sign_in_failed: ['Sign-in failed', 'warn', 'Sign-in'],
  lockout: ['Account locked', 'bad', 'Sign-in'],
  sign_out: ['Signed out', null, 'Sign-in'],
  user_added: ['Person added', 'cyan', 'People and tokens'],
  user_changed: ['Person changed', 'cyan', 'People and tokens'],
  password_reset: ['Password reset', 'violet', 'People and tokens'],
  token_created: ['Token created', 'cyan', 'People and tokens'],
  token_revoked: ['Token revoked', 'warn', 'People and tokens'],
  alert: ['Alert', 'bad', 'Alerts'],
  inbox_unreadable: ['Unreadable event', 'bad', 'Alerts'],
  consolidate: ['Consolidation', 'info', 'Server'],
  reembed: ['Re-embedding', 'info', 'Server'],
  'vector-index': ['Vector index build', 'info', 'Server'],
  housekeeping: ['Housekeeping', 'info', 'Server'],
  audit_retention: ['Retention cleanup', 'info', 'Server'],
  internal: ['Server write', 'info', 'Server'],
  share: ['Shared', 'violet', 'Sharing'],
  unshare: ['Unshared', 'violet', 'Sharing'],
  restrict: ['Restricted', 'bad', 'Sharing'],
  unrestrict: ['Unrestricted', 'violet', 'Sharing'],
  restricted_view: ['Restricted read', 'warn', 'Sharing'],
};
const WRITE_ACTIONS = new Set(['statement', 'admin', 'consolidate', 'reembed', 'vector-index', 'housekeeping', 'internal', 'share', 'unshare', 'restrict', 'unrestrict']);

function actionLabel(a) { const k = AUDIT_ACTIONS[a]; return k ? k[0] : String(a || '?').replace(/[_-]+/g, ' '); }
function actionBadge(a) { const k = AUDIT_ACTIONS[a]; const el = badge(actionLabel(a), k ? k[1] : null); el.title = a; return el; }
function hasChanges(x) { return (x.created || []).length + (x.updated || []).length + (x.deleted || []).length > 0 || !!x.ids_omitted; }
/** A write (it changed stored objects), as opposed to a sign-in, people or alert event. */
function isWrite(x) { return WRITE_ACTIONS.has(x.action) || (!AUDIT_ACTIONS[x.action] && hasChanges(x)); }

/** Who is looking: administrators and auditors see every entry, anyone else only their own. */
function auditRole() {
  if (S.overview) return S.overview.caller.admin ? 'admin' : 'member';
  return (S.me && S.me.role) || 'member';
}
function seesAll() { const r = auditRole(); return r === 'admin' || r === 'auditor'; }

/** Newest first by time (the number of fraction digits varies), then by commit. */
function newestFirst(a, b) { return (Date.parse(b.at) || 0) - (Date.parse(a.at) || 0) || (b.seq || 0) - (a.seq || 0); }

async function audit(opts) {
  const o = {};
  for (const [k, v] of Object.entries(opts)) if (v !== undefined && v !== '' && v !== null) o[k] = v;
  const r = await cypher(`CALL memory.audit($opts) YIELD ${AUDIT_FIELDS} RETURN ${AUDIT_FIELDS}`, { opts: o });
  return r.objs.sort(newestFirst).slice(0, opts.limit || 100);
}

/**
 * Entries since `opts.since`, newest first, and `cutoff`: when a partition
 * hit the limit, entries older than `cutoff` may be missing (null = complete).
 * Each partition returns up to `limit` rows, so the limit-th newest row is at
 * or after every truncated partition's oldest row.
 */
async function auditWindow(opts) {
  const o = {};
  for (const [k, v] of Object.entries(opts)) if (v !== undefined && v !== '' && v !== null) o[k] = v;
  const r = await cypher(`CALL memory.audit($opts) YIELD ${AUDIT_FIELDS} RETURN ${AUDIT_FIELDS}`, { opts: o });
  const rows = r.objs.sort(newestFirst);
  return { rows, cutoff: rows.length >= opts.limit ? rows[opts.limit - 1].at : null };
}

function changes(x) {
  const c = (x.created || []).length, u = (x.updated || []).length, d = (x.deleted || []).length;
  return h('span', { class: 'chips' }, c ? badge(`+${c} created`, 'green') : null, u ? badge(`~${u} updated`, 'info') : null, d ? badge(`−${d} deleted`, 'bad') : null, x.ids_omitted ? badge('ids hidden') : null, !c && !u && !d && !x.ids_omitted ? h('span', { class: 'muted' }, 'settings only') : null);
}

function auditDetails(x) {
  const ev = x.subject || x.detail;
  if (!ev) return isWrite(x) || hasChanges(x) ? changes(x) : h('span', { class: 'muted' }, '–');
  return h('div', { class: 'au-ev' },
    x.subject ? h('span', { class: 'au-subj' }, x.subject) : null,
    x.detail ? h('span', { class: 'muted', title: x.detail }, clip(x.detail, 140)) : null,
    hasChanges(x) ? changes(x) : null);
}

function auditTable(rows, compact) {
  const cols = [
    { label: 'When', cell: x => h('span', { class: 'nowrap', title: x.at }, compact ? ago(x.at) : when(x.at)) },
    { label: 'Who', cell: x => h('span', null, x.actor, x.maintenance ? [' ', badge('server', 'info')] : null) },
    { label: 'Action', cell: x => actionBadge(x.action) },
    { label: 'Details', cell: auditDetails },
  ];
  return table(cols, rows, { onRow: openAudit, empty: seesAll() ? 'Nothing recorded for these filters.' : 'Nothing recorded for you yet.' });
}

function openAudit(x) {
  // Only administrators can open memories from here; others see the ids.
  const idChip = (id) => S.overview ? h('button', { class: 'sm mono', title: id, onclick: () => openFact(id) }, short(id)) : h('code', { class: 'badge', title: id }, short(id));
  const ids = (label, list) => list && list.length ? [h('h3', null, label), h('div', { class: 'chips' }, list.map(idChip))] : null;
  const hash = (label, v) => v ? [h('dt', null, label), h('dd', null, h('code', { class: 'au-hash' }, v))] : null;
  drawer(h('div', null, h('div', { class: 'muted small' }, 'Audit entry'), h('code', null, x.id)), [
    h('dl', { class: 'kv' },
      h('dt', null, 'When'), h('dd', null, `${when(x.at)} (${x.at})`),
      h('dt', null, 'Who'), h('dd', null, x.actor),
      h('dt', null, 'Action'), h('dd', null, actionBadge(x.action), ' ', h('code', { class: 'muted small' }, x.action), x.maintenance ? ' · server maintenance' : ''),
      x.subject ? [h('dt', null, 'Subject'), h('dd', null, x.subject)] : null,
      x.detail ? [h('dt', null, 'Detail'), h('dd', { class: 'au-detail' }, x.detail)] : null,
      h('dt', null, 'Commit'), h('dd', null, `#${x.seq}`),
      x.idempotency_key ? [h('dt', null, 'Idempotency key'), h('dd', null, h('code', null, x.idempotency_key))] : null,
      hash('Statement SHA-256', x.statement_sha256),
      hash('Entry hash', x.hash),
      hash('Previous hash', x.prev_hash)),
    ids('Created', x.created), ids('Updated', x.updated), ids('Deleted', x.deleted),
    x.ids_omitted ? h('p', { class: 'muted small' }, `${num(x.ids_omitted)} more ids were changed but not listed.`) : null,
    hasChanges(x) ? h('p', { class: 'muted small section' }, 'Ids are memories, subjects, sources or links.' + (S.overview ? ' Opening one shows it if it is a memory that still exists.' : '')) : null,
  ]);
}

/* ----- chain check ----- */

async function auditVerify() {
  const cols = 'partition, ok, entries, verified, unchained, head, starts_after_removed, broken_seq, broken_id, broken_at, reason';
  const r = await cypher(`CALL memory.auditVerify() YIELD ${cols} RETURN ${cols}`);
  S.auditVerify = { at: new Date().toISOString(), rows: r.objs };
  return S.auditVerify;
}

function verifyResult(v) {
  const head = (p) => h('div', { class: 'row' }, h('b', null, p.partition), p.ok ? badge('chain intact', 'green') : badge('chain broken', 'bad'));
  return h('div', { class: 'au-verify' }, v.rows.map((p) => h('div', { class: 'tile' },
    head(p),
    p.ok
      ? [h('p', null, `${num(p.entries)} entries checked, ${num(p.verified)} verified by their hash.`),
        p.head ? [h('div', { class: 'small muted' }, 'Head hash'), copyLine(p.head),
          h('p', { class: 'muted small' }, 'Record this head hash somewhere outside Bamboo (a ticket, a signed note, another system). A later check that cannot reach the same hash means the trail was changed.')]
          : h('p', { class: 'muted small' }, 'No chained entries yet.')]
      : [h('p', null, 'The first break:'),
        h('dl', { class: 'kv' },
          h('dt', null, 'Commit'), h('dd', null, p.broken_seq === null ? '–' : `#${p.broken_seq}`),
          h('dt', null, 'Entry'), h('dd', null, p.broken_id ? h('code', null, p.broken_id) : '–'),
          h('dt', null, 'When'), h('dd', null, p.broken_at ? `${when(p.broken_at)} (${p.broken_at})` : '–'),
          h('dt', null, 'Reason'), h('dd', null, p.reason || '–')),
        h('p', { class: 'muted small' }, `${num(p.verified)} of ${num(p.entries)} entries verified before the break.`)],
    p.unchained ? h('div', { class: 'notice' }, `${num(p.unchained)} older entries were written before the trail was chained, so they cannot be checked.`) : null,
    p.starts_after_removed ? h('div', { class: 'notice' }, 'Older entries were removed by the retention period; the chain is checked from the oldest kept entry.') : null)),
  h('div', { class: 'muted small' }, `Checked ${when(v.at)}.`));
}

function chainStatus(v, run) {
  if (!seesAll()) return h('div', { class: 'muted small' }, 'Checking the chain is for administrators and auditors.');
  if (!v) return h('div', null, h('p', { class: 'muted small' }, 'Not checked in this session.'), h('button', { class: 'sm', onclick: run }, 'Verify now'));
  const broken = v.rows.filter(p => !p.ok);
  return h('div', null,
    h('div', { class: 'au-big ' + (broken.length ? 'bad' : 'ok') }, broken.length ? 'Broken' : 'Intact'),
    h('div', { class: 'muted small' }, broken.length
      ? `First break at ${broken[0].broken_seq === null ? 'an unknown commit' : '#' + broken[0].broken_seq} (${broken[0].partition})`
      : `${num(v.rows.reduce((a, p) => a + (p.entries || 0), 0))} entries · ${ago(v.at)}`),
    h('button', { class: 'sm section', onclick: run }, 'Verify again'));
}

/* ----- dashboard ----- */

const DASH_LIMIT = 1000;

function lastDays(n) {
  const out = [];
  const d = new Date(); d.setHours(0, 0, 0, 0);
  for (let i = n - 1; i >= 0; i--) { const s = new Date(d); s.setDate(d.getDate() - i); out.push(s); }
  return out;
}

/** Count rows per day; a day reaching back before `cutoff` is unknown (null). */
function perDay(days, rows, cutoff, keep) {
  const counts = days.map(() => 0);
  for (const x of rows) {
    if (!keep(x)) continue;
    const t = new Date(x.at).getTime();
    for (let i = days.length - 1; i >= 0; i--) if (t >= days[i].getTime()) { counts[i]++; break; }
  }
  const c = cutoff ? new Date(cutoff).getTime() : null;
  return counts.map((n, i) => (c !== null && days[i].getTime() < c ? null : n));
}

/** Small grouped bar chart: one group per day, one bar per series; null = unknown ("–"). */
function dayChart(days, series, label) {
  const max = Math.max(1, ...series.flatMap(se => se.values.filter(v => v !== null)));
  const chart = h('div', { class: 'au-chart', role: 'img', 'aria-label': label },
    days.map((d, i) => h('div', { class: 'au-day' },
      h('div', { class: 'au-grp' }, series.map((se) => {
        const v = se.values[i];
        const bar = h('i', { class: se.cls, 'data-h': v ? Math.max(0.02, v / max) : 0 });
        return h('div', { class: 'au-col', title: `${d.toLocaleDateString(undefined, { weekday: 'short', month: 'short', day: 'numeric' })}: ${v === null ? 'unknown (over the limit)' : num(v)} ${se.name}` },
          h('span', { class: 'v' + (v ? '' : ' zero') }, v === null ? '–' : String(v)), bar);
      })),
      h('div', { class: 'd' }, d.toLocaleDateString(undefined, { weekday: 'short' })))));
  for (const i of chart.querySelectorAll('i')) i.style.height = (Number(i.dataset.h) * 85).toFixed(1) + '%';
  return chart;
}

function legend(series) {
  return h('div', { class: 'au-legend' }, series.map(se => h('span', null, h('i', { class: se.cls }), se.name)));
}

function auditDashboard(onPick, onVerify) {
  const days = lastDays(7);
  const since = days[0].toISOString();
  const writes = h('div', null, loading());
  const signins = h('div', null, loading());
  const actors = h('div', null, loading());
  const alerts = h('div', null, loading());
  const chain = h('div');
  const runVerify = async () => {
    fill(chain, loading('Checking…'));
    try { await onVerify(); } catch (e) { fill(chain, errorBox(e)); }
  };
  fill(chain, chainStatus(S.auditVerify, runVerify));

  const capped = (cutoff) => cutoff ? h('div', { class: 'muted small' }, `More than ${num(DASH_LIMIT)} entries: days marked “–” are over the limit.`) : null;

  auditWindow({ since, limit: DASH_LIMIT }).then(({ rows, cutoff }) => {
    const w = perDay(days, rows, cutoff, isWrite);
    const total = w.includes(null) ? null : w.reduce((a, b) => a + b, 0);
    fill(writes, h('div', { class: 'au-total' }, num(total), h('span', { class: 'muted small' }, ' writes')),
      dayChart(days, [{ name: 'writes', cls: 'w', values: w }], 'Writes per day, last 7 days'), capped(cutoff));
    const by = new Map();
    for (const x of rows) by.set(x.actor, (by.get(x.actor) || 0) + 1);
    const top = [...by.entries()].sort((a, b) => b[1] - a[1]).slice(0, 5);
    const max = Math.max(1, ...top.map(t => t[1]));
    fill(actors, top.length ? h('div', { class: 'bars' }, top.map(([who, n]) => h('div', { class: 'bar' },
      h('button', { class: 'link', title: 'Show only ' + who, onclick: () => onPick({ actor: who }) }, who), h('span', { class: 'muted' }, cutoff ? `${num(n)}+` : num(n)),
      h('div', { class: 'track' }, h('div', { class: 'fill', 'data-w': n / max })))))
      : h('div', { class: 'muted small' }, 'No entries in the last 7 days.'),
    cutoff ? h('div', { class: 'muted small section' }, `Counted from the newest ${num(rows.length)} entries.`) : null);
    for (const f of actors.querySelectorAll('.fill')) f.style.width = (Number(f.dataset.w) * 100).toFixed(1) + '%';
  }).catch(e => { fill(writes, errorBox(e)); fill(actors, h('div', { class: 'muted' }, '–')); });

  Promise.all([auditWindow({ since, action: 'sign_in', limit: DASH_LIMIT }), auditWindow({ since, action: 'sign_in_failed', limit: DASH_LIMIT })])
    .then(([ok, bad]) => {
      const a = perDay(days, ok.rows, ok.cutoff, () => true), b = perDay(days, bad.rows, bad.cutoff, () => true);
      const series = [{ name: 'sign-ins', cls: 'ok', values: a }, { name: 'failed', cls: 'bad', values: b }];
      const sum = (v) => v.includes(null) ? null : v.reduce((x, y) => x + y, 0);
      fill(signins, h('div', { class: 'au-total' }, num(sum(a)), h('span', { class: 'muted small' }, ' sign-ins · '), num(sum(b)), h('span', { class: 'muted small' }, ' failed')),
        dayChart(days, series, 'Sign-ins and failed sign-ins per day, last 7 days'), legend(series), capped(ok.cutoff || bad.cutoff));
    }).catch(e => fill(signins, errorBox(e)));

  auditWindow({ since, action: 'alert', limit: 5 }).then(({ rows }) => {
    fill(alerts, rows.length ? h('ul', { class: 'au-alerts' }, rows.slice(0, 5).map(x => h('li', { tabindex: '0', onclick: () => openAudit(x), onkeydown: (e) => { if (e.key === 'Enter') openAudit(x); } },
      h('span', { class: 'muted small nowrap', title: x.at }, ago(x.at)), h('span', null, x.subject || actionLabel(x.action), x.detail ? h('span', { class: 'muted' }, ' · ', clip(x.detail, 90)) : null))))
      : h('div', { class: 'muted small' }, 'No alerts in the last 7 days.'),
    rows.length ? h('button', { class: 'link small section', onclick: () => onPick({ action: 'alert' }) }, 'All alerts →') : null);
  }).catch(e => fill(alerts, errorBox(e)));

  const card = (title, body) => h('div', { class: 'card' }, h('h2', null, title), body);
  S.auditChainRefresh = () => fill(chain, chainStatus(S.auditVerify, runVerify));
  return h('div', { class: 'au-dash' },
    h('div', { class: 'grid g2' }, card('Writes per day', writes), card('Sign-ins per day', signins)),
    h('div', { class: 'grid g3' }, card('Top actors', actors), card('Recent alerts', alerts), card('Chain', chain)));
}

/* ----- export ----- */

/** Partitions to export: the console's list, or the server's when it is `*`. */
async function exportPartitions() {
  if (S.partitions.length && !S.partitions.includes('*')) return S.partitions;
  const hl = await api('/v1/health');
  return (hl && hl.partitions) || [];
}

/**
 * Download every matching entry (NDJSON, oldest first) from the export
 * endpoint, one file per partition. Partitions the caller may not read are
 * skipped and returned.
 */
async function exportAll(f) {
  const parts = await exportPartitions();
  if (!parts.length) throw new Error('Export failed: the server listed no partitions.');
  const skipped = [];
  const headers = { accept: 'application/x-ndjson' };
  if (S.token) headers.authorization = 'Bearer ' + S.token;
  const day = new Date().toISOString().slice(0, 10);
  for (const p of parts) {
    const q = new URLSearchParams();
    for (const k of ['since', 'until', 'actor', 'action']) if (f[k]) q.set(k, f[k]);
    q.set('partition', p);
    const r = await fetch('/v1/admin/audit/export?' + q, { headers, credentials: 'same-origin', cache: 'no-store' });
    if (r.status === 403 && parts.length > 1) { skipped.push(p); continue; }
    if (!r.ok) {
      let msg = `HTTP ${r.status}`;
      try { const j = JSON.parse(await r.text()); if (j && j.error) msg = `${j.error.code}: ${j.error.message}`; } catch (_) { /* not JSON */ }
      if (r.status === 404) msg += ' (this server has no audit export endpoint)';
      throw new Error(`Export of ${p} failed: ${msg}`);
    }
    const blob = await r.blob();
    download(parts.length > 1 ? `bamboo-audit-${p}-${day}.ndjson` : `bamboo-audit-${day}.ndjson`, 'application/x-ndjson', blob);
  }
  if (skipped.length === parts.length) throw new Error(`Export failed: you may not export any partition (${skipped.join(', ')}).`);
  return skipped;
}

/* ----- page ----- */

function actionSelect(current) {
  const groups = {};
  for (const [a, [label, , g]] of Object.entries(AUDIT_ACTIONS)) (groups[g] = groups[g] || []).push([a, label]);
  const sel = h('select', { 'aria-label': 'Action' }, h('option', { value: '' }, 'Any action'),
    Object.entries(groups).map(([g, list]) => h('optgroup', { label: g }, list.map(([a, label]) => h('option', { value: a, selected: a === current }, label)))));
  if (current && !AUDIT_ACTIONS[current]) sel.append(h('option', { value: current, selected: true }, current));
  return sel;
}

async function viewAudit(main, params) {
  const all = seesAll();
  const actor = h('input', { placeholder: all ? 'principal' : 'you', value: params.get('actor') || '', disabled: !all });
  const object = h('input', { placeholder: 'an id', value: params.get('object') || '' });
  const action = actionSelect(params.get('action') || '');
  const since = h('input', { type: 'datetime-local' });
  const until = h('input', { type: 'datetime-local' });
  const limit = h('select', null, [10, 50, 100, 500, 1000].map(n => h('option', { value: n, selected: n === 50 }, n)));
  const serverToo = h('input', { type: 'checkbox', checked: true });
  const out = h('div', null, loading());
  const verifyOut = h('div');
  let rows = [];
  const filters = () => ({ actor: actor.value.trim(), object: object.value.trim(), action: action.value, since: toIso(since.value), until: toIso(until.value) });

  async function run() {
    fill(out, loading());
    try {
      rows = await audit({ ...filters(), limit: Number(limit.value) });
      if (!serverToo.checked) rows = rows.filter(x => !x.maintenance);
      const note = h('div', { class: 'au-note' });
      const exportBtn = h('button', { class: 'sm', title: 'Every entry matching the time, who and action filters, oldest first, one file per partition. The object filter and the server-maintenance setting are not applied.' }, 'Export all (NDJSON)');
      exportBtn.addEventListener('click', async () => {
        exportBtn.disabled = true;
        fill(note);
        try {
          const skipped = await exportAll(filters());
          if (skipped.length) fill(note, h('div', { class: 'notice warn' }, `Skipped partitions you may not read: ${skipped.join(', ')}.`));
        } catch (e) { fill(note, errorBox(e)); toast(e.message, true); }
        exportBtn.disabled = false;
      });
      fill(out, h('div', { class: 'card-head' }, h('span', { class: 'muted' }, `${rows.length} entries, newest first`),
        h('div', { class: 'row' }, h('button', { class: 'sm', onclick: () => download('bamboo-audit.json', 'application/json', JSON.stringify(rows, null, 2)) }, 'Export JSON'),
          h('button', { class: 'sm', onclick: () => download('bamboo-audit.csv', 'text/csv', toCsv(rows)) }, 'Export CSV'),
          all ? exportBtn : null)),
      all ? note : null,
      auditTable(rows, false));
    } catch (e) { fill(out, h('div', { class: 'drawer-body' }, errorBox(e))); }
  }

  async function verify() {
    fill(verifyOut, h('div', { class: 'card' }, loading('Checking the hash chain…')));
    try {
      const v = await auditVerify();
      if (S.auditChainRefresh) S.auditChainRefresh();
      fill(verifyOut, h('div', { class: 'card' }, h('div', { class: 'row' }, h('h2', null, 'Chain check'), h('span', { class: 'spacer' }), h('button', { class: 'ghost sm', 'aria-label': 'Close', onclick: () => fill(verifyOut) }, '✕')), verifyResult(v)));
    } catch (e) { fill(verifyOut, h('div', { class: 'card' }, errorBox(e))); throw e; }
    return S.auditVerify;
  }

  const pick = (f) => {
    if (f.actor !== undefined) actor.value = f.actor;
    if (f.action !== undefined) action.value = f.action;
    run();
    out.scrollIntoView({ behavior: 'smooth', block: 'start' });
  };

  const sub = all ? 'Every write, sign-in and change to people and tokens: who, when and what. Entries cannot be edited or deleted.'
    : 'Your own writes and sign-ins. Entries cannot be edited or deleted.';
  fill(main,
    header('Audit', sub, all ? h('button', { onclick: () => verify().catch(() => {}) }, 'Verify chain') : null),
    verifyOut,
    h('div', { class: 'muted small au-kicker' }, 'Last 7 days'),
    auditDashboard(pick, verify),
    h('div', { class: 'card section' }, h('form', { class: 'form cols', onsubmit: (e) => { e.preventDefault(); run(); } },
      h('label', { class: 'field' }, 'Who', actor), h('label', { class: 'field' }, 'Action', action),
      h('label', { class: 'field' }, 'Object id', object),
      h('label', { class: 'field' }, 'Since', since), h('label', { class: 'field' }, 'Until', until),
      h('label', { class: 'field' }, 'Limit', limit), h('label', { class: 'check' }, serverToo, 'Include server maintenance'),
      h('button', { class: 'primary', type: 'submit' }, 'Filter'))),
    h('div', { class: 'card pad0 section' }, out));
  run();
}

function toCsv(rows) {
  const cols = ['at', 'seq', 'actor', 'action', 'maintenance', 'id', 'subject', 'detail', 'created', 'updated', 'deleted', 'hash'];
  const cell = (v) => {
    let t = Array.isArray(v) ? v.join(' ') : v === null || v === undefined ? '' : String(v);
    // A cell starting like a formula is run by spreadsheets: keep it as text.
    if (/^[=+\-@\t\r]/.test(t)) t = "'" + t;
    return /[",\n\r]/.test(t) ? '"' + t.replace(/"/g, '""') + '"' : t;
  };
  return [cols.join(','), ...rows.map(r => cols.map(c => cell(r[c])).join(','))].join('\n') + '\n';
}

/* ---------- Maintenance ---------- */

const BUILT_IN_INDEXES = new Set(['entity_name', 'episode_source_uri', 'memory_text', 'memory_embedding']);
const IDENT = /^[A-Za-z_][A-Za-z0-9_]{0,63}$/;

async function viewMaintenance(main) {
  const indexes = h('div', null, loading());
  const settings = h('div', null, loading());
  const health = h('div', null, loading());

  async function loadIndexes() {
    try {
      const r = await cypher('SHOW INDEXES', {}, { partitions: [S.partitions[0]] });
      fill(indexes, table([
        { label: 'Name', cell: x => h('code', null, x.name) },
        { label: 'Type', cell: x => badge(x.type) },
        { label: 'Label', cell: x => x.label },
        { label: 'Properties', cell: x => (x.properties || []).join(', ') },
        { label: 'Dims', num: true, cell: x => x.dims || '' },
        { label: '', cell: x => BUILT_IN_INDEXES.has(x.name) ? badge('built in') : h('button', { class: 'sm danger', onclick: () => drop(x.name) }, 'Drop') },
      ], r.objs));
    } catch (e) { fill(indexes, errorBox(e)); }
  }
  async function drop(name) {
    if (!IDENT.test(name)) return toast('Unexpected index name', true);
    const ok = await confirmAction({ title: `Drop index ${name}?`, body: h('p', { class: 'muted' }, 'Queries that filter on it get slower; no data is lost.'), word: name, label: 'Drop index', danger: true });
    if (!ok) return;
    try { await writeAll(`DROP INDEX ${name}`); toast('Index dropped'); loadIndexes(); } catch (e) { fail(e); }
  }
  const iName = h('input', { placeholder: 'fact_topic' });
  const iLabel = h('input', { placeholder: 'Fact', value: 'Fact' });
  const iProp = h('input', { placeholder: 'topic' });
  const createForm = h('form', {
    class: 'form cols section',
    onsubmit: async (e) => {
      e.preventDefault();
      const [n, l, p] = [iName.value.trim(), iLabel.value.trim(), iProp.value.trim()];
      if (![n, l, p].every(x => IDENT.test(x))) return toast('Use letters, digits and _ only', true);
      try { await writeAll(`CREATE INDEX ${n} IF NOT EXISTS FOR (x:${l}) ON (x.${p})`); toast('Index created'); loadIndexes(); } catch (err) { fail(err); }
    },
  }, h('label', { class: 'field' }, 'Name', iName), h('label', { class: 'field' }, 'Label', iLabel), h('label', { class: 'field' }, 'Property', iProp), h('button', { class: 'primary', type: 'submit' }, 'Create index'));

  const cmd = (title, text, note) => h('div', null, h('div', { class: 'small' }, h('b', null, title), note ? h('span', { class: 'muted' }, ' — ' + note) : null), copyLine(text));
  fill(main,
    header('Maintenance', 'Indexes, settings and the commands that keep Bamboo healthy.'),
    h('div', { class: 'grid g2' },
      h('div', { class: 'card' }, h('h2', null, 'Command line'), h('div', { class: 'form' },
        cmd('Check the setup', 'bamboo doctor', 'config, storage, ports, exposure'),
        cmd('Re-embed after changing models', 'bamboo reembed', 'stop the server first'),
        cmd('Connect the AI apps on a computer', 'bamboo connect'),
        cmd('Issue an admin token', 'bamboo token create ops --admin'),
        cmd('Run in the background at login', 'bamboo service install'),
        cmd('Look inside a partition (read-only)', 'bamboo inspect --prefix AU/'))),
      h('div', { class: 'card' }, h('div', { class: 'row' }, h('h2', null, 'Health'), h('span', { class: 'spacer' }), h('a', { href: '/v1/metrics', target: '_blank', rel: 'noopener' }, 'Prometheus metrics →')), health)),
    h('div', { class: 'card pad0 section' }, h('div', { class: 'card-head' }, h('h2', null, 'Indexes'), h('button', { class: 'sm', onclick: loadIndexes }, 'Refresh')), indexes,
      h('div', { class: 'drawer-body' }, h('p', { class: 'muted small' }, 'Property indexes speed up queries that filter on a property. Memory text, embeddings, subjects and sources are indexed already.'), createForm)),
    h('div', { class: 'card section' }, h('div', { class: 'row' }, h('h2', null, 'Effective settings'), h('span', { class: 'spacer' }), h('span', { class: 'muted small' }, 'secrets hidden · change them in the config file, BAMBOO_* variables or flags, then restart')), settings));
  loadIndexes();
  api('/v1/admin/config').then((r) => fill(settings, h('pre', null, JSON.stringify(r.settings, null, 2)))).catch(e => fill(settings, errorBox(e)));
  api('/v1/health').then((r) => fill(health, h('dl', { class: 'kv' },
    h('dt', null, 'Status'), h('dd', null, h('span', { class: 'dot ' + (r.status === 'ok' ? 'ok' : 'bad') }), ' ', r.status),
    h('dt', null, 'Role'), h('dd', null, r.role),
    h('dt', null, 'Partitions'), h('dd', null, chips(r.partitions)),
    h('dt', null, 'Storage'), h('dd', null, h('code', null, S.overview.server.storage)),
    h('dt', null, 'Embeddings'), h('dd', null, S.overview.server.embedding || 'off')))).catch(e => fill(health, errorBox(e)));
}

/* ---------- Query ---------- */

const EXAMPLES = [
  ['Newest memories', 'MATCH (f:Fact) RETURN f.text, f.owner, f.visibility, f.valid_from ORDER BY f.valid_from DESC LIMIT 25', '{}'],
  ['Memories about a subject', 'MATCH (f:Fact)-[:ABOUT]->(e:Entity {name: $name}) RETURN f.text, f.valid_from ORDER BY f.valid_from DESC', '{"name": "checkout-api"}'],
  ['Recall like an agent', 'CALL memory.recall($q) YIELD text, score, via RETURN text, score, via', '{"q": "why did checkout fail?"}'],
  ['Superseded facts and their replacements', 'MATCH (n:Fact)-[:SUPERSEDES]->(o:Fact) RETURN o.text AS old, n.text AS new, o.valid_to AS replaced', '{}'],
  ['Memory per owner', 'MATCH (f:Fact) RETURN f.owner AS owner, count(f) AS memories ORDER BY memories DESC', '{}'],
  ['Company memory', 'MATCH (f:Fact) WHERE f.visibility = $v RETURN f.text, f.owner, f.valid_from', '{"v": "company"}'],
  ['Audit: last writes', 'CALL memory.audit({limit: 20}) YIELD at, actor, action, created RETURN at, actor, action, created', '{}'],
  ['Teams and members', 'CALL org.members() YIELD principal, team RETURN principal, team', '{}'],
  ['Indexes', 'SHOW INDEXES', '{}'],
];

function historyLoad() { try { return JSON.parse(localStorage.getItem('bamboo_admin_queries') || '[]'); } catch (_) { return []; } }
function historySave(q, p) {
  try {
    const list = historyLoad().filter(x => x.q !== q);
    list.unshift({ q, p });
    localStorage.setItem('bamboo_admin_queries', JSON.stringify(list.slice(0, 20)));
  } catch (_) { /* storage off */ }
}

function cellValue(v) {
  if (v === null || v === undefined) return h('span', { class: 'muted' }, 'null');
  if (typeof v === 'object') return h('code', null, JSON.stringify(v));
  return String(v);
}

async function viewQuery(main, params) {
  const q = h('textarea', { class: 'code', rows: 7, spellcheck: 'false', 'aria-label': 'Cypher query', value: params.get('q') || EXAMPLES[0][1] });
  const p = h('textarea', { class: 'code', rows: 3, spellcheck: 'false', 'aria-label': 'Parameters (JSON)', value: params.get('p') || '{}' });
  const temporal = h('select', null, h('option', { value: 'all' }, 'all versions'), h('option', { value: 'current' }, 'current only'));
  const asOf = h('input', { type: 'datetime-local' });
  const part = h('select', null, S.partitions.length > 1 ? h('option', { value: '*' }, 'all partitions (reads)') : null, S.partitions.map(x => h('option', { value: x }, x)));
  const examples = h('select', { 'aria-label': 'Examples' }, h('option', { value: '' }, 'Examples…'), EXAMPLES.map(([t], i) => h('option', { value: i }, t)));
  const recent = h('select', { 'aria-label': 'Recent queries' });
  const out = h('div');
  const view = { json: false, last: null };
  const fillRecent = () => fill(recent, h('option', { value: '' }, 'Recent…'), historyLoad().map((x, i) => h('option', { value: i }, x.q.slice(0, 70))));
  fillRecent();
  examples.addEventListener('change', () => { const e = EXAMPLES[Number(examples.value)]; if (e) { q.value = e[1]; p.value = e[2]; } examples.value = ''; });
  recent.addEventListener('change', () => { const e = historyLoad()[Number(recent.value)]; if (e) { q.value = e.q; p.value = e.p; } recent.value = ''; });

  function render() {
    const r = view.last;
    if (!r) return;
    const st = r.stats || {};
    const changed = Object.entries(st).filter(([, n]) => n).map(([k, n]) => `${k.replace(/_/g, ' ')}: ${n}`);
    fill(out,
      h('div', { class: 'card-head' },
        h('span', { class: 'muted' }, `${(r.rows || []).length} rows · ${r.ms} ms`, changed.length ? ' · ' + changed.join(', ') : '', r.deduplicated ? ' · deduplicated' : ''),
        h('div', { class: 'tabs' }, h('button', { class: view.json ? '' : 'on', onclick: () => { view.json = false; render(); } }, 'Table'), h('button', { class: view.json ? 'on' : '', onclick: () => { view.json = true; render(); } }, 'JSON'))),
      view.json ? h('div', { class: 'drawer-body' }, h('pre', null, JSON.stringify({ columns: r.columns, rows: r.rows, stats: r.stats, partitions: r.partitions }, null, 2)))
        : table((r.columns || []).map((c, i) => ({ label: c, cell: row => cellValue(row[i]) })), r.rows || [], { empty: 'No rows.' }));
  }

  async function run() {
    let params;
    try { params = JSON.parse(p.value || '{}'); } catch (e) { return toast('Parameters must be JSON: ' + e.message, true); }
    fill(out, h('div', { class: 'drawer-body' }, loading('Running…')));
    const t0 = performance.now();
    try {
      const opts = { temporal: temporal.value, partitions: part.value === '*' ? S.partitions : [part.value] };
      if (asOf.value) opts.as_of = toIso(asOf.value);
      const r = await cypher(q.value, params, opts);
      r.ms = Math.round(performance.now() - t0);
      view.last = r;
      historySave(q.value, p.value);
      fillRecent();
      render();
    } catch (e) { fill(out, h('div', { class: 'drawer-body' }, errorBox(e))); }
  }
  q.addEventListener('keydown', (e) => { if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); run(); } });

  fill(main,
    header('Query', 'openCypher with parameters. Runs as you, so visibility and the audit trail apply.'),
    h('div', { class: 'card' }, h('div', { class: 'form' },
      h('div', { class: 'row' }, examples, recent),
      h('label', { class: 'field' }, 'Query (Ctrl or ⌘ + Enter to run)', q),
      h('label', { class: 'field' }, 'Parameters (JSON)', p),
      h('div', { class: 'row' },
        h('label', { class: 'field' }, 'Versions', temporal),
        h('label', { class: 'field' }, 'As of', asOf),
        h('label', { class: 'field' }, 'Partition', part),
        h('span', { class: 'spacer' }),
        h('button', { class: 'primary', onclick: run }, 'Run')))),
    h('div', { class: 'card pad0 section' }, out));
  if (params.get('q')) run();
}

/* ---------- Graph ---------- */

const KINDS = ['Fact', 'Entity', 'Episode', 'Other'];
const KIND_NAMES = { Fact: 'Memories', Entity: 'Subjects', Episode: 'Sources', Other: 'Other' };
const KIND_ONE = { Fact: 'Memory', Entity: 'Subject', Episode: 'Source', Other: 'Node' };
const GRAPH_LIMITS = [10, 25, 50, 100, 200];
const GRAPH_DEFAULT = 50;
const FACT_FIELDS = 'id(f) AS id, f.text AS text, f.valid_from AS valid_from, f.valid_to AS valid_to, f.visibility AS visibility, f.owner AS owner';
const LINK_FIELDS = 'type(r) AS t, labels(o) AS labels, o.name AS name, o.source_uri AS uri, o.text AS text, o.valid_from AS valid_from, o.valid_to AS valid_to, r.similarity AS similarity, r.reason AS reason';

function kindOf(labels) {
  const l = labels || [];
  for (const k of ['Fact', 'Entity', 'Episode']) if (l.includes(k)) return k;
  return 'Other';
}
function clip(t, n) { const x = String(t === null || t === undefined ? '' : t); return x.length > n ? x.slice(0, n - 1) + '…' : x; }
function relName(t) { return String(t || '').toLowerCase().replace(/_/g, ' '); }

async function viewGraph(main, params) {
  const startLimit = GRAPH_LIMITS.includes(Number(params.get('limit'))) ? Number(params.get('limit')) : GRAPH_DEFAULT;
  const g = { nodes: new Map(), edges: new Map(), sel: null, k: 1, tx: 0, ty: 0, alpha: 0, raf: 0, fitted: false, hidden: new Set(), token: 0 };

  /* controls */
  const limit = h('select', { 'aria-label': 'How many memories to load' }, GRAPH_LIMITS.map(n => h('option', { value: n, selected: n === startLimit }, `${n} memories`)));
  const subject = h('input', { type: 'search', placeholder: 'Focus on a subject…', value: params.get('subject') || '', list: 'graph-subjects', 'aria-label': 'Focus on a subject' });
  const subjectList = h('datalist', { id: 'graph-subjects' });
  const history = h('input', { type: 'checkbox', checked: params.get('history') === '1' });
  const showLabels = h('input', { type: 'checkbox', checked: true });

  /* canvas */
  const svg = s('svg', { class: 'graph', role: 'img', 'aria-label': 'Knowledge graph of memories, subjects and sources' });
  const view = s('g', {});
  const edgeLayer = s('g', {});
  const labelLayer = s('g', {});
  const nodeLayer = s('g', {});
  view.append(edgeLayer, labelLayer, nodeLayer);
  svg.append(view);
  const status = h('div', { class: 'graph-status' });
  const legend = h('div', { class: 'legend' });
  const stats = h('div', { class: 'mini-stats' });
  const detail = h('div');

  const temporal = () => (history.checked ? 'all' : 'current');

  /* ----- data ----- */

  function addNode(id, kind, data) {
    let n = g.nodes.get(id);
    if (!n) {
      n = { id, kind, x: NaN, y: NaN, vx: 0, vy: 0, deg: 0 };
      g.nodes.set(id, n);
    }
    Object.assign(n, Object.fromEntries(Object.entries(data).filter(([, v]) => v !== null && v !== undefined)));
    if (kind === 'Fact' && data.valid_to !== undefined) n.valid_to = data.valid_to;
    n.label = n.kind === 'Fact' ? clip(n.text, 34) : n.kind === 'Entity' ? clip(n.name, 26) : n.kind === 'Episode' ? clip(n.uri, 30) : clip(n.name || n.text || n.labels && n.labels[0] || 'node', 26);
    return n;
  }
  function addEdge(a, t, b, extra) {
    const key = `${a}|${t}|${b}`;
    if (g.edges.has(key) || !g.nodes.has(a) || !g.nodes.has(b)) return;
    g.edges.set(key, Object.assign({ key, a, t, b }, extra));
  }
  function addFacts(rows) {
    for (const f of rows) addNode(f.id, 'Fact', { text: f.text, valid_from: f.valid_from, valid_to: f.valid_to, visibility: f.visibility, owner: f.owner });
  }
  /** Links of the given memories, both directions. Another memory joins only when it is linked to one already shown. */
  async function addLinks(ids) {
    if (!ids.length) return;
    const t = temporal();
    const [out, inc] = await Promise.all([
      cypher(`MATCH (f:Fact)-[r]->(o) WHERE id(f) IN $ids RETURN id(f) AS a, id(o) AS b, id(o) AS other, ${LINK_FIELDS}`, { ids }, { temporal: t }),
      cypher(`MATCH (o)-[r]->(f:Fact) WHERE id(f) IN $ids RETURN id(o) AS a, id(f) AS b, id(o) AS other, ${LINK_FIELDS}`, { ids }, { temporal: t }),
    ]);
    for (const x of [...out.objs, ...inc.objs]) {
      addNode(x.other, kindOf(x.labels), { name: x.name, uri: x.uri, text: x.text, valid_from: x.valid_from, valid_to: x.valid_to, labels: x.labels });
      addEdge(x.a, x.t, x.b, { similarity: x.similarity, reason: x.reason });
    }
  }
  function newestFirst(rows, n) {
    const seen = new Set();
    return rows.filter(r => !seen.has(r.id) && seen.add(r.id))
      .sort((a, b) => String(b.valid_from).localeCompare(String(a.valid_from))).slice(0, n);
  }

  async function load() {
    const token = ++g.token;
    const n = Number(limit.value), subj = subject.value.trim();
    const q = new URLSearchParams();
    if (subj) q.set('subject', subj);
    if (n !== GRAPH_DEFAULT) q.set('limit', n);
    if (history.checked) q.set('history', '1');
    window.history.replaceState(null, '', '#/graph' + (q.toString() ? '?' + q : ''));
    clear();
    fill(status, loading(subj ? `Loading memories about “${subj}”…` : `Loading the ${n} newest memories…`));
    try {
      const r = subj
        ? await cypher(`MATCH (e:Entity) WHERE toLower(e.name) CONTAINS toLower($subject) MATCH (f:Fact)-[:ABOUT]->(e) WITH DISTINCT f RETURN ${FACT_FIELDS} ORDER BY valid_from DESC LIMIT $limit`, { subject: subj, limit: n }, { temporal: temporal() })
        : await cypher(`MATCH (f:Fact) RETURN ${FACT_FIELDS} ORDER BY valid_from DESC LIMIT $limit`, { limit: n }, { temporal: temporal() });
      if (token !== g.token) return;
      const facts = newestFirst(r.objs, n);
      if (!facts.length) {
        fill(status, h('div', { class: 'empty' }, subj ? `No memories about a subject matching “${subj}”.` : 'No memories yet. Saved memories, their subjects and sources show up here as a graph.'));
        drawStats();
        return;
      }
      addFacts(facts);
      await addLinks(facts.map(f => f.id));
      if (token !== g.token) return;
      fill(status);
      build();
      heat(1);
    } catch (e) { if (token === g.token) fill(status, errorBox(e)); }
  }

  async function expand(n) {
    const lim = Number(limit.value);
    const before = g.nodes.size;
    try {
      if (n.kind === 'Fact') {
        await addLinks([n.id]);
      } else {
        const r = await cypher(`MATCH (f:Fact)-[r]->(o) WHERE id(o) = $id RETURN ${FACT_FIELDS} ORDER BY valid_from DESC LIMIT $limit`, { id: n.id, limit: lim }, { temporal: temporal() });
        const facts = newestFirst(r.objs, lim);
        addFacts(facts);
        await addLinks(facts.map(f => f.id));
      }
      const added = g.nodes.size - before;
      toast(added ? `Added ${added} node${added === 1 ? '' : 's'}` : 'Everything linked to it is already shown');
      build();
      heat(0.6);
      select(n);
    } catch (e) { fail(e); }
  }

  /* ----- drawing ----- */

  function clear() {
    g.nodes.clear(); g.edges.clear(); g.sel = null; g.fitted = false;
    edgeLayer.replaceChildren(); labelLayer.replaceChildren(); nodeLayer.replaceChildren();
    cancelAnimationFrame(g.raf); g.raf = 0;
    g.k = 1; g.tx = 0; g.ty = 0; applyView();
    drawDetail();
  }

  function radius(n) {
    if (n.kind === 'Fact') return 6;
    return Math.min(18, 7 + Math.sqrt(n.deg) * 2);
  }

  function build() {
    for (const n of g.nodes.values()) n.deg = 0;
    for (const e of g.edges.values()) { g.nodes.get(e.a).deg++; g.nodes.get(e.b).deg++; }
    const w = svg.clientWidth || 800, ht = svg.clientHeight || 600;
    let i = 0;
    for (const n of g.nodes.values()) {
      if (Number.isNaN(n.x)) {
        // start next to something it links to, else on a spiral around the centre
        const e = [...g.edges.values()].find(x => (x.a === n.id || x.b === n.id));
        const o = e && g.nodes.get(e.a === n.id ? e.b : e.a);
        if (o && !Number.isNaN(o.x)) { n.x = o.x + (Math.random() - 0.5) * 40; n.y = o.y + (Math.random() - 0.5) * 40; }
        else { const a = i * 2.4, rr = 12 * Math.sqrt(i + 1); n.x = (w / 2 - g.tx) / g.k + rr * Math.cos(a); n.y = (ht / 2 - g.ty) / g.k + rr * Math.sin(a); }
        i++;
      }
      if (!n.el) {
        n.circleEl = s('circle', { r: radius(n) });
        n.textEl = s('text', { x: radius(n) + 4, y: 4 }, n.label);
        n.el = s('g', { class: `node ${n.kind}`, 'data-id': n.id, tabindex: '0', role: 'button', 'aria-label': `${KIND_ONE[n.kind]}: ${n.label}` }, s('title', {}, n.kind === 'Fact' ? n.text : n.label), n.circleEl, n.textEl);
        nodeLayer.append(n.el);
      }
      n.circleEl.setAttribute('r', radius(n));
      n.textEl.setAttribute('x', radius(n) + 4);
      n.el.classList.toggle('old', n.kind === 'Fact' && !!n.valid_to);
    }
    for (const e of g.edges.values()) {
      if (e.el) continue;
      const ka = g.nodes.get(e.a).kind, kb = g.nodes.get(e.b).kind;
      e.el = s('line', { class: `edge ${e.t} from-${ka} to-${kb}` });
      e.label = s('text', { class: `edge-label from-${ka} to-${kb}`, 'text-anchor': 'middle' }, relName(e.t));
      edgeLayer.append(e.el);
      labelLayer.append(e.label);
    }
    drawStats();
    draw();
  }

  function draw() {
    const kf = (1 / Math.sqrt(g.k)).toFixed(3); // nodes and labels shrink slower than the zoom, so they stay readable
    const fs = (10 * kf).toFixed(2);
    for (const e of g.edges.values()) {
      e.label.setAttribute('font-size', fs);
      const a = g.nodes.get(e.a), b = g.nodes.get(e.b);
      e.el.setAttribute('x1', a.x.toFixed(1)); e.el.setAttribute('y1', a.y.toFixed(1));
      e.el.setAttribute('x2', b.x.toFixed(1)); e.el.setAttribute('y2', b.y.toFixed(1));
      e.label.setAttribute('x', ((a.x + b.x) / 2).toFixed(1)); e.label.setAttribute('y', ((a.y + b.y) / 2 - 3).toFixed(1));
    }
    for (const n of g.nodes.values()) n.el.setAttribute('transform', `translate(${n.x.toFixed(1)},${n.y.toFixed(1)}) scale(${kf})`);
  }

  function applyView() {
    view.setAttribute('transform', `translate(${g.tx.toFixed(1)},${g.ty.toFixed(1)}) scale(${g.k.toFixed(3)})`);
    if (g.nodes.size && !g.raf) draw();
  }

  /* ----- force layout (repulsion, springs, gentle pull to the centre) ----- */

  function tick() {
    const ns = [...g.nodes.values()], a = g.alpha;
    for (let i = 0; i < ns.length; i++) {
      const p = ns[i];
      for (let j = i + 1; j < ns.length; j++) {
        const q = ns[j];
        let dx = q.x - p.x, dy = q.y - p.y, d2 = dx * dx + dy * dy;
        if (d2 > 160000) continue;
        if (d2 < 1) { dx = Math.random() - 0.5; dy = Math.random() - 0.5; d2 = 1; }
        const f = 420 * a / d2;
        p.vx -= dx * f; p.vy -= dy * f; q.vx += dx * f; q.vy += dy * f;
      }
    }
    for (const e of g.edges.values()) {
      const p = g.nodes.get(e.a), q = g.nodes.get(e.b);
      const dx = q.x - p.x, dy = q.y - p.y, d = Math.sqrt(dx * dx + dy * dy) || 1;
      const len = e.t === 'ABOUT' ? 55 : e.t === 'FROM' ? 45 : 75;
      const k = (d - len) / d * a * 0.3 / Math.max(1, Math.min(p.deg, q.deg) / 2);
      p.vx += dx * k; p.vy += dy * k; q.vx -= dx * k; q.vy -= dy * k;
    }
    for (const n of ns) {
      if (n.fx !== undefined) { n.x = n.fx; n.y = n.fy; n.vx = n.vy = 0; continue; }
      n.vx -= n.x * 0.02 * a; n.vy -= n.y * 0.02 * a;
      n.vx *= 0.6; n.vy *= 0.6;
      n.x += Math.max(-40, Math.min(40, n.vx)); n.y += Math.max(-40, Math.min(40, n.vy));
    }
    g.alpha += (0 - g.alpha) * 0.03;
  }

  function heat(a) {
    g.alpha = Math.max(g.alpha, a);
    if (!g.raf) g.raf = requestAnimationFrame(frame);
  }
  function frame() {
    g.raf = 0;
    const steps = g.nodes.size > 250 ? 1 : 3;
    for (let i = 0; i < steps; i++) tick();
    draw();
    if (!g.fitted && g.alpha < 0.12) { g.fitted = true; fit(); }
    if (g.alpha > 0.004) g.raf = requestAnimationFrame(frame);
  }

  function fit() {
    const ns = [...g.nodes.values()].filter(n => !g.hidden.has(n.kind));
    if (!ns.length) return;
    const w = svg.clientWidth || 800, ht = svg.clientHeight || 600;
    let x0 = Infinity, y0 = Infinity, x1 = -Infinity, y1 = -Infinity;
    for (const n of ns) { x0 = Math.min(x0, n.x); y0 = Math.min(y0, n.y); x1 = Math.max(x1, n.x + 60); y1 = Math.max(y1, n.y); }
    const k = Math.max(0.15, Math.min(1.6, (w - 80) / Math.max(1, x1 - x0), (ht - 150) / Math.max(1, y1 - y0)));
    g.k = k;
    g.tx = w / 2 - (x0 + x1) / 2 * k;
    g.ty = ht / 2 - (y0 + y1) / 2 * k + 10;
    applyView();
  }
  function zoomBy(f) {
    const w = svg.clientWidth / 2, ht = svg.clientHeight / 2;
    const k = Math.max(0.15, Math.min(4, g.k * f));
    g.tx = w - (w - g.tx) * k / g.k; g.ty = ht - (ht - g.ty) * k / g.k; g.k = k;
    applyView();
  }

  /* ----- focus and selection ----- */

  function neighbours(n) {
    const out = [];
    for (const e of g.edges.values()) {
      if (e.a === n.id) out.push({ e, node: g.nodes.get(e.b), dir: 'out' });
      else if (e.b === n.id) out.push({ e, node: g.nodes.get(e.a), dir: 'in' });
    }
    return out;
  }
  function focus(n) {
    svg.classList.toggle('focus', !!n);
    const near = new Set(n ? [n.id, ...neighbours(n).map(x => x.node.id)] : []);
    for (const m of g.nodes.values()) m.el.classList.toggle('near', near.has(m.id));
    for (const e of g.edges.values()) {
      const on = !!n && (e.a === n.id || e.b === n.id);
      e.el.classList.toggle('near', on); e.label.classList.toggle('near', on);
    }
  }
  function select(n) {
    if (g.sel && g.sel.el) g.sel.el.classList.remove('selected');
    g.sel = n || null;
    if (n) n.el.classList.add('selected');
    focus(g.sel);
    drawDetail();
  }

  function drawStats() {
    const c = { Fact: 0, Entity: 0, Episode: 0, Other: 0 };
    for (const n of g.nodes.values()) c[n.kind]++;
    const tile = (label, v) => h('div', { class: 'tile' }, h('div', { class: 'label' }, label), h('div', { class: 'value' }, num(v)));
    fill(stats, tile('Memories', c.Fact), tile('Subjects', c.Entity), tile('Sources', c.Episode), tile('Links', g.edges.size));
    fill(legend, KINDS.filter(k => k !== 'Other' || c.Other).map(k => h('button', {
      type: 'button', class: g.hidden.has(k) ? 'off' : null, 'aria-pressed': String(!g.hidden.has(k)),
      title: g.hidden.has(k) ? `Show ${KIND_NAMES[k].toLowerCase()}` : `Hide ${KIND_NAMES[k].toLowerCase()}`,
      onclick: () => { if (g.hidden.has(k)) g.hidden.delete(k); else g.hidden.add(k); svg.classList.toggle('no-' + k, g.hidden.has(k)); drawStats(); },
    }, h('i', { class: k }), `${KIND_NAMES[k]} ${num(c[k])}`)));
  }

  function drawDetail() {
    const n = g.sel;
    if (!n) {
      fill(detail, h('h2', null, 'Selection'),
        h('p', { class: 'muted' }, 'Click a node to see what it is linked to. Hover to highlight its neighbours.'),
        h('ul', { class: 'neigh muted small' },
          h('li', null, 'Drag the background to move around; scroll or use + and − to zoom.'),
          h('li', null, 'Drag a node to pull its neighbours along.'),
          h('li', null, 'Double-click a subject or source to load more memories about it.'),
          h('li', null, 'Grey memories have been replaced by a newer version; dashed lines show what replaced them.')));
      return;
    }
    const nb = neighbours(n);
    const list = h('ul', { class: 'neigh' }, nb.length ? nb.slice(0, 60).map(({ e, node, dir }) => h('li', null,
      h('span', { class: 'rel' }, dir === 'out' ? `→ ${relName(e.t)}` : `← ${relName(e.t)}`),
      h('button', { class: 'link', onclick: () => { select(node); } }, node.kind === 'Fact' ? clip(node.text, 90) : node.label))) : h('li', { class: 'muted' }, 'No links shown. Try “Load linked”.'));
    const title = n.kind === 'Fact' ? h('p', { class: 'fact-text' }, n.text) : h('p', { class: 'fact-text' }, n.kind === 'Episode' ? n.uri : n.name || n.text || n.label);
    const kindBadge = badge(KIND_ONE[n.kind], n.kind === 'Fact' ? 'info' : n.kind === 'Entity' ? 'green' : n.kind === 'Episode' ? 'warn' : 'violet');
    fill(detail,
      h('div', { class: 'row' }, kindBadge, n.kind === 'Fact' ? statusOf(n) : null, n.kind === 'Fact' && n.visibility ? visBadge(n.visibility) : null),
      h('div', { class: 'section' }, title),
      n.kind === 'Fact' ? h('dl', { class: 'kv' },
        h('dt', null, 'Saved'), h('dd', null, timeCell(n.valid_from)),
        h('dt', null, 'Owner'), h('dd', null, n.owner || '–')) : null,
      h('h3', null, `Linked to (${nb.length})`),
      list,
      h('div', { class: 'row section' },
        n.kind === 'Fact' ? h('button', { class: 'primary sm', onclick: () => openFact(n.id, load) }, 'Open memory') : null,
        h('button', { class: 'sm', onclick: () => expand(n) }, n.kind === 'Fact' ? 'Load linked' : 'Load more memories'),
        n.kind === 'Entity' ? h('button', { class: 'sm', onclick: () => { subject.value = n.name; load(); } }, 'Focus graph here') : null,
        n.kind === 'Entity' ? h('a', { class: 'small', href: '#/memories?subject=' + encodeURIComponent(n.name) }, 'Browse in Memories') : null));
  }

  /* ----- pointer: pan, zoom, drag, click ----- */

  let drag = null;
  svg.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    const el = e.target.closest && e.target.closest('.node');
    const n = el ? g.nodes.get(el.dataset.id) : null;
    drag = { n, x: e.clientX, y: e.clientY, tx: g.tx, ty: g.ty, moved: false };
    svg.setPointerCapture(e.pointerId);
    svg.classList.add('dragging');
  });
  svg.addEventListener('pointermove', (e) => {
    if (!drag) {
      const el = e.target.closest && e.target.closest('.node');
      if (!g.sel) focus(el ? g.nodes.get(el.dataset.id) : null);
      return;
    }
    const dx = e.clientX - drag.x, dy = e.clientY - drag.y;
    if (Math.abs(dx) + Math.abs(dy) > 3) drag.moved = true;
    if (!drag.moved) return;
    if (drag.n) {
      const r = svg.getBoundingClientRect();
      drag.n.fx = (e.clientX - r.left - g.tx) / g.k;
      drag.n.fy = (e.clientY - r.top - g.ty) / g.k;
      heat(0.3);
    } else {
      g.tx = drag.tx + dx; g.ty = drag.ty + dy; applyView();
    }
  });
  const endDrag = () => {
    if (!drag) return;
    if (!drag.moved) select(drag.n);
    if (drag.n) { delete drag.n.fx; delete drag.n.fy; }
    drag = null;
    svg.classList.remove('dragging');
  };
  svg.addEventListener('pointerup', endDrag);
  svg.addEventListener('pointercancel', endDrag);
  svg.addEventListener('pointerleave', () => { if (!drag && !g.sel) focus(null); });
  svg.addEventListener('dblclick', (e) => {
    const el = e.target.closest && e.target.closest('.node');
    if (el) expand(g.nodes.get(el.dataset.id));
  });
  svg.addEventListener('wheel', (e) => {
    e.preventDefault();
    const r = svg.getBoundingClientRect(), mx = e.clientX - r.left, my = e.clientY - r.top;
    const k = Math.max(0.15, Math.min(4, g.k * Math.exp(-e.deltaY * 0.0015)));
    g.tx = mx - (mx - g.tx) * k / g.k; g.ty = my - (my - g.ty) * k / g.k; g.k = k;
    applyView();
  }, { passive: false });
  svg.addEventListener('keydown', (e) => {
    const el = e.target.closest && e.target.closest('.node');
    if (el && e.key === 'Enter') select(g.nodes.get(el.dataset.id));
    if (e.key === 'Escape') select(null);
  });

  /* ----- page ----- */

  for (const el of [limit, history]) el.addEventListener('change', load);
  showLabels.addEventListener('change', () => svg.classList.toggle('hide-labels', !showLabels.checked));
  subject.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); load(); } });
  subject.addEventListener('search', () => { if (!subject.value) load(); });

  const tools = h('div', { class: 'graph-tools' },
    subject, subjectList, limit,
    h('label', { class: 'check tile' }, history, 'Include replaced'),
    h('span', { class: 'spacer' }),
    h('button', { type: 'button', title: 'Reload', 'aria-label': 'Reload', onclick: load }, icon('reload')));
  const zoom = h('div', { class: 'graph-zoom' },
    h('button', { type: 'button', title: 'Zoom in', 'aria-label': 'Zoom in', onclick: () => zoomBy(1.25) }, icon('plus')),
    h('button', { type: 'button', title: 'Zoom out', 'aria-label': 'Zoom out', onclick: () => zoomBy(0.8) }, icon('minus')),
    h('button', { type: 'button', title: 'Fit to screen', 'aria-label': 'Fit to screen', onclick: fit }, icon('fit')));

  fill(main,
    header('Knowledge graph', 'How memories, their subjects and their sources connect. Loads the newest memories first.'),
    h('div', { class: 'graph-wrap' },
      h('div', { class: 'card graph-card' }, svg, tools, legend, zoom, status),
      h('div', { class: 'graph-side' },
        h('div', { class: 'card' }, h('h2', null, 'In view'), stats, h('label', { class: 'check section' }, showLabels, 'Show memory text on the graph')),
        h('div', { class: 'card' }, detail))));
  S.cleanup = () => { g.token++; cancelAnimationFrame(g.raf); };

  cypher('MATCH (e:Entity) RETURN e.name AS name ORDER BY name LIMIT 500', {}, { temporal: 'current' })
    .then(r => fill(subjectList, uniq(r.objs, x => x.name).map(x => h('option', { value: x.name })))).catch(() => { /* suggestions only */ });
  await load();
}

/* ---------- Who knows what ---------- */

const KNOWS_LIMITS = [50, 100, 250, 1000];

/** Merge org.whoKnows rows from several partitions: counts add up, the latest time wins. */
function mergeKnows(rows) {
  const m = new Map();
  for (const r of rows) {
    const key = [r.subject, r.kind, r.holder].join('\u0000');
    const x = m.get(key);
    if (!x) m.set(key, Object.assign({}, r));
    else { x.facts += r.facts || 0; if (String(r.latest) > String(x.latest)) x.latest = r.latest; }
  }
  return [...m.values()];
}

function knowsLink(subject, r) {
  const q = new URLSearchParams({ subject });
  q.set(r.kind === 'team' ? 'team' : 'owner', r.holder);
  return '#/memories?' + q;
}

async function viewKnows(main, params) {
  const subject = h('input', { type: 'search', placeholder: 'e.g. vault', value: params.get('subject') || '', 'aria-label': 'Subject' });
  const team = h('input', { placeholder: 'e.g. ops', value: params.get('team') || '', 'aria-label': 'Team' });
  const person = h('input', { placeholder: 'principal', value: params.get('person') || '', 'aria-label': 'Person' });
  const limit = h('select', { 'aria-label': 'Rows' }, KNOWS_LIMITS.map(n => h('option', { value: n, selected: String(n) === (params.get('limit') || '250') }, n)));
  const results = h('div', { class: 'card pad0 section' }, loading());
  const summary = h('div', { class: 'muted small' });

  async function run() {
    const o = { limit: Number(limit.value) };
    if (subject.value.trim()) o.match = subject.value.trim();
    if (team.value.trim()) o.team = team.value.trim();
    if (person.value.trim()) o.person = person.value.trim();
    const q = new URLSearchParams();
    if (o.match) q.set('subject', o.match);
    for (const k of ['team', 'person']) if (o[k]) q.set(k, o[k]);
    if (o.limit !== 250) q.set('limit', o.limit);
    window.history.replaceState(null, '', '#/knows' + (q.toString() ? '?' + q : ''));
    fill(results, loading());
    try {
      const r = await cypher('CALL org.whoKnows($o) YIELD subject, holder, kind, facts, latest, truncated RETURN subject, holder, kind, facts, latest, truncated', { o });
      fill(results, knowsGrid(mergeKnows(r.objs)));
      const n = new Set(r.objs.map(x => x.subject)).size;
      const who = new Set(r.objs.map(x => x.kind + ':' + x.holder)).size;
      fill(summary, r.objs.length ? `${num(n)} subjects · ${num(who)} people and teams` : '',
        r.objs.some(x => x.truncated) ? h('span', { class: 'badge warn', title: 'Bamboo stopped reading at its limits; counts may be low. Filter by subject to see one in full.' }, 'partial') : null);
    } catch (e) { fill(results, errorBox(e)); }
  }

  const form = h('form', { class: 'form cols', onsubmit: (e) => { e.preventDefault(); run(); } },
    h('label', { class: 'field' }, 'Subject', subject),
    h('label', { class: 'field' }, 'Shared with team', team),
    h('label', { class: 'field' }, 'Person', person),
    h('label', { class: 'field' }, 'Rows', limit),
    h('button', { class: 'primary', type: 'submit' }, 'Show'));
  limit.addEventListener('change', run);
  fill(main,
    header('Who knows what', 'Which people and teams hold memories about which subjects. Counts cover only memories you can see.'),
    h('div', { class: 'card' }, form, summary),
    results);
  run();
}

/** Subjects down the side, people and teams across; each cell opens those memories. */
function knowsGrid(rows) {
  if (!rows.length) return h('div', { class: 'empty' }, 'No subjects yet. Memories saved with “about” show up here.');
  const subjects = new Map();
  const holders = new Map();
  for (const r of rows) {
    subjects.set(r.subject, (subjects.get(r.subject) || 0) + (r.kind === 'person' ? r.facts : 0));
    const key = r.kind + ':' + r.holder;
    if (!holders.has(key)) holders.set(key, { kind: r.kind, holder: r.holder, total: 0 });
    holders.get(key).total += r.facts;
  }
  const cols = [...holders.values()].sort((a, b) => (a.kind === b.kind ? 0 : a.kind === 'person' ? -1 : 1) || b.total - a.total || a.holder.localeCompare(b.holder));
  const subs = [...subjects.entries()].sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([s]) => s);
  const cell = new Map(rows.map(r => [r.subject + '\u0000' + r.kind + ':' + r.holder, r]));
  const max = Math.max(1, ...rows.map(r => r.facts));
  return h('div', { class: 'table-wrap' }, h('table', { class: 'knows' },
    h('thead', null, h('tr', null, h('th', { class: 'sticky' }, 'Subject'),
      cols.map(c => h('th', { class: 'num', title: c.kind === 'team' ? 'Team ' + c.holder : c.holder },
        c.kind === 'team' ? badge(c.holder, 'violet') : c.holder)))),
    h('tbody', null, subs.map(sub => h('tr', null,
      h('th', { class: 'sticky', scope: 'row' }, h('a', { href: '#/memories?subject=' + encodeURIComponent(sub) }, sub)),
      cols.map(c => {
        const r = cell.get(sub + '\u0000' + c.kind + ':' + c.holder);
        if (!r) return h('td', { class: 'num muted' }, '·');
        const level = Math.min(4, Math.ceil((r.facts / max) * 4));
        return h('td', { class: 'num' }, h('a', {
          class: 'heat l' + level,
          href: knowsLink(sub, r),
          title: `${r.facts} ${r.facts === 1 ? 'memory' : 'memories'} · latest ${when(r.latest)}`,
          'aria-label': `${c.holder}: ${r.facts} about ${sub}`,
        }, num(r.facts)));
      }))))));
}

/* ---------- start ---------- */

const VIEWS = {
  overview: viewOverview,
  memories: viewMemories,
  graph: viewGraph,
  knows: viewKnows,
  review: viewReview,
  access: viewAccess,
  people: viewPeople,
  audit: viewAudit,
  maintenance: viewMaintenance,
  query: viewQuery,
};

boot();
