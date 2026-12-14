'use strict';
// No innerHTML anywhere: every value reaches the page through textContent or setAttribute.
const $ = id => document.getElementById(id);
const csrf = document.querySelector('meta[name=csrf]').content;
let S = null, PV = null, tab = null, cur = { key: '', update: null };
const ui = {};

function h(tag, props, ...kids) {
  const e = document.createElement(tag);
  for (const k in props || {}) {
    const v = props[k];
    if (k === 'class') e.className = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'value') e.value = v;
    else if (k === 'checked') e.checked = v;
    else e.setAttribute(k, v);
  }
  kids.flat(9).forEach(c => { if (c != null && c !== false) e.append(c.nodeType ? c : String(c)); });
  return e;
}
const btn = (label, fn, cls) => h('button', { type: 'button', class: cls || '', onclick: fn }, label);
const fpFmt = fp => (fp || '').match(/.{1,8}/g)?.join(' ') || '';
function table(head, rows) {
  const t = h('table'); t.append(h('tr', {}, head.map(x => h('th', {}, x))));
  rows.forEach(r => t.append(h('tr', {}, r.map((c, i) => h('td', { 'data-label': head[i] || '' }, c)))));
  return t;
}
// Label / value rows that stack on a phone instead of scrolling sideways.
function kv(rows) {
  return h('div', { class: 'kv' }, rows.map(([k, v]) => h('div', { class: 'kvrow' }, h('div', { class: 'k' }, k), h('div', { class: 'v' }, v))));
}
function field(label, input, hint) {
  return h('div', {}, h('label', {}, label), input, hint ? h('div', { class: 'hint' }, hint) : null);
}
const checkbox = (label, checked) => {
  const c = h('input', { type: 'checkbox', checked: !!checked });
  return { box: c, el: h('label', {}, c, label) };
};
function profileLines(p) {
  const l = [];
  if (p.chip) l.push(`processor: ${p.chip}`);
  if (p.cpu_cores != null) l.push(`${p.cpu_cores} processor cores`);
  if (p.ram_gb != null) l.push(`${p.ram_gb} GB of memory${p.free_gb != null ? ', about ' + p.free_gb + ' GB free now' : ''}`);
  if (p.gpu) l.push(`graphics: ${p.gpu}${p.vram_gb != null ? ', ' + p.vram_gb + ' GB' : ''}${p.unified_memory ? ' (shares the main memory)' : ''}`);
  if (p.on_ac != null) l.push(p.on_ac ? 'on mains power' : `on battery${p.battery_pct != null ? ' (' + p.battery_pct + '%)' : ''}`);
  if (p.free_disk_gb != null) l.push(`about ${p.free_disk_gb} GB of free disk space for models`);
  return l.length ? l : ['nothing could be read'];
}
// A switch on My machine: changing it is saved at once and takes effect on the next report to the pool.
function toggle(label, on, body) {
  const c = checkbox(label, on);
  c.box.addEventListener('change', () => go(() => call('sharing', body(c.box.checked))));
  return c.el;
}
const SHARE_SWITCHES = [['cores', 'processor cores'], ['chip', 'processor name'], ['memory', 'memory'], ['free_memory', 'free memory right now'],
  ['gpu', 'graphics'], ['power', 'mains or battery'], ['disk', 'free disk space']];
function bar(n, d) {
  const i = h('i'); i.style.width = (d ? Math.min(100, 100 * n / d) : 0) + '%';
  return h('span', { class: 'bar' }, i);
}

// ---- live activity: counts and times only, never any text ----
const seenIds = {};
const clock = ts => new Date(ts * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
function feed(name, rows, line) {
  const box = h('div', { class: 'feed' });
  const last = seenIds[name];
  rows.slice(0, 50).forEach(r => box.append(h('div', { class: 'frow' + (last !== undefined && r.id > last ? ' flash' : '') }, line(r))));
  if (!rows.length) box.append(h('div', { class: 'dim' }, 'Nothing yet. Ask a question on the Ask tab and the answer shows up here.'));
  seenIds[name] = rows.length ? Math.max(...rows.map(r => r.id)) : (last || 0);
  return box;
}
const secs = ms => (ms / 1000).toFixed(1) + ' s';
function bump(el, text) {
  if (el.textContent !== text) { const had = el.textContent !== ''; el.textContent = text; if (had) { el.classList.remove('flash'); void el.offsetWidth; el.classList.add('flash'); } }
}

function showError(msg) {
  const e = $('err'); e.textContent = '';
  if (msg) e.append(h('div', { class: 'err' }, msg));
}
async function get(path) {
  const r = await fetch(path);
  const j = await r.json();
  if (!r.ok) throw new Error(j.error || 'request failed');
  return j;
}
async function call(act, body) {
  const r = await fetch('/api/do/' + act, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrf },
    body: JSON.stringify(body || {}),
  });
  const j = await r.json();
  if (!r.ok) throw new Error(j.error || 'request failed');
  return j;
}
// run an action, show its error, refresh
async function go(fn) {
  showError('');
  try { await fn(); } catch (e) { showError(e.message); }
  await poll();
}
async function copy(text, node) {
  try { await navigator.clipboard.writeText(text); node.textContent = 'copied'; }
  catch (e) {
    const r = document.createRange(); r.selectNodeContents(node.parentNode.querySelector('.code'));
    const s = getSelection(); s.removeAllRanges(); s.addRange(r); node.textContent = 'selected: press Ctrl+C';
  }
}
function qrSvg(q) {
  const NS = 'http://www.w3.org/2000/svg';
  const s = document.createElementNS(NS, 'svg');
  s.setAttribute('class', 'qr'); s.setAttribute('viewBox', `-3 -3 ${q.size + 6} ${q.size + 6}`);
  s.setAttribute('role', 'img'); s.setAttribute('aria-label', 'QR code of the invite');
  const bg = document.createElementNS(NS, 'rect');
  for (const [k, v] of [['x', -3], ['y', -3], ['width', q.size + 6], ['height', q.size + 6], ['fill', '#fff']]) bg.setAttribute(k, v);
  const p = document.createElementNS(NS, 'path');
  p.setAttribute('d', q.path); p.setAttribute('fill', '#000');
  s.append(bg, p);
  return s;
}

// ---- views: each builder makes static DOM once and returns update() for the live parts ----
function show(key, build) {
  if (cur.key !== key) { const v = $('view'); v.textContent = ''; cur = { key, update: build(v) }; }
  if (cur.update) cur.update();
}

// First-run checklist for the owner: shown until all three steps are done.
function steps(box) {
  box.textContent = '';
  if (!S.pool) return;
  const machines = S.pool.members.length, asked = (S.ask && S.ask.tokens_today > 0) || (S.pool.activity || []).length > 0;
  if (machines && asked) return;
  const item = (n, done, text, action) => h('div', { class: 'step' + (done ? ' done' : '') }, h('span', { class: 'n' }, done ? '\u2713' : String(n)), ' ', text, ' ', action || '');
  box.append(h('div', { class: 'card steps' }, h('div', { class: 'dim' }, 'Getting started'),
    item(1, true, 'Pool started.'),
    item(2, machines > 0, machines ? 'A machine joined.' : 'Invite a machine: make a join code and give it to a friend.', machines ? '' : btn('Make a join code', () => { tab = 'invite'; poll(); })),
    item(3, asked, asked ? 'You asked a question.' : 'Ask a question and see which machine answers.', asked || !machines ? '' : btn('Ask now', () => { tab = 'ask'; poll(); }))));
}

function welcome(v) {
  const pick = (title, text, t) => h('div', { class: 'card pick', tabindex: '0', role: 'button',
    onclick: () => { tab = t; ui.startForm = t === 'pool'; poll(); }, onkeydown: e => { if (e.key === 'Enter' || e.key === ' ') { tab = t; ui.startForm = t === 'pool'; poll(); } } },
    h('h2', {}, title), h('div', {}, text));
  v.append(h('p', {}, 'Share the computers you trust so a small group can use one private AI. Choose what this computer does.'),
    h('div', { class: 'grid2' },
      pick('Start a pool', 'You are the owner. You decide which computers join and who may ask questions.', 'pool'),
      pick('Join a pool', 'Someone gave you a join code. This computer will answer questions for their pool.', 'machine')));
}

function startPool(v) {
  const name = h('input', { type: 'text', value: S.saved_pool || S.hostname, maxlength: '40' });
  const mode = h('select', {},
    h('option', { value: 'local' }, 'This machine only (try it out, nothing leaves this computer)'),
    h('option', { value: 'lan' }, 'LAN: machines on my network can join'),
    h('option', { value: 'internet' }, 'Internet: machines dial in over HTTPS from anywhere'));
  const pub = h('input', { type: 'text', placeholder: 'https://pool.example.com:8740' });
  const port = h('input', { type: 'number', value: '8740', min: '1', max: '65535' });
  const pubField = field('Public address other machines will use', pub, 'You must forward this port and have a name or address that points to it. Invites are signed to this pool\'s certificate fingerprint, so no public CA is needed.');
  const sync = () => { pubField.style.display = mode.value === 'internet' ? '' : 'none'; };
  mode.addEventListener('change', sync); sync();
  v.append(h('h2', {}, 'Start a pool'),
    h('div', { class: 'card' },
      field('Pool name', name), field('Who can reach it', mode), pubField, field('Port', port),
      h('div', { class: 'row' }, btn('Start pool', () => go(async () => {
        await call('pool-create', { name: name.value, mode: mode.value, public_url: pub.value, port: +port.value });
        ui.startForm = false; tab = 'pool';
      })))),
    h('div', { class: 'hint' }, 'In LAN and Internet modes the pool listens on the network over HTTPS (TLS 1.3, certificate pinned by every invite). Loopback is the default for a reason: only widen it on purpose.'));
}

// The Pod card: the pool as one computer, then what the pool suggests the owner load.
function podCard(pod) {
  const mem = pod.free_mem_gb != null && pod.total_mem_gb > 0 ? `${pod.free_mem_gb} GB free of ${pod.total_mem_gb} GB` : 'memory not shared';
  const out = h('div', { class: 'card pod' },
    h('div', {}, h('b', {}, 'Pod card'), '  ', h('span', { class: 'dim' }, 'this pool as one computer')),
    kv([
      ['address', h('span', { class: 'on' }, pod.address + '/v1')],
      ['machines', `${pod.machines}, ${mem}${pod.memory_note ? ' (' + pod.memory_note + ')' : ''}`],
      ['models', pod.models.length ? pod.models.map(m => h('div', {}, `${m.name}: on ${m.machines} machine${m.machines === 1 ? '' : 's'}${m.loaded ? ', loaded on ' + m.loaded : ''}`)) : 'none yet'],
      ['waiting now', String(pod.queue_depth)],
    ]));
  if ((pod.cannot_load || []).length) out.append(h('div', { class: 'hint' }, 'Cannot load models here (the member has not allowed it): ' + pod.cannot_load.join(', ')));
  (pod.loading || []).forEach(l => out.append(h('div', { class: 'row' },
    `Loading ${l.model} on ${l.machine}: ${l.pct}% `, bar(l.pct, 100), ' ',
    btn('Stop', () => go(() => call('pod-stop', { machine: l.machine }))))));
  (pod.suggestions || []).forEach(s => out.append(h('div', { class: 'warn pod-suggest' },
    h('div', {}, s.text),
    h('div', { class: 'row' }, btn('Load it', () => go(() => call('pod-load', { id: s.id }))), ' ',
      btn('Not now', () => go(() => call('pod-hide', { id: s.id })))))));
  return out;
}

function poolView(v) {
  const podBox = h('div');
  const head = h('div', { class: 'card' });
  const keyOut = h('div');
  const kname = h('input', { type: 'text', placeholder: 'e.g. laptop-app', maxlength: '40' });
  const ktok = h('input', { type: 'number', value: '0', min: '0' });
  const kreq = h('input', { type: 'number', value: '0', min: '0' });
  const kconc = h('input', { type: 'number', value: '4', min: '1' });
  const klocal = checkbox('Only my own machines may answer for this key', false);
  const pointsBox = h('div', { class: 'card' });
  const gkey = h('select', {}), gnum = h('input', { type: 'number', value: '10', step: '1' }), gnote = h('input', { type: 'text', placeholder: 'why (optional)', maxlength: '200' });
  const stepBox = h('div'), conf = h('div'), statBox = h('div'), mem = h('div'), models = h('div'), keys = h('div'), extra = h('div'), live = h('div'), today = h('div', { class: 'stats' });
  const sure = (msg, yes, fn) => {
    conf.textContent = '';
    conf.append(h('div', { class: 'err' }, msg, ' ', btn(yes, () => { conf.textContent = ''; go(fn); }), ' ', btn('Cancel', () => { conf.textContent = ''; })));
    conf.scrollIntoView({ block: 'nearest' });
  };
  v.append(podBox, head, conf, stepBox,
    h('h2', {}, 'Live activity'), today, live, h('h2', {}, 'Machines'), mem, h('h2', {}, 'Stats per machine'), statBox, keys,
    pointsBox,
    h('details', { class: 'card' }, h('summary', {}, 'Make a key for an app'),
      h('div', { class: 'hint' }, 'A key lets a program (or a friend on the Ask tab) use this pool. It is shown once.'),
      h('div', { class: 'grid2' }, field('Key name', kname), field('Most requests at once', kconc),
        field('Daily token limit (0 = no limit)', ktok), field('Daily request limit (0 = no limit)', kreq)),
      klocal.el,
      h('div', { class: 'row' }, btn('Create key', () => go(async () => {
        const r = await call('key-create', { name: kname.value, daily_tokens: +ktok.value, daily_requests: +kreq.value,
          max_concurrent: +kconc.value, keep_local: klocal.box.checked });
        kname.value = '';
        keyOut.textContent = '';
        keyOut.append(h('div', { class: 'ok' }, `Key "${r.name}" (shown once, only its hash is stored). Base URL: ${r.url}`),
          h('div', { class: 'code' }, r.key), btn('Copy key', e => copy(r.key, e.target)));
      }))), keyOut),
    h('h2', {}, 'Models'), models, extra);
  return () => {
    const p = S.pool; if (!p) return;
    pointsBox.textContent = '';
    const on = p.points && p.points.enabled;
    const members = p.keys.filter(k => !k.revoked && k.points);
    const chosen = gkey.value;
    gkey.textContent = '';
    members.forEach(k => gkey.append(h('option', { value: String(k.id) }, `${k.linked_to} (${k.points.balance})`)));
    if (chosen) gkey.value = chosen;
    pointsBox.append(h('h2', {}, 'Points'),
      h('div', {}, on ? 'Points are on: a member whose machines answer other people earns points.' : 'Points are off: nothing is earned. Balances are kept.', ' ',
        btn(on ? 'Turn points off' : 'Turn points on', () => call('points-set', { enabled: !on }))),
      members.length ? h('div', { class: 'row' }, gkey, gnum, gnote, btn('Give or take back', () => call('points-grant', { key_id: +gkey.value, points: +gnum.value, note: gnote.value })))
        : h('div', { class: 'dim' }, 'No key is linked to a member yet. Link a key to a member in the table above to give points.'),
      h('div', { class: 'hint' }, 'A negative number takes points back, never below zero. Points have no cash value and expire after 90 days.'));
    steps(stepBox);
    podBox.textContent = '';
    if (p.pod) podBox.append(podCard(p.pod));
    head.textContent = '';
    head.append(h('div', {}, h('span', { class: 'on' }, p.pool), '  ', h('span', { class: 'dim' }, p.mode === 'local' ? 'this machine only' : p.mode)),
      h('div', {}, 'Address: ', h('span', { class: 'on' }, p.url + '/v1')),
      h('details', {}, h('summary', {}, 'Details'), h('div', {}, 'Fingerprint (a machine joining checks this): ', h('span', { class: 'fp' }, fpFmt(p.fingerprint))), h('div', {}, 'Four check words: ', h('span', { class: 'on' }, S.pool.words || ''))),
      h('div', { class: 'row' }, btn('Stop pool', () => sure('Stop the pool? Every machine stops serving and every app using a key gets errors until you start it again. Nothing is deleted.', 'Yes, stop the pool', () => call('pool-stop')))));
    const rq = p.keys.reduce((n, k) => n + k.requests_today, 0), tk = p.keys.reduce((n, k) => n + k.tokens_today, 0);
    today.textContent = '';
    today.append(h('span', {}, 'Today: '), h('b', {}, rq), ' requests, ', h('b', {}, tk), ' tokens');
    live.textContent = '';
    live.append(feed('pool', p.activity || [], a => `${clock(a.ts)}  ${a.key} \u2192 ${a.machine} \u00b7 ${a.tokens} tokens \u00b7 ${secs(a.ms)}`));
    const tunerCell = t => !t || !t.reporting ? 'not reporting' : t.mode === 'off' ? 'off'
      : `${t.mode}: ${t.limit} of ${t.ceiling} at once, ${Math.round(t.spare * 100)}% spare, ${t.loaded.length} loaded`;
    mem.textContent = '';
    mem.append(p.members.length ? table(['machine', 'state', 'yours?', 'busy now', 'reply time', 'work done', 'models', 'tuner', ''],
      p.members.map(m => [h('span', { class: m.accepting ? 'on' : 'off' }, m.name),
        m.accepting ? 'accepting' : (m.healthy ? 'refusing: ' + m.reason : 'down: ' + m.reason),
        m.own ? 'yes' : 'no', [bar(m.in_flight, m.max_concurrent), ` ${m.in_flight}/${m.max_concurrent}`],
        m.latency_ms == null ? '-' : m.latency_ms + ' ms', `${m.served.requests} ${m.served.requests === 1 ? 'request' : 'requests'}, ${m.served.tokens} tokens`,
        m.models.join(', '), tunerCell(m.tuner), btn('Remove', () => sure(`Remove the machine "${m.name}" from the pool? It stops serving at once and needs a new join code to come back. Its past usage stays in the totals.`, 'Yes, remove it', () => call('member-remove', { name: m.name })))]))
      : h('div', { class: 'dim' }, 'No machines yet. Go to Invite and send the code to a friend.'));
    statBox.textContent = '';
    const st = p.stats || [];
    const ago = x => x == null ? 'never' : x < 5 ? 'just now' : x < 90 ? `${x} s ago` : `${Math.round(x / 60)} min ago`;
    statBox.append(st.length ? table(['machine', 'answers given', 'tokens read', 'tokens written', 'speed', 'first word after', 'average answer', 'failed tries', 'last heard from', 'hardware'],
      st.map(m => [m.name, m.requests, m.tokens_in, m.tokens_out, m.tokens_per_s == null ? 'not measured yet' : m.tokens_per_s + ' tokens per second',
        m.first_word_ms == null ? '-' : m.first_word_ms + ' ms', m.avg_answer_s == null ? '-' : m.avg_answer_s + ' s', m.errors, ago(m.last_seen_s), m.hardware || 'not shared']))
      : h('div', { class: 'dim' }, 'Numbers appear here once a machine has joined and answered a question.'),
      h('div', { class: 'dim' }, 'For graphs, a monitoring tool can read the same numbers from /metrics (see the README).'));
    const by = {};
    p.members.forEach(m => m.models.forEach(x => { by[x] = by[x] || { n: 0, w: 0 }; if (m.accepting) by[x].n++; if (m.accepting && m.loaded.includes(x)) by[x].w++; }));
    models.textContent = '';
    models.append(Object.keys(by).length ? table(['model', 'machines that have it', 'ready to answer now'], Object.keys(by).sort().map(k => [k, by[k].n, by[k].w])) : h('div', { class: 'dim' }, 'No models yet. They appear when a machine joins and shares one.'));
    keys.textContent = '';
    const free = (p.people || []).filter(x => !x.owner && x.machines > 0 && !p.keys.some(k => !k.revoked && k.linked_to === x.name));
    const who = k => k.owner ? 'Owner' : k.linked_to ? h('span', {}, k.linked_to, ' ', btn('Unlink', () => call('key-unlink', { key_id: k.id }))) : k.revoked ? '' : h('details', {}, h('summary', {}, 'Guest. Link to member'),
      free.length ? free.map(x => btn(x.name, () => call('key-link', { key_id: k.id, person: x.name }))) : h('span', { class: 'dim' }, 'Every member who has joined already has a key.'));
    const pts = k => k.points ? `${k.points.balance}` + (k.points.enabled ? '' : ' (off)') : '-';
    const row = k => [k.name, who(k), pts(k), k.tokens_today, k.requests_today,
      (k.daily_tokens ? k.daily_tokens + ' tokens' : 'no token limit') + ', ' + (k.daily_requests ? k.daily_requests + ' requests' : 'no request limit'),
      k.keep_local ? 'yes' : 'no', k.tokens_total, k.queued, k.queued ? (k.oldest_wait_ms / 1000).toFixed(1) + ' s' : '-',
      k.revoked ? '' : btn('Revoke', () => sure(`Revoke the key "${k.name}"? Any app using it stops working at once, and this cannot be undone. You can make a new key.`, 'Yes, revoke it', () => call('key-revoke', { name: k.name })))];
    const head7 = ['key', 'member', 'points', 'tokens today', 'requests today', 'daily limit', 'own machines only', 'tokens in total', 'waiting', 'longest wait', ''];
    const live7 = p.keys.filter(k => !k.revoked), dead = p.keys.filter(k => k.revoked);
    const rev = h('details', {}, h('summary', {}, `Revoked keys (${dead.length})`), table(head7, dead.map(row)));
    if (ui.revOpen) rev.open = true;
    rev.addEventListener('toggle', () => { ui.revOpen = rev.open; });
    keys.append(h('h2', {}, 'Keys for apps'), h('div', { class: 'hint' }, 'A token is a small piece of a word. The AI reads and writes in tokens, so tokens measure how much work was done.'), live7.length ? table(head7, live7.map(row))
      : h('div', { class: 'dim' }, 'No keys yet. Make one under Keys for apps so a program can use this pool.'),
      free.length ? h('div', { class: 'row' }, h('span', { class: 'dim' }, 'Members with no key: '), free.map(x => btn(`Create key for ${x.name}`, () => go(async () => {
        const r = await call('key-create-for', { person: x.name });
        keyOut.textContent = '';
        keyOut.append(h('div', { class: 'ok' }, `Key for ${x.name} (shown once, only its hash is stored). Send it to them yourself. Base URL: ${r.url}`),
          h('div', { class: 'code' }, r.key), btn('Copy key', e => copy(r.key, e.target)));
      })))) : h('span'),
      dead.length ? rev : h('span'),
      h('div', { class: 'dim' }, `Waiting line: ${p.queue.depth} requests waiting now; each key can have ${p.queue.cap_per_key} waiting, each for up to ${p.queue.max_wait_s} s.`));
    extra.textContent = '';
    const sh = p.shard, sb = p.standby || {};
    const stand = sb.role === 'standby'
      ? `this pool is a standby of ${sb.primary}${sb.active ? ' and is serving now' : ' (waiting)'}`
      : (sb.approved && sb.approved.length ? `${sb.approved.length} approved standby pool(s)` : 'none');
    const seen = (S.lan && S.lan.agents) || [];
    extra.append(h('h2', {}, 'Machines seen on your network that have not joined'),
      seen.length ? h('div', {}, seen.map(x => h('div', {}, `${x.name} at ${x.host}:${x.port}`))) : h('div', { class: 'dim' }, 'none'),
      h('h2', {}, 'Advanced: split models and backup pool'),
      h('div', {}, 'Split model across machines: ', sh ? `${sh.model} on ${sh.members.join(', ')} (${sh.failed ? 'failed: ' + sh.failed : sh.ready ? 'ready' : 'starting'})` : 'none'),
      h('div', {}, 'Backup pool: ', stand));
  };
}


function inviteView(v) {
  const own = checkbox('This is my own machine (do not ask for its name)', true);
  const models = h('input', { type: 'text', placeholder: 'optional: the model name you want them to share', spellcheck: 'false' });
  const out = h('div'), longOut = h('div');
  let timer = null;
  const uses = h('input', { type: 'number', value: '1', min: '1', max: '1000' });
  const mins = h('select', {}, [['15', '15 minutes'], ['60', '1 hour'], ['1440', '1 day'], ['10080', '7 days']]
    .map(([a, b]) => h('option', Object.assign({ value: a }, a === '60' ? { selected: 'selected' } : {}), b)));
  const want = () => models.value.split(',').map(x => x.trim()).filter(Boolean);
  function countdown(el, until) {
    clearInterval(timer);
    const tick = () => {
      const left = Math.max(0, Math.round((until - Date.now()) / 1000));
      el.textContent = left ? `Works for ${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')} more, one time only.` : 'This code has expired. Make a new one.';
      if (!left) clearInterval(timer);
    };
    tick(); timer = setInterval(tick, 1000);
  }
  v.append(h('h2', {}, 'Invite a machine'),
    h('div', { class: 'hint' }, 'Make a code, give it to the person. They type it on their Join tab.'),
    h('div', { class: 'card' },
      own.el, field('Model you want them to share (optional)', models),
      h('div', { class: 'row' }, btn('Make a join code', () => go(async () => {
        const r = await call('join-code-create', { own: own.box.checked, want: want() });
        const cd = h('div', { class: 'dim' });
        out.textContent = '';
        out.append(h('div', { class: 'bigcode' }, r.code), cd,
          btn('Copy code', e => copy(r.code, e.target)), ' ', btn('Copy link with address', e => copy(r.link, e.target)),
          h('div', { class: 'dim' }, 'Easiest: send the link. The friend pastes it into the Join code box and the address fills itself. Or they scan this on a phone:'), qrSvg(r.qr),
          h('div', {}, 'Your pool\'s four check words (the new machine shows the same words): ', h('span', { class: 'words' }, r.words)),
          h('div', {}, 'Pool address (typed with the code if they do not use the link): ', h('b', {}, r.url)));
        countdown(cd, Date.now() + r.minutes * 60000);
      }))), out),
    h('details', { class: 'card' }, h('summary', {}, 'Long invite (for pools reached over the internet, or when you cannot type)'),
      h('div', { class: 'grid2' }, field('Uses', uses), field('Expires after', mins)),
      h('div', { class: 'row' }, btn('Create long invite', () => go(async () => {
        const r = await call('invite', { own: own.box.checked, uses: +uses.value, minutes: +mins.value, want: want() });
        longOut.textContent = '';
        longOut.append(h('div', { class: 'ok' }, `${r.uses} use(s), expires in ${r.minutes} minutes. Shown once; send it only to the person who should join.`),
          h('div', { class: 'code' }, r.code), btn('Copy invite', e => copy(r.code, e.target)), ' ', btn('Copy link', e => copy(r.link, e.target)), qrSvg(r.qr),
          h('div', { class: 'hint' }, 'Fingerprint to check by another channel: ' + fpFmt(S.pool.fingerprint)));
      }))), longOut));
  return null;
}

function memberPoolView(v) {
  const intro = h('div', { class: 'card' }), tot = h('div'), mach = h('div'), mods = h('div');
  const live = h('div');
  v.append(intro, h('h2', {}, 'Today'), tot, h('h2', {}, 'Live activity'), live, h('h2', {}, 'Machines in this pool'), mach, h('h2', {}, 'Models you can ask'), mods);
  return () => {
    const d = PV; if (!d || d.role !== 'member') return;
    intro.textContent = '';
    if (d.error) {
      intro.textContent = ''; tot.textContent = ''; live.textContent = ''; mach.textContent = ''; mods.textContent = '';
      intro.append(h('div', { class: 'err' }, 'This machine cannot reach the pool right now. The owner may have stopped it or removed this machine. If it stays like this, open My machine, leave the pool, and join again with a new join code.'),
        h('details', {}, h('summary', {}, 'Details'), h('div', { class: 'dim' }, d.error))); return;
    }
    const o = d.overview;
    intro.append(h('div', {}, 'Pool ', h('b', {}, o.pool), '. You can look but not change anything here: the owner manages invites and keys.'));
    if (o.points) intro.append(h('div', { class: 'note' }, o.points.line));
    tot.textContent = '';
    tot.append(table(['', 'requests answered', 'tokens produced'], [['whole pool today', o.today.requests, o.today.tokens], ['this machine today', o.mine.requests, o.mine.tokens]]));
    live.textContent = '';
    live.append(feed('poolm', o.activity, a => `${clock(a.ts)}  a request \u2192 ${a.machine} \u00b7 ${a.tokens} tokens \u00b7 ${secs(a.ms)}`));
    mach.textContent = '';
    mach.append(!o.machines.length ? h('div', { class: 'dim' }, 'No machines are reachable right now. Ask the pool owner to check that their machines are on.') : table(['machine', 'state', 'busy now', 'models'], o.machines.map(m => [
      h('span', { class: m.accepting ? 'on' : 'off' }, m.name + (m.name === d.you ? ' (you)' : '')),
      m.accepting ? 'ready' : m.reason, [bar(m.in_flight, m.max_concurrent), ` ${m.in_flight} of ${m.max_concurrent}`], m.models.join(', ')])));
    mods.textContent = '';
    mods.append(o.models.length ? h('div', {}, o.models.join(', ')) : h('div', { class: 'dim' }, 'No machine is ready right now. Wait a minute, or ask the pool owner.'));
  };
}

// Machine tuner on My machine: the three-way switch, what it runs now, advice cards and what it did.
const TUNER_TEXT = {
  off: 'The tuner does nothing on this machine.',
  suggest: 'The tuner shows advice and changes nothing. "Do it" carries out one piece of advice, once.',
  auto: 'The tuner makes small changes itself: how many requests run at once (never above your ceiling), how long models stay loaded, unloading one idle model when memory is short and loading a model the pool wants ready. Everything it does is listed below.',
};
function tunerBlock(t) {
  const out = h('div', { class: 'card tuner' });
  const pick = h('div', { class: 'row' }, ['off', 'suggest', 'auto'].map(m =>
    btn(m[0].toUpperCase() + m.slice(1), () => go(() => call('tuner-mode', { mode: m })), t.set_mode === m ? 'cur' : '')));
  out.append(pick, h('div', { class: 'hint' }, TUNER_TEXT[t.set_mode] || ''));
  if (t.reason) out.append(h('div', { class: 'dim' }, t.reason));
  out.append(h('div', {}, `Running up to ${t.limit} request${t.limit === 1 ? '' : 's'} at once; your ceiling is ${t.ceiling}.`));
  (t.loaded || []).forEach(m => out.append(h('div', { class: 'dim' },
    `${m.name}: ${(m.size / 1e9).toFixed(1)} GB${m.size_vram != null && m.size_vram < m.size ? ', partly on the processor' : ''}${m.unloads_in_s != null ? `, unloads in ${Math.max(1, Math.round(m.unloads_in_s / 60))} min` : ''}`)));
  (t.advice || []).forEach(a => {
    const node = h('div', { class: 'warn pod-suggest' }, h('div', {}, a.text));
    if (a.command) { const c = h('span', { class: 'code' }, a.command); const cb = btn('Copy', () => copy(a.command, cb)); node.append(h('div', {}, c, ' ', cb)); }
    node.append(h('div', { class: 'row' },
      a.can_do ? btn('Do it', () => go(() => call('tuner-do', { id: a.id }))) : (a.command ? btn('I did this', () => go(() => call('tuner-hide', { id: a.id }))) : null), ' ',
      btn('Not now', () => go(() => call('tuner-hide', { id: a.id })))));
    out.append(node);
  });
  out.append(h('h3', {}, 'What the tuner did'));
  const box = h('div', { class: 'feed' });
  (t.log || []).forEach(r => box.append(h('div', { class: 'frow' }, `${clock(r.at)}  ${r.text}${r.manual ? ' (you asked for it)' : ''}`)));
  if (!(t.log || []).length) box.append(h('div', { class: 'dim' }, 'Nothing yet.'));
  out.append(box);
  return out;
}

function machineView(v) {
  const big = h('div', { class: 'big' }), why = h('div', { class: 'dim' });
  const stats = h('div'), actions = h('div', { class: 'row' }), confirmBox = h('div'), live = h('div'), tuner = h('div');
  const tokNum = h('div', { class: 'bignum' }), reqNum = h('span', { class: 'on' });
  const joined = h('div', { class: 'note' });
  if (ui.joinedMsg) joined.append(ui.joinedMsg, ' ', btn('OK', () => { ui.joinedMsg = ''; joined.remove(); }));
  v.append(joined, big, why, actions, confirmBox, h('h2', {}, 'Today'), tokNum, h('div', {}, 'tokens served today \u00b7 ', reqNum, ' requests'), h('h2', {}, 'Live activity'), live, h('h2', {}, 'Machine tuner'), tuner, stats,
    h('div', { class: 'warn' }, 'The pool owner can read every prompt this machine serves and every answer it gives.'));
  return () => {
    const a = S.agent; if (!a) return;
    big.textContent = a.status; big.className = 'big s-' + a.status;
    why.textContent = a.reason + (a.on_backup ? ' (using the standby pool)' : '');
    actions.textContent = '';
    actions.append(a.status === 'PAUSED' ? btn('Resume', () => go(() => call('resume'))) : btn('Pause', () => go(() => call('pause'))),
      btn('Leave pool', () => {
        confirmBox.textContent = '';
        confirmBox.append(h('div', { class: 'err' }, 'Leave the pool? This machine stops serving at once and must use a new invite to join again. '),
          btn('Yes, leave', () => go(async () => { const n = S.agent && S.agent.pool_name; await call('leave', { confirm: true }); ui.joinedMsg = ''; ui.leftMsg = `You left ${n || 'the pool'}. This machine no longer answers questions.`; })), ' ', btn('Cancel', () => { confirmBox.textContent = ''; }));
      }));
    bump(tokNum, String(a.served_tokens)); bump(reqNum, String(a.served_requests));
    live.textContent = '';
    live.append(feed('machine', a.activity || [], r => `${clock(r.ts)}  request served \u00b7 ${r.tokens} tokens \u00b7 ${secs(r.ms)}`));
    tuner.textContent = '';
    if (a.tuner) tuner.append(tunerBlock(a.tuner));
    stats.textContent = '';
    stats.append(kv([
      ['requests being answered now', [bar(a.in_flight, a.max_concurrent), ` ${a.in_flight}/${a.max_concurrent}`]],
      ['models shared', a.models.includes('*') ? 'all installed models' : a.models.join(', ')],
      ['pool', `${a.pool_name || '?'} (${a.mode === 'tunnel' ? 'this machine dials out, no open port' : 'pool dials this machine'})`],
      ['pool certificate', h('details', {}, h('summary', {}, 'Details'), h('span', { class: 'fp' }, fpFmt(a.pool_fp)))],
      ['you share', [toggle('Tell the pool about this machine at all', a.profile_shared, on => ({ share_profile: on })),
        ...SHARE_SWITCHES.map(([k, t]) => toggle(t, a.share[k], on => ({ share: { [k]: on } })))]],
      ['downloads', toggle('Allow the pool to download models here', a.allow_pull, on => ({ allow_pull: on }))],
      ['told the pool', a.profile_shared ? (a.profile ? [h('div', {}, 'These facts about this machine (nothing else): '), ...profileLines(a.profile).map(t => h('div', {}, t))] : 'nothing could be read') : 'nothing. You chose not to share hardware facts.'],
      ['when it serves', [a.idle_only_s ? `only after ${Math.round(a.idle_only_s / 60)} idle min; ` : '', a.schedule ? `window ${a.schedule}; ` : '', a.allow_shard ? `may hold part of a large model${a.shard_mem ? ' up to ' + a.shard_mem + ' MB' : ''}` : 'always whole models']],
      ['what you give and get', S.pool ? 'You also own a pool: see the Pool tab for what each key used.' : 'Your work is counted above. Use the Ask tab to ask the pool a question.'],
    ]));
  };
}

function joinView(v) {
  const paste = h('input', { type: 'text', placeholder: 'Join code like ABCD-EFGH-JKMN, or a pasted link', spellcheck: 'false', autocomplete: 'off' });
  const addr = h('input', { type: 'text', placeholder: 'https://pool-address:8740', spellcheck: 'false' });
  const addrF = field('Pool address', addr, 'The owner shows it under the code on their Invite tab. Leave it as it is for a pool found on your network.');
  const lanBox = h('div'), checked = h('div'), settings = h('div');
  let info = null, backends = [], sel = null, want = [], fresh = true;
  const name = h('input', { type: 'text', value: S.hostname, maxlength: '40' });
  const burl = h('input', { type: 'text', value: 'http://127.0.0.1:11434' });
  const modelBox = h('div'), allM = checkbox('Share every installed model', false);
  const shareAll = checkbox('Tell the pool about this machine, so it can send work to the right machine (untick to share nothing)', true);
  const prof = SHARE_SWITCHES.map(([k, t]) => [k, checkbox('Tell the pool this machine\'s ' + t, true)]);
  const pull = checkbox('Allow the pool to download models here', true);
  const conc = h('input', { type: 'number', value: '1', min: '1', max: '256' });
  const idleC = checkbox('Only serve when I am not using this computer', false);
  const idleM = h('input', { type: 'number', value: '5', min: '1' });
  const schC = checkbox('Only serve inside a time window', false);
  const s1 = h('input', { type: 'text', value: '22:00' }), s2 = h('input', { type: 'text', value: '07:00' });
  const shC = checkbox('Allow sharding (this machine may hold part of a large model)', false);
  const shM = h('input', { type: 'number', value: '0', min: '0' });
  const conn = h('select', {}, h('option', { value: 'tunnel' }, 'Dial out to the pool (no port opened here, recommended)'),
    h('option', { value: 'lan' }, 'Listen on my network (the pool connects to me)'));
  const port = h('input', { type: 'number', value: '8742', min: '1', max: '65535' });
  const portF = field('Port to listen on', port);
  conn.addEventListener('change', () => { portF.style.display = conn.value === 'lan' ? '' : 'none'; });
  portF.style.display = 'none';
  let touched = false;
  burl.addEventListener('input', () => { touched = true; });

  function preselect() {
    modelBox.querySelectorAll('input[data-model]').forEach(i => {
      if (want.length && want.includes(i.dataset.model)) i.checked = true;
    });
    if (!want.length && sel && sel.models.length === 1) { const f = modelBox.querySelector('input[data-model]'); if (f && !modelBox.querySelector('input:checked')) f.checked = true; }
  }
  async function scan() {
    try { backends = await get('/api/backends?url=' + encodeURIComponent(burl.value)); } catch (e) { backends = []; showError(e.message); }
    sel = backends[0] || null;
    modelBox.textContent = '';
    if (!sel) { modelBox.append(h('div', { class: 'dim' }, 'No model program (Ollama or llama.cpp) answered at that address. Start it, then press Detect.')); return; }
    sel.models.forEach(m => { const c = checkbox(m, false); c.box.dataset.model = m; modelBox.append(c.el); });
    if (!sel.models.length) modelBox.append(h('div', { class: 'dim' }, 'The model program has no models installed.'));
    preselect();
  }
  async function auto() {
    try { const all = await get('/api/backends'); if (all[0] && !touched) burl.value = all[0].url; } catch (e) { /* none found */ }
    await scan();
  }
  function missing() {
    if (!want.length || !sel) return null;
    const have = new Set(sel.models);
    const gone = want.filter(m => !have.has(m));
    return gone.length ? 'The pool asks for ' + gone.join(', ') + ', which this machine does not have. Install it in Ollama, press Detect, or pick another model.' : null;
  }
  function drawChecked() {
    checked.textContent = ''; settings.textContent = '';
    if (!info) return;
    want = info.want || [];
    const hex = h('details', {}, h('summary', {}, 'Details'), h('div', { class: 'dim' }, 'Full certificate fingerprint. This machine will talk only to a pool with this certificate:'), h('div', { class: 'fp' }, fpFmt(info.fingerprint)),
      h('div', { class: 'dim' }, 'Address: ' + info.urls.join(', ')));
    const trust = checkbox('These words match what the pool owner sees on their Invite tab', false);
    ui.trust = trust;
    checked.append(h('div', { class: 'card' },
      h('div', {}, 'Pool: ', h('span', { class: 'on' }, info.pool_name || '(unnamed)')),
      h('div', {}, 'Check these four words with the pool owner (say them out loud or message them):'),
      h('div', { class: 'words' }, info.words), hex, trust.el));
    const warn = h('div', { class: 'note' });
    const more = h('details', {}, h('summary', {}, 'More options'),
      field('Name of this machine', name), field('Model program on this machine', burl), btn('Detect', () => go(async () => { touched = true; await scan(); warn.textContent = missing() || ''; })),
      allM.el, shareAll.el, ...prof.map(([, c]) => c.el), pull.el, field('Most requests at once', conc),
      idleC.el, field('Idle minutes before serving', idleM),
      schC.el, h('div', { class: 'grid2' }, field('From (HH:MM)', s1), field('Until (HH:MM)', s2)),
      shC.el, field('Memory cap for a shard (MB, 0 = no cap)', shM),
      field('How this machine connects', conn), portF);
    settings.append(h('h2', {}, 'Share this machine'),
      h('div', { class: 'card' },
        h('div', {}, want.length ? 'The pool asks for: ' + want.join(', ') : 'Tick the AI models this machine will share:'),
        h('div', { class: 'scrollbox' }, modelBox), warn, more,
        h('div', { class: 'row' }, btn('Join pool', () => go(async () => {
          if (!trust.box.checked) throw new Error('Tick the box once the four words match.');
          const models = [...modelBox.querySelectorAll('input[data-model]')].filter(i => i.checked).map(i => i.dataset.model);
          if (!models.length && !allM.box.checked) throw new Error('Tick at least one model to share, then press Join pool again.');
          await call('join', {
            invite: info.from_code ? '' : paste.value, allow_pull: pull.box.checked, share_profile: shareAll.box.checked, share: Object.fromEntries(prof.map(([k, c]) => [k, c.box.checked])), name: name.value, backend: burl.value, models, all_models: allM.box.checked,
            max_concurrent: +conc.value, idle_minutes: idleC.box.checked ? +idleM.value : 0,
            schedule: schC.box.checked ? s1.value + '-' + s2.value : '', allow_shard: shC.box.checked,
            shard_mem: shC.box.checked ? +shM.value : 0, connection: conn.value, port: conn.value === 'lan' ? +port.value : 0,
          });
          ui.joinedMsg = `You are in. This machine now answers questions for ${info.pool_name || 'the pool'}. You can pause or leave at any time on this page. Ask the owner for a key: it is how you see your points and ask the pool yourself.`; ui.leftMsg = '';
          tab = 'machine';
        })))));
    auto().then(() => { warn.textContent = missing() || ''; });
  }
  async function check(text, url) {
    text = text.trim();
    if (!text) throw new Error('Paste or type the join code first.');
    const link = text.match(/^barnraise:\/\/join\?(.*)$/);
    let code = text, a = url || addr.value.trim();
    if (link) {
      const q = new URLSearchParams(link[1]);
      if (q.get('invite')) code = q.get('invite'); else { code = q.get('code') || ''; a = q.get('addr') || a; }
    }
    if (/br1_/.test(code)) { info = await call('join-inspect', { invite: code }); info.from_code = false; paste.value = code; }
    else {
      if (!a) throw new Error('Type the pool address too. The owner shows it under the code on their Invite tab.');
      info = await call('join-lookup', { code, url: a }); info.from_code = true;
    }
    drawChecked();
  }
  function drawLan() {
    const pools = (S.lan && S.lan.pools) || [];
    lanBox.textContent = '';
    if (!pools.length) { lanBox.append(h('div', { class: 'dim' }, 'No pools found on your network yet. If the owner is on the same Wi-Fi, they appear here within a minute. Otherwise type the code below.')); return; }
    lanBox.append(h('div', { class: 'dim' }, 'Pools on your network:'));
    pools.forEach(p => lanBox.append(h('div', { class: 'card lanpool' }, h('span', { class: 'on' }, p.name), ' on ', h('span', { class: 'host' }, p.host), ' ',
      btn('Join', () => { addr.value = `https://${p.host}:${p.port}`; paste.focus(); paste.placeholder = 'Type the join code the owner shows you'; ui.lanPick = p; }))));
  }
  v.append(h('h2', {}, 'Join a pool'),
    ui.leftMsg ? h('div', { class: 'note' }, ui.leftMsg) : h('span'),
    h('div', { class: 'hint' }, 'Ask the pool owner for a join code from their Invite tab, then type it here.'),
    lanBox,
    h('div', { class: 'card' }, field('Join code', paste), addrF,
      h('div', { class: 'row' }, btn('Continue', () => go(() => check(paste.value))))),
    checked, settings);
  return () => { if (fresh || (S.lan && JSON.stringify(S.lan.pools) !== ui.lanSeen)) { fresh = false; ui.lanSeen = JSON.stringify(S.lan && S.lan.pools); drawLan(); } };
}

// ---- shell -----------------------------------------------------------------------------
const TABS = [['ask', 'Ask'], ['machine', 'My machine'], ['pool', 'Pool'], ['invite', 'Invite']];
function drawTabs() {
  const t = $('tabs'); t.textContent = '';
  if (!tab) { t.style.display = 'none'; return; }
  t.style.display = '';
  TABS.forEach(([k, label]) =>
    t.append(h('button', { type: 'button', class: tab === k ? 'cur' : '', onclick: () => { tab = k; showError(''); poll(); } }, label), ' '));
}
let chat = { messages: [], busy: false, abort: null, model: '' };
function askView(v) {
  const total = h('div', { class: 'dim' }), keyBox = h('div'), box = h('div', { class: 'chat' }), status = h('div', { class: 'hint' });
  const model = h('select', {}), noModels = h('div', { class: 'note' });
  const input = h('textarea', { placeholder: 'Type a question and press Send', rows: '3' });
  const send = btn('Send', () => sendIt()), stop = btn('Stop', () => chat.abort && chat.abort.abort());
  const fresh = btn('New conversation', () => { chat.messages = []; box.textContent = ''; });
  const think = checkbox('Let the model think first (slower, more tokens)', false);
  const prio = checkbox('Priority: a larger share of turns when everyone is busy (costs 2 points, only if your question has to wait)', false);
  const prioWhy = h('div', { class: 'dim' });
  const limitMsg = h('span', { class: 'dim' });
  const limit = btn('Raise today\'s limit', () => go(async () => {
    try { const r = await call('ask-limit', { tokens: 1000 }); limitMsg.textContent = `Raised by ${r.bought} tokens for ${r.points} points. Good until midnight UTC.`; }
    catch (e) { limitMsg.textContent = e.message; }
  }));
  stop.style.display = 'none';
  let loaded = '';
  async function loadModels() {
    try {
      const m = (await get('/api/models')).models;
      loaded = m.join('|');
      const keep = model.value || chat.model;
      model.textContent = '';
      m.forEach(x => model.append(h('option', { value: x }, x)));
      if (keep && m.includes(keep)) model.value = keep;
    } catch (e) { status.textContent = 'Could not list models: ' + e.message; }
  }
  function bubble(role, text) {
    const b = h('div', { class: 'msg ' + role }, h('div', { class: 'who' }, role === 'user' ? 'You' : 'Answer'), h('div', { class: 'txt' }, text));
    box.append(b); b.scrollIntoView({ block: 'nearest' }); return b;
  }
  async function sendIt() {
    const text = input.value.trim();
    if (!text || chat.busy || !model.value) return;
    chat.busy = true; chat.model = model.value; input.value = ''; status.textContent = '';
    send.style.display = 'none'; stop.style.display = '';
    chat.messages.push({ role: 'user', content: text });
    bubble('user', text);
    const ans = bubble('assistant', ''), out = ans.querySelector('.txt'), prog = h('div', { class: 'dim' });
    ans.append(prog);
    out.textContent = 'Waiting for a machine to answer...';
    let got = '', meta = null, pieces = 0; const began = Date.now();
    const tick = setInterval(() => { prog.textContent = `${pieces ? 'Answering' : 'Working'}... ${Math.round((Date.now() - began) / 1000)} s` + (pieces ? ` \u00b7 about ${pieces} tokens so far` : (Date.now() - began > 8000 ? ' \u00b7 the first answer can take a minute while the model loads on the other machine' : '')); }, 300);
    chat.abort = new AbortController();
    try {
      const r = await fetch('/api/ask', { method: 'POST', signal: chat.abort.signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrf },
        body: JSON.stringify({ model: model.value, messages: chat.messages, think: think.box.checked, priority: prio.box.checked && !prio.box.disabled }) });
      if (!r.ok) throw new Error((await r.json()).error || 'request failed');
      const rd = r.body.getReader(), dec = new TextDecoder(); let buf = '';
      for (;;) {
        const { done, value } = await rd.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        let i;
        while ((i = buf.indexOf('\n\n')) >= 0) {
          const block = buf.slice(0, i); buf = buf.slice(i + 2);
          const ev = block.split('\n').find(l => l.startsWith('event:')), data = block.split('\n').filter(l => l.startsWith('data:')).map(l => l.slice(5).trim()).join('');
          if (!data || data === '[DONE]') continue;
          let j; try { j = JSON.parse(data); } catch (e) { continue; }
          if (ev) { meta = j; continue; }
          const d = j.choices && j.choices[0] && j.choices[0].delta;
          if (d && (d.content || d.reasoning_content || d.reasoning)) pieces++;
          if (d && !d.content && (d.reasoning_content || d.reasoning) && !got) out.textContent = 'The model is thinking before it answers...';
          if (d && d.content) { got += d.content; out.textContent = got; ans.scrollIntoView({ block: 'nearest' }); }
        }
      }
      if (!got) out.textContent = '(the machine sent no text)';
      chat.messages.push({ role: 'assistant', content: got });
      const p = meta && meta.prompt_tokens, c = meta && meta.completion_tokens;
      ans.append(h('div', { class: 'meta' }, meta
        ? `answered by ${meta.member || 'a machine'} \u00b7 ` + (p != null && c != null ? `${p} in + ${c} out = ${p + c} tokens` : 'token count not reported') + ` \u00b7 ${(meta.ms / 1000).toFixed(1)} s` + (meta.why ? ` \u00b7 ${meta.why}` : '') + ({ used: ' \u00b7 priority used', unavailable: ' \u00b7 priority not available (you need 2 points)', off: ' \u00b7 points are off, so no priority' }[meta.priority] || '')
        : 'answer cut short'));
    } catch (e) {
      out.textContent = e.name === 'AbortError' ? (got || '(stopped)') : 'Could not get an answer: ' + e.message;
      ans.classList.add('failed');
      if (!got) chat.messages.pop();
    }
    clearInterval(tick); prog.remove();
    chat.busy = false; send.style.display = ''; stop.style.display = 'none'; input.focus();
    setTimeout(poll, 400);
  }
  input.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendIt(); } });
  v.append(h('h2', {}, 'Ask'), total, keyBox,
    h('div', { class: 'card' }, h('div', { class: 'row' }, h('label', {}, 'Model'), model, fresh), think.el, prio.el, prioWhy, h('div', { class: 'row' }, limit, limitMsg), box, input,
      h('div', { class: 'row' }, send, stop), noModels, status));
  loadModels();
  return () => {
    const k = S.ask; if (!k) return;
    total.textContent = k.role === 'owner' ? `Used today with this app's key: ${k.tokens_today} tokens (a token is a small piece of a word)` : `You used ${k.tokens_today} tokens today through this app (a token is a small piece of a word)`;
    keyBox.textContent = '';
    if (k.role === 'none') {
      keyBox.append(h('div', { class: 'card' }, 'Asking needs a pool. ', btn('Start a pool', () => { tab = 'pool'; ui.startForm = true; poll(); }), ' ', btn('Join a pool', () => { tab = 'machine'; poll(); })));
    } else if (k.needs_key) {
      const key = h('input', { type: 'text', placeholder: 'br-...', spellcheck: 'false', autocomplete: 'off' });
      keyBox.append(h('div', { class: 'card' }, h('div', {}, 'The pool owner gives you a key (it starts with br-). Paste it once. It stays in this app\'s memory only and is gone when you close the app.'),
        field('Key', key), btn('Use this key', () => go(async () => { await call('ask-key', { key: key.value }); key.value = ''; await loadModels(); }))));
    }
    const why = k.role === 'none' ? 'Asking needs a pool.' : k.role === 'owner' ? 'Your key always has priority, at no cost.' : k.needs_key ? 'Paste your key above first: points belong to your key.' : '';
    prio.box.disabled = !!why; if (why) prio.box.checked = false;
    limit.disabled = !!why;
    limit.title = why || 'Spend points for 1000 more tokens today (1 point buys 500 tokens). At most twice the daily limit can be bought in a day.';
    prioWhy.textContent = why;
    if (!model.options.length && !chat.busy) loadModels();
    noModels.textContent = !model.options.length && k.role !== 'none' && !k.needs_key
      ? (k.role === 'owner' ? 'No machine is ready to answer yet. Go to Invite and send the code to a friend.' : 'No machine in the pool is ready to answer yet. Wait a minute or ask the pool owner.') : '';
  };
}

function route() {
  if (!tab && !S.agent && !S.pool && !S.saved_pool) { show('welcome', v => { welcome(v); }); return; }
  if (!tab) tab = 'ask';
  if (tab === 'ask') show('ask', askView);
  else if (tab === 'machine') { if (S.agent) show('machine', machineView); else show('join', joinView); }
  else if (tab === 'invite') {
    if (S.pool) show('invite', inviteView);
    else show('invite-none', v => { v.append(h('h2', {}, 'Invite'), h('div', { class: 'card' }, 'You need a pool before you can invite anyone. ', btn('Start a pool', () => { tab = 'pool'; poll(); }))); });
  } else if (ui.startForm) show('startpool', v => { startPool(v); });
  else if (!PV) return;
  else if (PV.role === 'owner') show('pool', poolView);
  else if (PV.role === 'member') show('poolm', memberPoolView);
  else show('poolnone', v => {
    v.append(h('h2', {}, 'Pool'), h('div', { class: 'card' },
      h('div', {}, 'This machine is not part of a pool yet. Start your own, or join a friend\'s.'),
      h('div', { class: 'row' }, btn('Start a pool', () => { ui.startForm = true; poll(); }), btn('Join a pool', () => { tab = 'machine'; poll(); }))));
  });
}
async function poll() {
  try {
    S = await get('/api/state');
    PV = tab === 'pool' ? await get('/api/poolview') : null;
  } catch (e) { showError(e.message); return; }
  const bits = [];
  if (S.pool) bits.push(`pool ${S.pool.pool}: ${S.pool.members.length} machine(s)`);
  if (S.agent) bits.push(`this machine: ${S.agent.status}`);
  $('sub').textContent = bits.join('   ') || 'share computers, ask one private AI';
  if (S.pool_error) showError('Pool: ' + S.pool_error);
  if (S.agent_error) showError('Agent: ' + S.agent_error);
  route(); drawTabs();
}
poll(); setInterval(poll, 1500);
