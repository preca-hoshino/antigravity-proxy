use serde::Serialize;
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[derive(Debug, Clone, Serialize)]
pub struct LogItem {
    pub id: u64,
    pub timestamp: String,
    pub level: String,
    pub message: String,
    pub raw: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "payload")]
pub enum ServerSseEvent {
    Log(LogItem),
    Init(serde_json::Value),
    Update(serde_json::Value),
    Cooldown(serde_json::Value),
    Flash(serde_json::Value),
}

pub struct LogBroadcaster {
    pub sender: broadcast::Sender<ServerSseEvent>,
}

impl LogBroadcaster {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(500);
        Self { sender }
    }

    pub fn broadcast(&self, level: &str, message: &str) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let time_str = chrono::Local::now().format("%H:%M:%S").to_string();
        let raw = format!("[{}] [{}] {}", time_str, level.to_uppercase(), message);

        let item = LogItem {
            id,
            timestamp: time_str,
            level: level.to_string(),
            message: message.to_string(),
            raw,
        };

        let _ = self.sender.send(ServerSseEvent::Log(item));
    }

    pub fn emit_event(&self, event: ServerSseEvent) {
        let _ = self.sender.send(event);
    }
}

fn build_filter(level: &str) -> Result<EnvFilter, String> {
    let level = level.trim().to_ascii_lowercase();
    if !["error", "warn", "info", "debug", "trace"].contains(&level.as_str()) {
        return Err("server.log_level must be error, warn, info, debug, or trace".into());
    }
    Ok(if matches!(level.as_str(), "debug" | "trace") {
        EnvFilter::new(format!("info,antigravity_proxy={level},wire={level}"))
    } else {
        EnvFilter::new(&level)
    })
}

pub fn init_logger(level: &str, cli_override: bool) -> Result<Arc<LogBroadcaster>, String> {
    let broadcaster = Arc::new(LogBroadcaster::new());
    let configured_filter = build_filter(level)?;
    let env_filter = if cli_override {
        configured_filter
    } else {
        EnvFilter::try_from_default_env().unwrap_or(configured_filter)
    };

    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(true)
        .with_level(true)
        .with_ansi(true)
        .compact();

    tracing_subscriber::registry()
        .with(env_filter)
        .with(fmt_layer)
        .init();

    Ok(broadcaster)
}

pub fn wire_enabled() -> bool {
    tracing::enabled!(target: "wire", tracing::Level::DEBUG)
}

pub fn log_chunk(id: &str, direction: &str, bytes: &[u8]) {
    tracing::debug!(target: "wire", id, direction, body = %String::from_utf8_lossy(bytes));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_filter_enables_wire_without_enabling_dependency_debug() {
        let filter = build_filter("DEBUG").unwrap().to_string();
        assert!(filter.contains("wire=debug"));
        assert!(filter.contains("antigravity_proxy=debug"));
        assert!(filter.contains("info"));
        assert!(build_filter("invalid").is_err());
        assert!(!build_filter("info").unwrap().to_string().contains("wire=debug"));
    }

    #[test]
    fn config_defaults_to_info_and_accepts_debug() {
        let default: crate::config::AppConfig = toml::from_str("").unwrap();
        assert_eq!(default.server.log_level, "info");
        let configured: crate::config::AppConfig = toml::from_str("[server]\nlog_level = 'debug'").unwrap();
        assert_eq!(configured.server.log_level, "debug");
    }
}
