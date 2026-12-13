use super::*;
use crate::account::storage::AntigravityAccount;
use crate::config::build_http_client;
use crate::logger::ServerSseEvent;
use crate::proxy::routes_openai::AppState;
use crate::upstream::headers::generate_fingerprint;
use crate::upstream::oauth::{
    exchange_code, generate_auth_url, get_project_id, get_user_email, refresh_access_token,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::RwLock;

pub struct Server {
    pub accounts: RwLock<Vec<Arc<Account>>>,
    pub http_state: Arc<AppState>,
    pub slots: Semaphore,
    pub api: String,
    pub admin: String,
    pub root: PathBuf,
    pub settings_path: PathBuf,
    pub cursor: AtomicUsize,
    pub settings: RwLock<Value>,
    pub logs: Mutex<VecDeque<Value>>,
    pub control: Mutex<()>,
}

impl Server {
    pub async fn mode(&self) -> String {
        self.settings
            .read()
            .await
            .get("mode")
            .and_then(|v| v.as_str())
            .filter(|m| matches!(*m, "http" | "acp"))
            .unwrap_or("http")
            .to_string()
    }

    pub async fn order(&self) -> Vec<Arc<Account>> {
        let mut list = self.accounts.read().await.clone();
        let n = list.len();
        if n > 1 && self.settings.read().await["strategy"] == "round_robin" {
            list.rotate_left(self.cursor.fetch_add(1, Ordering::Relaxed) % n);
        }
        list
    }

    pub async fn log(&self, cat: &str, id: &str, message: &str) {
        let mut logs = self.logs.lock().await;
        if logs.len() == 150 {
            logs.pop_front();
        }
        let seq = logs.back().and_then(|x| x["seq"].as_u64()).unwrap_or(0) + 1;
        logs.push_back(json!({"seq":seq,"time":now(),"cat":cat,"account":id,"message":message}));
    }

    async fn save_settings(&self, cfg: Value) -> Result<(), String> {
        if let Some(parent) = self.settings_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&self.settings_path, cfg.to_string())
            .map_err(|_| "配置保存失败".to_string())?;
        *self.settings.write().await = cfg;
        Ok(())
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Default)]
pub struct Stats {
    requests: u64,
    failed: u64,
    at: u64,
    measured: u64,
    input: u64,
    output: u64,
    cached: u64,
    thought: u64,
    reads: u64,
    thoughts: u64,
}

pub struct Account {
    pub id: String,
    pub home: PathBuf,
    pub worker: Mutex<Option<acp::Agent>>,
    pub models: Mutex<Vec<String>>,
    pub last: Mutex<Value>,
    stats: Mutex<Stats>,
    quota: Mutex<Value>,
    levels: Mutex<Value>,
    email: Mutex<Option<String>>,
}

impl Account {
    pub fn new(root: &std::path::Path, id: &str) -> acp::Result<Arc<Self>> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("账号名只允许 1–64 个英文字母、数字、- 或 _");
        }
        let home = root.join(id);
        if home.is_symlink() {
            return Err("invalid directory");
        }
        acp::prepare(&home).map_err(|_| "创建账号目录失败")?;
        Ok(Arc::new(Self {
            id: id.into(),
            home,
            worker: Mutex::default(),
            models: Mutex::default(),
            last: Mutex::default(),
            stats: Mutex::default(),
            quota: Mutex::default(),
            levels: Mutex::default(),
            email: Mutex::default(),
        }))
    }

    async fn login_email(&self) -> Option<String> {
        let path = self
            .home
            .join(".gemini/antigravity-cli/antigravity-oauth-token");
        let bytes = tokio::fs::read(path).await.ok()?;
        let login: Value = serde_json::from_slice(&bytes).ok()?;
        let email = login.get("id_token_email")?.as_str()?.trim();
        (email.contains('@') && !email.chars().any(char::is_whitespace)).then(|| email.to_owned())
    }

    pub async fn record(&self, s: &Server, result: &acp::Result<Value>) {
        let mut st = self.stats.lock().await;
        st.at = now();
        st.requests += 1;
        let (cat, msg) = match result {
            Ok(end) => {
                let u = &end["usage"];
                if !u.is_null() {
                    st.measured += 1;
                    st.input += u["prompt_tokens"].as_u64().unwrap_or_default();
                    st.output += u["completion_tokens"].as_u64().unwrap_or_default();
                    if let Some(c) = u["prompt_tokens_details"]["cached_tokens"].as_u64() {
                        st.cached += c;
                        st.reads += 1
                    }
                    if let Some(t) = u["completion_tokens_details"]["reasoning_tokens"].as_u64() {
                        st.thought += t;
                        st.thoughts += 1
                    }
                }
                (
                    "METRICS",
                    format!(
                        "{} · {} in / {} out",
                        end["reason"], u["prompt_tokens"], u["completion_tokens"]
                    ),
                )
            }
            Err(e) => {
                st.failed += 1;
                ("PROXY", e.to_string())
            }
        };
        drop(st);
        s.log(cat, &self.id, &msg).await;
    }

    async fn quota(&self, s: &Server) {
        let mut cmd = acp::command(&self.home);
        let result = timeout(
            Duration::from_secs(30),
            cmd.args(["-p", "/usage", "--output-format", "json"])
                .output(),
        )
        .await;
        let mut buckets = vec![];
        if let Ok(Ok(out)) = result {
            if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                for g in v["command"]["data"]["groups"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    for b in g["buckets"].as_array().into_iter().flatten() {
                        if let Some(left) = b["remaining_fraction"].as_f64() {
                            buckets.push(json!({"group":g["name"],"name":b["name"],"window":b["window"],"left":left,"reset":b["reset_time"]}))
                        }
                    }
                }
            }
        }
        s.log(
            "QUOTA",
            &self.id,
            if buckets.is_empty() {
                "无配额数据"
            } else {
                "配额已更新"
            },
        )
        .await;
        *self.quota.lock().await = json!(buckets);
    }
}

pub async fn bridge_http_logs(s: Arc<Server>) {
    let mut rx = s.http_state.broadcaster.sender.subscribe();
    loop {
        match rx.recv().await {
            Ok(ServerSseEvent::Log(item)) => {
                let msg = item.message.trim();
                if let Some(rest) = msg.strip_prefix("[METRICS]") {
                    s.log("METRICS", "", rest.trim()).await;
                } else if let Some(rest) = msg.strip_prefix("[QUOTA]") {
                    s.log("QUOTA", "", rest.trim()).await;
                } else {
                    s.log("PROXY", "", msg).await;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

// Only restart previously ready accounts in ACP mode. Never probe a pending login in a loop.
pub async fn supervise(s: &Server) {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        if s.mode().await != "acp" {
            continue;
        }
        for a in s.accounts.read().await.clone() {
            if s.mode().await != "acp" {
                break;
            }
            let Ok(mut slot) = a.worker.try_lock() else {
                continue;
            };
            if a.home.join("disabled").exists()
                || a.models.lock().await.is_empty()
                || slot.as_mut().is_some_and(acp::Agent::alive)
            {
                continue;
            }
            *slot = None;
            let result = timeout(Duration::from_secs(45), async {
                let mut ag = acp::Agent::start(&a.home).await?;
                let models = ag.probe().await?;
                Ok::<_, &'static str>((ag, models))
            })
            .await
            .unwrap_or(Err("restart timeout"));
            match result {
                Ok((ag, (models, levels))) => {
                    *a.levels.lock().await = levels;
                    *slot = Some(ag);
                    *a.models.lock().await = models;
                    s.log("PROXY", &a.id, "ACP 进程已恢复").await;
                }
                Err(e) => {
                    if e == "check agy login" {
                        a.models.lock().await.clear();
                    }
                    *a.last.lock().await = json!({"status":e});
                    s.log("PROXY", &a.id, e).await;
                }
            }
        }
    }
}

pub async fn refresh(s: &Server, target: &str, quota: bool) {
    let accounts = s.accounts.read().await.clone();
    for a in accounts {
        if !target.is_empty() && target != a.id {
            continue;
        }
        let Ok(mut w) = a.worker.try_lock() else {
            s.log("PROXY", &a.id, "忙碌，跳过刷新").await;
            continue;
        };
        let email = a.login_email().await;
        if *a.email.lock().await != email {
            *w = None;
            *a.email.lock().await = email;
        }
        if a.home.join("disabled").exists() {
            continue;
        }
        let result = timeout(Duration::from_secs(45), async {
            let mut ag = acp::Agent::acquire(&mut w, &a.home).await?;
            let list = ag.probe().await?;
            *w = Some(ag);
            Ok::<_, &str>(list)
        })
        .await
        .unwrap_or(Err("probe timeout"));
        let msg = match result {
            Ok((list, levels)) => {
                *a.levels.lock().await = levels;
                *a.models.lock().await = list;
                "ready"
            }
            Err(e) => {
                a.models.lock().await.clear();
                e
            }
        };
        *a.last.lock().await = json!({"status":msg});
        s.log("AUTH", &a.id, msg).await;
        if quota && msg == "ready" {
            a.quota(s).await
        }
    }
}

pub async fn refresh_http(s: &Server, target: &str) {
    let target_opt = (!target.is_empty()).then_some(target);
    let results = s
        .http_state
        .account_manager
        .refresh_and_fetch_models_for(target_opt)
        .await;
    for (email, res) in results {
        match res {
            Ok(data) => {
                s.log(
                    "QUOTA",
                    &email,
                    &format!("已刷新 {} 个模型变体", data.models.len()),
                )
                .await;
            }
            Err(err) => {
                s.log("AUTH", &email, &err).await;
            }
        }
    }
}

pub async fn http_quota_loop(s: Arc<Server>) {
    let interval_ms = s.http_state.config.quota.refresh_interval_ms.max(30_000);
    let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
    loop {
        interval.tick().await;
        if s.mode().await == "http" {
            let _guard = s.control.lock().await;
            refresh_http(&s, "").await;
        }
    }
}

fn http_quota_buckets(
    acc: &AntigravityAccount,
    groups: &[crate::upstream::quota::QuotaGroupSummary],
) -> Vec<Value> {
    let mut buckets = Vec::new();
    for g in groups {
        if let Some(ref b) = g.five_hour {
            if let Some(left) = b.remaining_fraction {
                buckets.push(json!({
                    "group": g.display_name,
                    "name": if b.display_name.is_empty() { "5-Hour".to_string() } else { b.display_name.clone() },
                    "window": "5h",
                    "left": left,
                    "reset": b.reset_time,
                }));
            }
        }
        if let Some(ref b) = g.weekly {
            if let Some(left) = b.remaining_fraction {
                buckets.push(json!({
                    "group": g.display_name,
                    "name": if b.display_name.is_empty() { "Weekly".to_string() } else { b.display_name.clone() },
                    "window": "weekly",
                    "left": left,
                    "reset": b.reset_time,
                }));
            }
        }
    }
    if buckets.is_empty() {
        if let Some(ref qs) = acc.quota {
            for q in qs {
                let left = q
                    .remaining_fraction
                    .unwrap_or_else(|| (q.get_percentage() / 100.0).clamp(0.0, 1.0));
                buckets.push(json!({
                    "group": if q.group_name.is_empty() { "模型配额" } else { &q.group_name },
                    "name": q.model_id,
                    "window": "quota",
                    "left": left,
                    "reset": q.reset_time,
                }));
            }
        }
    }
    buckets
}

async fn status(s: &Server) -> Value {
    let mode = s.mode().await;
    let mut rows = vec![];
    if mode == "http" {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let accounts = s.http_state.account_manager.get_accounts().await;
        let rt_map = s.http_state.account_manager.runtime_snapshot().await;
        let busy_map = s.http_state.account_manager.busy_snapshot().await;
        for acc in accounts {
            let rt = rt_map.get(&acc.email).cloned().unwrap_or_default();
            let active_cooldowns: HashMap<String, i64> = acc
                .cooldowns
                .iter()
                .filter(|(_, exp)| **exp > now_ms)
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            let status_text = if acc.disabled {
                "已停用".to_string()
            } else if !active_cooldowns.is_empty() {
                "冷却中".to_string()
            } else if !rt.last_status.is_empty() {
                rt.last_status.clone()
            } else if acc.access_token.is_some() {
                "ready".to_string()
            } else {
                "待刷新".to_string()
            };
            let quota = http_quota_buckets(&acc, &rt.quota_groups);
            rows.push(json!({
                "account": acc.email,
                "email": acc.email,
                "busy": busy_map.get(&acc.email).copied().unwrap_or(0) > 0,
                "disabled": acc.disabled,
                "models": rt.models,
                "reasoning_levels": rt.reasoning_levels,
                "last": { "status": status_text, "usage": rt.last_usage },
                "quota": quota,
                "requests": rt.requests,
                "failed": rt.failed,
                "at": rt.at,
                "measured": rt.measured,
                "input": rt.input,
                "output": rt.output,
                "cached": rt.cached,
                "thought": rt.thought,
                "reads": rt.reads,
                "thoughts": rt.thoughts,
                "extra": {
                    "project_id": acc.project_id,
                    "health_score": acc.health_score,
                    "cooldowns": active_cooldowns,
                    "token_usage": acc.token_usage,
                }
            }));
        }
    } else {
        for a in s.accounts.read().await.clone() {
            let st = a.stats.lock().await;
            rows.push(json!({
                "account": a.id,
                "email": a.email.lock().await.clone(),
                "busy": a.worker.try_lock().is_err(),
                "disabled": a.home.join("disabled").exists(),
                "models": a.models.lock().await.clone(),
                "reasoning_levels": a.levels.lock().await.clone(),
                "last": a.last.lock().await.clone(),
                "quota": a.quota.lock().await.clone(),
                "requests": st.requests,
                "failed": st.failed,
                "at": st.at,
                "measured": st.measured,
                "input": st.input,
                "output": st.output,
                "cached": st.cached,
                "thought": st.thought,
                "reads": st.reads,
                "thoughts": st.thoughts
            }));
        }
    }

    json!({
        "accounts": rows,
        "settings": s.settings.read().await.clone(),
        "logs": s.logs.lock().await.clone(),
        "version": env!("CARGO_PKG_VERSION"),
        "http_info": {
            "config_proxy": s.http_state.config.server.proxy,
            "cooldown_ms": s.http_state.config.rotation.cooldown_ms,
            "max_attempts": s.http_state.config.retry.max_attempts,
        }
    })
}

async fn release_idle_acp_workers(s: &Server) {
    for a in s.accounts.read().await.clone() {
        if let Ok(mut w) = a.worker.try_lock() {
            *w = None;
        }
    }
}

fn parse_oauth_input(raw: &str) -> Result<(String, String), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入回调 URL 或授权 Code".to_string());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = url::Url::parse(trimmed).map_err(|_| "无效的回调 URL".to_string())?;
        let code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .filter(|c| !c.is_empty())
            .ok_or_else(|| "回调 URL 中未找到 code 参数".to_string())?;
        let redirect_uri = format!(
            "{}://{}{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or("localhost"),
            parsed.port().map(|p| format!(":{p}")).unwrap_or_default(),
            parsed.path()
        );
        Ok((code, redirect_uri))
    } else {
        Ok((
            trimmed.to_string(),
            "http://localhost:8317/oauth-callback".to_string(),
        ))
    }
}

async fn add_http_account_by_token(
    s: &Server,
    refresh_token: String,
    custom_project_id: Option<String>,
) -> Result<String, String> {
    let token_str = refresh_token.trim().to_string();
    if token_str.is_empty() {
        return Err("Refresh Token 不能为空".to_string());
    }
    let client = s.http_state.account_manager.client().await;
    let token_res = refresh_access_token(&client, &token_str).await?;
    let email = get_user_email(&client, &token_res.access_token).await?;
    let fp = generate_fingerprint(Some(&email));
    let project_id = match custom_project_id
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
    {
        Some(pid) => pid,
        None => get_project_id(&client, &token_res.access_token, &fp)
            .await
            .unwrap_or_default(),
    };

    let new_account = AntigravityAccount {
        email: email.clone(),
        refresh_token: token_str,
        access_token: Some(token_res.access_token),
        expires_at: Some(chrono::Utc::now().timestamp_millis() + (token_res.expires_in * 1000)),
        project_id: (!project_id.is_empty()).then_some(project_id),
        health_score: 100.0,
        last_used: 0,
        token_usage: 0,
        cooldowns: HashMap::new(),
        disabled: false,
        fingerprint: Some(fp),
        quota: None,
    };

    s.http_state
        .account_manager
        .add_or_update_account(new_account)
        .await?;
    refresh_http(s, &email).await;
    Ok(email)
}

async fn action(s: &Arc<Server>, v: Value) -> Result<Option<Value>, String> {
    let _guard = s
        .control
        .try_lock()
        .map_err(|_| "管理操作正在进行".to_string())?;
    let id = v["account"].as_str().unwrap_or_default();
    let op = v["op"]
        .as_str()
        .ok_or_else(|| "missing action".to_string())?;
    let current_mode = s.mode().await;

    match op {
        "mode" => {
            let next_mode = v["mode"]
                .as_str()
                .filter(|m| matches!(*m, "acp" | "http"))
                .ok_or_else(|| "模式无效（仅支持 acp / http）".to_string())?;
            if next_mode != current_mode {
                let mut cfg = s.settings.read().await.clone();
                cfg["mode"] = json!(next_mode);
                let strat = cfg["strategy"].as_str().unwrap_or("priority");
                if next_mode == "acp" && strat == "hybrid" {
                    cfg["strategy"] = json!("priority");
                }
                s.save_settings(cfg).await?;
                if next_mode == "http" {
                    release_idle_acp_workers(s).await;
                    let s_bg = s.clone();
                    tokio::spawn(async move {
                        let _g = s_bg.control.lock().await;
                        refresh_http(&s_bg, "").await;
                    });
                } else {
                    let s_bg = s.clone();
                    tokio::spawn(async move {
                        let _g = s_bg.control.lock().await;
                        refresh(&s_bg, "", false).await;
                    });
                }
                s.log(
                    "PROXY",
                    "",
                    &format!("已切换代理模式 -> {}", next_mode.to_uppercase()),
                )
                .await;
            }
            return Ok(None);
        }
        "settings" => {
            let seconds = v["timeout"]
                .as_u64()
                .filter(|x| (30..=1800).contains(x))
                .ok_or_else(|| "超时范围 30–1800 秒".to_string())?;
            let strategy = v["strategy"]
                .as_str()
                .ok_or_else(|| "策略无效".to_string())?;
            let valid_strategy = if current_mode == "http" {
                matches!(strategy, "hybrid" | "round_robin" | "priority")
            } else {
                matches!(strategy, "round_robin" | "priority")
            };
            if !valid_strategy {
                return Err("策略无效".to_string());
            }

            let http_proxy = v["http_proxy"].as_str().unwrap_or("").trim().to_string();
            let new_client = build_http_client(Some(&http_proxy), &s.http_state.config)?;
            s.http_state.account_manager.set_client(new_client).await;
            s.http_state
                .account_manager
                .set_strategy(strategy.to_string())
                .await;

            let cfg = json!({
                "mode": current_mode,
                "strategy": strategy,
                "timeout": seconds,
                "http_proxy": http_proxy,
            });
            s.save_settings(cfg).await?;
        }
        "refresh" => {
            if current_mode == "http" {
                refresh_http(s, id).await;
            } else {
                refresh(s, id, true).await;
            }
        }
        "oauth_url" => {
            let url = generate_auth_url(8317);
            return Ok(Some(json!({ "oauth_url": url })));
        }
        "oauth_exchange" => {
            let raw = v["callback"].as_str().unwrap_or_default();
            let (code, redirect_uri) = parse_oauth_input(raw)?;
            let client = s.http_state.account_manager.client().await;
            let token_res = exchange_code(&client, &code, &redirect_uri).await?;
            let refresh_token = token_res
                .refresh_token
                .ok_or_else(|| "Google 未返回 refresh_token（请确认授权同意页面）".to_string())?;
            let email = add_http_account_by_token(s, refresh_token, None).await?;
            s.log("AUTH", &email, "OAuth 授权添加账号成功").await;
            return Ok(None);
        }
        "add_token" => {
            let token = v["refresh_token"].as_str().unwrap_or_default().to_string();
            let project = v["project_id"].as_str().map(str::to_string);
            let email = add_http_account_by_token(s, token, project).await?;
            s.log("AUTH", &email, "通过 Refresh Token 添加账号成功")
                .await;
            return Ok(None);
        }
        "reset_cooldown" => {
            if id.is_empty() {
                s.http_state.account_manager.reset_all_cooldowns().await;
            } else {
                s.http_state.account_manager.reset_cooldown(id).await;
            }
        }
        "set_project" => {
            let project_id = v["project_id"].as_str().unwrap_or_default();
            if !s
                .http_state
                .account_manager
                .update_project_id(id, project_id)
                .await?
            {
                return Err("账号不存在".to_string());
            }
            refresh_http(s, id).await;
        }
        "rediscover_project" => {
            let accounts = s.http_state.account_manager.get_accounts().await;
            let acc = accounts
                .into_iter()
                .find(|a| a.email == id)
                .ok_or_else(|| "账号不存在".to_string())?;
            let client = s.http_state.account_manager.client().await;
            let token = match acc.access_token {
                Some(t) => t,
                None => {
                    refresh_access_token(&client, &acc.refresh_token)
                        .await?
                        .access_token
                }
            };
            let fp = acc
                .fingerprint
                .unwrap_or_else(|| generate_fingerprint(Some(&acc.email)));
            let new_pid = get_project_id(&client, &token, &fp).await?;
            if new_pid.is_empty() {
                return Err("未探测到 Project ID".to_string());
            }
            s.http_state
                .account_manager
                .update_project_id(id, &new_pid)
                .await?;
            refresh_http(s, id).await;
        }
        "add" => {
            if current_mode != "acp" {
                return Err("HTTP 模式请使用 OAuth 或 Refresh Token 添加账号".to_string());
            }
            let mut list = s.accounts.write().await;
            if list.iter().any(|a| a.id.eq_ignore_ascii_case(id)) {
                return Err("账号已存在".to_string());
            }
            let a = Account::new(&s.root, id).map_err(|e| e.to_string())?;
            std::fs::write(a.home.join("managed"), []).map_err(|_| "账号保存失败".to_string())?;
            list.push(a);
        }
        "enable" | "disable" | "remove" => {
            if current_mode == "http" {
                match op {
                    "remove" => {
                        if !s.http_state.account_manager.remove_account(id).await? {
                            return Err("账号不存在".to_string());
                        }
                    }
                    "disable" => {
                        if !s.http_state.account_manager.set_disabled(id, true).await? {
                            return Err("账号不存在".to_string());
                        }
                    }
                    _ => {
                        if !s.http_state.account_manager.set_disabled(id, false).await? {
                            return Err("账号不存在".to_string());
                        }
                        refresh_http(s, id).await;
                    }
                }
            } else {
                let a = s
                    .accounts
                    .read()
                    .await
                    .iter()
                    .find(|a| a.id == id)
                    .cloned()
                    .ok_or_else(|| "账号不存在".to_string())?;
                let mut worker = a.worker.try_lock().map_err(|_| "账号忙碌".to_string())?;
                let flag = a.home.join("disabled");
                match op {
                    "remove" => {
                        std::fs::remove_file(a.home.join("managed"))
                            .map_err(|_| "环境变量账号请从 ACCOUNTS 移除".to_string())?;
                        s.accounts.write().await.retain(|x| x.id != id);
                    }
                    "disable" => std::fs::write(flag, []).map_err(|_| "停用失败".to_string())?,
                    _ => {
                        if flag.exists() {
                            std::fs::remove_file(flag).map_err(|_| "启用失败".to_string())?
                        }
                    }
                }
                *worker = None;
                a.models.lock().await.clear();
                drop(worker);
                if op == "enable" {
                    refresh(s, id, true).await
                }
            }
        }
        _ => return Err("未知操作".to_string()),
    }
    s.log("PROXY", id, op).await;
    Ok(None)
}

async fn control(State(s): State<App>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    if !auth(&h, &s.admin) {
        return error(401, "unauthorized");
    }
    match action(&s, v).await {
        Ok(extra) => {
            let mut st = status(&s).await;
            if let (Some(obj), Some(ext)) = (
                st.as_object_mut(),
                extra.and_then(|e| e.as_object().cloned()),
            ) {
                for (k, v) in ext {
                    obj.insert(k, v);
                }
            }
            Json(st).into_response()
        }
        Err(e) => error(400, &e),
    }
}

async fn events(State(s): State<App>, h: HeaderMap) -> Response {
    if !auth(&h, &s.admin) {
        return error(401, "unauthorized");
    }
    sse(Body::from_stream(async_stream::stream! {
        loop {
            yield Ok::<_,std::convert::Infallible>(format!("data: {}\n\n",status(&s).await));
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    }))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            "/css/styles.css",
            get(|| async {
                (
                    [("content-type", "text/css")],
                    include_str!("../web/css/styles.css"),
                )
            }),
        )
        .route(
            "/js/app.js",
            get(|| async {
                (
                    [("content-type", "text/javascript")],
                    include_str!("../web/js/app.js"),
                )
            }),
        )
        .route("/api/control", post(control))
        .route("/api/sse", get(events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::manager::AccountManager;
    use crate::account::storage::AccountStorage;
    use crate::config::AppConfig;
    use crate::logger::LogBroadcaster;
    use crate::upstream::transform::SensitiveWordMatcher;
    use axum::http::Request;
    use tower::ServiceExt;

    fn test_server() -> (Arc<Server>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ag-dual-test-{}", uuid::Uuid::new_v4()));
        let root = dir.join("accounts");
        std::fs::create_dir_all(&root).unwrap();
        let config = Arc::new(AppConfig::default());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let manager = Arc::new(AccountManager::new(
            AccountStorage::new(dir.join("http-accounts.json")),
            config.clone(),
            client,
        ));
        let http_state = Arc::new(AppState {
            account_manager: manager,
            config,
            broadcaster: Arc::new(LogBroadcaster::new()),
            sensitive_words: SensitiveWordMatcher::new(&[]).unwrap(),
        });
        let server = Arc::new(Server {
            accounts: RwLock::new(vec![]),
            http_state,
            slots: Semaphore::new(4),
            api: "test-api-key-123456".into(),
            admin: "test-admin-key-123".into(),
            root,
            settings_path: dir.join("settings.json"),
            cursor: Default::default(),
            settings: RwLock::new(json!({
                "mode": "http",
                "strategy": "hybrid",
                "timeout": 600,
                "http_proxy": ""
            })),
            logs: Mutex::default(),
            control: Mutex::default(),
        });
        (server, dir)
    }

    #[tokio::test]
    async fn mode_switch_persists_and_adjusts_strategy() {
        let (s, dir) = test_server();
        assert_eq!(s.mode().await, "http");

        action(&s, json!({"op": "mode", "mode": "acp"}))
            .await
            .unwrap();
        assert_eq!(s.mode().await, "acp");
        assert_eq!(s.settings.read().await["strategy"], "priority");

        let saved: Value =
            serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(saved["mode"], "acp");

        action(&s, json!({"op": "mode", "mode": "http"}))
            .await
            .unwrap();
        assert_eq!(s.mode().await, "http");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn control_requires_admin_auth_and_parses_oauth_callback() {
        let (s, dir) = test_server();
        let app = routes().with_state(s.clone());
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/control")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"op":"refresh"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        let (code, uri) =
            parse_oauth_input("http://localhost:8317/oauth-callback?code=abc123&scope=email")
                .unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(uri, "http://localhost:8317/oauth-callback");

        let _ = std::fs::remove_dir_all(dir);
    }
}
