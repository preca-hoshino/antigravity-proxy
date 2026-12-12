use super::*;
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::sync::RwLock;

pub struct Server {
    pub accounts: RwLock<Vec<Arc<Account>>>,
    pub slots: Semaphore,
    pub api: String,
    pub admin: String,
    pub root: PathBuf,
    pub cursor: AtomicUsize,
    pub settings: RwLock<Value>,
    pub logs: Mutex<VecDeque<Value>>,
    pub control: Mutex<()>,
}
impl Server {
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
// Only restart previously ready accounts. Never probe a pending login in a loop.
pub async fn supervise(s: &Server) {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        for a in s.accounts.read().await.clone() {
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
async fn status(s: &Server) -> Value {
    let mut rows = vec![];
    for a in s.accounts.read().await.clone() {
        let st = a.stats.lock().await;
        rows.push(json!({"account":a.id,"email":a.email.lock().await.clone(),"busy":a.worker.try_lock().is_err(),"disabled":a.home.join("disabled").exists(),"models":a.models.lock().await.clone(),"reasoning_levels":a.levels.lock().await.clone(),"last":a.last.lock().await.clone(),"quota":a.quota.lock().await.clone(),"requests":st.requests,"failed":st.failed,"at":st.at,"measured":st.measured,"input":st.input,"output":st.output,"cached":st.cached,"thought":st.thought,"reads":st.reads,"thoughts":st.thoughts}));
    }
    json!({"accounts":rows,"settings":s.settings.read().await.clone(),"logs":s.logs.lock().await.clone(),"version":env!("CARGO_PKG_VERSION")})
}
async fn action(s: &App, v: Value) -> acp::Result<()> {
    let _guard = s.control.try_lock().map_err(|_| "管理操作正在进行")?;
    let id = v["account"].as_str().unwrap_or_default();
    let op = v["op"].as_str().ok_or("missing action")?;
    match op {
        "settings" => {
            let seconds = v["timeout"]
                .as_u64()
                .filter(|x| (30..=1800).contains(x))
                .ok_or("超时范围 30–1800 秒")?;
            if !matches!(v["strategy"].as_str(), Some("round_robin" | "priority")) {
                return Err("策略无效");
            }
            let cfg = json!({"strategy":v["strategy"],"timeout":seconds});
            std::fs::write(s.root.join("settings.json"), cfg.to_string())
                .map_err(|_| "配置保存失败")?;
            *s.settings.write().await = cfg;
        }
        "refresh" => refresh(s, id, true).await,
        "add" => {
            let mut list = s.accounts.write().await;
            if list.iter().any(|a| a.id.eq_ignore_ascii_case(id)) {
                return Err("账号已存在");
            }
            let a = Account::new(&s.root, id)?;
            std::fs::write(a.home.join("managed"), []).map_err(|_| "账号保存失败")?;
            list.push(a);
        }
        "enable" | "disable" | "remove" => {
            let a = s
                .accounts
                .read()
                .await
                .iter()
                .find(|a| a.id == id)
                .cloned()
                .ok_or("账号不存在")?;
            let mut worker = a.worker.try_lock().map_err(|_| "账号忙碌")?;
            let flag = a.home.join("disabled");
            match op {
                "remove" => {
                    std::fs::remove_file(a.home.join("managed"))
                        .map_err(|_| "环境变量账号请从 ACCOUNTS 移除")?;
                    s.accounts.write().await.retain(|x| x.id != id);
                }
                "disable" => std::fs::write(flag, []).map_err(|_| "停用失败")?,
                _ => {
                    if flag.exists() {
                        std::fs::remove_file(flag).map_err(|_| "启用失败")?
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
        _ => return Err("未知操作"),
    }
    s.log("PROXY", id, op).await;
    Ok(())
}
async fn control(State(s): State<App>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    if !auth(&h, &s.admin) {
        return error(401, "unauthorized");
    }
    match action(&s, v).await {
        Ok(()) => Json(status(&s).await).into_response(),
        Err(e) => error(400, e),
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
