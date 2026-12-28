/// Zero-build embedded Web & Phone Workbench HTML served directly from the pure-Rust binary.
pub const WEB_WORKBENCH_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Pi-Wm 纯 Rust 工作台</title>
<style>
:root{--bg:#0f172a;--panel:#1e293b;--border:#334155;--text:#f1f5f9;--muted:#94a3b8;--accent:#10b981;--danger:#ef4444;}
*{box-sizing:border-box}body{margin:0;font-family:-apple-system,BlinkMacSystemFont,"Microsoft YaHei",sans-serif;background:var(--bg);color:var(--text);display:flex;height:100vh}
aside{width:260px;background:var(--panel);border-right:1px solid var(--border);padding:14px;display:flex;flex-direction:column;gap:10px;overflow:auto}
main{flex:1;display:flex;flex-direction:column;overflow:hidden}
header{padding:12px 18px;border-bottom:1px solid var(--border);display:flex;gap:12px;align-items:center;justify-content:space-between}
.badge{background:#064e3b;color:#6ee7b7;padding:3px 8px;border-radius:999px;font-size:12px}
#chat{flex:1;overflow:auto;padding:18px;display:flex;flex-direction:column;gap:12px}
.msg{padding:12px 14px;border-radius:10px;max-width:860px;white-space:pre-wrap;line-height:1.55;border:1px solid var(--border)}
.msg.user{align-self:flex-end;background:#1d4ed8;border-color:#2563eb}
.msg.assistant{align-self:flex-start;background:var(--panel)}
.msg.tool{align-self:flex-start;background:#0b1220;font-family:Consolas,monospace;font-size:12px;color:#cbd5e1}
footer{padding:12px 18px;border-top:1px solid var(--border);display:flex;gap:10px}
input,textarea,button,select{background:#0b1220;color:var(--text);border:1px solid var(--border);border-radius:8px;padding:8px 10px;font:inherit}
textarea{flex:1;resize:none;height:52px}
button{cursor:pointer;background:var(--accent);color:#052e16;font-weight:600;border:none}
button.secondary{background:#334155;color:var(--text)}
.item{padding:8px 10px;border-radius:8px;cursor:pointer;border:1px solid transparent}
.item:hover,.item.active{background:#0f172a;border-color:var(--border)}
</style>
</head>
<body>
<aside>
  <h3 style="margin:0">Pi-Wm Rust</h3>
  <div class="badge">100% 纯 Rust 本地引擎</div>
  <input id="token" placeholder="粘贴网关访问令牌" />
  <button onclick="connect()">连接本机引擎</button>
  <hr style="border-color:var(--border);width:100%" />
  <div style="font-size:12px;color:var(--muted)">会话列表</div>
  <button class="secondary" onclick="createSession()">+ 新建会话</button>
  <div id="sessions"></div>
</aside>
<main>
  <header>
    <div><strong id="sessionTitle">未连接</strong> <span id="envBadge" style="color:var(--muted);font-size:12px"></span></div>
    <div style="display:flex;gap:8px">
      <button class="secondary" onclick="compactCurrent()">压缩记忆</button>
      <button class="secondary" onclick="cancelCurrent()">停止</button>
    </div>
  </header>
  <div id="chat"></div>
  <footer>
    <textarea id="prompt" placeholder="输入指令，按 Ctrl+Enter 发送..."></textarea>
    <button onclick="sendTurn()">发送</button>
  </footer>
</main>
<script>
let TOKEN = localStorage.getItem('wuming_rust_token') || new URLSearchParams(location.search).get('token') || '';
document.getElementById('token').value = TOKEN;
let SESSIONS = [], CURRENT_SESSION = null, WORKSPACES = [], WS = null;
async function api(path, opt={}) {
  const res = await fetch(path, {...opt, headers: {'Content-Type':'application/json','Authorization':'Bearer '+TOKEN, ...(opt.headers||{})}});
  if (!res.ok) throw new Error(await res.text());
  return res.json();
}
async function connect() {
  TOKEN = document.getElementById('token').value.trim();
  localStorage.setItem('wuming_rust_token', TOKEN);
  const h = await (await fetch('/health')).json();
  document.getElementById('envBadge').textContent = h.executionEnvironment.engine + ' · ' + h.executionEnvironment.terminalMode;
  WORKSPACES = (await api('/api/v1/workspaces')).workspaces || [];
  await reloadSessions();
  if (WS) WS.close();
  WS = new WebSocket((location.protocol==='https:'?'wss://':'ws://')+location.host+'/ws?token='+encodeURIComponent(TOKEN));
  WS.onmessage = (e) => {
    const m = JSON.parse(e.data);
    if (m.type === 'event' && m.event.type === 'run_finished' && CURRENT_SESSION) loadTranscript(CURRENT_SESSION.id);
  };
}
async function reloadSessions() {
  SESSIONS = (await api('/api/v1/sessions')).sessions || [];
  const el = document.getElementById('sessions');
  el.innerHTML = '';
  for (const s of SESSIONS) {
    const d = document.createElement('div');
    d.className = 'item' + (CURRENT_SESSION && CURRENT_SESSION.id===s.id ? ' active' : '');
    d.textContent = s.title + ' (' + s.revision + ')';
    d.onclick = () => selectSession(s);
    el.appendChild(d);
  }
  if (!CURRENT_SESSION && SESSIONS.length) selectSession(SESSIONS[0]);
}
async function selectSession(s) {
  CURRENT_SESSION = s;
  document.getElementById('sessionTitle').textContent = s.title;
  await loadTranscript(s.id);
  await reloadSessions();
}
async function loadTranscript(sid) {
  const data = await api('/api/v1/sessions/'+sid+'/transcript');
  const chat = document.getElementById('chat');
  chat.innerHTML = '';
  for (const it of data.items || []) {
    const d = document.createElement('div');
    d.className = 'msg ' + it.role;
    d.textContent = (it.toolName ? '['+it.toolName+']\n' : '') + it.content;
    chat.appendChild(d);
  }
  chat.scrollTop = chat.scrollHeight;
}
async function createSession() {
  if (!WORKSPACES.length) return alert('请先在桌面端或命令行绑定一个工作区目录');
  const r = await api('/api/v1/sessions', {method:'POST', body: JSON.stringify({workspaceId: WORKSPACES[0].id, title:'网页对话'})});
  CURRENT_SESSION = r.session;
  await reloadSessions();
}
async function sendTurn() {
  if (!CURRENT_SESSION) return;
  const p = document.getElementById('prompt');
  const text = p.value.trim(); if (!text) return;
  p.value = '';
  await api('/api/v1/sessions/'+CURRENT_SESSION.id+'/turns', {method:'POST', body: JSON.stringify({prompt:text})});
  await loadTranscript(CURRENT_SESSION.id);
}
async function compactCurrent() {
  if (!CURRENT_SESSION) return;
  await api('/api/v1/sessions/'+CURRENT_SESSION.id+'/compact', {method:'POST', body:'{}'});
  alert('会话记忆已压缩保存');
}
async function cancelCurrent() {
  if (!CURRENT_SESSION) return;
  await api('/api/v1/sessions/'+CURRENT_SESSION.id+'/cancel', {method:'POST', body:'{}'});
}
if (TOKEN) connect().catch(()=>{});
</script>
</body>
</html>"##;

pub const PHONE_WORKBENCH_HTML: &str = r##"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1" />
<title>Pi-Wm 手机远程接续</title>
<style>
body{margin:0;font-family:-apple-system,sans-serif;background:#0b1220;color:#f8fafc;padding:14px}
.card{background:#1e293b;border:1px solid #334155;border-radius:12px;padding:14px;margin-bottom:12px}
input,button,textarea{width:100%;padding:10px;border-radius:8px;border:1px solid #475569;background:#0f172a;color:#f8fafc;margin-top:8px;box-sizing:border-box}
button{background:#10b981;color:#052e16;font-weight:700;border:none}
.msg{padding:10px;border-radius:8px;margin-top:8px;background:#0f172a;white-space:pre-wrap;font-size:14px}
</style>
</head>
<body>
<h3 style="margin-top:0">Pi-Wm 手机接续（纯 Rust）</h3>
<div class="card" id="pairCard">
  <div>在电脑端确认配对后，粘贴配对令牌即可接续对话（不包含终端与模型密钥管理权限）：</div>
  <input id="ptoken" placeholder="手机配对令牌" />
  <button onclick="loadPhone()">进入手机工作台</button>
</div>
<div id="app" style="display:none">
  <div class="card">
    <select id="psel" onchange="loadChat()" style="width:100%;padding:10px;background:#0f172a;color:#fff;border-radius:8px"></select>
    <div id="pchat"></div>
    <textarea id="pinput" rows="3" placeholder="发送指令到电脑端执行..."></textarea>
    <button onclick="sendPhone()">发送</button>
  </div>
</div>
<script>
let PT = localStorage.getItem('wuming_phone_token') || '';
document.getElementById('ptoken').value = PT;
async function papi(path, opt={}) {
  const r = await fetch(path, {...opt, headers:{'Content-Type':'application/json','Authorization':'Bearer '+PT}});
  if (!r.ok) throw new Error(await r.text());
  return r.json();
}
async function loadPhone() {
  PT = document.getElementById('ptoken').value.trim();
  localStorage.setItem('wuming_phone_token', PT);
  const data = await papi('/api/v1/phone/sessions');
  document.getElementById('pairCard').style.display='none';
  document.getElementById('app').style.display='block';
  const sel = document.getElementById('psel'); sel.innerHTML='';
  for (const s of data.sessions || []) {
    const o = document.createElement('option'); o.value=s.id; o.textContent=s.title; sel.appendChild(o);
  }
  if (sel.value) loadChat();
}
async function loadChat() {
  const sid = document.getElementById('psel').value;
  const data = await papi('/api/v1/phone/sessions/'+sid+'/transcript');
  const el = document.getElementById('pchat'); el.innerHTML='';
  for (const it of data.items || []) {
    const d = document.createElement('div'); d.className='msg'; d.textContent='['+it.role+'] '+it.content; el.appendChild(d);
  }
}
async function sendPhone() {
  const sid = document.getElementById('psel').value;
  const inp = document.getElementById('pinput');
  if (!inp.value.trim()) return;
  await papi('/api/v1/phone/sessions/'+sid+'/turns', {method:'POST', body:JSON.stringify({prompt:inp.value})});
  inp.value=''; await loadChat();
}
if (PT) loadPhone().catch(()=>{});
</script>
</body>
</html>"##;
