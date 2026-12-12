use crate::acp::Result;
use serde_json::{json, Value};
use tokio::sync::mpsc::Sender;
pub enum Event {
    Text(String),
    End(Value),
    Error(&'static str),
}
pub struct Turn {
    pub model: String,
    pub system: String,
    pub prompt: String,
    pub effort: Option<String>,
    tools: Vec<Value>,
    buf: String,
    choice: Value,
    parallel: bool,
}
const TAG: &str = "<tool_calls>";
fn message_text(content: &Value) -> Result<String> {
    if let Some(text) = content.as_str() {
        return Ok(text.to_owned());
    }
    let parts = content.as_array().ok_or("text or text parts required")?;
    let mut text = String::new();
    for part in parts {
        if !matches!(
            part["type"].as_str(),
            Some("text" | "input_text" | "output_text")
        ) {
            return Err("only text content parts are supported");
        }
        text.push_str(
            part["text"]
                .as_str()
                .ok_or("missing text in content part")?,
        );
    }
    Ok(text)
}

impl Turn {
    pub fn parse(v: &Value) -> Result<Self> {
        let model = v["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("model required")?
            .to_string();
        // Only supported options are read; never forward the raw request.
        let effort = v["reasoning_effort"].as_str().map(str::to_owned);
        let mut system = String::new();
        let mut msgs = Vec::new();
        for m in v["messages"].as_array().ok_or("messages required")? {
            match m["role"].as_str() {
                Some("system" | "developer") => {
                    system.push_str(&message_text(&m["content"])?);
                    system.push('\n')
                }
                Some("user" | "assistant" | "tool") => {
                    let mut msg = m.clone();
                    if !(m["role"] == "assistant"
                        && m["content"].is_null()
                        && m["tool_calls"].is_array())
                    {
                        msg["content"] = Value::String(message_text(&m["content"])?);
                    }
                    msg.as_object_mut().unwrap().retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "role" | "content" | "name" | "tool_calls" | "tool_call_id"
                        )
                    });
                    msgs.push(msg)
                }
                _ => return Err("unsupported role"),
            }
        }
        if msgs.is_empty() {
            return Err("empty conversation");
        }
        let mut choice = v["tool_choice"].clone();
        let mut tools = vec![];
        if choice != "none" {
            for t in v["tools"].as_array().into_iter().flatten() {
                if t["type"] != "function" {
                    continue;
                }
                let mut f = t["function"].clone();
                if !f["name"].is_string() {
                    return Err("function name required");
                }
                f.as_object_mut()
                    .unwrap()
                    .retain(|k, _| matches!(k.as_str(), "name" | "description" | "parameters"));
                tools.push(json!({"type":"function","function":f}));
            }
        }
        if tools.is_empty()
            || (choice != "auto" && choice != "required" && choice["type"] != "function")
        {
            choice = Value::Null;
        }
        let parallel = v["parallel_tool_calls"] != false;
        if !tools.is_empty() {
            system.push_str(&format!("\nClient runs functions. To call, end with <tool_calls>[{{\"name\":\"fn\",\"arguments\":{{}}}}]</tool_calls>. No markdown. Functions: {}. Choice: {}. Parallel: {}",json!(tools),choice,parallel))
        }
        let prompt = json!(msgs).to_string();
        if prompt.len() + system.len() > 150000 {
            return Err("input too long");
        }
        Ok(Self {
            model,
            system,
            prompt,
            effort,
            tools,
            choice,
            parallel,
            buf: String::new(),
        })
    }
    pub async fn feed(&mut self, s: &str, tx: &Sender<Event>) -> Result<()> {
        self.buf.push_str(s);
        let n = if self.tools.is_empty() {
            self.buf.len()
        } else {
            self.buf.find(TAG).unwrap_or_else(|| {
                self.buf.len()
                    - (1..TAG.len())
                        .rev()
                        .find(|&i| self.buf.ends_with(&TAG[..i]))
                        .unwrap_or(0)
            })
        };
        if n > 0 {
            tx.send(Event::Text(self.buf.drain(..n).collect()))
                .await
                .map_err(|_| "closed")?
        }
        Ok(())
    }
    pub fn end(&self, r: Value) -> Result<Value> {
        let mut reason = match r["stopReason"].as_str() {
            Some("end_turn") => "stop",
            Some("max_tokens") => "length",
            _ => return Err("abnormal ACP stop"),
        };
        let mut calls = vec![];
        let mut tail = self.buf.as_str();
        if let Some(raw) = tail.strip_prefix(TAG) {
            let a: Vec<Value> = serde_json::from_str(
                raw.trim_end()
                    .strip_suffix("</tool_calls>")
                    .ok_or("partial tool call")?,
            )
            .map_err(|_| "bad tool JSON")?;
            if reason != "stop" || a.is_empty() || (!self.parallel && a.len() > 1) {
                return Err("unexpected calls");
            }
            for c in a {
                let name = &c["name"];
                let f = self
                    .tools
                    .iter()
                    .find(|t| t["function"]["name"] == *name)
                    .ok_or("unknown function")?;
                let args = &c["arguments"];
                if !args.is_object()
                    || self.choice.is_object() && self.choice["function"]["name"] != *name
                    || f["function"]["parameters"]["required"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|k| args.get(k.as_str().unwrap_or("")).is_none())
                {
                    return Err("invalid arguments or choice");
                }
                calls.push(json!({"id":format!("call_{}",uuid::Uuid::new_v4().simple()),"type":"function","function":{"name":name,"arguments":args.to_string()}}))
            }
            reason = "tool_calls";
            tail = ""
        } else if self.choice == "required" || self.choice.is_object() {
            return Err("missing required call");
        }
        Ok(json!({"reason":reason,"tail":tail,"calls":calls,"usage":usage(&r["usage"])}))
    }
}
fn usage(u: &Value) -> Option<Value> {
    let i = u["inputTokens"].as_u64()?;
    let o = u["outputTokens"].as_u64()?;
    let total = u["totalTokens"].as_u64()?;
    let c = u["cachedReadTokens"].as_u64();
    let t = u["thoughtTokens"].as_u64();
    let mut pairs = vec![];
    for a in [Some(i), i.checked_add(c.unwrap_or(0))]
        .into_iter()
        .flatten()
    {
        for b in [Some(o), o.checked_add(t.unwrap_or(0))]
            .into_iter()
            .flatten()
        {
            if a.checked_add(b) == Some(total)
                && a >= c.unwrap_or(0)
                && b >= t.unwrap_or(0)
                && !pairs.contains(&(a, b))
            {
                pairs.push((a, b))
            }
        }
    }
    if pairs.len() != 1 {
        return None;
    }
    let (a, b) = pairs[0];
    let mut x = json!({"prompt_tokens":a,"completion_tokens":b,"total_tokens":total});
    if let Some(n) = c {
        x["prompt_tokens_details"] = json!({"cached_tokens":n})
    }
    if let Some(n) = t {
        x["completion_tokens_details"] = json!({"reasoning_tokens":n})
    }
    Some(x)
}
#[test]
fn accepts_chat_text_parts_and_preserves_tool_history() {
    let t = Turn::parse(&json!({"model":"test","messages":[
        {"role":"developer","content":[{"type":"text","text":"简答"}]},
        {"role":"user","content":[{"type":"text","text":"你"},{"type":"text","text":"好"}]},
        {"role":"assistant","content":null,"tool_calls":[{"id":"a"}]},
        {"role":"tool","tool_call_id":"a","content":[{"type":"text","text":"成功"}]}
    ]}))
    .unwrap();
    let messages: Value = serde_json::from_str(&t.prompt).unwrap();
    assert_eq!(t.system, "简答\n");
    assert_eq!(messages[0]["content"], "你好");
    assert_eq!(
        messages[1]["tool_calls"][0]["id"],
        messages[2]["tool_call_id"]
    );
    assert_eq!(messages[2]["content"], "成功");
}
#[test]
fn ignores_unsupported_options() {
    let v = json!({"model":"test","messages":[{"role":"user","content":"hi","extra":"ignored"}],"temperature":0.7,"top_p":0.8,"stop":["ignored"],"max_tokens":1,"max_completion_tokens":2,"response_format":{"type":"json_object"},"logprobs":true,"n":3,"tools":[{"type":"custom"},{"type":"function","function":{"name":"demo","strict":true,"parameters":{"properties":{"strict":{"type":"string"}}}}}]});
    let t = Turn::parse(&v).unwrap();
    assert_eq!(t.tools.len(), 1);
    assert!(t.tools[0]["function"].get("strict").is_none());
    assert_eq!(
        t.tools[0]["function"]["parameters"]["properties"]["strict"]["type"],
        "string"
    );
    assert!(!t.prompt.contains("ignored"));
    assert!(Turn::parse(&json!({"temperature":1})).is_err());
}
#[test]
fn counts() {
    for (i, o) in [(1000, 200), (400, 120)] {
        let u=usage(&json!({"inputTokens":i,"outputTokens":o,"cachedReadTokens":600,"thoughtTokens":80,"totalTokens":1200})).unwrap();
        assert_eq!(u["prompt_tokens"], 1000);
        assert_eq!(u["completion_tokens"], 200)
    }
    assert!(usage(&json!({"used":20})).is_none())
}
