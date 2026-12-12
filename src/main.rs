mod acp;
mod chat;
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chat::{Event, Turn};
use serde_json::{json, Value};
use std::{env, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, Mutex, Semaphore},
    time::timeout,
};
struct Account {
    home: PathBuf,
    worker: Mutex<Option<acp::Agent>>,
    models: Mutex<Vec<String>>,
    last: Mutex<Value>,
}
struct Server {
    accounts: Vec<Account>,
    slots: Semaphore,
    api: String,
    admin: String,
}
type App = Arc<Server>;
fn auth(h: &HeaderMap, key: &str) -> bool {
    h.get("authorization")
        .and_then(|x| x.to_str().ok())
        .and_then(|x| x.strip_prefix("Bearer "))
        == Some(key)
}
fn error(code: u16, msg: &str) -> Response {
    (StatusCode::from_u16(code).unwrap(),Json(json!({"error":{"message":msg,"type":if code==400{"invalid_request_error"}else{"server_error"}}}))).into_response()
}
async fn refresh(s: &Server) {
    for a in &s.accounts {
        if let Ok(mut w) = a.worker.try_lock() {
            let result = timeout(Duration::from_secs(45), async {
                let mut ag = acp::Agent::start(&a.home).await?;
                let list = ag.probe().await?;
                *w = Some(ag);
                Ok::<_, &str>(list)
            })
            .await
            .unwrap_or(Err("probe timeout"));
            match result {
                Ok(list) => {
                    *a.models.lock().await = list;
                    *a.last.lock().await = json!({"status":"ready"})
                }
                Err(e) => {
                    *w = None;
                    a.models.lock().await.clear();
                    *a.last.lock().await = json!({"status":e})
                }
            }
        }
    }
}
async fn status(s: &Server) -> Value {
    let mut rows = vec![];
    for a in &s.accounts {
        rows.push(json!({"account":a.home.file_name().unwrap().to_string_lossy(),"busy":a.worker.try_lock().is_err(),"models":a.models.lock().await.clone(),"last":a.last.lock().await.clone()}))
    }
    json!({"accounts":rows,"version":env!("CARGO_PKG_VERSION")})
}
async fn models(State(s): State<App>, h: HeaderMap) -> Response {
    if !auth(&h, &s.api) {
        return error(401, "unauthorized");
    }
    let mut ids = std::collections::BTreeSet::new();
    for a in &s.accounts {
        ids.extend(a.models.lock().await.clone())
    }
    Json(json!({"object":"list","data":ids.iter().map(|id|json!({"id":id,"object":"model","created":0,"owned_by":"antigravity"})).collect::<Vec<_>>()})).into_response()
}
async fn execute(s: &Server, mut t: Turn, tx: &mpsc::Sender<Event>) -> acp::Result<Value> {
    let _permit = s.slots.try_acquire().map_err(|_| "queue full")?;
    let (a, mut worker) = timeout(Duration::from_secs(15), async {
        loop {
            let mut found = false;
            for a in &s.accounts {
                if a.models.lock().await.contains(&t.model) {
                    found = true;
                    if let Ok(w) = a.worker.try_lock() {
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
    let mut ag = match worker.take() {
        Some(a) => a,
        None => timeout(Duration::from_secs(45), acp::Agent::start(&a.home))
            .await
            .map_err(|_| "start timeout")??,
    };
    let result = tokio::select! {_=tx.closed()=>Err("disconnected"),res=timeout(Duration::from_secs(600),ag.run(&mut t,tx))=>res.unwrap_or(Err("generation timeout")).and_then(|r|t.end(r))};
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
    let t = match Turn::parse(&v) {
        Ok(t) => t,
        Err(e) => return error(400, e),
    };
    let usage = v["stream_options"]["include_usage"] == true;
    let mut base = json!({"id":format!("chatcmpl-{}",uuid::Uuid::new_v4().simple()),"created":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),"model":t.model});
    let (tx, mut rx) = mpsc::channel(64);
    tokio::spawn(async move {
        let ev = match execute(&s, t, &tx).await {
            Ok(end) => Event::End(end),
            Err(e) => Event::Error(e),
        };
        let _ = tx.send(ev).await;
    });
    let mut first = rx.recv().await;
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
    sse(Body::from_stream(
        async_stream::stream! {let chunk=|d:Value,r:Value|{let mut c=base.clone();c["choices"]=json!([{"index":0,"delta":d,"finish_reason":r}]);format!("data: {c}\n\n")};yield Ok::<_,std::convert::Infallible>(chunk(json!({"role":"assistant"}),Value::Null));loop{match first.take(){Some(Event::Text(x))=>yield Ok(chunk(json!({"content":x}),Value::Null)),Some(Event::End(mut e))=>{if e["tail"]!=""{yield Ok(chunk(json!({"content":e["tail"]}),Value::Null))}for(i,c)in e["calls"].as_array_mut().unwrap().iter_mut().enumerate(){c["index"]=json!(i);yield Ok(chunk(json!({"tool_calls":[c]}),Value::Null))}yield Ok(chunk(json!({}),e["reason"].clone()));if usage&&!e["usage"].is_null(){let mut u=base.clone();u["choices"]=json!([]);u["usage"]=e["usage"].clone();yield Ok(format!("data: {u}\n\n"))}yield Ok("data: [DONE]\n\n".into());break},ev=>{let msg=if let Some(Event::Error(e))=ev{e}else{"stream lost"};yield Ok(format!("data: {}\n\n",json!({"error":{"message":msg}})));break}}loop{match timeout(Duration::from_secs(15),rx.recv()).await{Ok(e)=>{first=e;break},Err(_)=>yield Ok(": ping\n\n".into())}}}},
    ))
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root =
        PathBuf::from(env::var("DATA_DIR").unwrap_or_else(|_| "./data".into())).join("accounts");
    std::fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let mut accounts = vec![];
    for id in env::var("ACCOUNTS")
        .unwrap_or_else(|_| "default".into())
        .split(',')
    {
        if id.is_empty()
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err("invalid account".into());
        }
        let home = root.join(id);
        acp::prepare(&home)?;
        if env::args().nth(1).as_deref() == Some("login")
            && env::args().nth(2).unwrap_or_else(|| "default".into()) == id
        {
            let status = acp::command(&home)
                .args(["acp", "--login"])
                .status()
                .await?;
            std::process::exit(status.code().unwrap_or(1))
        }
        accounts.push(Account {
            home,
            worker: Mutex::new(None),
            models: Mutex::default(),
            last: Mutex::default(),
        })
    }
    if env::args().nth(1).is_some_and(|a| a != "serve") {
        return Err("usage: serve | login <configured account>".into());
    }
    let api = env::var("AG_API_KEY")?;
    let admin = env::var("AG_WEB_PASSWORD")?;
    if api.len() < 16 || admin.len() < 16 || api == admin {
        return Err("set distinct credentials (16+ chars)".into());
    }
    let s = Arc::new(Server {
        accounts,
        slots: Semaphore::new(16),
        api,
        admin,
    });
    let p = s.clone();
    tokio::spawn(async move { refresh(&p).await });
    let r=Router::new().route("/",get(||async{Html(include_str!("../web/index.html"))})).route("/healthz",get(||async{"ok"})).route("/v1/models",get(models)).route("/v1/chat/completions",post(chat)).route("/api/refresh",post(|State(s):State<App>,h:HeaderMap|async move{if !auth(&h,&s.admin){return error(401,"unauthorized")}refresh(&s).await;Json(status(&s).await).into_response()})).route("/api/sse",get(|State(s):State<App>,h:HeaderMap|async move{if !auth(&h,&s.admin){return error(401,"unauthorized")}sse(Body::from_stream(async_stream::stream!{loop{yield Ok::<_,std::convert::Infallible>(format!("data: {}\n\n",status(&s).await));tokio::time::sleep(Duration::from_secs(3)).await}}))})).with_state(s);
    axum::serve(
        tokio::net::TcpListener::bind(
            env::var("LISTEN").unwrap_or_else(|_| "127.0.0.1:8317".into()),
        )
        .await?,
        r,
    )
    .await?;
    Ok(())
}
