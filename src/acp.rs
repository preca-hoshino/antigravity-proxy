use crate::chat::{Event, Turn};
use serde_json::{json, Value};
use std::{
    env, io,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::mpsc::Sender,
};
pub type Result<T> = std::result::Result<T, &'static str>;
pub fn command(home: &Path) -> Command {
    let mut c = Command::new(env::var("AGY_BIN").unwrap_or_else(|_| "agy".into()));
    c.env_clear();
    for k in [
        "PATH",
        "SystemRoot",
        "TMP",
        "TEMP",
        "LANG",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
        "SSL_CERT_FILE",
    ] {
        if let Some(x) = env::var_os(k) {
            c.env(k, x);
        }
    }
    c.env("HOME", home)
        .env("USERPROFILE", home)
        .current_dir(home.join("workspace"))
        .kill_on_drop(true);
    c
}
pub fn prepare(home: &Path) -> io::Result<()> {
    let plugin = home.join(".gemini/config/plugins/gateway");
    std::fs::create_dir_all(plugin.join("agents"))?;
    std::fs::create_dir_all(home.join("workspace"))?;
    std::fs::write(plugin.join("plugin.json"), r#"{"name":"gateway"}"#)?;
    std::fs::write(plugin.join("agents/gateway.md"),"---\nname: gateway\ndescription: Text response gateway\ntools: []\n---\nRespond only to the supplied conversation. Never run local tools.\n")
}
pub struct Agent {
    child: Child,
    input: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    seq: u64,
    cwd: PathBuf,
    pub sid: String,
}
fn option<'a>(opts: &'a Value, key: &str) -> Option<&'a Value> {
    opts["configOptions"]
        .as_array()?
        .iter()
        .find(|o| o["id"] == key || o["category"] == key)
}
fn values(o: &Value) -> Vec<String> {
    o["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x["value"].as_str().map(str::to_owned))
        .collect()
}
impl Agent {
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
    pub async fn acquire(slot: &mut Option<Self>, home: &Path) -> Result<Self> {
        if let Some(mut agent) = slot.take() {
            if agent.alive() {
                return Ok(agent);
            }
        }
        Self::start(home).await
    }
    pub async fn start(home: &Path) -> Result<Self> {
        let mut child = command(home)
            .arg("acp")
            .arg("--gemini-dir")
            .arg(home.join(".gemini"))
            .args(["--agent", "gateway", "--disable-telemetry"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "agy unavailable")?;
        let mut a = Self {
            input: child.stdin.take().unwrap(),
            lines: BufReader::new(child.stdout.take().unwrap()).lines(),
            child,
            seq: 0,
            cwd: home.join("workspace"),
            sid: String::new(),
        };
        let init=a.rpc("initialize",json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"antigravity-proxy","version":env!("CARGO_PKG_VERSION")}}),None).await?;
        if init["protocolVersion"] != 1 {
            return Err("unsupported ACP version");
        }
        Ok(a)
    }
    async fn send(&mut self, v: Value) -> Result<()> {
        let mut bytes = v.to_string().into_bytes();
        bytes.push(b'\n');
        self.input
            .write_all(&bytes)
            .await
            .map_err(|_| "ACP write failed")
    }
    async fn rpc(
        &mut self,
        name: &str,
        params: Value,
        mut stream: Option<(&mut Turn, &Sender<Event>)>,
    ) -> Result<Value> {
        self.seq += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.seq,"method":name,"params":params}))
            .await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .map_err(|_| "ACP read failed")?
                .ok_or("agy exited")?;
            let m: Value = serde_json::from_str(&line).map_err(|_| "invalid ACP frame")?;
            match m["method"].as_str() {
                Some("session/update") => {
                    let p = &m["params"];
                    if self.sid.is_empty() || p["sessionId"] != self.sid {
                        continue;
                    }
                    let u = &p["update"];
                    match u["sessionUpdate"].as_str() {
                        Some("tool_call" | "tool_call_update") => {
                            return Err("unexpected local tool")
                        }
                        Some("agent_message_chunk") => {
                            if let Some((t, tx)) = &mut stream {
                                t.feed(u["content"]["text"].as_str().ok_or("non-text output")?, tx)
                                    .await?
                            }
                        }
                        _ => {}
                    }
                }
                Some(method) if !m["id"].is_null() => {
                    let mut reply = json!({"jsonrpc":"2.0","id":m["id"]});
                    if method == "session/request_permission" {
                        reply["result"] = json!({"outcome":{"outcome":"cancelled"}})
                    } else {
                        reply["error"] = json!({"code":-32601,"message":"unsupported"})
                    }
                    self.send(reply).await?;
                }
                None if m["id"] == self.seq => {
                    if !m["error"].is_null() {
                        return Err(match name {
                            "initialize" => "initialize failed",
                            "session/new" => "check agy login",
                            "session/set_config_option" => "unsupported model option",
                            _ => "ACP request failed",
                        });
                    }
                    return m.get("result").cloned().ok_or("missing result");
                }
                _ => {}
            }
        }
    }
    async fn open(&mut self, system: &str) -> Result<Value> {
        let mut p = json!({"cwd":self.cwd,"mcpServers":[]});
        if !system.is_empty() {
            p["_meta"] = json!({"antigravity":{"systemPrompt":{"append":system}}})
        }
        let s = self.rpc("session/new", p, None).await?;
        self.sid = s["sessionId"]
            .as_str()
            .filter(|x| !x.is_empty())
            .ok_or("no session")?
            .into();
        Ok(s)
    }
    pub async fn probe(&mut self) -> Result<(Vec<String>, Value)> {
        let s = self.open("").await?;
        let model = option(&s, "model").ok_or("no model options")?;
        let list = values(model);
        let mut levels = json!({});
        // Query the initial selection before changing the session's model.
        for id in &list {
            if model["currentValue"] == *id {
                levels[id.as_str()] = json!(option(&s, "thought_level").map(values));
            }
        }
        for id in &list {
            if model["currentValue"] == *id {
                continue;
            }
            let params = json!({"sessionId":self.sid,"configId":model["id"],"value":id});
            if let Ok(reply) = self.rpc("session/set_config_option", params, None).await {
                if option(&reply, "model")
                    .and_then(|m| m["currentValue"].as_str())
                    .is_some_and(|current| current != id)
                {
                    continue;
                }
                levels[id.as_str()] = json!(option(&reply, "thought_level").map(values));
            }
        }
        self.close().await?;
        if list.is_empty() {
            return Err("empty model list");
        }
        Ok((list, levels))
    }
    pub async fn close(&mut self) -> Result<()> {
        self.rpc("session/close", json!({"sessionId":self.sid}), None)
            .await?;
        self.sid.clear();
        Ok(())
    }
    pub async fn cancel(&mut self) {
        if !self.sid.is_empty() {
            let _=self.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.sid}})).await;
        }
        let _ = self.child.kill().await;
    }
    pub async fn run(&mut self, t: &mut Turn, tx: &Sender<Event>) -> Result<Value> {
        let mut s = self.open(&t.system).await?;
        for (key, v) in [
            ("model", Some(&t.model)),
            ("thought_level", t.effort.as_ref()),
        ] {
            if let Some(v) = v {
                let Some(o) = option(&s, key).filter(|o| values(o).contains(v)) else {
                    if key == "thought_level" {
                        continue;
                    }
                    return Err("unsupported model option");
                };
                if o["currentValue"] != *v {
                    s = self
                        .rpc(
                            "session/set_config_option",
                            json!({"sessionId":self.sid,"configId":o["id"],"value":v}),
                            None,
                        )
                        .await?;
                }
            }
        }
        let p = json!({"sessionId":self.sid,"prompt":[{"type":"text","text":t.prompt}]});
        self.rpc("session/prompt", p, Some((t, tx))).await
    }
}
