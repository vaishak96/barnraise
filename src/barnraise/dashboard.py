"""Status dashboard on 127.0.0.1. Same hardening pattern as trine: Host and Origin checks,
JSON-only POST, body cap, strict CSP, and the page renders everything with textContent."""

from __future__ import annotations

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit

from . import discover
from .pool import Pool

MAX_BODY = 4096
CSP = ("default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; "
       "connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'")

PAGE = """<!doctype html><html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1"><title>barnraise</title>
<style>
*{box-sizing:border-box}
html{background:#3a2a10}body{margin:0;display:flow-root;min-height:100vh;color:#fff;font:14px/1.5 system-ui,-apple-system,"Segoe UI",sans-serif;-webkit-font-smoothing:antialiased;
background:linear-gradient(180deg,#1d8fb8 0%,#16708f 45%,#3a2a10 100%)}
main{max-width:1080px;margin:32px auto;padding:clamp(24px,5vw,48px);border-radius:12px;
background:linear-gradient(180deg,rgba(34,14,0,.34),rgba(70,34,0,.30) 52%,rgba(160,120,48,.45));
box-shadow:inset 0 0 0 1px rgba(255,255,255,.14),0 24px 60px rgba(0,0,0,.25)}
h1{font:400 38px/1.1 "Instrument Serif",Georgia,serif;margin:0 0 6px;letter-spacing:.01em}
h2{font-size:11px;font-weight:600;text-transform:uppercase;letter-spacing:.14em;color:rgba(255,255,255,.68);
margin:34px 0 8px;padding-bottom:8px;border-bottom:1px solid rgba(255,255,255,.22)}
.warn{border:1px solid rgba(255,184,107,.6);background:rgba(255,184,107,.12);border-radius:6px;padding:10px 14px;margin:18px 0}
table{width:100%;border-collapse:collapse}th,td{text-align:left;padding:8px 10px;border-bottom:1px solid rgba(255,255,255,.16);vertical-align:top}
th{font-size:11px;font-weight:600;text-transform:uppercase;letter-spacing:.1em;color:rgba(255,255,255,.68)}
.bar{display:inline-block;width:80px;height:6px;border-radius:99px;background:rgba(255,255,255,.18);vertical-align:middle;overflow:hidden}
.bar i{display:block;height:100%;background:#ffb86b}.dim{color:rgba(255,255,255,.68)}.on{font-weight:600}
.off{text-decoration:line-through;color:rgba(255,255,255,.5)}
button{font:inherit;font-size:12px;color:#fff;background:rgba(255,255,255,.06);border:1px solid rgba(255,255,255,.3);border-radius:99px;padding:3px 12px;cursor:pointer}
button:hover{border-color:#fff;background:rgba(255,255,255,.16)}button:focus-visible{outline:2px solid #ffb86b;outline-offset:2px}
@media (max-width:700px){main{margin:0;border-radius:0}table{display:block;overflow-x:auto}th,td{white-space:nowrap}h1{font-size:30px}}
</style></head><body><main>
<h1 id="title">barnraise</h1><div class="dim" id="sub"></div>
<div class="warn">Members can read every prompt they serve. Use this pool only with people you trust.</div>
<h2>Members</h2><table id="members"></table>
<h2>Models</h2><table id="models"></table>
<h2>Usage per key (today, UTC)</h2><table id="keys"></table>
<h2>Seen on LAN, not joined</h2><div id="lan" class="dim">none</div>
</main><script>
const $=id=>document.getElementById(id);
function cell(tr,txt,cls,th){const c=document.createElement(th?'th':'td');c.textContent=String(txt);
 if(cls)c.className=cls;tr.appendChild(c);return c}
function row(t,cells,th){const r=document.createElement('tr');cells.forEach(c=>cell(r,c,'',th));t.appendChild(r);return r}
function bar(n,d){const s=document.createElement('span');s.className='bar';const i=document.createElement('i');
 i.style.width=(d?Math.min(100,100*n/d):0)+'%';s.appendChild(i);return s}
async function post(url,obj){await fetch(url,{method:'POST',headers:{'Content-Type':'application/json'},
 body:JSON.stringify(obj)});load()}
function btn(label,fn){const b=document.createElement('button');b.textContent=label;b.onclick=fn;return b}
async function load(){
 const d=await (await fetch('/api/state')).json();
 $('title').textContent='barnraise / '+d.pool;
 $('sub').textContent=d.members.length+' members, '+d.members.filter(m=>m.accepting).length+' accepting';
 const mt=$('members');mt.textContent='';
 row(mt,['member','status','own','load','latency','served','models',''],true);
 d.members.forEach(m=>{const r=row(mt,[m.name,m.accepting?'accepting':(m.healthy?'refusing: '+m.reason:'down: '+m.reason),
  m.own?'yes':'no','',m.latency_ms==null?'-':m.latency_ms+' ms',m.served.requests+' req / '+m.served.tokens+' tok',
  m.models.join(', '),'']);
  r.children[3].textContent='';r.children[3].appendChild(bar(m.in_flight,m.max_concurrent));
  r.children[3].appendChild(document.createTextNode(' '+m.in_flight+'/'+m.max_concurrent));
  r.children[0].className=m.accepting?'on':'off';
  r.children[7].appendChild(btn('remove',()=>{if(confirm('Remove '+m.name+'?'))post('/api/members/remove',{name:m.name})}))});
 const md=$('models');md.textContent='';row(md,['model','members','warm'],true);
 const by={};d.members.forEach(m=>m.models.forEach(x=>{by[x]=by[x]||{n:0,w:0};if(m.accepting)by[x].n++;
  if(m.accepting&&m.loaded.includes(x))by[x].w++}));
 Object.keys(by).sort().forEach(k=>row(md,[k,by[k].n,by[k].w]));
 const kt=$('keys');kt.textContent='';row(kt,['key','tokens today','requests today','quota','keep local','all-time tokens',''],true);
 d.keys.forEach(k=>{const q=(k.daily_tokens?k.daily_tokens+' tok':'no tok cap')+' / '+(k.daily_requests?k.daily_requests+' req':'no req cap');
  const r=row(kt,[k.name+(k.revoked?' (revoked)':''),k.tokens_today,k.requests_today,q,k.keep_local?'yes':'no',k.tokens_total,'']);
  if(!k.revoked)r.children[6].appendChild(btn('revoke',()=>post('/api/keys/revoke',{name:k.name})))});
 const lan=await (await fetch('/api/lan')).json();$('lan').textContent=lan.length?lan.map(x=>x.name+' @ '+x.host+':'+x.port).join(', '):'none';
}
load();setInterval(load,3000);
</script></body></html>"""


class DashHandler(BaseHTTPRequestHandler):
    pool: Pool
    port: int
    lan_cache: tuple[float, list] = (0.0, [])
    server_version = "barnraise-dash"

    def log_message(self, fmt, *args):
        pass

    def allowed_hosts(self) -> set[str]:
        return {f"127.0.0.1:{self.port}", f"localhost:{self.port}"}

    def reply(self, status: int, body: bytes, ctype: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Content-Security-Policy", CSP)
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def js(self, status: int, obj) -> None:
        self.reply(status, json.dumps(obj).encode(), "application/json")

    def guard(self) -> bool:
        if self.headers.get("Host", "") not in self.allowed_hosts():
            self.js(403, {"error": "bad Host header"})
            return False
        origin = self.headers.get("Origin")
        if origin is not None and origin.removeprefix("http://") not in self.allowed_hosts():
            self.js(403, {"error": "bad Origin header"})
            return False
        return True

    def do_GET(self):  # noqa: N802
        if not self.guard():
            return
        path = urlsplit(self.path).path
        if path == "/":
            self.reply(200, PAGE.encode(), "text/html; charset=utf-8")
        elif path == "/api/state":
            self.js(200, self.pool.snapshot())
        elif path == "/api/lan":
            self.js(200, self.lan())
        else:
            self.js(404, {"error": "not found"})

    def lan(self) -> list:
        import time
        ts, cached = DashHandler.lan_cache
        if time.time() - ts > 30:  # browse costs ~2 s; keep it off the request path
            DashHandler.lan_cache = (time.time(), cached)
            import threading
            threading.Thread(target=self._refresh_lan, daemon=True).start()
        return cached

    def _refresh_lan(self) -> None:
        import time
        joined = {m["url"] for m in self.pool.db.members()}
        seen = [s for s in discover.browse("agent", 2.0)
                if f"http://{s['host']}:{s['port']}" not in joined]
        DashHandler.lan_cache = (time.time(), seen)

    def do_POST(self):  # noqa: N802
        if not self.guard():
            return
        if self.headers.get("Origin") is None:
            return self.js(403, {"error": "Origin header required"})
        if self.headers.get("Content-Type", "").split(";")[0].strip().lower() != "application/json":
            return self.js(415, {"error": "Content-Type must be application/json"})
        try:
            n = int(self.headers.get("Content-Length", "0"))
            if not 0 <= n <= MAX_BODY:
                return self.js(413, {"error": "body too large"})
            data = json.loads(self.rfile.read(n) or b"{}")
            name = str(data["name"])[:80]
        except (ValueError, KeyError, TypeError):
            return self.js(400, {"error": "bad request"})
        path = urlsplit(self.path).path
        if path == "/api/members/remove":
            return self.js(200, {"ok": self.pool.db.remove_member(name)})
        if path == "/api/keys/revoke":
            return self.js(200, {"ok": self.pool.db.revoke_key(name)})
        self.js(404, {"error": "not found"})


def make_dashboard(pool: Pool, port: int) -> ThreadingHTTPServer:
    handler = type("D", (DashHandler,), {"pool": pool, "port": port, "lan_cache": (0.0, [])})
    srv = ThreadingHTTPServer(("127.0.0.1", port), handler)
    srv.daemon_threads = True
    return srv
