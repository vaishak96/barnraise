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
  rows.forEach(r => t.append(h('tr', {}, r.map(c => h('td', {}, c)))));
  return t;
}
function field(label, input, hint) {
  return h('div', {}, h('label', {}, label), input, hint ? h('div', { class: 'hint' }, hint) : null);
}
const checkbox = (label, checked) => {
  const c = h('input', { type: 'checkbox', checked: !!checked });
  return { box: c, el: h('label', {}, c, label) };
};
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
  if (!rows.length) box.append(h('div', { class: 'dim' }, 'Nothing yet. Answers will show up here as they are served.'));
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

function welcome(v) {
  const pick = (title, text, t) => h('div', { class: 'card pick', tabindex: '0', role: 'button',
    onclick: () => { tab = t; ui.startForm = t === 'pool'; poll(); }, onkeydown: e => { if (e.key === 'Enter' || e.key === ' ') { tab = t; ui.startForm = t === 'pool'; poll(); } } },
    h('h2', {}, title), h('div', {}, text));
  v.append(h('p', {}, 'Share the computers you trust into one private LLM endpoint. Choose how this machine takes part.'),
    h('div', { class: 'grid2' },
      pick('Start a pool', 'You own the endpoint. You make invites and API keys, and decide who joins.', 'pool'),
      pick('Join a pool', 'Someone sent you an invite. This machine serves requests for their pool.', 'machine')));
}

function startPool(v) {
  const name = h('input', { type: 'text', value: S.saved_pool || S.hostname, maxlength: '40' });
  const mode = h('select', {},
    h('option', { value: 'local' }, 'This machine only (try it out, nothing leaves this computer)'),
    h('option', { value: 'lan' }, 'LAN: machines on my network can join'),
    h('option', { value: 'internet' }, 'Internet: members dial in over HTTPS from anywhere'));
  const pub = h('input', { type: 'text', placeholder: 'https://pool.example.com:8740' });
  const port = h('input', { type: 'number', value: '8740', min: '1', max: '65535' });
  const pubField = field('Public address members will use', pub, 'You must forward this port and have a name or address that points to it. Invites are signed to this pool\'s certificate fingerprint, so no public CA is needed.');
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

function poolView(v) {
  const head = h('div', { class: 'card' });
  const keyOut = h('div');
  const kname = h('input', { type: 'text', placeholder: 'e.g. laptop-app', maxlength: '40' });
  const ktok = h('input', { type: 'number', value: '0', min: '0' });
  const kreq = h('input', { type: 'number', value: '0', min: '0' });
  const kconc = h('input', { type: 'number', value: '4', min: '1' });
  const klocal = checkbox('Keep local: this key may only use my own machines', false);
  const mem = h('div'), models = h('div'), keys = h('div'), extra = h('div'), live = h('div'), today = h('div', { class: 'stats' });
  v.append(head,
    h('h2', {}, 'API keys'),
    h('div', { class: 'card' },
      h('div', { class: 'grid2' }, field('Key name', kname), field('Max concurrent', kconc),
        field('Daily token quota (0 = none)', ktok), field('Daily request quota (0 = none)', kreq)),
      klocal.el,
      h('div', { class: 'row' }, btn('Create key', () => go(async () => {
        const r = await call('key-create', { name: kname.value, daily_tokens: +ktok.value, daily_requests: +kreq.value,
          max_concurrent: +kconc.value, keep_local: klocal.box.checked });
        kname.value = '';
        keyOut.textContent = '';
        keyOut.append(h('div', { class: 'ok' }, `Key "${r.name}" (shown once, only its hash is stored). Base URL: ${r.url}`),
          h('div', { class: 'code' }, r.key), btn('Copy key', e => copy(r.key, e.target)));
      }))), keyOut),
    h('h2', {}, 'Live activity'), today, live, keys, h('h2', {}, 'Machines'), mem, h('h2', {}, 'Models'), models, extra);
  return () => {
    const p = S.pool; if (!p) return;
    head.textContent = '';
    head.append(h('div', {}, h('span', { class: 'on' }, p.pool), '  ', h('span', { class: 'dim' }, p.mode === 'local' ? 'this machine only' : p.mode)),
      h('div', {}, 'Address: ', h('span', { class: 'on' }, p.url + '/v1')),
      h('div', {}, 'Certificate fingerprint: ', h('span', { class: 'fp' }, fpFmt(p.fingerprint))),
      h('div', { class: 'row' }, btn('Stop pool', () => { if (confirm('Stop the pool? Members lose service until you start it again.')) go(() => call('pool-stop')); })));
    const rq = p.keys.reduce((n, k) => n + k.requests_today, 0), tk = p.keys.reduce((n, k) => n + k.tokens_today, 0);
    today.textContent = '';
    today.append(h('span', {}, 'Today: '), h('b', {}, rq), ' requests, ', h('b', {}, tk), ' tokens');
    live.textContent = '';
    live.append(feed('pool', p.activity || [], a => `${clock(a.ts)}  ${a.key} \u2192 ${a.machine} \u00b7 ${a.tokens} tokens \u00b7 ${secs(a.ms)}`));
    mem.textContent = '';
    mem.append(p.members.length ? table(['member', 'status', 'own', 'load', 'latency', 'served', 'models', ''],
      p.members.map(m => [h('span', { class: m.accepting ? 'on' : 'off' }, m.name),
        m.accepting ? 'accepting' : (m.healthy ? 'refusing: ' + m.reason : 'down: ' + m.reason),
        m.own ? 'yes' : 'no', [bar(m.in_flight, m.max_concurrent), ` ${m.in_flight}/${m.max_concurrent}`],
        m.latency_ms == null ? '-' : m.latency_ms + ' ms', `${m.served.requests} req / ${m.served.tokens} tok`,
        m.models.join(', '), btn('remove', () => { if (confirm('Remove ' + m.name + '?')) go(() => call('member-remove', { name: m.name })); })]))
      : h('div', { class: 'dim' }, 'No members yet. Create an invite above.'));
    const by = {};
    p.members.forEach(m => m.models.forEach(x => { by[x] = by[x] || { n: 0, w: 0 }; if (m.accepting) by[x].n++; if (m.accepting && m.loaded.includes(x)) by[x].w++; }));
    models.textContent = '';
    models.append(Object.keys(by).length ? table(['model', 'members', 'warm'], Object.keys(by).sort().map(k => [k, by[k].n, by[k].w])) : h('div', { class: 'dim' }, 'none'));
    keys.textContent = '';
    keys.append(h('h2', {}, 'Keys and queue'), p.keys.length ? table(['key', 'tokens today', 'requests today', 'quota', 'keep local', 'all-time tokens', 'queued', 'oldest wait', ''],
      p.keys.map(k => [k.name + (k.revoked ? ' (revoked)' : ''), k.tokens_today, k.requests_today,
        (k.daily_tokens ? k.daily_tokens + ' tok' : 'no tok cap') + ' / ' + (k.daily_requests ? k.daily_requests + ' req' : 'no req cap'),
        k.keep_local ? 'yes' : 'no', k.tokens_total, k.queued, k.queued ? (k.oldest_wait_ms / 1000).toFixed(1) + ' s' : '-',
        k.revoked ? '' : btn('revoke', () => { if (confirm('Revoke key ' + k.name + '?')) go(() => call('key-revoke', { name: k.name })); })]))
      : h('div', { class: 'dim' }, 'No keys yet.'),
      h('div', { class: 'dim' }, `Queue: ${p.queue.depth} waiting; up to ${p.queue.cap_per_key} per key, ${p.queue.max_wait_s} s each.`));
    extra.textContent = '';
    const sh = p.shard, sb = p.standby || {};
    const stand = sb.role === 'standby'
      ? `this pool is a standby of ${sb.primary}${sb.active ? ' and is serving now' : ' (waiting)'}`
      : (sb.approved && sb.approved.length ? `${sb.approved.length} approved standby pool(s)` : 'none');
    const seen = (S.lan && S.lan.agents) || [];
    extra.append(h('h2', {}, 'Seen on your network, not joined'),
      seen.length ? h('div', {}, seen.map(x => h('div', {}, `${x.name} at ${x.host}:${x.port}`))) : h('div', { class: 'dim' }, 'none'),
      h('h2', {}, 'Shard group and standby'),
      h('div', {}, 'Shard group: ', sh ? `${sh.model} on ${sh.members.join(', ')} (${sh.failed ? 'failed: ' + sh.failed : sh.ready ? 'ready' : 'starting'})` : 'none'),
      h('div', {}, 'Standby pool: ', stand));
  };
}


function inviteView(v) {
  const own = checkbox('This is my own machine (do not ask for a name)', true);
  const uses = h('input', { type: 'number', value: '1', min: '1', max: '1000' });
  const mins = h('select', {}, [['15', '15 minutes'], ['60', '1 hour'], ['1440', '1 day'], ['10080', '7 days']]
    .map(([a, b]) => h('option', Object.assign({ value: a }, a === '60' ? { selected: 'selected' } : {}), b)));
  const inviteOut = h('div');
  v.append(h('h2', {}, 'Invite a machine'),
    h('div', { class: 'card' },
      own.el, h('div', { class: 'grid2' }, field('Uses', uses), field('Expires after', mins)),
      h('div', { class: 'row' }, btn('Create invite', () => go(async () => {
        const r = await call('invite', { own: own.box.checked, uses: +uses.value, minutes: +mins.value });
        inviteOut.textContent = '';
        inviteOut.append(h('div', { class: 'ok' }, `Invite for ${r.url}: ${r.uses} use(s), expires in ${r.minutes} minutes. Shown once; send it only to the person who should join.`),
          h('div', { class: 'code' }, r.code), btn('Copy code', e => copy(r.code, e.target)), ' ',
          btn('Copy link', e => copy(r.link, e.target)), qrSvg(r.qr),
          h('div', { class: 'hint' }, 'Check the fingerprint with the new member by another channel: ' + fpFmt(S.pool.fingerprint)));
      }))), inviteOut));
  return null;
}

function memberPoolView(v) {
  const intro = h('div', { class: 'card' }), tot = h('div'), mach = h('div'), mods = h('div');
  const live = h('div');
  v.append(intro, h('h2', {}, 'Today'), tot, h('h2', {}, 'Live activity'), live, h('h2', {}, 'Machines in this pool'), mach, h('h2', {}, 'Models you can use'), mods);
  return () => {
    const d = PV; if (!d || d.role !== 'member') return;
    intro.textContent = '';
    if (d.error) { intro.append(h('div', { class: 'err' }, 'Could not reach the pool: ' + d.error)); return; }
    const o = d.overview;
    intro.append(h('div', {}, 'Pool ', h('b', {}, o.pool), '. You can look but not change anything here: the owner manages invites and keys.'));
    tot.textContent = '';
    tot.append(table(['', 'requests', 'tokens'], [['whole pool today', o.today.requests, o.today.tokens], ['this machine today', o.mine.requests, o.mine.tokens]]));
    live.textContent = '';
    live.append(feed('poolm', o.activity, a => `${clock(a.ts)}  a request \u2192 ${a.machine} \u00b7 ${a.tokens} tokens \u00b7 ${secs(a.ms)}`));
    mach.textContent = '';
    mach.append(table(['machine', 'status', 'busy', 'models'], o.machines.map(m => [
      h('span', { class: m.accepting ? 'on' : 'off' }, m.name + (m.name === d.you ? ' (you)' : '')),
      m.accepting ? 'ready' : m.reason, [bar(m.in_flight, m.max_concurrent), ` ${m.in_flight} of ${m.max_concurrent}`], m.models.join(', ')])));
    mods.textContent = '';
    mods.append(o.models.length ? h('div', {}, o.models.join(', ')) : h('div', { class: 'dim' }, 'No machine is ready right now.'));
  };
}

function machineView(v) {
  const big = h('div', { class: 'big' }), why = h('div', { class: 'dim' });
  const stats = h('div'), actions = h('div', { class: 'row' }), confirmBox = h('div'), live = h('div');
  const tokNum = h('div', { class: 'bignum' }), reqNum = h('span', { class: 'on' });
  v.append(big, why, actions, confirmBox, h('h2', {}, 'Today'), tokNum, h('div', {}, 'tokens served today \u00b7 ', reqNum, ' requests'), h('h2', {}, 'Live activity'), live, stats,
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
          btn('Yes, leave', () => go(() => call('leave', { confirm: true }))), ' ', btn('Cancel', () => { confirmBox.textContent = ''; }));
      }));
    bump(tokNum, String(a.served_tokens)); bump(reqNum, String(a.served_requests));
    live.textContent = '';
    live.append(feed('machine', a.activity || [], r => `${clock(r.ts)}  request served \u00b7 ${r.tokens} tokens \u00b7 ${secs(r.ms)}`));
    stats.textContent = '';
    stats.append(table(['', ''], [
      ['in flight', [bar(a.in_flight, a.max_concurrent), ` ${a.in_flight}/${a.max_concurrent}`]],
      ['sharing', a.models.includes('*') ? 'all installed models' : a.models.join(', ')],
      ['pool', `${a.pool_name || '?'} (${a.mode === 'tunnel' ? 'this machine dials out, no open port' : 'pool dials this machine'})`],
      ['pool fingerprint', h('span', { class: 'fp' }, fpFmt(a.pool_fp))],
      ['rules', [a.idle_only_s ? `only after ${Math.round(a.idle_only_s / 60)} idle min; ` : '', a.schedule ? `window ${a.schedule}; ` : '', a.allow_shard ? `sharding allowed${a.shard_mem ? ' up to ' + a.shard_mem + ' MB' : ''}` : 'no sharding']],
      ['give versus get', S.pool ? 'You also own a pool: see the Pool tab for what each key used.' : 'Give is shown above. What you use from the pool is on the pool owner\'s dashboard.'],
    ]));
  };
}

function joinView(v) {
  const invite = h('textarea', { placeholder: 'Paste the invite code (br1_...) or barnraise://join link', spellcheck: 'false' });
  const checked = h('div'), settings = h('div');
  let info = null, backends = [], sel = null;
  const trust = checkbox('The fingerprint matches what the pool owner told me, and I trust this pool', false);
  const name = h('input', { type: 'text', value: S.hostname, maxlength: '40' });
  const burl = h('input', { type: 'text', value: 'http://127.0.0.1:11434' });
  const modelBox = h('div'), allM = checkbox('Share every installed model', false);
  const conc = h('input', { type: 'number', value: '1', min: '1', max: '256' });
  const idleC = checkbox('Only serve when I am not using this computer', false);
  const idleM = h('input', { type: 'number', value: '5', min: '1' });
  const schC = checkbox('Only serve inside a time window', false);
  const s1 = h('input', { type: 'text', value: '22:00' }), s2 = h('input', { type: 'text', value: '07:00' });
  const shC = checkbox('Allow sharding (this machine may hold part of a large model)', false);
  const shM = h('input', { type: 'number', value: '0', min: '0' });
  const conn = h('select', {}, h('option', { value: 'tunnel' }, 'Dial out to the pool (no port opened here, recommended)'),
    h('option', { value: 'lan' }, 'Listen on my LAN (the pool connects to me)'));
  const port = h('input', { type: 'number', value: '8742', min: '1', max: '65535' });
  const portF = field('Port to listen on', port);
  conn.addEventListener('change', () => { portF.style.display = conn.value === 'lan' ? '' : 'none'; });
  portF.style.display = 'none';

  async function scan() {
    try { backends = await get('/api/backends?url=' + encodeURIComponent(burl.value)); } catch (e) { backends = []; showError(e.message); }
    sel = backends[0] || null;
    modelBox.textContent = '';
    if (!sel) { modelBox.append(h('div', { class: 'dim' }, 'No Ollama or llama.cpp answered at that address. Start it, then press Detect.')); return; }
    sel.models.forEach(m => {
      const c = checkbox(m, false); c.box.dataset.model = m; modelBox.append(c.el);
    });
    if (!sel.models.length) modelBox.append(h('div', { class: 'dim' }, 'The backend has no models installed.'));
  }
  let touched = false;
  burl.addEventListener('input', () => { touched = true; });
  async function auto() {
    try {
      const all = await get('/api/backends');
      if (all[0] && !touched) burl.value = all[0].url;
    } catch (e) { /* none found */ }
    await scan();
  }
  function drawChecked() {
    checked.textContent = '';
    if (!info) return;
    checked.append(h('div', { class: 'card' },
      h('div', {}, 'Pool: ', h('span', { class: 'on' }, info.pool_name || '(unnamed)')),
      h('div', {}, 'Address: ', info.urls.join(', ')),
      h('div', {}, 'Certificate fingerprint (this machine will talk only to a pool with this certificate):'),
      h('div', { class: 'fp' }, fpFmt(info.fingerprint)), trust.el));
    settings.textContent = '';
    settings.append(h('h2', {}, 'What to share'),
      h('div', { class: 'card' }, field('Name of this machine', name),
        field('Local model server', burl), btn('Detect', () => go(scan)),
        h('label', {}, 'Models'), modelBox, allM.el,
        field('Most requests at once', conc),
        idleC.el, field('Idle minutes before serving', idleM),
        schC.el, h('div', { class: 'grid2' }, field('From (HH:MM)', s1), field('Until (HH:MM)', s2)),
        shC.el, field('Memory cap for a shard (MB, 0 = no cap)', shM),
        field('How this machine connects', conn), portF,
        h('div', { class: 'row' }, btn('Join pool', () => go(async () => {
          if (!trust.box.checked) throw new Error('Confirm the pool fingerprint first.');
          const models = [...modelBox.querySelectorAll('input[data-model]')].filter(i => i.checked).map(i => i.dataset.model);
          await call('join', {
            invite: invite.value, name: name.value, backend: burl.value, models, all_models: allM.box.checked,
            max_concurrent: +conc.value, idle_minutes: idleC.box.checked ? +idleM.value : 0,
            schedule: schC.box.checked ? s1.value + '-' + s2.value : '', allow_shard: shC.box.checked,
            shard_mem: shC.box.checked ? +shM.value : 0, connection: conn.value, port: conn.value === 'lan' ? +port.value : 0,
          });
          tab = 'machine';
        })))));
    auto();
  }
  v.append(h('h2', {}, 'Join a pool'),
    h('div', { class: 'card' }, field('Invite', invite),
      h('div', { class: 'row' }, btn('Check invite', () => go(async () => {
        info = await call('join-inspect', { invite: invite.value }); drawChecked();
      })))),
    checked, settings);
  return null;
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
  const model = h('select', {});
  const input = h('textarea', { placeholder: 'Type a question and press Send', rows: '3' });
  const send = btn('Send', () => sendIt()), stop = btn('Stop', () => chat.abort && chat.abort.abort());
  const fresh = btn('New conversation', () => { chat.messages = []; box.textContent = ''; });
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
    const ans = bubble('assistant', ''), out = ans.querySelector('.txt');
    out.textContent = 'Waiting for a machine to answer...';
    let got = '', meta = null;
    chat.abort = new AbortController();
    try {
      const r = await fetch('/api/ask', { method: 'POST', signal: chat.abort.signal,
        headers: { 'Content-Type': 'application/json', 'X-CSRF-Token': csrf },
        body: JSON.stringify({ model: model.value, messages: chat.messages }) });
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
          if (d && d.content) { got += d.content; out.textContent = got; ans.scrollIntoView({ block: 'nearest' }); }
        }
      }
      if (!got) out.textContent = '(the machine sent no text)';
      chat.messages.push({ role: 'assistant', content: got });
      const p = meta && meta.prompt_tokens, c = meta && meta.completion_tokens;
      ans.append(h('div', { class: 'meta' }, meta
        ? `answered by ${meta.member || 'a machine'} \u00b7 ` + (p != null && c != null ? `${p} in + ${c} out = ${p + c} tokens` : 'token count not reported') + ` \u00b7 ${(meta.ms / 1000).toFixed(1)} s`
        : 'answer cut short'));
    } catch (e) {
      out.textContent = e.name === 'AbortError' ? (got || '(stopped)') : 'Could not get an answer: ' + e.message;
      ans.classList.add('failed');
      if (!got) chat.messages.pop();
    }
    chat.busy = false; send.style.display = ''; stop.style.display = 'none'; input.focus();
    setTimeout(poll, 400);
  }
  input.addEventListener('keydown', e => { if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); sendIt(); } });
  v.append(h('h2', {}, 'Ask'), total, keyBox,
    h('div', { class: 'card' }, h('div', { class: 'row' }, h('label', {}, 'Model'), model, fresh), box, input,
      h('div', { class: 'row' }, send, stop), status));
  loadModels();
  return () => {
    const k = S.ask; if (!k) return;
    total.textContent = k.role === 'owner' ? `Tokens used today with this app's key: ${k.tokens_today}` : `Tokens you used today through this app: ${k.tokens_today}`;
    keyBox.textContent = '';
    if (k.role === 'none') {
      keyBox.append(h('div', { class: 'card' }, 'Asking needs a pool. ', btn('Start a pool', () => { tab = 'pool'; ui.startForm = true; poll(); }), ' ', btn('Join a pool', () => { tab = 'machine'; poll(); })));
    } else if (k.needs_key) {
      const key = h('input', { type: 'text', placeholder: 'br-...', spellcheck: 'false', autocomplete: 'off' });
      keyBox.append(h('div', { class: 'card' }, h('div', {}, 'The pool owner gives you a key (it starts with br-). Paste it once. It stays in this app\'s memory only and is gone when you close the app.'),
        field('Key', key), btn('Use this key', () => go(async () => { await call('ask-key', { key: key.value }); key.value = ''; await loadModels(); }))));
    }
    if (!model.options.length && !chat.busy) loadModels();
  };
}

function route() {
  if (!tab && !S.agent && !S.pool && !S.saved_pool) { show('welcome', v => { welcome(v); }); return; }
  if (!tab) tab = 'ask';
  if (tab === 'ask') show('ask', askView);
  else if (tab === 'machine') { if (S.agent) show('machine', machineView); else show('join', joinView); }
  else if (tab === 'invite') {
    if (S.pool) show('invite', inviteView);
    else show('invite-none', v => { v.append(h('h2', {}, 'Invite'), h('div', { class: 'card' }, 'Inviting people needs a pool. ', btn('Start a pool', () => { tab = 'pool'; poll(); }))); });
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
  if (S.pool) bits.push(`pool ${S.pool.pool}: ${S.pool.members.length} member(s)`);
  if (S.agent) bits.push(`this machine: ${S.agent.status}`);
  $('sub').textContent = bits.join('   ') || 'private LLM pools';
  if (S.pool_error) showError('Pool: ' + S.pool_error);
  if (S.agent_error) showError('Agent: ' + S.agent_error);
  route(); drawTabs();
}
poll(); setInterval(poll, 1500);
