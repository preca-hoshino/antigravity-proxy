use super::storage::{AccountStorage, AntigravityAccount};
use crate::config::AppConfig;
use crate::upstream::headers::generate_fingerprint;
use crate::upstream::oauth::refresh_access_token;
use crate::upstream::quota::{
    fetch_available_models_raw, merge_models_with_quotas, FetchAvailableModelsResult,
    QuotaGroupSummary,
};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Default)]
pub struct HttpAccountRuntime {
    pub models: Vec<String>,
    pub reasoning_levels: Value,
    pub quota_groups: Vec<QuotaGroupSummary>,
    pub last_status: String,
    pub last_usage: Value,
    pub requests: u64,
    pub failed: u64,
    pub at: u64,
    pub measured: u64,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub thought: u64,
    pub reads: u64,
    pub thoughts: u64,
}

pub struct AccountManager {
    accounts: Arc<RwLock<Vec<AntigravityAccount>>>,
    storage: Arc<AccountStorage>,
    #[allow(dead_code)]
    config: Arc<AppConfig>,
    client: Arc<RwLock<Client>>,
    strategy: Arc<RwLock<String>>,
    cursor: AtomicUsize,
    runtime: Arc<RwLock<HashMap<String, HttpAccountRuntime>>>,
    busy_counts: Arc<RwLock<HashMap<String, usize>>>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl AccountManager {
    pub fn new(storage: AccountStorage, config: Arc<AppConfig>, client: Client) -> Self {
        let loaded = storage.load_accounts();
        let strategy = config.rotation.strategy.clone();
        Self {
            accounts: Arc::new(RwLock::new(loaded)),
            storage: Arc::new(storage),
            config,
            client: Arc::new(RwLock::new(client)),
            strategy: Arc::new(RwLock::new(strategy)),
            cursor: AtomicUsize::new(0),
            runtime: Arc::new(RwLock::new(HashMap::new())),
            busy_counts: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn client(&self) -> Client {
        self.client.read().await.clone()
    }

    pub async fn set_client(&self, client: Client) {
        *self.client.write().await = client;
    }

    pub async fn set_strategy(&self, strategy: String) {
        *self.strategy.write().await = strategy.clone();
        let lock = self.accounts.read().await;
        let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
    }

    pub async fn get_accounts(&self) -> Vec<AntigravityAccount> {
        self.accounts.read().await.clone()
    }

    pub async fn runtime_snapshot(&self) -> HashMap<String, HttpAccountRuntime> {
        self.runtime.read().await.clone()
    }

    pub async fn busy_snapshot(&self) -> HashMap<String, usize> {
        self.busy_counts.read().await.clone()
    }

    pub async fn acquire_busy(&self, email: &str) {
        let mut counts = self.busy_counts.write().await;
        *counts.entry(email.to_string()).or_insert(0) += 1;
    }

    pub async fn release_busy(&self, email: &str) {
        let mut counts = self.busy_counts.write().await;
        if let Some(count) = counts.get_mut(email) {
            if *count <= 1 {
                counts.remove(email);
            } else {
                *count -= 1;
            }
        }
    }

    pub async fn record_request(
        &self,
        email: &str,
        ok: bool,
        status_msg: &str,
        usage: Option<(u64, u64, u64, u64)>,
    ) {
        let mut rt = self.runtime.write().await;
        let entry = rt.entry(email.to_string()).or_default();
        entry.at = now_secs();
        entry.requests += 1;
        entry.last_status = status_msg.to_string();
        if ok {
            if let Some((input, output, cached, thought)) = usage {
                entry.measured += 1;
                entry.input += input;
                entry.output += output;
                if cached > 0 {
                    entry.cached += cached;
                    entry.reads += 1;
                }
                if thought > 0 {
                    entry.thought += thought;
                    entry.thoughts += 1;
                }
                entry.last_usage = json!({
                    "prompt_tokens": input,
                    "completion_tokens": output,
                    "total_tokens": input + output,
                });
            } else {
                entry.last_usage = Value::Null;
            }
        } else {
            entry.failed += 1;
            entry.last_usage = Value::Null;
        }
        drop(rt);

        if ok {
            let total_tokens = usage.map(|(i, o, _, _)| (i + o) as i64).unwrap_or(0);
            let strategy = self.strategy.read().await.clone();
            let mut lock = self.accounts.write().await;
            if let Some(acc) = lock.iter_mut().find(|a| a.email == email) {
                acc.token_usage += total_tokens;
                acc.health_score = (acc.health_score + 2.0).min(100.0);
                let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
            }
        }
    }

    pub async fn models_catalog(&self) -> Vec<String> {
        let accounts = self.accounts.read().await.clone();
        let rt = self.runtime.read().await;
        let mut ids = BTreeSet::new();
        for acc in accounts {
            if acc.disabled {
                continue;
            }
            if let Some(info) = rt.get(&acc.email) {
                ids.extend(info.models.iter().cloned());
            }
        }
        ids.into_iter().collect()
    }

    pub async fn add_or_update_account(
        &self,
        mut account: AntigravityAccount,
    ) -> Result<(), String> {
        if account.fingerprint.is_none() {
            account.fingerprint = Some(generate_fingerprint(Some(&account.email)));
        }

        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        if let Some(pos) = lock.iter().position(|a| a.email == account.email) {
            lock[pos] = account;
        } else {
            lock.push(account);
        }

        self.storage.save_accounts_with_strategy(&lock, &strategy)
    }

    pub async fn remove_account(&self, email: &str) -> Result<bool, String> {
        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        let prev_len = lock.len();
        lock.retain(|a| a.email != email);
        let removed = lock.len() < prev_len;

        if removed {
            self.storage.save_accounts_with_strategy(&lock, &strategy)?;
            self.runtime.write().await.remove(email);
        }
        Ok(removed)
    }

    pub async fn set_disabled(&self, email: &str, disabled: bool) -> Result<bool, String> {
        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        if let Some(acc) = lock.iter_mut().find(|a| a.email == email) {
            acc.disabled = disabled;
            self.storage.save_accounts_with_strategy(&lock, &strategy)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn mark_cooldown(&self, email: &str, pool: &str, duration_ms: u64) {
        let key = format!("{}|{}", email, pool);
        let expiry = chrono::Utc::now().timestamp_millis() + duration_ms as i64;
        let strategy = self.strategy.read().await.clone();

        let mut lock = self.accounts.write().await;
        if let Some(acc) = lock.iter_mut().find(|a| a.email == email) {
            acc.cooldowns.insert(key, expiry);
            acc.health_score = (acc.health_score - 10.0).max(0.0);
            let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
        }
    }

    pub async fn reset_cooldown(&self, email: &str) {
        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        if let Some(acc) = lock.iter_mut().find(|a| a.email == email) {
            acc.cooldowns.clear();
            acc.health_score = 100.0;
            let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
        }
    }

    pub async fn reset_all_cooldowns(&self) {
        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        for acc in lock.iter_mut() {
            acc.cooldowns.clear();
            acc.health_score = 100.0;
        }
        let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
    }

    pub async fn update_project_id(&self, email: &str, project_id: &str) -> Result<bool, String> {
        let strategy = self.strategy.read().await.clone();
        let mut lock = self.accounts.write().await;
        if let Some(acc) = lock.iter_mut().find(|a| a.email == email) {
            acc.project_id = if project_id.trim().is_empty() {
                None
            } else {
                Some(project_id.trim().to_string())
            };
            self.storage.save_accounts_with_strategy(&lock, &strategy)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn get_best_account(
        &self,
        pool: &str,
        _model: &str,
        tried_emails: &[String],
    ) -> Option<AntigravityAccount> {
        let now = chrono::Utc::now().timestamp_millis();
        let mut candidates = Vec::new();

        {
            let accounts = self.accounts.read().await;
            for acc in accounts.iter() {
                if acc.disabled || tried_emails.contains(&acc.email) {
                    continue;
                }

                let key = format!("{}|{}", acc.email, pool);
                if let Some(&cooldown_expiry) = acc.cooldowns.get(&key) {
                    if cooldown_expiry > now {
                        continue;
                    }
                }

                candidates.push(acc.clone());
            }
        }

        if candidates.is_empty() {
            return None;
        }

        let strategy = self.strategy.read().await.clone();
        match strategy.as_str() {
            "round_robin" => {
                let n = candidates.len();
                if n > 1 {
                    let shift = self.cursor.fetch_add(1, Ordering::Relaxed) % n;
                    candidates.rotate_left(shift);
                }
            }
            "priority" => {}
            _ => {
                candidates.sort_by(|a, b| {
                    let score_a = a.health_score - (a.last_used as f64 * 0.00001);
                    let score_b = b.health_score - (b.last_used as f64 * 0.00001);
                    score_b
                        .partial_cmp(&score_a)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
        }

        let mut chosen = candidates.into_iter().next()?;
        let client = self.client.read().await.clone();

        let buffer_ms = 60_000;
        let needs_refresh = match chosen.expires_at {
            Some(exp) => now + buffer_ms >= exp,
            None => true,
        };

        if needs_refresh || chosen.access_token.is_none() {
            tracing::info!(email = %chosen.email, "Refreshing access token before upstream request");
            match refresh_access_token(&client, &chosen.refresh_token).await {
                Ok(token_resp) => {
                    chosen.access_token = Some(token_resp.access_token);
                    chosen.expires_at = Some(now + (token_resp.expires_in * 1000));

                    let mut lock = self.accounts.write().await;
                    if let Some(pos) = lock.iter().position(|a| a.email == chosen.email) {
                        lock[pos].access_token = chosen.access_token.clone();
                        lock[pos].expires_at = chosen.expires_at;
                        let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
                    }
                }
                Err(e) => {
                    tracing::error!(email = %chosen.email, error = %e, "Failed to refresh access token");
                    return None;
                }
            }
        }

        if chosen.fingerprint.is_none() {
            chosen.fingerprint = Some(generate_fingerprint(Some(&chosen.email)));
            let mut lock = self.accounts.write().await;
            if let Some(pos) = lock.iter().position(|a| a.email == chosen.email) {
                lock[pos].fingerprint = chosen.fingerprint.clone();
                let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
            }
        }

        {
            let mut lock = self.accounts.write().await;
            if let Some(pos) = lock.iter().position(|a| a.email == chosen.email) {
                lock[pos].last_used = now;
                let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
            }
        }

        Some(chosen)
    }

    pub async fn refresh_and_fetch_models_for(
        &self,
        target_email: Option<&str>,
    ) -> Vec<(String, Result<FetchAvailableModelsResult, String>)> {
        let accounts = self.accounts.read().await.clone();
        let client = self.client.read().await.clone();
        let strategy = self.strategy.read().await.clone();
        let now = chrono::Utc::now().timestamp_millis();
        let mut results = Vec::new();

        for mut acc in accounts {
            if let Some(target) = target_email {
                if acc.email != target {
                    continue;
                }
            }
            if acc.disabled {
                continue;
            }

            let buffer_ms = 60_000;
            let needs_refresh = match acc.expires_at {
                Some(exp) => now + buffer_ms >= exp,
                None => true,
            };

            let mut refresh_err: Option<String> = None;
            if needs_refresh || acc.access_token.is_none() {
                match refresh_access_token(&client, &acc.refresh_token).await {
                    Ok(token_resp) => {
                        acc.access_token = Some(token_resp.access_token);
                        acc.expires_at = Some(now + (token_resp.expires_in * 1000));
                        let mut lock = self.accounts.write().await;
                        if let Some(pos) = lock.iter().position(|a| a.email == acc.email) {
                            lock[pos].access_token = acc.access_token.clone();
                            lock[pos].expires_at = acc.expires_at;
                            let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
                        }
                    }
                    Err(e) => {
                        refresh_err = Some(e);
                    }
                }
            }

            if let Some(err) = refresh_err {
                let mut rt = self.runtime.write().await;
                let entry = rt.entry(acc.email.clone()).or_default();
                entry.last_status = err.clone();
                results.push((acc.email.clone(), Err(err)));
                continue;
            }

            let fp = acc
                .fingerprint
                .clone()
                .unwrap_or_else(|| generate_fingerprint(Some(&acc.email)));

            if let (Some(token), Some(project_id)) = (&acc.access_token, &acc.project_id) {
                match fetch_available_models_raw(&client, token, &fp, project_id).await {
                    Ok(res) => {
                        {
                            let mut lock = self.accounts.write().await;
                            if let Some(pos) = lock.iter().position(|a| a.email == acc.email) {
                                lock[pos].quota = Some(res.quotas.clone());
                                let _ = self.storage.save_accounts_with_strategy(&lock, &strategy);
                            }
                        }

                        let merged = merge_models_with_quotas(&res.models, &res.quota_groups);
                        let mut models = Vec::new();
                        let mut levels = serde_json::Map::new();
                        for m in &merged {
                            if m.tag_title.as_deref() == Some("Unavailable") {
                                continue;
                            }
                            models.push(m.base_id.clone());
                            if !m.tiers.is_empty() {
                                levels.insert(m.base_id.clone(), json!(m.tiers));
                            }
                        }

                        {
                            let mut rt = self.runtime.write().await;
                            let entry = rt.entry(acc.email.clone()).or_default();
                            entry.models = models;
                            entry.reasoning_levels = Value::Object(levels);
                            entry.quota_groups = res.quota_groups.clone();
                            entry.last_status = "ready".to_string();
                        }

                        results.push((acc.email.clone(), Ok(res)));
                    }
                    Err(e) => {
                        let mut rt = self.runtime.write().await;
                        let entry = rt.entry(acc.email.clone()).or_default();
                        entry.last_status = e.clone();
                        results.push((acc.email.clone(), Err(e)));
                    }
                }
            } else {
                let err = "缺少 access_token 或 project_id".to_string();
                let mut rt = self.runtime.write().await;
                let entry = rt.entry(acc.email.clone()).or_default();
                entry.last_status = err.clone();
                results.push((acc.email.clone(), Err(err)));
            }
        }

        results
    }
}
