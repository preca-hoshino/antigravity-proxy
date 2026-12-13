'use strict';
const $ = id => document.getElementById(id);
const show = (id,on) => $(id).classList.toggle('hidden',!on);
const all = selector => document.querySelectorAll(selector);
const fmt = n => n == null ? '—' : n.toLocaleString();
const time = seconds => seconds ? new Date(seconds*1000).toLocaleString() : '—';
let state, authorization, expanded=false, filter='ALL', cleared=0, connected=false, renderedMode=null;
const isHttp = () => (state?.settings?.mode || 'http') === 'http';
function add(parent,tag,text='',cls='') {
  const el=document.createElement(tag);
  el.className=cls; el.textContent=text; parent.append(el); return el;
}
function button(parent,label,click,cls='btn btn-outline btn-xs') {
  const b=add(parent,'button',label,cls);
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
async function control(op,account,params={},silent=false) {
  try {
    const r=await fetch('/api/control',{method:'POST',headers:{Authorization:authorization,'Content-Type':'application/json'},body:JSON.stringify({op,account,...params})});
    const data=await r.json(); if(!r.ok)throw Error(data.error.message);
    render(data); if(!silent)toast('操作已完成'); return data;
  } catch(e) {
    toast(e.message,true);
    if(state){
      $('mode-selector').value=state.settings.mode||'http';
      $('strategy-selector').value=state.settings.strategy;
    }
    return null;
  }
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
function openHttpAddModal() {
  const f=modal('添加 HTTP 账号');
  const tabs=add(f,'div','','modal-tabs');
  const tOauth=button(tabs,'Google OAuth 授权',()=>switchTab('oauth'),'modal-tab active');
  const tToken=button(tabs,'Refresh Token 导入',()=>switchTab('token'),'modal-tab');
  const body=add(f,'div','','cfg-section');

  async function renderOauth() {
    body.replaceChildren();
    add(body,'p','1. 在浏览器打开下方 Google 授权链接并完成同意授权；跳转后即使本地端口未监听，也请从地址栏复制完整回调 URL（或 code 参数）粘贴到下方。','help-text');
    const urlBox=add(body,'code','正在生成授权链接...','code-box');
    const actions=add(body,'div','','oauth-actions');
    const openLink=add(actions,'a','打开 Google 授权页','btn btn-outline btn-sm');
    openLink.target='_blank';openLink.rel='noopener noreferrer';openLink.href='#';
    let currentUrl='';
    button(actions,'复制授权链接',()=>currentUrl&&copy(currentUrl),'btn btn-outline btn-sm');
    async function loadUrl(){
      const res=await control('oauth_url','',{},true);
      if(res?.oauth_url){currentUrl=res.oauth_url;urlBox.textContent=currentUrl;openLink.href=currentUrl}
    }
    button(actions,'重新生成',loadUrl,'btn btn-ghost btn-sm');
    add(body,'label','2. 粘贴回调 URL 或授权 Code','field-label');
    const cbInput=add(body,'input','','input');
    cbInput.placeholder='http://localhost:8317/oauth-callback?code=... 或直接粘贴 code';
    cbInput.required=true;
    const submit=add(body,'button','完成授权并添加账号','btn btn-primary');
    f.onsubmit=async e=>{
      e.preventDefault();submit.disabled=true;
      const ok=await control('oauth_exchange','',{callback:cbInput.value});
      submit.disabled=false;
      if(ok)$('dialog').close();
    };
    loadUrl();
  }

  function renderToken() {
    body.replaceChildren();
    add(body,'label','Google Refresh Token','field-label');
    const tokInput=add(body,'input','','input');
    tokInput.placeholder='1//04...';tokInput.required=true;
    add(body,'label','Project ID（可选，留空自动探测）','field-label');
    const pidInput=add(body,'input','','input');
    pidInput.placeholder='cloudaicompanion-project-id';
    const submit=add(body,'button','验证并导入账号','btn btn-primary');
    tokInput.focus();
    f.onsubmit=async e=>{
      e.preventDefault();submit.disabled=true;
      const ok=await control('add_token','',{refresh_token:tokInput.value,project_id:pidInput.value});
      submit.disabled=false;
      if(ok)$('dialog').close();
    };
  }

  function switchTab(kind) {
    tOauth.classList.toggle('active',kind==='oauth');
    tToken.classList.toggle('active',kind==='token');
    if(kind==='oauth')renderOauth();else renderToken();
  }
  renderOauth();
}
$('btn-add-account').onclick=()=>{
  if(isHttp()){openHttpAddModal();return}
  const f=modal('添加 ACP 账号'); const input=add(f,'input','','input');
  input.placeholder='账号标识，例如 work-01';input.pattern='[A-Za-z0-9_\\-]{1,64}';input.required=true;
  add(f,'button','创建独立账号目录','btn btn-primary');input.focus();
  f.onsubmit=async e=>{e.preventDefault();const id=input.value;if(await control('add',id))loginHelp(modal('授权 · '+id),id)};
};
$('btn-settings').onclick=()=>{
  const f=modal('网关设置');add(f,'label','推理超时（30–1800 秒）','field-label');
  const input=add(f,'input','','input');Object.assign(input,{type:'number',required:true,min:30,max:1800,value:state.settings.timeout||600});
  let proxyInput=null;
  if(isHttp()){
    add(f,'label','HTTP 出站代理（支持 HTTP / SOCKS5，留空沿用 config.toml / 环境变量）','field-label');
    proxyInput=add(f,'input','','input');
    proxyInput.placeholder=state.http_info?.config_proxy||'例如 http://127.0.0.1:7890 或 socks5://127.0.0.1:1080';
    proxyInput.value=state.settings.http_proxy||'';
  }
  add(f,'p',isHttp()
    ?'HTTP 模式调度策略：智能混合按健康分与最近使用排序，轮询依次分配，优先级按账号文件顺序分配。'
    :'ACP 模式调度策略：轮询依次分配，优先级按账号配置顺序分配。每个账号最多同时处理一轮。');
  const url=location.origin+'/v1';button(f,'复制 Base URL · '+url,()=>copy(url));
  add(f,'p','凭据与监听地址由服务环境变量配置。统计从本次启动开始，仅汇总已报告的 Token。','muted');
  add(f,'button','保存','btn btn-primary');
  f.onsubmit=async e=>{
    e.preventDefault();
    const payload={...state.settings,timeout:input.valueAsNumber};
    if(proxyInput)payload.http_proxy=proxyInput.value.trim();
    if(await control('settings',null,payload))$('dialog').close();
  };
};
$('mode-selector').onchange=e=>control('mode',null,{mode:e.target.value});
$('strategy-selector').onchange=e=>control('settings',null,{...state.settings,strategy:e.target.value});
$('btn-reset-cooldowns').onclick=()=>control('reset_cooldown','');
const identityName=a=>a.email||a.account;
const resetDate=new Intl.DateTimeFormat('zh-CN',{month:'numeric',day:'numeric',hour:'2-digit',minute:'2-digit',hourCycle:'h23'});
function resetLabel(value){
  if(!value)return '';
  const date=new Date(typeof value==='number'&&value<1e12?value*1000:value);
  return Number.isNaN(date.getTime())?'':resetDate.format(date);
}
function quotaGroups(parent,quotas){
  const groups=new Map();
  for(const q of quotas||[]){
    if(!Number.isFinite(q.left))continue;
    const group=q.group||'模型配额';
    if(!groups.has(group))groups.set(group,[]);
    groups.get(group).push(q);
  }
  if(!groups.size)add(parent,'div','暂无配额数据，请刷新账号。','muted');
  for(const [group,items] of groups){
    const section=add(parent,'section','','usage-group');
    add(section,'h3',group);
    for(const q of items){
      const used=Math.min(100,Math.max(0,(1-q.left)*100));
      const label=String(q.name||q.window||'配额').replace(/ Limit Remaining$/i,'').replace(/^Five Hour$/i,'5-Hour');
      const reset=resetLabel(q.reset);
      const line=add(section,'div','','usage-line');
      add(line,'span',label+(reset?' · 重置于 '+reset:''));
      const value=add(line,'div');add(value,'strong',Math.round(used)+'%');add(value,'span',' 已用');
      const track=add(section,'div','','usage-track');track.title=used.toFixed(1)+'% 已用';
      add(track,'div').style.width=used+'%';
    }
  }
}
function details(a) {
  const f=modal(identityName(a));
  const summaryParts=isHttp()
    ?[a.disabled?'已停用':a.last?.status||'待刷新',a.extra?.health_score!=null?'健康分 '+Math.round(a.extra.health_score):null,a.extra?.project_id?'Project: '+a.extra.project_id:'无 Project ID','已计量 '+a.measured+' 轮']
    :[a.email?a.account:null,a.disabled?'已停用':a.last?.status||'待授权','已计量 '+a.measured+' 轮'];
  add(f,'div',summaryParts.filter(Boolean).join(' · '),'muted');
  quotaGroups(f,a.quota);
  const stats=add(f,'details','','usage-extra');add(stats,'summary','用量与模型 · '+a.models.length+' 个模型');
  add(stats,'p','输入 '+fmt(a.measured?a.input:null)+' · 输出 '+fmt(a.measured?a.output:null)+' · 缓存读取 '+fmt(a.reads?a.cached:null)+' · 推理 '+fmt(a.thoughts?a.thought:null));
  add(stats,'p',a.models.join(' / ')||'未发现模型','muted');
  const manage=add(f,'details','','usage-extra');
  if(isHttp()){
    add(manage,'summary','账号配置与冷却');
    add(manage,'label','Project ID','field-label');
    const row=add(manage,'div','','cfg-inline');
    const pid=add(row,'input','','input');pid.value=a.extra?.project_id||'';pid.placeholder='cloudaicompanion-project-id';
    button(row,'保存',()=>control('set_project',a.account,{project_id:pid.value}));
    button(row,'重新探测',()=>control('rediscover_project',a.account));
    const cdEntries=Object.entries(a.extra?.cooldowns||{});
    if(cdEntries.length){
      const nowMs=Date.now();
      const cdText=cdEntries.map(([k,exp])=>k.split('|').pop()+': '+Math.max(0,Math.ceil((exp-nowMs)/1000))+'s').join(' · ');
      add(manage,'p','当前冷却：'+cdText,'warn-banner');
    }
    button(manage,'重置冷却与健康分',()=>control('reset_cooldown',a.account));
    button(manage,'移除 HTTP 账号',async()=>{if(confirm('从 HTTP 账号列表移除 '+a.account+'？')&&await control('remove',a.account))$('dialog').close()},'btn btn-danger-ghost btn-xs');
  }else{
    add(manage,'summary','账号授权与管理');loginHelp(manage,a.account);
    button(manage,'从面板移除（保留目录）',async()=>{if(confirm('从管理列表移除 '+a.account+'？')&&await control('remove',a.account))$('dialog').close()});
  }
}
const bucket=q=>String(q.window||q.name||q.group||'未分类');
const color=p=>p==null?'muted':p<15?'rose':p<40?'amber':'emerald';
const pct=p=>p==null?'—':Math.round(p)+'%';
function bar(parent,p,cls){
  add(add(parent,'div','',cls),'div','','pool-bar-fill bg-'+color(p)).style.width=Math.min(100,Math.max(0,p||0))+'%';
}
function quota(a,key){
  const rows=(a.quota||[]).filter(q=>bucket(q)===key);
  return rows.length?100*rows.reduce((n,q)=>n+q.left,0)/rows.length:null;
}
let windows=[];
function metrics(accounts){
  const grid=$('pool-grid');grid.replaceChildren();
  windows=[...new Set(accounts.flatMap(a=>(a.quota||[]).map(bucket)))].slice(0,2);
  function card(label,value,sub,p){
    const box=add(grid,'div','','pool-card');const top=add(box,'div','','pool-card-top');
    top.onclick=()=>$('btn-toggle-all-metrics').click();add(top,'div',label,'pool-card-label');
    const row=add(top,'div','','pool-card-value-row');add(row,'span',value,'pool-card-value text-'+color(p));add(row,'span',sub,'pool-card-sub');
    bar(box,p,'pool-bar-track');return expanded?add(box,'div','','pool-card-details'):null;
  }
  for(let i=0;i<2;i++){
    const key=windows[i],title=key||['短周期','长周期'][i];$('window'+i).textContent=title+' 剩余';
    const available=accounts.filter(a=>!a.disabled&&quota(a,key)!=null);
    const p=available.length?available.reduce((n,a)=>n+quota(a,key),0)/available.length:null;
    const body=card(title+' 配额池',pct(p),available.length?available.length+' 个账号 · 平均剩余':'暂无数据',p);
    if(body)for(const a of accounts){const row=add(body,'div','','pool-mini-row');const n=quota(a,key);add(row,'span',identityName(a),'pool-mini-name');bar(row,n,'pool-mini-track');add(row,'span',pct(n),'pool-mini-reset')}
  }
  const ready=accounts.filter(a=>!a.disabled&&!a.busy&&(a.models.length||isHttp()&&a.last?.status==='ready')).length;
  const body=card('账号健康与模型目录',ready+'/'+accounts.length,new Set(accounts.flatMap(a=>a.models)).size+' 个上游模型',100*ready/(accounts.length||1));
  const sum=k=>accounts.reduce((n,a)=>n+a[k],0);
  if(body)for(const [k,label,n] of [['requests','请求'],['failed','失败'],['input','输入','measured'],['output','输出','measured'],['cached','缓存读取','reads'],['thought','推理','thoughts']]){
    const row=add(body,'div','','kv-item');add(row,'span',label,'kv-key');add(row,'span',fmt(n&&!sum(n)?null:sum(k)),'kv-val');
  }
}
function tables(){
  const rows=$('accounts-table-body'),models=$('models-table-body'),catalog=new Map();rows.replaceChildren();models.replaceChildren();
  for(const a of state.accounts){
    for(const m of a.models){if(!catalog.has(m))catalog.set(m,[]);const tiers=a.reasoning_levels?.[m];
      const label=tiers?.length?tiers.join(', '):'未报告';
      const groups=catalog.get(m);
      let group=groups.find(g=>g.label===label);
      if(!group){group={label,ids:[]};groups.push(group)}
      group.ids.push(identityName(a))}
    if(![a.account,a.email].join(' ').toLowerCase().includes($('find-account').value.toLowerCase()))continue;
    const tr=add(rows,'tr','','account-row');const cell=()=>add(tr,'td');
    tr.classList.toggle('is-disabled',a.disabled);tr.onclick=e=>{if(!e.target.closest('button,label,input'))details(a)};
    const identity=add(cell(),'div','','identity-cell');add(identity,'div',identityName(a).slice(0,2).toUpperCase(),'avatar');
    const meta=add(identity,'div','','identity-meta');const name=add(meta,'div',identityName(a),'identity-email');
    const badgeStatus=a.disabled?'已停用':a.busy?'处理中':a.last?.status||(isHttp()?'待刷新':'待授权');
    const badgeTone=a.disabled?'muted':a.busy?'amber':badgeStatus==='冷却中'?'amber':(a.models.length||badgeStatus==='ready')?'emerald':'rose';
    add(name,'span',badgeStatus,'badge badge-'+badgeTone);
    const subParts=[a.email&&a.email!==a.account?a.account:null,a.models.length+' 模型',a.requests+' 请求 / '+a.failed+' 失败'];
    if(isHttp()&&a.extra?.health_score!=null)subParts.push('健康 '+Math.round(a.extra.health_score));
    add(meta,'div',subParts.filter(Boolean).join(' · '),'identity-id');
    for(let i=0;i<2;i++){
      const key=windows[i],p=quota(a,key);const box=add(cell(),'div','','quota-cell');
      if(p==null){add(box,'span','—','quota-reset');continue}
      const top=add(box,'div','','quota-top');add(top,'span',pct(p),'text-'+color(p));
      const reset=a.quota.find(q=>bucket(q)===key)?.reset;
      if(reset)add(top,'span',resetLabel(reset),'quota-reset');bar(box,p,'quota-track');
    }
    cell().textContent=time(a.at);const actions=add(cell(),'div','','actions-cell');
    const toggle=add(actions,'label','','switch');const input=add(toggle,'input');input.type='checkbox';input.checked=!a.disabled;input.disabled=a.busy;input.setAttribute('aria-label','启用 '+a.account);add(toggle,'span','','slider');
    input.onchange=async()=>{input.disabled=true;if(!await control(a.disabled?'enable':'disable',a.account))tables()};
    button(actions,'↻',()=>control('refresh',a.account)).disabled=a.disabled||a.busy;
    button(actions,'详情',()=>details(a));
  }
  $('stat-models-count').textContent=catalog.size;
  for(const [model,groups] of catalog){if(!model.toLowerCase().includes($('find-model').value.toLowerCase()))continue;
    for(const {label,ids} of groups){
      const tr=add(models,'tr');add(tr,'td',model);add(tr,'td',label);add(tr,'td',ids.join(', '));
      button(add(tr,'td'),'复制 ID',()=>copy(model));
    }
  }
  for(const body of [rows,models])if(!body.children.length)add(add(body,'tr'),'td','暂无匹配数据 · 请检查账号授权或刷新目录','empty-cell').colSpan=body===rows?5:4;
}
function logs(){
  const out=$('logs-content'),follow=out.scrollHeight-out.clientHeight-out.scrollTop<30;
  out.replaceChildren();for(const l of state.logs){if(l.seq<=cleared||filter!=='ALL'&&l.cat!==filter)continue;
    const row=add(out,'div','','log-line');add(row,'span',time(l.time),'log-time');add(row,'span',l.cat,'log-cat log-cat-'+l.cat);add(row,'span',[l.account,l.message].filter(Boolean).join(' · '));}
  if(follow)out.scrollTop=out.scrollHeight;
}
function syncStrategyOptions(mode) {
  if(renderedMode===mode)return;
  renderedMode=mode;
  const sel=$('strategy-selector');
  const opts=mode==='http'
    ?[['hybrid','策略：智能混合'],['round_robin','策略：轮询'],['priority','策略：优先级']]
    :[['round_robin','策略：轮询'],['priority','策略：优先级']];
  sel.replaceChildren();
  for(const [val,label] of opts){const o=add(sel,'option',label);o.value=val}
}
function render(data){
  state=data;const a=data.accounts;show('login-view',false);show('app-shell',true);
  const mode=data.settings.mode||'http';
  $('app-version').textContent='v'+data.version;
  $('app-transport').textContent=(mode==='http'?'HTTP':'ACP')+' · SSE';
  $('mode-selector').value=mode;
  syncStrategyOptions(mode);
  $('strategy-selector').value=data.settings.strategy;
  show('btn-reset-cooldowns',mode==='http');
  $('stat-total-accounts').textContent=a.length;$('stat-ready-accounts').textContent=a.filter(x=>!x.disabled&&!x.busy&&(x.models.length||mode==='http'&&x.last?.status==='ready')).length;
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
      for(const f of frames)if(f.startsWith('data: ')){if(!connected){connected=true;cleared=0}render(JSON.parse(f.slice(6)))}}
  }catch{if(!connected)break}
  if(!connected)break;$('app-transport').textContent='重连中';await new Promise(resolve=>setTimeout(resolve,3500));}
  $('dialog').close();show('app-shell',false);show('login-view',true);$('login-submit').disabled=false;$('login-error').textContent='连接失败，请检查管理密码及网络';show('login-error',true);
};
