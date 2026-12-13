mod account;
mod acp;
mod chat;
mod cli;
mod config;
mod console;
mod logger;
mod proxy;
mod upstream;

use account::manager::AccountManager;
use account::storage::{AccountStorage, AntigravityAccount};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chat::{Event, Turn};
use clap::Parser;
use cli::{AccountSubcommands, Cli, Commands, ConfigSubcommands, ServeArgs};
use colored::Colorize;
use comfy_table::{presets::UTF8_FULL, Cell, Color, Row, Table};
use config::{build_http_client, AppConfig};
use console::{Account, Server};
use proxy::routes_openai::{
    chat_completions as http_chat_completions, list_models as http_list_models, AppState,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::{collections::BTreeSet, env, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, Mutex, RwLock, Semaphore},
    time::timeout,
};
use tower_http::cors::CorsLayer;
use upstream::headers::generate_fingerprint;
use upstream::oauth::{
    exchange_code, generate_auth_url, get_project_id, get_user_email, refresh_access_token,
};
use upstream::transform::SensitiveWordMatcher;

type App = Arc<Server>;

fn auth(h: &HeaderMap, key: &str) -> bool {
    h.get("authorization")
        .and_then(|x| x.to_str().ok())
        .and_then(|x| x.strip_prefix("Bearer "))
        == Some(key)
}

fn error(code: u16, msg: &str) -> Response {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(json!({"error":{"message":msg,"type":if code==400{"invalid_request_error"}else{"server_error"}}})),
    )
        .into_response()
}

async fn models(State(s): State<App>, h: HeaderMap) -> Response {
    if !auth(&h, &s.api) {
        return error(401, "unauthorized");
    }
    if s.mode().await == "http" {
        let discovered = s.http_state.account_manager.models_catalog().await;
        if discovered.is_empty() {
            return http_list_models().await;
        }
        return Json(json!({
            "object": "list",
            "data": discovered.iter().map(|id| json!({
                "id": id,
                "object": "model",
                "created": 0,
                "owned_by": "antigravity"
            })).collect::<Vec<_>>()
        }))
        .into_response();
    }
    let mut ids = BTreeSet::new();
    for a in s.accounts.read().await.iter() {
        ids.extend(a.models.lock().await.clone());
    }
    Json(json!({
        "object": "list",
        "data": ids.iter().map(|id| json!({
            "id": id,
            "object": "model",
            "created": 0,
            "owned_by": "antigravity"
        })).collect::<Vec<_>>()
    }))
    .into_response()
}

async fn execute_acp(s: &Server, mut t: Turn, tx: &mpsc::Sender<Event>) -> acp::Result<Value> {
    let started = std::time::Instant::now();
    let _permit = s.slots.try_acquire().map_err(|_| "queue full")?;
    let order = s.order().await;
    let (a, mut worker) = timeout(Duration::from_secs(15), async {
        loop {
            let mut found = false;
            for a in &order {
                if a.models.lock().await.contains(&t.model) {
                    found = true;
                    if let Ok(w) = a.worker.try_lock() {
                        if !a.models.lock().await.contains(&t.model) {
                            continue;
                        }
                        return Ok((a, w));
                    }
                }
            }
            if !found {
                return Err("model unavailable");
            }
            tokio::time::sleep(Duration::from_millis(100)).await
        }
    })
    .await
    .map_err(|_| "queue timeout")??;
    let mut ag = timeout(
        Duration::from_secs(45),
        acp::Agent::acquire(&mut worker, &a.home),
    )
    .await
    .map_err(|_| "start timeout")??;
    let seconds = s.settings.read().await["timeout"].as_u64().unwrap_or(600);
    let result = tokio::select! {
        _ = tx.closed() => Err("disconnected"),
        res = timeout(Duration::from_secs(seconds), ag.run(&mut t, tx)) =>
            res.unwrap_or(Err("generation timeout")).and_then(|r| t.end(r)),
    };
    if matches!(result, Err("disconnected" | "closed")) {
        s.log(
            "PROXY",
            &a.id,
            &format!(
                "下游连接已断开，取消请求 · {} ms",
                started.elapsed().as_millis()
            ),
        )
        .await;
        let _ = timeout(Duration::from_secs(2), ag.cancel()).await;
        return Err("disconnected");
    }
    a.record(s, &result).await;
    match &result {
        Ok(end) => {
            *a.last.lock().await = json!({"status":end["reason"],"usage":end["usage"]});
            if matches!(
                timeout(Duration::from_secs(4), ag.close()).await,
                Ok(Ok(()))
            ) {
                *worker = Some(ag)
            }
        }
        Err(e) => {
            *a.last.lock().await = json!({"status":e});
            let _ = timeout(Duration::from_secs(2), ag.cancel()).await;
        }
    }
    result
}

fn sse(body: Body) -> Response {
    Response::builder()
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap()
}

async fn chat(State(s): State<App>, h: HeaderMap, Json(v): Json<Value>) -> Response {
    if !auth(&h, &s.api) {
        return error(401, "unauthorized");
    }
    if s.mode().await == "http" {
        return http_chat_completions(State(s.http_state.clone()), Json(v)).await;
    }

    let t = match Turn::parse(&v) {
        Ok(t) => t,
        Err(e) => return error(400, e),
    };
    let usage = v["stream_options"]["include_usage"] == true;
    let mut base = json!({
        "id": format!("chatcmpl-{}", uuid::Uuid::new_v4().simple()),
        "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        "model": t.model
    });
    let (tx, mut rx) = mpsc::channel(64);
    let s_exec = s.clone();
    tokio::spawn(async move {
        let ev = match execute_acp(&s_exec, t, &tx).await {
            Ok(end) => Event::End(end),
            Err(e) => Event::Error(e),
        };
        let _ = tx.send(ev).await;
    });
    // Preserve HTTP errors during setup, but don't leave slow SSE clients idle indefinitely.
    let mut first = if v["stream"] == true {
        timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap_or(None)
    } else {
        rx.recv().await
    };
    if let Some(Event::Error(e)) = first {
        return error(
            match e {
                "unsupported model option" => 400,
                "model unavailable" => 404,
                "queue timeout" | "queue full" => 503,
                _ => 502,
            },
            e,
        );
    }
    if v["stream"] != true {
        let mut text = String::new();
        loop {
            match first.take() {
                Some(Event::Text(x)) => text.push_str(&x),
                Some(Event::End(end)) => {
                    text.push_str(end["tail"].as_str().unwrap());
                    let mut msg = json!({"role":"assistant","content":text});
                    if end["reason"] == "tool_calls" {
                        msg["tool_calls"] = end["calls"].clone()
                    }
                    base["object"] = json!("chat.completion");
                    base["choices"] =
                        json!([{"index":0,"message":msg,"finish_reason":end["reason"]}]);
                    if !end["usage"].is_null() {
                        base["usage"] = end["usage"].clone()
                    }
                    return Json(base).into_response();
                }
                Some(Event::Error(e)) => return error(502, e),
                None => return error(502, "stream lost"),
            };
            first = rx.recv().await
        }
    }
    base["object"] = json!("chat.completion.chunk");
    if usage {
        base["usage"] = Value::Null
    }
    sse(Body::from_stream(async_stream::stream! {
        let chunk = |d: Value, r: Value| {
            let mut c = base.clone();
            c["choices"] = json!([{"index":0,"delta":d,"finish_reason":r}]);
            format!("data: {c}\n\n")
        };
        yield Ok::<_, std::convert::Infallible>(chunk(json!({"role":"assistant"}), Value::Null));
        while first.is_none() {
            match timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(event) => {
                    first = event;
                    break;
                }
                Err(_) => yield Ok(": ping\n\n".into()),
            }
        }
        loop {
            match first.take() {
                Some(Event::Text(x)) => yield Ok(chunk(json!({"content":x}), Value::Null)),
                Some(Event::End(mut e)) => {
                    if e["tail"] != "" {
                        yield Ok(chunk(json!({"content":e["tail"]}), Value::Null));
                    }
                    for (i, c) in e["calls"].as_array_mut().unwrap().iter_mut().enumerate() {
                        c["index"] = json!(i);
                        yield Ok(chunk(json!({"tool_calls":[c]}), Value::Null));
                    }
                    yield Ok(chunk(json!({}), e["reason"].clone()));
                    if usage && !e["usage"].is_null() {
                        let mut u = base.clone();
                        u["choices"] = json!([]);
                        u["usage"] = e["usage"].clone();
                        yield Ok(format!("data: {u}\n\n"));
                    }
                    yield Ok("data: [DONE]\n\n".into());
                    break;
                }
                ev => {
                    let msg = if let Some(Event::Error(e)) = ev { e } else { "stream lost" };
                    yield Ok(format!("data: {}\n\n", json!({"error":{"message":msg}})));
                    break;
                }
            }
            loop {
                match timeout(Duration::from_secs(15), rx.recv()).await {
                    Ok(e) => {
                        first = e;
                        break;
                    }
                    Err(_) => yield Ok(": ping\n\n".into()),
                }
            }
        }
    }))
}

fn load_acp_accounts(
    root: &std::path::Path,
) -> Result<Vec<Arc<Account>>, Box<dyn std::error::Error>> {
    let mut names: Vec<String> = env::var("ACCOUNTS")
        .unwrap_or_else(|_| "default".into())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let mut managed = vec![];
    for item in std::fs::read_dir(root)? {
        let item = item?;
        if item.file_type()?.is_dir() && item.path().join("managed").is_file() {
            managed.push(item.file_name().to_string_lossy().into_owned())
        }
    }
    managed.sort();
    names.extend(managed);
    let mut accounts: Vec<Arc<Account>> = vec![];
    for id in names {
        if accounts.iter().any(|a| a.id.eq_ignore_ascii_case(&id)) {
            continue;
        }
        accounts.push(Account::new(root, &id)?);
    }
    Ok(accounts)
}

fn resolve_http_accounts_path(
    args: &ServeArgs,
    cfg: &AppConfig,
    data_dir: &std::path::Path,
) -> PathBuf {
    if let Some(ref path) = args.accounts {
        return path.clone();
    }
    if let Ok(path) = env::var("HTTP_ACCOUNTS_FILE") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    if cfg.server.accounts_file != "antigravity-accounts.json" {
        return PathBuf::from(&cfg.server.accounts_file);
    }
    let legacy = PathBuf::from("antigravity-accounts.json");
    if legacy.exists() {
        return legacy;
    }
    data_dir.join("http-accounts.json")
}

async fn run_serve(
    args: ServeArgs,
    cli_log_level: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let api = env::var("AG_API_KEY")?;
    let admin = env::var("AG_WEB_PASSWORD")?;
    if api.len() < 16 || admin.len() < 16 || api == admin {
        return Err("set distinct credentials (16+ chars)".into());
    }

    let data_dir = PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "./data".into()));
    let root = data_dir.join("accounts");
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let data_dir = root.parent().unwrap_or(&root).to_path_buf();

    let config_path = args
        .config
        .clone()
        .or_else(|| env::var("AG_CONFIG").ok().map(PathBuf::from))
        .unwrap_or_else(|| {
            let local = PathBuf::from("config.toml");
            if local.exists() {
                local
            } else {
                let in_data = data_dir.join("config.toml");
                if in_data.exists() {
                    in_data
                } else {
                    local
                }
            }
        });
    let mut cfg = AppConfig::load_or_create(&config_path);
    let level = cli_log_level.as_deref().unwrap_or(&cfg.server.log_level);
    let broadcaster = logger::init_logger(level, cli_log_level.is_some())?;

    let settings_path = data_dir.join("settings.json");
    let legacy_settings = root.join("settings.json");
    let raw_settings: Option<Value> = std::fs::read(&settings_path)
        .ok()
        .or_else(|| std::fs::read(&legacy_settings).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());

    let default_mode = args
        .mode
        .clone()
        .or_else(|| {
            raw_settings
                .as_ref()
                .and_then(|v| v["mode"].as_str().map(str::to_owned))
        })
        .or_else(|| env::var("AG_MODE").ok())
        .filter(|m| matches!(m.as_str(), "http" | "acp"))
        .unwrap_or_else(|| "http".to_string());

    let mut initial_settings = raw_settings.unwrap_or_else(|| {
        json!({
            "mode": default_mode,
            "strategy": cfg.rotation.strategy,
            "timeout": (cfg.retry.default_timeout_ms / 1000).clamp(30, 1800),
            "http_proxy": cfg.server.proxy.clone().unwrap_or_default(),
        })
    });
    if let Some(obj) = initial_settings.as_object_mut() {
        obj.entry("mode".to_string())
            .or_insert_with(|| json!(default_mode));
        if args.mode.is_some() {
            obj.insert("mode".to_string(), json!(default_mode));
        }
        obj.entry("strategy".to_string())
            .or_insert_with(|| json!(cfg.rotation.strategy));
        obj.entry("timeout".to_string())
            .or_insert_with(|| json!((cfg.retry.default_timeout_ms / 1000).clamp(30, 1800)));
        obj.entry("http_proxy".to_string())
            .or_insert_with(|| json!(cfg.server.proxy.clone().unwrap_or_default()));
    }

    let settings_proxy = initial_settings["http_proxy"].as_str().unwrap_or("");
    let client = build_http_client(Some(settings_proxy), &cfg)?;

    let accounts_path = resolve_http_accounts_path(&args, &cfg, &data_dir);
    cfg.server.accounts_file = accounts_path.to_string_lossy().to_string();
    if let Some(s) = initial_settings["strategy"].as_str() {
        cfg.rotation.strategy = s.to_string();
    }

    let config_arc = Arc::new(cfg);
    let storage = AccountStorage::new(&accounts_path);
    let account_manager = Arc::new(AccountManager::new(
        storage,
        config_arc.clone(),
        client.clone(),
    ));
    let sensitive_words = SensitiveWordMatcher::new(&config_arc.features.sensitive_words)?;

    let http_state = Arc::new(AppState {
        account_manager,
        config: config_arc.clone(),
        broadcaster,
        sensitive_words,
    });

    let acp_accounts = load_acp_accounts(&root)?;

    let s = Arc::new(Server {
        accounts: RwLock::new(acp_accounts),
        http_state,
        slots: Semaphore::new(16),
        api,
        admin,
        root,
        settings_path,
        cursor: Default::default(),
        settings: RwLock::new(initial_settings),
        logs: Mutex::default(),
        control: Mutex::default(),
    });

    tokio::spawn(console::bridge_http_logs(s.clone()));

    let p = s.clone();
    tokio::spawn(async move {
        if p.mode().await == "http" {
            {
                let _guard = p.control.lock().await;
                console::refresh_http(&p, "").await;
            }
        } else {
            {
                let _guard = p.control.lock().await;
                console::refresh(&p, "", false).await;
            }
        }
        let s_acp = p.clone();
        tokio::spawn(async move { console::supervise(&s_acp).await });
        console::http_quota_loop(p).await;
    });

    let listen_addr = if args.host.is_some() || args.port.is_some() {
        let host = args.host.unwrap_or_else(|| config_arc.server.host.clone());
        let port = args.port.unwrap_or(config_arc.server.port);
        format!("{host}:{port}")
    } else if let Ok(listen) = env::var("LISTEN") {
        listen
    } else {
        format!("{}:{}", config_arc.server.host, config_arc.server.port)
    };

    let r = build_router(s.clone());

    println!(
        "{}",
        "=========================================================".bright_cyan()
    );
    println!(
        "  {}",
        format!(
            "ANTIGRAVITY PROXY v{} ({})",
            env!("CARGO_PKG_VERSION"),
            s.mode().await.to_uppercase()
        )
        .bold()
        .bright_green()
    );
    println!(
        "{}",
        "=========================================================".bright_cyan()
    );
    println!(
        "  {} http://{}/v1",
        "• OpenAI API Endpoint: ".bright_yellow(),
        listen_addr
    );
    println!(
        "  {} http://{}",
        "• Web Management UI:   ".bright_yellow(),
        listen_addr
    );
    println!(
        "  {} {}",
        "• HTTP Accounts File:  ".bright_yellow(),
        accounts_path.display().to_string().cyan()
    );
    println!(
        "{}",
        "=========================================================".bright_cyan()
    );

    axum::serve(tokio::net::TcpListener::bind(&listen_addr).await?, r).await?;
    Ok(())
}

fn build_router(s: App) -> Router {
    console::routes()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::disable())
        .layer(CorsLayer::permissive())
        .with_state(s)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let cmd = cli
        .command
        .unwrap_or_else(|| Commands::Serve(ServeArgs::default()));

    match cmd {
        Commands::Serve(args) => run_serve(args, cli.log_level).await?,

        Commands::Login { id } => {
            let root = PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "./data".into()))
                .join("accounts");
            std::fs::create_dir_all(&root)?;
            let root = root.canonicalize()?;
            let id = id.unwrap_or_else(|| "default".to_string());
            let a = Account::new(&root, &id).map_err(|e| e.to_string())?;
            let status = acp::command(&a.home)
                .args(["acp", "--login"])
                .status()
                .await?;
            std::process::exit(status.code().unwrap_or(1));
        }

        Commands::Account(args) => {
            let cfg = AppConfig::load_or_create(&args.config);
            let client = build_http_client(None, &cfg)?;
            let storage = AccountStorage::new(&args.file);

            match args.action {
                AccountSubcommands::List { json } => {
                    let accounts = storage.load_accounts();
                    if json {
                        println!("{}", serde_json::to_string_pretty(&accounts)?);
                        return Ok(());
                    }

                    if accounts.is_empty() {
                        println!(
                            "{}",
                            "No accounts configured yet. Use 'account add' to add one.".yellow()
                        );
                        return Ok(());
                    }

                    let mut table = Table::new();
                    table.load_preset(UTF8_FULL);
                    table.set_header(vec![
                        Cell::new("Email").fg(Color::Cyan),
                        Cell::new("Health").fg(Color::Green),
                        Cell::new("Project ID").fg(Color::Yellow),
                        Cell::new("Cool Down").fg(Color::Magenta),
                        Cell::new("Quotas Left").fg(Color::Blue),
                    ]);

                    let now = chrono::Utc::now().timestamp_millis();

                    for acc in accounts {
                        let health_color = if acc.health_score > 80.0 {
                            Color::Green
                        } else if acc.health_score > 50.0 {
                            Color::Yellow
                        } else {
                            Color::Red
                        };

                        let cd_str = if acc.disabled {
                            "Disabled".to_string()
                        } else if acc.cooldowns.is_empty() {
                            "Ready".to_string()
                        } else {
                            acc.cooldowns
                                .iter()
                                .filter(|(_, exp)| **exp > now)
                                .map(|(k, exp)| {
                                    format!(
                                        "{}: {}s",
                                        k.split('|').next_back().unwrap_or(""),
                                        (*exp - now) / 1000
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        };
                        let cd_display = if cd_str.is_empty() {
                            "Ready".to_string()
                        } else {
                            cd_str
                        };

                        let quota_summary = acc
                            .quota
                            .map(|qs| {
                                qs.iter()
                                    .take(3)
                                    .map(|q| {
                                        format!("{}: {:.0}%", q.group_name, q.get_percentage())
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" | ")
                            })
                            .unwrap_or_else(|| "N/A".to_string());

                        table.add_row(Row::from(vec![
                            Cell::new(&acc.email),
                            Cell::new(format!("{:.0}", acc.health_score)).fg(health_color),
                            Cell::new(acc.project_id.as_deref().unwrap_or("N/A")),
                            Cell::new(cd_display),
                            Cell::new(quota_summary),
                        ]));
                    }

                    println!("{table}");
                }

                AccountSubcommands::Add { token, oauth } => {
                    if let Some(refresh_token) = token {
                        println!("{}", "Exchanging refresh token for access token...".cyan());
                        let token_res = refresh_access_token(&client, &refresh_token).await?;
                        let email = get_user_email(&client, &token_res.access_token).await?;
                        let fp = generate_fingerprint(Some(&email));
                        let project_id =
                            get_project_id(&client, &token_res.access_token, &fp).await?;

                        let new_account = AntigravityAccount {
                            email: email.clone(),
                            refresh_token,
                            access_token: Some(token_res.access_token),
                            expires_at: Some(
                                chrono::Utc::now().timestamp_millis()
                                    + (token_res.expires_in * 1000),
                            ),
                            project_id: (!project_id.is_empty()).then_some(project_id),
                            health_score: 100.0,
                            last_used: 0,
                            token_usage: 0,
                            cooldowns: std::collections::HashMap::new(),
                            disabled: false,
                            fingerprint: Some(fp),
                            quota: None,
                        };

                        let mut accounts = storage.load_accounts();
                        accounts.retain(|a| a.email != email);
                        accounts.push(new_account);
                        storage.save_accounts(&accounts)?;

                        println!("{} Account added: {}", "✔".green(), email.bold());
                    } else if oauth {
                        let auth_port = 8317;
                        let auth_url = generate_auth_url(auth_port);

                        println!(
                            "{}",
                            "Starting temporary local OAuth listener on port 8317...".cyan()
                        );
                        println!("Please authorize Antigravity in your browser:");
                        println!("  {}", auth_url.bright_blue().underline());

                        let _ = open::that(&auth_url);

                        use axum::{extract::Query, routing::get, Router};
                        use std::sync::mpsc;

                        let (tx, rx) = mpsc::channel::<String>();
                        let tx_arc = Arc::new(std::sync::Mutex::new(Some(tx)));

                        let app = Router::new().route(
                            "/oauth-callback",
                            get({
                                let tx_clone = tx_arc.clone();
                                move |Query(params): Query<std::collections::HashMap<String, String>>| async move {
                                    if let Some(code) = params.get("code") {
                                        if let Some(tx) = tx_clone.lock().unwrap().take() {
                                            let _ = tx.send(code.clone());
                                        }
                                        "<h1>Authorization Successful!</h1><p>You can close this tab and return to the terminal.</p>"
                                    } else {
                                        "<h1>Authorization Failed!</h1>"
                                    }
                                }
                            }),
                        );

                        let listener =
                            tokio::net::TcpListener::bind(format!("127.0.0.1:{}", auth_port))
                                .await?;
                        let server_handle = tokio::spawn(async move {
                            let _ = axum::serve(listener, app).await;
                        });

                        println!("{}", "Waiting for browser OAuth callback...".yellow());
                        let code = rx.recv()?;
                        server_handle.abort();

                        let redirect_uri = format!("http://localhost:{}/oauth-callback", auth_port);
                        let token_res = exchange_code(&client, &code, &redirect_uri).await?;
                        let refresh_token = token_res
                            .refresh_token
                            .ok_or("No refresh token returned by Google")?;
                        let email = get_user_email(&client, &token_res.access_token).await?;
                        let fp = generate_fingerprint(Some(&email));
                        let project_id =
                            get_project_id(&client, &token_res.access_token, &fp).await?;

                        let new_account = AntigravityAccount {
                            email: email.clone(),
                            refresh_token,
                            access_token: Some(token_res.access_token),
                            expires_at: Some(
                                chrono::Utc::now().timestamp_millis()
                                    + (token_res.expires_in * 1000),
                            ),
                            project_id: (!project_id.is_empty()).then_some(project_id),
                            health_score: 100.0,
                            last_used: 0,
                            token_usage: 0,
                            cooldowns: std::collections::HashMap::new(),
                            disabled: false,
                            fingerprint: Some(fp),
                            quota: None,
                        };

                        let mut accounts = storage.load_accounts();
                        accounts.retain(|a| a.email != email);
                        accounts.push(new_account);
                        storage.save_accounts(&accounts)?;

                        println!(
                            "{} OAuth login successful! Added account: {}",
                            "✔".green(),
                            email.bold()
                        );
                    } else {
                        println!("Please provide either --oauth or --token <REFRESH_TOKEN>");
                    }
                }

                AccountSubcommands::Refresh { email } => {
                    let mut accounts = storage.load_accounts();
                    for acc in accounts.iter_mut() {
                        if let Some(ref target) = email {
                            if acc.email != *target {
                                continue;
                            }
                        }

                        println!("Refreshing tokens and quota for {}...", acc.email.cyan());
                        if let Ok(token_res) =
                            refresh_access_token(&client, &acc.refresh_token).await
                        {
                            acc.access_token = Some(token_res.access_token.clone());
                            acc.expires_at = Some(
                                chrono::Utc::now().timestamp_millis()
                                    + (token_res.expires_in * 1000),
                            );

                            let fp = acc
                                .fingerprint
                                .clone()
                                .unwrap_or_else(|| generate_fingerprint(Some(&acc.email)));
                            if let Some(ref pid) = acc.project_id {
                                match upstream::quota::fetch_quota(
                                    &client,
                                    &token_res.access_token,
                                    &fp,
                                    pid,
                                )
                                .await
                                {
                                    Ok(quotas) => {
                                        println!("Fetched {} quotas", quotas.len());
                                        acc.quota = Some(quotas);
                                    }
                                    Err(e) => {
                                        eprintln!("Failed to fetch quota: {}", e);
                                    }
                                }
                            }
                        }
                    }
                    if let Err(e) = storage.save_accounts(&accounts) {
                        eprintln!("Failed to save accounts: {}", e);
                    }
                    println!("{} Quotas and tokens refreshed.", "✔".green());
                }

                AccountSubcommands::Remove { email } => {
                    let mut accounts = storage.load_accounts();
                    let len_before = accounts.len();
                    accounts.retain(|a| a.email != email);
                    if accounts.len() < len_before {
                        storage.save_accounts(&accounts)?;
                        println!("{} Removed account {}", "✔".green(), email.cyan());
                    } else {
                        println!("Account {} not found.", email.yellow());
                    }
                }

                AccountSubcommands::Reset { email } => {
                    let mut accounts = storage.load_accounts();
                    for acc in accounts.iter_mut() {
                        if let Some(ref target) = email {
                            if acc.email != *target {
                                continue;
                            }
                        }
                        acc.cooldowns.clear();
                        acc.health_score = 100.0;
                    }
                    storage.save_accounts(&accounts)?;
                    println!("{} Reset cooldowns and health score.", "✔".green());
                }
            }
        }

        Commands::Models(args) => {
            let cfg = AppConfig::load_or_create(&args.config);
            let client = build_http_client(None, &cfg)?;
            let storage = AccountStorage::new(&args.file);
            let accounts = storage.load_accounts();

            if accounts.is_empty() {
                println!(
                    "{}",
                    "No accounts configured yet. Use 'account add' to add one.".yellow()
                );
                return Ok(());
            }

            let mut all_results = Vec::new();

            for mut acc in accounts {
                if let Some(ref target) = args.email {
                    if acc.email != *target {
                        continue;
                    }
                }

                let now = chrono::Utc::now().timestamp_millis();
                let needs_refresh = match acc.expires_at {
                    Some(exp) => now + 60_000 >= exp,
                    None => true,
                };

                if needs_refresh || acc.access_token.is_none() {
                    if let Ok(token_res) = refresh_access_token(&client, &acc.refresh_token).await {
                        acc.access_token = Some(token_res.access_token);
                        acc.expires_at = Some(now + (token_res.expires_in * 1000));
                    }
                }

                let fp = acc
                    .fingerprint
                    .clone()
                    .unwrap_or_else(|| generate_fingerprint(Some(&acc.email)));
                if let (Some(token), Some(project_id)) = (&acc.access_token, &acc.project_id) {
                    if !args.json {
                        println!(
                            "Fetching upstream model catalog for {}...",
                            acc.email.cyan()
                        );
                    }
                    match upstream::quota::fetch_available_models_raw(
                        &client, token, &fp, project_id,
                    )
                    .await
                    {
                        Ok(res) => {
                            all_results.push((acc.email.clone(), res));
                        }
                        Err(e) => {
                            eprintln!(
                                "Failed to fetch upstream models for {}: {}",
                                acc.email.yellow(),
                                e
                            );
                        }
                    }
                }
            }

            if args.json {
                println!("{}", serde_json::to_string_pretty(&all_results)?);
                return Ok(());
            }

            for (email, res) in all_results {
                upstream::quota::print_models_summary_table(&email, &res);
            }
        }

        Commands::Config(args) => match args.action {
            ConfigSubcommands::Show => {
                let cfg = AppConfig::load_or_create(&args.file);
                println!("{}", toml::to_string_pretty(&cfg)?);
            }
            ConfigSubcommands::Set { key, value } => {
                println!("Config key: {}, value: {}", key, value);
            }
        },

        Commands::Test(args) => {
            println!("Testing proxy endpoint: {}", args.url.cyan());
            println!("Model: {}", args.model.green());

            let client = Client::new();
            let start = std::time::Instant::now();

            let payload = json!({
                "model": args.model,
                "messages": [
                    { "role": "user", "content": "Hello, please reply with 'Proxy works perfectly!'" }
                ],
                "stream": false
            });

            let mut req = client.post(&args.url).json(&payload);
            let key = args.api_key.or_else(|| env::var("AG_API_KEY").ok());
            if let Some(ref key) = key {
                if !key.is_empty() {
                    req = req.bearer_auth(key);
                }
            }

            match req.send().await {
                Ok(res) => {
                    let elapsed = start.elapsed();
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    if status.is_success() {
                        println!(
                            "{} Response ({:?}):\n{}",
                            "✔ Status 200 OK".green().bold(),
                            elapsed,
                            body
                        );
                    } else {
                        println!(
                            "{} Response: {}",
                            format!("✖ Status {}", status).red().bold(),
                            body
                        );
                    }
                }
                Err(e) => {
                    println!("{} Error: {}", "✖ Failed to connect".red().bold(), e);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn large_request_bodies_exceeding_2mib_are_accepted() {
        let dir = std::env::temp_dir().join(format!("ag-body-limit-{}", uuid::Uuid::new_v4()));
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
            broadcaster: Arc::new(logger::LogBroadcaster::new()),
            sensitive_words: SensitiveWordMatcher::new(&[]).unwrap(),
        });
        let server = Arc::new(Server {
            accounts: RwLock::new(vec![]),
            http_state,
            slots: Semaphore::new(4),
            api: "test-api-key".into(),
            admin: "test-admin-key".into(),
            root,
            settings_path: dir.join("settings.json"),
            cursor: Default::default(),
            settings: RwLock::new(json!({
                "mode": "acp",
                "strategy": "hybrid",
                "timeout": 600,
                "http_proxy": ""
            })),
            logs: Mutex::default(),
            control: Mutex::default(),
        });

        let app = build_router(server);
        let large_text = "x".repeat(3 * 1024 * 1024);

        let chat_req = Request::post("/v1/chat/completions")
            .header("authorization", "Bearer test-api-key")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "model": "claude-sonnet-4-5",
                    "messages": [],
                    "padding": large_text
                })
                .to_string(),
            ))
            .unwrap();
        let chat_res = app.clone().oneshot(chat_req).await.unwrap();
        assert_eq!(chat_res.status(), StatusCode::BAD_REQUEST);

        let control_req = Request::post("/api/control")
            .header("authorization", "Bearer test-admin-key")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "action": "unknown",
                    "padding": large_text
                })
                .to_string(),
            ))
            .unwrap();
        let control_res = app.oneshot(control_req).await.unwrap();
        assert_ne!(control_res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
