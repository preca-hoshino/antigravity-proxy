'use strict';
const $ = id => document.getElementById(id);
const show = (id,on) => $(id).classList.toggle('hidden',!on);
const all = selector => document.querySelectorAll(selector);
const fmt = n => n == null ? '—' : n.toLocaleString();
const time = seconds => seconds ? new Date(seconds*1000).toLocaleString() : '—';
let state, authorization, expanded=false, filter='ALL', cleared=0, connected=false;
function add(parent,tag,text='',cls='') {
  const el=document.createElement(tag);
  el.className=cls; el.textContent=text; parent.append(el); return el;
}
function button(parent,label,click) {
  const b=add(parent,'button',label,'btn btn-outline btn-xs');
  b.type='button'; b.onclick=click; return b;
}
function toast(msg,error=false) {
  const t=add($('toast-container'),'div',msg,error?'toast toast-err':'toast toast-ok');
  setTimeout(()=>t.remove(),4000);
}
async function copy(text) {
  try {await navigator.clipboard.writeText(text);toast('已复制')}
  catch {prompt('复制到剪贴板',text)}
}
async function control(op,account,params={}) {
  try {
    const r=await fetch('/api/control',{method:'POST',headers:{Authorization:authorization,'Content-Type':'application/json'},body:JSON.stringify({op,account,...params})});
    const data=await r.json(); if(!r.ok)throw Error(data.error.message);
    render(data); toast('操作已完成'); return true;
  } catch(e) {toast(e.message,true);if(state)$('strategy-selector').value=state.settings.strategy;return false}
}
function modal(title) {
  $('title').textContent=title; const f=$('form'); f.replaceChildren(); f.onsubmit=e=>e.preventDefault();
  if(!$('dialog').open)$('dialog').showModal();return f;
}
$('close').onclick=()=>$('dialog').close();
function loginHelp(f,id) {
  add(f,'p','在部署目录中执行官方 CLI 登录，完成后刷新账号。不要将授权凭据粘贴到控制台。');
  const cmd='docker compose exec antigravity-proxy antigravity-proxy login '+id;
  add(f,'code',cmd,'code-box');button(f,'复制登录命令',()=>copy(cmd));
}
$('btn-add-account').onclick=()=>{
  const f=modal('添加 ACP 账号'); const input=add(f,'input','','input');
  input.placeholder='账号标识，例如 work-01';input.pattern='[A-Za-z0-9_\\-]{1,64}';input.required=true;
  add(f,'button','创建独立账号目录','btn btn-primary');input.focus();
  f.onsubmit=async e=>{e.preventDefault();const id=input.value;if(await control('add',id))loginHelp(modal('授权 · '+id),id)};
};
$('btn-settings').onclick=()=>{
  const f=modal('网关设置');add(f,'label','推理超时（30–1800 秒）','field-label');
  const input=add(f,'input','','input');Object.assign(input,{type:'number',required:true,min:30,max:1800,value:state.settings.timeout});
  add(f,'p','调度策略：轮询依次分配，优先级按账号配置顺序分配。每个账号最多同时处理一轮。');
  const url=location.origin+'/v1';button(f,'复制 Base URL · '+url,()=>copy(url));
  add(f,'p','凭据与监听地址由服务环境变量配置。统计从本次启动开始，仅汇总已报告的 Token。','muted');
  add(f,'button','保存','btn btn-primary');f.onsubmit=async e=>{e.preventDefault();if(await control('settings',null,{...state.settings,timeout:input.valueAsNumber}))$('dialog').close()};
};
$('strategy-selector').onchange=e=>control('settings',null,{...state.settings,strategy:e.target.value});
function details(a) {
  const f=modal('账号 · '+a.account);
  add(f,'p','最近状态：'+(a.last?.status||'待授权')+' · 已计量 '+a.measured+' 轮');
  add(f,'p','输入 '+fmt(a.measured?a.input:null)+' · 输出 '+fmt(a.measured?a.output:null)+' · 缓存读取 '+fmt(a.reads?a.cached:null)+' · 推理 '+fmt(a.thoughts?a.thought:null));
  for(const q of a.quota||[])add(f,'p',[q.group,q.name,(q.left*100).toFixed(1)+'%',q.reset].filter(Boolean).join(' · '));
  add(f,'p',a.models.join(' / ')||'未发现模型','muted');loginHelp(f,a.account);
  button(f,'从面板移除（保留目录）',async()=>{if(confirm('从管理列表移除 '+a.account+'？')&&await control('remove',a.account))$('dialog').close()});
}
function metrics(accounts){
  const grid=$('pool-grid');grid.replaceChildren();
  for(const [key,label,count] of [['requests','请求次数'],['input','输入 Token','measured'],['output','输出 Token','measured'],['cached','缓存读取','reads'],['thought','推理 Token','thoughts']]){
    const card=add(grid,'article','','pool-card'); add(card,'div',label,'pool-card-label');
    const sum=k=>accounts.reduce((n,a)=>n+a[k],0);
    add(card,'div',fmt(count&&!sum(count)?null:sum(key)),'pool-card-value');
    add(card,'div',count?'已报告 '+sum(count)+' 轮':'失败 '+sum('failed')+' 次','pool-card-sub');
    if(expanded)for(const a of accounts)add(card,'div',a.account+' · '+fmt(count&&!a[count]?null:a[key]),'pool-card-details');
  }
}
function tables(){
  const rows=$('accounts-table-body'),models=$('models-table-body'),catalog=new Map();rows.replaceChildren();models.replaceChildren();
  for(const a of state.accounts){
    for(const m of a.models){if(!catalog.has(m))catalog.set(m,[]);catalog.get(m).push(a.account)}
    if(!a.account.toLowerCase().includes($('find-account').value.toLowerCase()))continue;
    const tr=add(rows,'tr','','account-row');const cell=()=>add(tr,'td');
    button(cell(),a.account,()=>details(a));const ready=a.models.length>0;
    add(cell(),'span',a.disabled?'已停用':a.busy?'处理中':a.last?.status||'待授权','badge badge-'+(a.disabled?'muted':a.busy?'amber':ready?'emerald':'rose'));
    const quota=cell(); if(!a.quota?.length)quota.textContent='—';
    for(const q of a.quota||[]){const label=add(quota,'div',[q.group,q.name,Math.round(q.left*100)+'%'].filter(Boolean).join(' · '));label.title=String(q.reset||'');const bar=add(quota,'div','','pool-bar-track');add(bar,'div','','pool-bar-fill').style.cssText='background:var(--emerald);width:'+Math.min(100,Math.max(0,q.left*100))+'%'}
    cell().textContent=a.requests+' / '+a.failed;cell().textContent=time(a.at);const actions=cell();
    button(actions,'详情',()=>details(a));button(actions,'刷新',()=>control('refresh',a.account)).disabled=a.disabled||a.busy;
    button(actions,a.disabled?'启用':'停用',()=>control(a.disabled?'enable':'disable',a.account)).disabled=a.busy;
  }
  $('stat-models-count').textContent=catalog.size;
  for(const [model,ids] of catalog){if(!model.toLowerCase().includes($('find-model').value.toLowerCase()))continue;
    const tr=add(models,'tr');add(tr,'td',model);add(tr,'td',ids.join(', '));button(add(tr,'td'),'复制 ID',()=>copy(model))}
  for(const body of [rows,models])if(!body.children.length)add(add(body,'tr'),'td','暂无匹配数据 · 请检查账号授权或刷新目录','empty-cell').colSpan=6;
}
function logs(){
  const out=$('logs-content'),follow=out.scrollHeight-out.clientHeight-out.scrollTop<30;
  out.replaceChildren();for(const l of state.logs){if(l.seq<=cleared||filter!=='ALL'&&l.cat!==filter)continue;
    const row=add(out,'div','','log-line');add(row,'span',time(l.time),'log-time');add(row,'span',l.cat,'log-cat log-cat-'+l.cat);add(row,'span',[l.account,l.message].filter(Boolean).join(' · '));}
  if(follow)out.scrollTop=out.scrollHeight;
}
function render(data){
  state=data;const a=data.accounts;show('login-view',false);show('app-shell',true);
  $('app-version').textContent='v'+data.version;$('strategy-selector').value=data.settings.strategy;
  $('stat-total-accounts').textContent=a.length;$('stat-ready-accounts').textContent=a.filter(x=>x.models.length&&!x.busy&&!x.disabled).length;
  $('last-updated').textContent=new Date().toLocaleTimeString();metrics(a);tables();logs();
}
for(const b of all('[data-view]'))b.onclick=()=>{for(const t of all('[data-view]')){show('view-'+t.dataset.view,b===t);t.classList.toggle('active',b===t)}};
for(const b of all('[data-filter]'))b.onclick=()=>{filter=b.dataset.filter;for(const t of all('[data-filter]'))t.classList.toggle('active',b===t);logs()};
$('find-account').oninput=$('find-model').oninput=tables;
$('btn-refresh-all').onclick=$('btn-refresh-models').onclick=()=>control('refresh');
$('btn-toggle-all-metrics').onclick=e=>{expanded=!expanded;e.target.textContent=expanded?'收起指标':'展开指标';metrics(state.accounts)};
$('btn-logs-clear').onclick=()=>{cleared=state.logs.at(-1)?.seq||0;logs()};
$('btn-logs-toggle').onclick=()=>$('logs-panel').classList.toggle('collapsed');
const output=$('logs-content');output.onscroll=()=>show('btn-logs-bottom',output.scrollHeight-output.clientHeight-output.scrollTop>30);
$('btn-logs-bottom').onclick=()=>output.scrollTop=output.scrollHeight;
$('logs-resizer').onpointerdown=e=>{const bar=e.target;bar.setPointerCapture(e.pointerId);bar.onpointermove=ev=>$('logs-panel').style.height=Math.min(innerHeight*.6,Math.max(80,innerHeight-ev.clientY))+'px';bar.onlostpointercapture=()=>bar.onpointermove=null};
const media=matchMedia('(prefers-color-scheme:dark)');
function theme(t){document.documentElement.classList.toggle('dark',t==='dark'||t==='system'&&media.matches);$('btn-theme').title='主题：'+t;localStorage.theme=t}
theme(localStorage.theme||'system');media.onchange=()=>theme(localStorage.theme);
$('btn-theme').onclick=()=>theme(({system:'light',light:'dark',dark:'system'})[localStorage.theme]);
$('btn-logout').onclick=()=>location.reload();$('toggle-login-visibility').onclick=()=>{const p=$('login-password');p.type=p.type==='password'?'text':'password'};
$('login-form').onsubmit=async e=>{
  e.preventDefault();authorization='Bearer '+$('login-password').value;e.target.reset();show('login-error',false);$('login-submit').disabled=true;
  while(true){try{
    const r=await fetch('/api/sse',{headers:{Authorization:authorization}});if(r.status===401){authorization=null;connected=false;break}if(!r.ok)throw Error();
    let pending='';const reader=r.body.pipeThrough(new TextDecoderStream()).getReader();
    for(;;){const {value,done}=await reader.read();if(done)break;pending+=value;const frames=pending.split('\n\n');pending=frames.pop();
      for(const f of frames)if(f.startsWith('data: ')){if(!connected){connected=true;cleared=0}$('app-transport').textContent='ACP · SSE';render(JSON.parse(f.slice(6)))}}
  }catch{if(!connected)break}
  if(!connected)break;$('app-transport').textContent='重连中';await new Promise(resolve=>setTimeout(resolve,3500));}
  $('dialog').close();show('app-shell',false);show('login-view',true);$('login-submit').disabled=false;$('login-error').textContent='连接失败，请检查管理密码及网络';show('login-error',true);
};
