use crate::models::claude::ClaudeAuthMode;
use crate::modules::atomic_write::{parse_json_with_auto_restore, write_string_atomic};
use crate::modules::multi_model_xai::{self, XaiAccountUsage, XaiOAuthStartResponse};
use crate::modules::{
    account, claude_account, codex_local_access, gemini_account, logger, process,
    workbuddy_account, workbuddy_api, workbuddy_oauth, managed_provider_api, kiro_account, github_copilot_account, agent_provider_bridge, aws_quick,
};
use rand::{distributions::Alphanumeric, Rng};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Mutex as StdMutex, OnceLock,
};
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{oneshot, Mutex};
use tokio::time::{timeout, Duration};

const STATE_FILE: &str = "multi_model_api_service.json";
const XAI_USAGE_FILE: &str = "multi_model_xai_usage.json";
const SIDECAR_DIR: &str = "multi_model_api_service";
const DEFAULT_PORT: u16 = 1466;
const CLAUDE_WEB_HELPER_PORT_OFFSET: u16 = 1;
const WATCHDOG_INTERVAL_SECONDS: u64 = 15;
const WATCHDOG_RESTART_COOLDOWN_SECONDS: u64 = 30;
const WATCHDOG_MAX_RESTART_COOLDOWN_SECONDS: u64 = 300;
const WATCHDOG_FAILURE_THRESHOLD: u32 = 3;
const DEFAULT_MODEL_SYNC_INTERVAL_MINUTES: u32 = 60;
static WATCHDOG_STARTED: AtomicBool = AtomicBool::new(false);
static MODEL_SYNC_STARTED: AtomicBool = AtomicBool::new(false);
static ACCOUNT_USAGE_REFRESHING: AtomicBool = AtomicBool::new(false);
static CLAUDE_CLI_SUPPRESSED: AtomicBool = AtomicBool::new(false);
static ACCOUNT_USAGE_GENERATION: AtomicU64 = AtomicU64::new(0);
static QUOTA_REFRESH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static ANTIGRAVITY_PROJECT_FETCH_AT: OnceLock<StdMutex<BTreeMap<String, Instant>>> = OnceLock::new();
static ROUTE_DISPATCHES: OnceLock<StdMutex<BTreeMap<String, MultiModelRouteDispatch>>> =
    OnceLock::new();
static ACCOUNT_USAGE_CACHE: OnceLock<StdMutex<Vec<MultiModelAccountUsage>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelApiKey {
    pub id: String,
    pub label: String,
    pub key: String,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub excluded_models: Vec<String>,
    #[serde(default)]
    pub account_ids: Vec<String>,
    #[serde(default)]
    pub model_prefix: String,
    #[serde(default)]
    pub provider_gateway: Option<Value>,
    #[serde(default)]
    pub source: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelDefinition {
    pub id: String,
    #[serde(default)]
    pub alias: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelAccount {
    pub id: String,
    pub name: String,
    pub provider: String,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub cli_path: String,
    #[serde(default)]
    pub cli_app: String,
    #[serde(default)]
    pub cli_profile: String,
    #[serde(default)]
    pub credential_json: Option<Value>,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub models: Vec<MultiModelDefinition>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubaoWorkCliModels {
    pub cli_path: String,
    pub app: String,
    pub profile: String,
    pub profile_name: String,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelApiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_scope")]
    pub access_scope: String,
    #[serde(default)]
    pub upstream_proxy: String,
    #[serde(default = "default_routing")]
    pub routing_strategy: String,
    #[serde(default)]
    pub session_affinity: bool,
    #[serde(default = "default_session_ttl")]
    pub session_affinity_ttl: String,
    #[serde(default = "default_retries")]
    pub request_retries: u8,
    #[serde(default)]
    pub debug_logs: bool,
    #[serde(default = "default_true")]
    pub auto_sync_models: bool,
    #[serde(default = "default_model_sync_interval_minutes")]
    pub model_sync_interval_minutes: u32,
    #[serde(default)]
    pub api_keys: Vec<MultiModelApiKey>,
    #[serde(default)]
    pub accounts: Vec<MultiModelAccount>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelApiState {
    pub config: MultiModelApiConfig,
    pub running: bool,
    pub base_url: String,
    pub last_error: Option<String>,
    pub claude_cli_error: Option<String>,
    pub catalog: Vec<MultiModelCatalogEntry>,
    pub self_heal: MultiModelSelfHealState,
    pub xai_accounts: Vec<XaiAccountUsage>,
    pub account_usages: Vec<MultiModelAccountUsage>,
    pub route_dispatches: Vec<MultiModelRouteDispatch>,
    pub model_sync: MultiModelSyncState,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelSyncState {
    pub status: String,
    pub last_attempt_at: Option<String>,
    pub last_success_at: Option<String>,
    pub next_sync_at: Option<String>,
    pub discovered: usize,
    pub added: usize,
    pub sources_succeeded: usize,
    pub sources_failed: usize,
    pub last_error: Option<String>,
}

#[derive(Default)]
struct ModelSyncRuntime {
    status: String,
    last_attempt: Option<Instant>,
    last_attempt_at: Option<String>,
    last_success_at: Option<String>,
    discovered: usize,
    added: usize,
    sources_succeeded: usize,
    sources_failed: usize,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelRouteDispatch {
    pub account_id: String,
    pub selected: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub last_model: String,
    pub last_selected_at: Option<String>,
}

fn route_dispatch_store() -> &'static StdMutex<BTreeMap<String, MultiModelRouteDispatch>> {
    ROUTE_DISPATCHES.get_or_init(|| StdMutex::new(BTreeMap::new()))
}

fn clear_route_dispatches() {
    if let Ok(mut store) = route_dispatch_store().lock() {
        store.clear();
    }
}

fn record_route_dispatch(value: &Value) {
    let event_type = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(event_type, "auth_selected" | "auth_result") {
        return;
    }
    let account_id = value
        .get("accountId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if account_id.is_empty() {
        return;
    }
    let model = value
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let Ok(mut store) = route_dispatch_store().lock() else {
        return;
    };
    let item = store
        .entry(account_id.to_string())
        .or_insert_with(|| MultiModelRouteDispatch {
            account_id: account_id.to_string(),
            ..Default::default()
        });
    if !model.is_empty() {
        item.last_model = model.to_string();
    }
    match event_type {
        "auth_selected" => {
            item.selected = item.selected.saturating_add(1);
            item.last_selected_at = Some(chrono::Utc::now().to_rfc3339());
        }
        "auth_result" => match value.get("success").and_then(Value::as_bool) {
            Some(true) => item.succeeded = item.succeeded.saturating_add(1),
            Some(false) => item.failed = item.failed.saturating_add(1),
            None => {}
        },
        _ => {}
    }
}

fn current_route_dispatches() -> Vec<MultiModelRouteDispatch> {
    route_dispatch_store()
        .lock()
        .map(|store| store.values().cloned().collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelAccountUsage {
    pub account_id: String,
    pub updated_at: Option<String>,
    pub status: String,
    pub status_reason: Option<String>,
    pub buckets: Vec<MultiModelUsageBucket>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelUsageBucket {
    pub id: String,
    pub label: String,
    pub remaining_percent: i32,
    pub remaining: Option<f64>,
    pub total: Option<f64>,
    pub reset_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelQuotaRefreshResult {
    pub state: MultiModelApiState,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelSelfHealState {
    pub status: String,
    pub consecutive_failures: u32,
    pub restart_attempts: u32,
    pub restart_failures: u32,
    pub last_success_at: Option<String>,
    pub last_repair_at: Option<String>,
    pub next_restart_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelCatalogEntry {
    pub provider: String,
    pub id: String,
    pub capabilities: Vec<String>,
    pub max_input_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelApiTestResult {
    pub ok: bool,
    pub status: u16,
    pub latency_ms: u64,
    pub model: String,
    pub response: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelRepairCheck {
    pub id: String,
    pub label: String,
    pub status: String,
    pub detail: String,
    pub action: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiModelRepairReport {
    pub ok: bool,
    pub repaired: usize,
    pub restarted: bool,
    pub checked_at: String,
    pub duration_ms: u64,
    pub checks: Vec<MultiModelRepairCheck>,
    pub state: MultiModelApiState,
}

#[derive(Default)]
struct RuntimeState {
    child: Option<Child>,
    helpers: Vec<Child>,
    adopted_pids: Vec<u32>,
    last_error: Option<String>,
    claude_cli_error: Option<String>,
}

#[derive(Default)]
struct SelfHealRuntime {
    consecutive_failures: u32,
    restart_attempts: u32,
    restart_failures: u32,
    last_success_at: Option<String>,
    last_repair_at: Option<String>,
    next_restart_at: Option<String>,
    next_restart_after: Option<Instant>,
    last_error: Option<String>,
}

struct ClaudeWebLaunch {
    config_path: PathBuf,
    runtime_path: PathBuf,
    port: u16,
}

#[derive(Clone)]
struct ClaudeCliLaunch {
    port: u16,
    secret: String,
    credential_url: String,
    credential_key: String,
}

struct MultiModelLaunch {
    config_path: PathBuf,
    runtime_path: PathBuf,
    claude_web: Option<ClaudeWebLaunch>,
    claude_cli: Vec<ClaudeCliLaunch>,
}

// These values must stay stable when a quota refresh rewrites the running
// sidecar manifest. Secrets belong to the current app process, not the user
// account file, and are never reused after restarting C.le.
fn claude_cli_launch(account_id: &str) -> Result<ClaudeCliLaunch, String> {
    static HELPERS: OnceLock<StdMutex<BTreeMap<String, ClaudeCliLaunch>>> = OnceLock::new();
    let mut helpers = HELPERS.get_or_init(|| StdMutex::new(BTreeMap::new()))
        .lock().map_err(|_| "Claude CLI 通道状态不可用")?;
    if let Some(helper) = helpers.get(account_id) { return Ok(helper.clone()); }
    if account_id.is_empty() || !account_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err("Claude CLI 账号标识无效".into());
    }
    let port = (0..32).find_map(|_| {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        (!helpers.values().any(|helper| helper.port == port)).then_some(port)
    }).ok_or("无法分配 Claude CLI 本机端口")?;
    let bridge = workbuddy_api::descriptor().ok_or("C.le 凭证管理尚未启动")?;
    let bridge_id = format!("claude~{account_id}");
    let launch = ClaudeCliLaunch { port, secret: random_key(),
        credential_url: bridge.url(&bridge_id), credential_key: bridge.key(&bridge_id) };
    helpers.insert(account_id.to_string(), launch.clone());
    Ok(launch)
}

// Add a separate route for a managed subscription without modifying the
// original account, its OAuth credential, or the existing Claude route.
fn ensure_claude_cli_routes(config: &mut MultiModelApiConfig) -> bool {
    let parents: Vec<_> = config.accounts.iter().filter(|account|
        account.provider == "claude" && account.auth_mode == "oauth_json"
            && account.source.starts_with("cle:claude:"))
        .cloned().collect();
    let mut changed = false;
    for parent in parents {
        let Some(id) = parent.source.strip_prefix("cle:claude:") else { continue };
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') { continue; }
        let source = format!("cle:claude-cli:{id}");
        let cli_models: Vec<_> = parent.models.iter().filter(|m| m.id.starts_with("claude-"))
            .map(|model| {
                let mut model = model.clone();
                model.id = format!("claude-cli/{}", model.id);
                model.alias.clear();
                model.capabilities.retain(|cap| cap == "text" || cap == "reasoning");
                if !model.capabilities.iter().any(|cap| cap == "text") { model.capabilities.push("text".into()); }
                model
            }).collect();
        if let Some(existing) = config.accounts.iter_mut().find(|item| item.source == source) {
            let ids: BTreeSet<_> = existing.models.iter().map(|m| m.id.clone()).collect();
            for model in cli_models.into_iter().filter(|m| !ids.contains(&m.id)) {
                existing.models.push(model);
                changed = true;
            }
        } else {
            let mut route = parent.clone();
            route.id = format!("cle-claude-cli-{id}");
            if config.accounts.iter().any(|item| item.id == route.id) { continue; }
            route.name = parent.name.replacen("Claude ·", "Claude CLI ·", 1);
            route.provider = "claude-cli".into();
            route.auth_mode = "local_cli".into();
            route.source = source;
            route.api_key.clear();
            route.base_url.clear();
            route.credential_json = None;
            route.prefix.clear();
            route.headers.clear();
            route.models = cli_models;
            config.accounts.push(route);
            changed = true;
        }
    }
    changed
}

fn runtime() -> &'static Mutex<RuntimeState> {
    static RUNTIME: OnceLock<Mutex<RuntimeState>> = OnceLock::new();
    RUNTIME.get_or_init(|| Mutex::new(RuntimeState::default()))
}

fn lifecycle() -> &'static Mutex<()> {
    static LIFECYCLE: OnceLock<Mutex<()>> = OnceLock::new();
    LIFECYCLE.get_or_init(|| Mutex::new(()))
}

fn repair_lifecycle() -> &'static Mutex<()> {
    static REPAIR_LIFECYCLE: OnceLock<Mutex<()>> = OnceLock::new();
    REPAIR_LIFECYCLE.get_or_init(|| Mutex::new(()))
}

fn self_heal_runtime() -> &'static Mutex<SelfHealRuntime> {
    static SELF_HEAL_RUNTIME: OnceLock<Mutex<SelfHealRuntime>> = OnceLock::new();
    SELF_HEAL_RUNTIME.get_or_init(|| Mutex::new(SelfHealRuntime::default()))
}

fn model_sync_runtime() -> &'static Mutex<ModelSyncRuntime> {
    static MODEL_SYNC_RUNTIME: OnceLock<Mutex<ModelSyncRuntime>> = OnceLock::new();
    MODEL_SYNC_RUNTIME.get_or_init(|| Mutex::new(ModelSyncRuntime::default()))
}

fn default_true() -> bool {
    true
}
fn default_port() -> u16 {
    DEFAULT_PORT
}
fn default_scope() -> String {
    "localhost".into()
}
fn default_auth_mode() -> String {
    "api_key".into()
}
fn default_routing() -> String {
    "round-robin".into()
}
fn default_session_ttl() -> String {
    "1h".into()
}
fn default_retries() -> u8 {
    2
}
fn default_model_sync_interval_minutes() -> u32 {
    DEFAULT_MODEL_SYNC_INTERVAL_MINUTES
}

fn random_key() -> String {
    let suffix: String = rand::thread_rng()
        .sample_iter(&Alphanumeric)
        .take(40)
        .map(char::from)
        .collect();
    format!("cle-mm-{suffix}")
}

fn default_config() -> MultiModelApiConfig {
    MultiModelApiConfig {
        enabled: false,
        port: DEFAULT_PORT,
        access_scope: default_scope(),
        upstream_proxy: String::new(),
        routing_strategy: default_routing(),
        // API requests are stateless and should be spread across the account
        // pool by default. Users who need a sticky upstream session can still
        // opt in explicitly from the service settings.
        session_affinity: false,
        session_affinity_ttl: default_session_ttl(),
        request_retries: default_retries(),
        debug_logs: false,
        auto_sync_models: true,
        model_sync_interval_minutes: default_model_sync_interval_minutes(),
        api_keys: vec![MultiModelApiKey {
            id: uuid::Uuid::new_v4().to_string(),
            label: "默认全模型 Key".into(),
            key: random_key(),
            allowed_models: Vec::new(),
            excluded_models: Vec::new(),
            account_ids: Vec::new(),
            model_prefix: String::new(),
            provider_gateway: None,
            source: "cle:generated".into(),
            enabled: true,
        }],
        accounts: Vec::new(),
    }
}

fn data_dir() -> Result<PathBuf, String> {
    account::get_data_dir()
        .or_else(|_| account::resolve_data_dir())
        .map_err(|error| format!("解析多模型 API 数据目录失败: {error}"))
}

fn state_path() -> Result<PathBuf, String> {
    Ok(data_dir()?.join(STATE_FILE))
}

fn sidecar_dir() -> Result<PathBuf, String> {
    Ok(data_dir()?.join(SIDECAR_DIR))
}

fn load_config() -> Result<MultiModelApiConfig, String> {
    let path = state_path()?;
    if !path.exists() {
        let mut config = default_config();
        let migration = migrate_legacy_key_records(&mut config)?;
        normalize_config(&mut config)?;
        migrate_legacy_round_robin_affinity(&mut config)?;
        save_config_file(&config)?;
        if let Some((marker, marker_payload)) = migration {
            write_string_atomic(&marker, &marker_payload)?;
        }
        return Ok(config);
    }
    let raw = std::fs::read_to_string(&path)
        .map_err(|error| format!("读取多模型 API 配置失败: {error}"))?;
    let mut config: MultiModelApiConfig = parse_json_with_auto_restore(&path, &raw)
        .map_err(|error| format!("解析多模型 API 配置失败: {error}"))?;
    let removed_separated_gpt_accounts = config.accounts.iter().any(is_separated_gpt_account);
    let legacy_openai = config.accounts.iter().any(|account| account.provider == "openai");
    let capacity_defaults_added = apply_model_capacity_defaults(&mut config);
    let aws_quick_renamed = config.accounts.iter().any(|route| route.source.starts_with(aws_quick::SOURCE_PREFIX)
        && route.models.iter().any(|model| aws_quick::renamed(&model.id).is_some()));
    normalize_config(&mut config)?;
    let affinity_migrated = migrate_legacy_round_robin_affinity(&mut config)?;
    let legacy_migration = migrate_legacy_key_records(&mut config)?;
    if affinity_migrated || legacy_migration.is_some() || removed_separated_gpt_accounts || legacy_openai || capacity_defaults_added || aws_quick_renamed {
        // Normalize again because imported records came from older schemas.
        normalize_config(&mut config)?;
        save_config_file(&config)?;
    }
    if let Some((marker, marker_payload)) = legacy_migration {
        write_string_atomic(&marker, &marker_payload)?;
    }
    Ok(config)
}

/// Older releases enabled one-hour session affinity by default even when the
/// selected strategy was round-robin. Most API clients send a stable session
/// identifier, so the affinity wrapper bypassed the round-robin selector after
/// the first request and exhausted one account. Migrate that old default once;
/// after the marker exists, an explicit user choice is preserved.
fn migrate_legacy_round_robin_affinity(config: &mut MultiModelApiConfig) -> Result<bool, String> {
    let marker = data_dir()?.join(".multi_model_round_robin_affinity_migrated_v1");
    if marker.exists() {
        return Ok(false);
    }
    let changed = config.routing_strategy == "round-robin" && config.session_affinity;
    if changed {
        config.session_affinity = false;
        // Persist the corrected value before committing the migration marker.
        // A failed write must remain retryable on the next launch.
        save_config_file(config)?;
    }
    let payload = serde_json::to_string_pretty(&json!({
        "version": 1,
        "migratedAt": chrono::Utc::now().to_rfc3339(),
        "disabledLegacyDefault": changed
    }))
    .unwrap_or_else(|_| "{\"version\":1}".into());
    write_string_atomic(&marker, &payload)?;
    Ok(changed)
}

fn migrate_legacy_key_records(
    config: &mut MultiModelApiConfig,
) -> Result<Option<(PathBuf, String)>, String> {
    let current_root = data_dir()?;
    let marker = current_root.join(".legacy_multi_model_keys_migrated_v1");
    if marker.exists() {
        return Ok(None);
    }

    let mut sources: Vec<(PathBuf, &'static str, &'static str)> = Vec::new();
    if let Some(parent) = current_root.parent() {
        let cockpit = parent.join(".antigravity_cockpit");
        sources.push((
            cockpit
                .join("codex_local_access_sidecar")
                .join("manifest.json"),
            "apiKeys",
            "legacy:cockpit:codex-sidecar",
        ));
        sources.push((
            cockpit.join(STATE_FILE),
            "apiKeys",
            "legacy:cockpit:multi-model",
        ));
    }
    #[cfg(windows)]
    sources.push((
        PathBuf::from(r"F:\C.le.控制台\desktop-src\multi-platform-proxy-api\config.json"),
        "localApiKeys",
        "legacy:old-console:multi-platform-proxy-api",
    ));

    let archive_root = current_root
        .join("legacy_import")
        .join("api_service_records");
    std::fs::create_dir_all(&archive_root)
        .map_err(|error| format!("创建旧 API 服务记录归档失败: {error}"))?;
    let mut imported = 0usize;
    let mut archived = 0usize;
    let mut discovered = 0usize;
    for (index, (path, property, source)) in sources.iter().enumerate() {
        if !path.is_file() {
            continue;
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("读取旧 API Key 记录失败 {}: {error}", path.display()))?;
        let value: Value = serde_json::from_str(&raw)
            .map_err(|error| format!("解析旧 API Key 记录失败 {}: {error}", path.display()))?;
        let archive_name = format!(
            "{index:02}-{}",
            path.file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("records.json")
        );
        let archive_path = archive_root.join(archive_name);
        if !archive_path.exists() {
            std::fs::copy(path, &archive_path)
                .map_err(|error| format!("归档旧 API Key 记录失败 {}: {error}", path.display()))?;
        }
        archived += 1;
        if let Some(records) = value.get(*property).and_then(Value::as_array) {
            discovered += records.len();
            imported += merge_legacy_api_keys(config, records, source);
        }
    }

    let marker_payload = serde_json::to_string_pretty(&json!({
        "version": 1,
        "migratedAt": chrono::Utc::now().to_rfc3339(),
        "archivedSourceFiles": archived,
        "discoveredRecords": discovered,
        "importedUniqueRecords": imported,
        "finalKeyRecords": config.api_keys.len(),
        "archiveDir": archive_root.to_string_lossy()
    }))
    .unwrap_or_else(|_| "{\"version\":1}".into());
    Ok(Some((marker, marker_payload)))
}

fn merge_legacy_api_keys(
    config: &mut MultiModelApiConfig,
    records: &[Value],
    source: &str,
) -> usize {
    let mut imported = 0usize;
    for (index, record) in records.iter().enumerate() {
        let key = record
            .as_str()
            .or_else(|| record.get("key").and_then(Value::as_str))
            .or_else(|| record.get("apiKey").and_then(Value::as_str))
            .unwrap_or_default()
            .trim()
            .to_string();
        if key.is_empty() || config.api_keys.iter().any(|item| item.key == key) {
            continue;
        }
        let string_list = |name: &str| {
            record
                .get(name)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|item| !item.is_empty())
                        .map(ToOwned::to_owned)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let legacy_label = record
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("Key");
        config.api_keys.push(MultiModelApiKey {
            id: record
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| format!("legacy-{value}"))
                .unwrap_or_else(|| format!("legacy-key-{}-{index}", uuid::Uuid::new_v4())),
            label: format!("旧记录 · {legacy_label}"),
            key,
            allowed_models: string_list("allowedModels"),
            excluded_models: string_list("excludedModels"),
            account_ids: string_list("accountIds"),
            model_prefix: record
                .get("modelPrefix")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            provider_gateway: record
                .get("providerGateway")
                .cloned()
                .filter(|value| !value.is_null()),
            source: source.to_string(),
            enabled: record
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        });
        imported += 1;
    }
    imported
}

fn save_config_file(config: &MultiModelApiConfig) -> Result<(), String> {
    let path = state_path()?;
    let raw = serde_json::to_string_pretty(config)
        .map_err(|error| format!("序列化多模型 API 配置失败: {error}"))?;
    write_string_atomic(&path, &raw)
}

fn xai_usage_path() -> Result<PathBuf, String> {
    Ok(data_dir()?.join(XAI_USAGE_FILE))
}

fn load_xai_usage_cache() -> Vec<XaiAccountUsage> {
    let Ok(path) = xai_usage_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_xai_usage_cache(items: &[XaiAccountUsage]) -> Result<(), String> {
    let path = xai_usage_path()?;
    let raw = serde_json::to_string_pretty(items)
        .map_err(|error| format!("序列化 Grok 额度缓存失败: {error}"))?;
    write_string_atomic(&path, &raw)
}

fn normalize_config(config: &mut MultiModelApiConfig) -> Result<(), String> {
    // Doubao routes saved before the thinking levels and media models existed get
    // them without waiting for a manual sync; a model the user disabled stays disabled.
    for route in config.accounts.iter_mut().filter(|route| route.provider == "doubao-web") {
        for model in crate::modules::doubao_chat_api::base_models() {
            if !route.models.iter().any(|known| known.id == model.id) { route.models.push(model); }
        }
    }
    // AWS Quick routes saved by 1.1.57 get the real model names, limits and
    // image support on load, not only on the next sync.
    rename_aws_quick_models(config);
    for route in config.accounts.iter_mut().filter(|route| route.source.starts_with(aws_quick::SOURCE_PREFIX)) {
        merge_workbuddy_models(&mut route.models, aws_quick_models());
    }
    apply_model_capacity_defaults(config);
    if config.port == 0 {
        config.port = DEFAULT_PORT;
    }
    config.access_scope = match config.access_scope.trim().to_ascii_lowercase().as_str() {
        "lan" => "lan".into(),
        _ => "localhost".into(),
    };
    config.routing_strategy = match config.routing_strategy.trim().to_ascii_lowercase().as_str() {
        "fill-first" | "fill_first" => "fill-first".into(),
        _ => "round-robin".into(),
    };
    if config.session_affinity_ttl.trim().is_empty() {
        config.session_affinity_ttl = default_session_ttl();
    }
    // Zero disables failover in the upstream SDK, while excessive retries can
    // duplicate paid generation work and amplify provider outages.
    config.request_retries = config.request_retries.clamp(1, 4);
    config.model_sync_interval_minutes = config.model_sync_interval_minutes.clamp(15, 1440);
    let mut keys = BTreeSet::new();
    for item in &mut config.api_keys {
        item.id = item.id.trim().to_string();
        if item.id.is_empty() {
            item.id = uuid::Uuid::new_v4().to_string();
        }
        item.key = item.key.trim().to_string();
        if item.key.is_empty() {
            item.key = random_key();
        }
        if !keys.insert(item.key.clone()) {
            return Err("下游 API Key 不能重复".into());
        }
    }
    // Codex/GPT desktop credentials belong exclusively to the dedicated Codex
    // service. Older builds synchronized them into this account pool; purge
    // those persisted routes before validation and sidecar synthesis.
    config
        .accounts
        .retain(|account| !is_separated_gpt_account(account));
    let mut account_ids = BTreeSet::new();
    for account in &mut config.accounts {
        account.id = account.id.trim().to_string();
        if account.id.is_empty() {
            account.id = uuid::Uuid::new_v4().to_string();
        }
        if !account_ids.insert(account.id.clone()) {
            return Err(format!("账号 ID 重复: {}", account.id));
        }
        account.provider = normalize_provider(&account.provider);
        // Remove the duplicate provider, not users' compatible gateway routes.
        // Keep IDs, keys, models and downstream account permissions intact.
        if account.provider == "openai" {
            account.provider = "custom".into();
            if account.base_url.trim().is_empty() {
                account.base_url = "https://api.openai.com/v1".into();
            }
        }
        account.cli_path = account.cli_path.trim().to_string();
        account.cli_profile = account.cli_profile.trim().to_string();
        if account.name.trim().is_empty() {
            account.name = format!("{} account", account.provider);
        }
        if account.enabled
            && account.auth_mode != "oauth_json"
            && !(account.provider == "doubao-work" && account.auth_mode == "local_cli")
            && !(account.provider == "claude-cli" && account.auth_mode == "local_cli" && account.source.starts_with("cle:claude-cli:"))
            && account.api_key.trim().is_empty()
            && account.credential_json.is_none()
        {
            return Err(format!(
                "账号 {} 缺少 API Key 或 OAuth credential",
                account.name
            ));
        }
        for model in &mut account.models {
            model.id = model.id.trim().to_string();
            model.alias = model.alias.trim().to_string();
        }
        account.models.retain(|model| !model.id.is_empty());
    }
    for key in &mut config.api_keys {
        key.account_ids.retain(|id| account_ids.contains(id));
    }
    Ok(())
}

fn apply_model_capacity_defaults(config: &mut MultiModelApiConfig) -> bool {
    let mut changed = false;
    for account in &mut config.accounts {
        let provider = normalize_provider(&account.provider);
        let capacity_channel = if provider == "gemini" && account.auth_mode == "oauth_json" {
            "gemini-cli"
        } else { provider.as_str() };
        let upstream_limits = cached_antigravity_capacities(account);
        for model in &mut account.models {
            let (input, output) = super::model_capacity::defaults(capacity_channel, model.id.trim());
            if model.max_input_tokens.filter(|value| *value > 0).is_none() && input.is_some() {
                model.max_input_tokens = input; changed = true;
            }
            if model.max_output_tokens.filter(|value| *value > 0).is_none() && output.is_some() {
                model.max_output_tokens = output; changed = true;
            }
            if let Some((input, output)) = upstream_limits.get(&model.id) {
                if input.is_some() && model.max_input_tokens != *input {
                    model.max_input_tokens = *input; changed = true;
                }
                if output.is_some() && model.max_output_tokens != *output {
                    model.max_output_tokens = *output; changed = true;
                }
            }
        }
    }
    changed
}

fn is_separated_gpt_account(account: &MultiModelAccount) -> bool {
    let provider = normalize_provider(&account.provider);
    provider == "codex"
        || provider == "chat2api"
        || provider == "aurora"
        || account.id == "local-chat2api"
        || account.id == "local-aurora"
}

fn normalize_provider(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "anthropic" | "claude" => "claude".into(),
        "google" | "gemini" => "gemini".into(),
        "grok" | "x.ai" | "xai" => "xai".into(),
        "seedance" | "doubao-seedance" | "doubao_seedance" => "doubao-seedance".into(),
        "openai" => "openai".into(),
        "codex" => "codex".into(),
        "" => "openai".into(),
        other => other
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' {
                    ch
                } else {
                    '-'
                }
            })
            .collect(),
    }
}

fn builtin_catalog() -> Vec<MultiModelCatalogEntry> {
    let specs: &[(&str, &str, &[&str])] = &[
        ("xai", "grok-4.3", &["text", "vision", "reasoning"]),
        ("xai", "grok-4.20-0309-reasoning", &["text", "reasoning"]),
        ("xai", "grok-4.20-0309-non-reasoning", &["text"]),
        ("xai", "grok-4.20-multi-agent-0309", &["text", "reasoning"]),
        ("xai", "grok-3-mini", &["text", "reasoning"]),
        ("xai", "grok-3-mini-fast", &["text", "reasoning"]),
        ("xai", "grok-imagine-image", &["image"]),
        ("xai", "grok-imagine-image-quality", &["image"]),
        ("xai", "grok-imagine-video", &["video"]),
        (
            "antigravity",
            "claude-opus-4-6-thinking",
            &["text", "vision", "reasoning"],
        ),
        (
            "antigravity",
            "claude-sonnet-4-6",
            &["text", "vision", "reasoning"],
        ),
        (
            "antigravity",
            "gemini-3-pro-high",
            &["text", "vision", "reasoning"],
        ),
        ("antigravity", "gemini-3-flash", &["text", "vision"]),
        (
            "antigravity",
            "gemini-3.1-flash-image",
            &["text", "vision", "image"],
        ),
        ("antigravity", "veo-3.1-generate-preview", &["video"]),
        (
            "claude",
            "claude-opus-4-6",
            &["text", "vision", "reasoning"],
        ),
        (
            "claude",
            "claude-sonnet-4-6",
            &["text", "vision", "reasoning"],
        ),
        (
            "gemini",
            "gemini-3.1-pro-preview",
            &["text", "vision", "reasoning"],
        ),
        ("gemini", "gemini-3-flash-preview", &["text", "vision"]),
        ("gemini", "veo-3.1-generate-preview", &["video"]),
        ("gemini", "veo-3.0-generate-preview", &["video"]),
        ("doubao-seedance", "doubao-seedance-1.5-pro", &["video"]),
        (
            "doubao-seedance",
            "doubao-seedance-1.0-pro-fast",
            &["video"],
        ),
    ];
    specs
        .iter()
        .map(|(provider, id, caps)| MultiModelCatalogEntry {
            provider: (*provider).into(),
            id: (*id).into(),
            capabilities: caps.iter().map(|item| (*item).into()).collect(),
            max_input_tokens: super::model_capacity::defaults(provider, id).0,
            max_output_tokens: super::model_capacity::defaults(provider, id).1,
        })
        .collect()
}

fn catalog_for_config(config: &MultiModelApiConfig) -> Vec<MultiModelCatalogEntry> {
    // Antigravity availability is account-scoped and changes independently of
    // the application release. Static suggestions must not be presented as
    // callable models; only enabled, saved account models are authoritative.
    let mut result = builtin_catalog()
        .into_iter()
        .filter(|entry| entry.provider != "antigravity")
        .collect::<Vec<_>>();
    let mut seen: BTreeSet<(String, String)> = result
        .iter()
        .map(|entry| (entry.provider.clone(), entry.id.to_ascii_lowercase()))
        .collect();
    let mut account_entries = BTreeSet::new();
    for account in config.accounts.iter().filter(|account| account.enabled) {
        for model in &account.models {
            let key = (account.provider.clone(), model.id.to_ascii_lowercase());
            if !model.enabled { continue; }
            if seen.insert(key.clone()) {
                result.push(MultiModelCatalogEntry {
                    provider: account.provider.clone(),
                    id: model.id.clone(),
                    capabilities: model.capabilities.clone(),
                    max_input_tokens: model.max_input_tokens,
                    max_output_tokens: model.max_output_tokens,
                });
                account_entries.insert(key);
            } else if let Some(entry) = result.iter_mut().find(|entry| entry.provider == account.provider && entry.id.eq_ignore_ascii_case(&model.id)) {
                if account_entries.insert(key) {
                    // A configured channel overrides a generic suggestion.
                    entry.capabilities = model.capabilities.clone();
                    entry.max_input_tokens = model.max_input_tokens;
                    entry.max_output_tokens = model.max_output_tokens;
                } else {
                    // Match the API's rotating pool: advertise the minimum of
                    // known per-account maxima, never another account's budget.
                    entry.max_input_tokens = match (entry.max_input_tokens, model.max_input_tokens) {
                        (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b),
                    };
                    entry.max_output_tokens = match (entry.max_output_tokens, model.max_output_tokens) {
                        (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b),
                    };
                }
            }
        }
    }
    result
}

fn model_json(model: &MultiModelDefinition, image_flag: bool) -> Value {
    let mut value = json!({"name": model.id, "alias": model.alias});
    if image_flag && model.capabilities.iter().any(|cap| cap == "image") {
        value["image"] = Value::Bool(true);
    }
    value
}

fn claude_web_cookie_value<'a>(auth_export: &'a Value, name: &str) -> Option<&'a str> {
    auth_export
        .get("cookies")?
        .as_array()?
        .iter()
        .find(|cookie| cookie.get("name").and_then(Value::as_str) == Some(name))?
        .get("value")?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn claude_web_runtime_account(
    account: &MultiModelAccount,
    fallback_proxy_url: &str,
) -> Result<Value, String> {
    let credential = account
        .credential_json
        .as_ref()
        .ok_or_else(|| format!("Claude Web 账号 {} 缺少认证记录", account.name))?;
    let export_path = credential
        .get("auth_export_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Claude Web 账号 {} 缺少 auth export 路径", account.name))?;
    let raw = std::fs::read_to_string(export_path).map_err(|error| {
        format!(
            "读取 Claude Web 账号 {} 的 auth export 失败: {error}",
            account.name
        )
    })?;
    let auth_export: Value = serde_json::from_str(&raw).map_err(|error| {
        format!(
            "解析 Claude Web 账号 {} 的 auth export 失败: {error}",
            account.name
        )
    })?;
    let session_key = claude_web_cookie_value(&auth_export, "sessionKey")
        .ok_or_else(|| format!("Claude Web 账号 {} 缺少 sessionKey", account.name))?;
    let organization_id = claude_web_cookie_value(&auth_export, "lastActiveOrg")
        .ok_or_else(|| format!("Claude Web 账号 {} 缺少 lastActiveOrg", account.name))?;
    let cookie_header = auth_export
        .get("cookies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|cookie| {
            let name = cookie.get("name")?.as_str()?.trim();
            let value = cookie.get("value")?.as_str()?.trim();
            if name.is_empty()
                || value.is_empty()
                || name.contains([';', '='])
                || value.contains(['\r', '\n', ';'])
            {
                return None;
            }
            Some(format!("{name}={value}"))
        })
        .collect::<Vec<_>>()
        .join("; ");
    let subscription = crate::modules::subscription_proxy::enabled_local_proxy();
    let proxy_url = if let Some(proxy) = subscription.as_deref() {
        proxy
    } else if account.proxy_url.trim().is_empty() {
        fallback_proxy_url.trim()
    } else {
        account.proxy_url.trim()
    };
    Ok(json!({
        "id": account.id,
        "label": account.name,
        "sessionKey": session_key,
        "lastActiveOrg": organization_id,
        "cookieHeader": cookie_header,
        "proxyUrl": proxy_url,
        "enabled": true
    }))
}

fn loopback_proxy_is_available(proxy_url: &str) -> Option<bool> {
    let parsed = url::Url::parse(proxy_url.trim()).ok()?;
    let host = parsed.host_str()?.trim_matches(|ch| ch == '[' || ch == ']');
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    let address = format!("127.0.0.1:{port}").parse().ok()?;
    Some(
        std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(350))
            .is_ok(),
    )
}

fn managed_antigravity_model_quotas() -> BTreeMap<String, BTreeMap<String, i32>> {
    account::list_accounts()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|managed| {
            let quota = managed.quota?;
            let models = quota
                .models
                .into_iter()
                .filter(|model| is_routable_antigravity_model(&model.name))
                .map(|model| {
                    (
                        model.name.trim().to_ascii_lowercase(),
                        model.percentage.clamp(0, 100),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            (!models.is_empty()).then_some((managed.id, models))
        })
        .collect()
}

fn write_launch_files(config: &MultiModelApiConfig) -> Result<MultiModelLaunch, String> {
    let root = sidecar_dir()?;
    let auths = root.join("auths");
    std::fs::create_dir_all(&auths)
        .map_err(|error| format!("创建多模型 API sidecar 目录失败: {error}"))?;

    // Migrate before removing legacy auth files. A gateway may have already
    // rotated its copy since the account manager last saved its snapshot.
    for route in config.accounts.iter().filter(|route| route.auth_mode == "oauth_json") {
        let Some(id) = route.source.strip_prefix("cle:claude:") else { continue; };
        let path = auths.join(format!("{}.json", safe_file_name(&route.id)));
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err("无法读取旧 Claude 代理凭证，已停止清理".into()),
        };
        let candidate: Value = serde_json::from_slice(&raw).map_err(|_| "旧 Claude 代理凭证损坏，已保留原文件并停止清理")?;
        let expires = oauth_expiration(&candidate).map(|at| at.timestamp_millis())
            .or_else(|| candidate.get("expired").and_then(Value::as_i64).filter(|at| *at > 0)
                .map(|at| if at < 10_000_000_000 {at.saturating_mul(1000)} else {at}));
        claude_account::migrate_legacy_gateway_credential(id, &candidate, route.credential_json.as_ref(), expires)?;
    }

    let mut gemini_keys = Vec::new();
    let mut claude_keys = Vec::new();
    let mut compat = Vec::new();
    let mut providers = BTreeSet::new();
    let mut model_ids = BTreeSet::new();
    let mut aliases = Vec::new();
    let mut manifest_accounts = Vec::new();
    let mut account_auth_ids = BTreeMap::new();
    let mut expected_auth_files = BTreeSet::new();
    let antigravity_model_quotas = managed_antigravity_model_quotas();
    let effective_upstream_proxy = resolve_workbench_proxy(&config.upstream_proxy);
    let helper_port = config
        .port
        .checked_add(CLAUDE_WEB_HELPER_PORT_OFFSET)
        .unwrap_or(config.port - 1);
    let claude_web_internal_key = random_key();
    let mut claude_web_accounts = Vec::new();
    let mut claude_web_models = BTreeMap::<String, MultiModelDefinition>::new();
    let mut claude_cli_helpers = Vec::new();

    for account in config.accounts.iter().filter(|item| item.enabled && !(item.provider == "claude-cli" && CLAUDE_CLI_SUPPRESSED.load(Ordering::Relaxed))) {
        // A selected workbench subscription is authoritative even for older
        // accounts carrying a stale per-account proxy from another computer.
        let account_proxy = crate::modules::subscription_proxy::enabled_local_proxy()
            .unwrap_or_else(|| account.proxy_url.clone());
        let models: Vec<_> = account.models.iter().filter(|item| item.enabled).collect();
        for model in &models {
            model_ids.insert(model.id.clone());
            if !model.alias.is_empty() {
                model_ids.insert(model.alias.clone());
                aliases.push(json!({"sourceModel": model.id, "alias": model.alias, "fork": true}));
            }
        }
        let provider = normalize_provider(&account.provider);
        let cli_helper = if provider == "claude-cli" {
            let id = account.source.strip_prefix("cle:claude-cli:")
                .ok_or("Claude CLI 通道必须关联 C.le 账号")?;
            let helper = claude_cli_launch(id)?;
            claude_cli_helpers.push(helper.clone());
            Some(helper)
        } else { None };
        let workbuddy_id = account.source.strip_prefix("cle:workbuddy:");
        let native_id = (managed_provider_api::credential_supported(&provider)
            && (provider != "claude" || account.auth_mode == "oauth_json"))
            .then(|| account.source.strip_prefix(&format!("cle:{provider}:"))).flatten();
        let native_bridge_id = native_id.map(|id| format!("{provider}~{id}"));
        let bridge = if provider == "workbuddy" || native_id.is_some() {
            Some(workbuddy_api::descriptor().ok_or("WorkBuddy 凭证管理尚未启动")?)
        } else { None };
        let workbuddy_key = bridge.as_ref().zip(workbuddy_id).map(|(bridge, id)| bridge.key(id));
        let native_key = bridge.as_ref().zip(native_bridge_id.as_ref()).map(|(bridge,id)| bridge.key(id));
        let key = cli_helper.as_ref().map(|helper| helper.secret.as_str())
            .or(native_key.as_deref()).or(workbuddy_key.as_deref()).unwrap_or_else(|| account.api_key.trim());
        let common = json!({
            "api-key": key,
            "priority": account.priority,
            "prefix": account.prefix,
            "base-url": account.base_url,
            "proxy-url": account_proxy,
            "headers": account.headers,
            "models": models.iter().map(|item| model_json(item, false)).collect::<Vec<_>>()
        });
        match provider.as_str() {
            "claude-cli" => {
                let helper = cli_helper.as_ref().ok_or("Claude CLI helper 不可用")?;
                providers.insert("claude-cli".into());
                let mapped_models = models.iter().map(|model| json!({
                    "name": model.id.strip_prefix("claude-cli/").unwrap_or(&model.id),
                    "alias": model.id
                })).collect::<Vec<_>>();
                compat.push(json!({
                    "name": "claude-cli", "priority": account.priority,
                    "base-url": format!("http://127.0.0.1:{}/v1", helper.port),
                    "api-key-entries": [{"api-key": key, "proxy-url": "direct"}],
                    "models": mapped_models, "disable-cooling": true
                }));
            }
            "claude" if native_id.is_some() => {
                let bridge_id = native_bridge_id.as_ref().unwrap();
                providers.insert("claude".into());
                let mut entry = common.clone();
                entry["headers"]["X-Cle-Managed-Credential-URL"] = json!(bridge.as_ref().unwrap().url(bridge_id));
                claude_keys.push(entry);
            }
            "kiro" | "github-copilot" => {
                let bridge_id = native_bridge_id.as_ref().ok_or("原生代理账号必须关联 C.le 已登录账号")?;
                providers.insert(provider.clone());
                let mapped_models = models.iter().flat_map(|model| {
                    let prefix = format!("{provider}/");
                    let upstream = model.id.strip_prefix(&prefix).unwrap_or(&model.id);
                    let mut entries = vec![json!({"name":upstream,"alias":model.id})];
                    if !model.alias.trim().is_empty() { entries.push(json!({"name":upstream,"alias":model.alias})); }
                    entries
                }).collect::<Vec<_>>();
                compat.push(json!({"name":provider,"priority":account.priority,"base-url":"https://api.githubcopilot.com",
                    "api-key-entries":[{"api-key":key,"proxy-url":if account_proxy.trim().is_empty() {effective_upstream_proxy.as_str()} else {account_proxy.as_str()}}],
                    "headers":{"X-Cle-Managed-Credential-URL":bridge.as_ref().unwrap().url(bridge_id)},"models":mapped_models}));
            }
            "workbuddy" => {
                let managed_id = workbuddy_id.ok_or("WorkBuddy 代理账号必须关联 C.le 已登录账号")?;
                let managed = workbuddy_account::load_account(managed_id).ok_or("WorkBuddy 账号已删除")?;
                if workbuddy_account::paused(&managed) { continue; }
                providers.insert("workbuddy".to_string());
                let mapped_models = models.iter().flat_map(|model| {
                    let upstream = model.id.strip_prefix("workbuddy/").unwrap_or(&model.id);
                    let mut entries = vec![json!({"name": upstream, "alias": model.id})];
                    if !model.alias.trim().is_empty() { entries.push(json!({"name": upstream, "alias": model.alias})); }
                    entries
                }).collect::<Vec<_>>();
                compat.push(json!({
                    "name": "workbuddy", "priority": account.priority,
                    "base-url": format!("{}/v2", workbuddy_api::chat_base(&managed)),
                    "api-key-entries": [{"api-key": key, "proxy-url": if account_proxy.trim().is_empty() { effective_upstream_proxy.as_str() } else { account_proxy.as_str() }}],
                    "headers": {"X-Cle-Workbuddy-Credential-URL": bridge.as_ref().unwrap().url(managed_id)},
                    "models": mapped_models,
                }));
            }
            "doubao-web" => {
                // Doubao web chat is served by cle-cliproxy itself; the cookie
                // is fetched per request over the credential bridge.
                native_bridge_id.as_ref().ok_or("豆包对话通道必须关联 C.le 已登录的豆包账号")?;
            }
            "doubao-work" if account.auth_mode == "local_cli" => {
                // Doubao Work authenticates through its own signed-in desktop
                // renderer; its routes are intercepted by cle-cliproxy instead
                // of being registered as a CLIProxyAPI executor provider.
            }
            "claude-web" => {
                providers.insert("claude-web".to_string());
                claude_web_accounts.push(claude_web_runtime_account(
                    account,
                    &effective_upstream_proxy,
                )?);
                for model in &models {
                    claude_web_models
                        .entry(model.id.to_ascii_lowercase())
                        .or_insert_with(|| (*model).clone());
                }
            }
            "xai" if account.auth_mode == "oauth_json" || account.credential_json.is_some() => {
                // Native xAI OAuth credentials must be file-backed so CLIProxyAPI can
                // select the xAI executor and refresh expired access tokens.  Treating
                // them as OpenAI-compatible API keys leaves an empty api-key entry and
                // makes every Grok request fail with `auth_not_found`.
                let credential = account.credential_json.clone().unwrap_or_else(|| json!({}));
                let credential = normalize_oauth_credential("xai", credential);
                providers.insert("xai".to_string());
                write_auth_file(&auths, &account.id, &credential, &mut expected_auth_files)?;
            }
            "xai" => {
                providers.insert("xai".to_string());
                // xAI API keys use the OpenAI-compatible credential synthesizer.
                // OAuth credentials are handled by the guarded arm above.
                compat.push(json!({
                    "name": "xai",
                    "priority": account.priority,
                    "prefix": account.prefix,
                    "base-url": if account.base_url.trim().is_empty() { "https://api.x.ai/v1" } else { &account.base_url },
                    "api-key-entries": [{"api-key": key, "proxy-url": account_proxy}],
                    "models": models.iter().map(|item| model_json(item, true)).collect::<Vec<_>>(),
                    "headers": account.headers
                }));
            }
            "claude" if account.auth_mode != "oauth_json" => {
                providers.insert("claude".to_string());
                claude_keys.push(common);
            }
            "gemini" if account.auth_mode != "oauth_json" => {
                providers.insert("gemini".to_string());
                gemini_keys.push(common);
            }
            "openai" if account.auth_mode != "oauth_json" => {
                providers.insert("openai".to_string());
                compat.push(json!({
                    "name": "openai",
                    "priority": account.priority,
                    "prefix": account.prefix,

                    "base-url": if account.base_url.trim().is_empty() { "https://api.openai.com/v1" } else { &account.base_url },
                    "api-key-entries": [{"api-key": key, "proxy-url": account_proxy}],
                    "models": models.iter().map(|item| model_json(item, true)).collect::<Vec<_>>(),
                    "headers": account.headers,
                    "disable-cooling": true
                }));
            }
            "doubao-seedance" => {
                // Seedance uses browser connect.sid credentials and is handled
                // directly by the integrated Go gateway on the same 1466 port.
                // Do not synthesize a second OpenAI-compatible upstream here.
                providers.insert("doubao-seedance".to_string());
            }
            _ if account.auth_mode == "oauth_json" || account.credential_json.is_some() => {
                let credential = account.credential_json.clone().unwrap_or_else(|| json!({}));
                let mut credential = normalize_oauth_credential(&provider, credential);
                if credential.get("type").is_none() {
                    credential["type"] = Value::String(provider.clone());
                }
                let credential_type = credential
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(&provider);
                providers.insert(normalize_provider(credential_type));
                write_auth_file(&auths, &account.id, &credential, &mut expected_auth_files)?;
            }
            _ => {
                providers.insert(provider.clone());
                let compat_models = models.iter().flat_map(|model| {
                    if account.source.starts_with("agent2api:") || account.source.starts_with(aws_quick::SOURCE_PREFIX) {
                        // the bridge takes Quick's mode names, clients the real model names
                        let upstream: &str = match account.source.starts_with(aws_quick::SOURCE_PREFIX).then(|| aws_quick::upstream_mode(&model.id)).flatten() {
                            Some(mode) => mode,
                            None => model.id.strip_prefix(&format!("{provider}/")).unwrap_or(&model.id),
                        };
                        let mut entries = vec![json!({"name": upstream, "alias": model.id})];
                        if !model.alias.is_empty() { entries.push(json!({"name": upstream, "alias": model.alias})); }
                        entries
                    } else { vec![model_json(model, true)] }
                }).collect::<Vec<_>>();
                compat.push(json!({
                    "name": provider,
                    "priority": account.priority,
                    "prefix": account.prefix,
                    "base-url": account.base_url,
                    "api-key-entries": [{"api-key": key, "proxy-url": if account.source.starts_with("agent2api:") || account.source.starts_with(aws_quick::SOURCE_PREFIX) { "direct" } else { &account_proxy }}],
                    "models": compat_models,
                    "headers": account.headers,
                    "disable-cooling": true
                }));
            }
        }
        let manifest_provider = if provider == "claude-web" {
            "claude-web".to_string()
        } else if account.auth_mode == "oauth_json" {
            account
                .credential_json
                .as_ref()
                .and_then(|value| value.get("type"))
                .and_then(Value::as_str)
                .map(normalize_provider)
                .unwrap_or_else(|| provider.clone())
        } else {
            provider.clone()
        };
        let manifest_auth_id = if provider == "claude-web" || provider == "doubao-work" || provider == "workbuddy" || native_id.is_some() {
            account.id.clone()
        } else if account.auth_mode == "oauth_json" || account.credential_json.is_some() {
            format!("{}.json", safe_file_name(&account.id))
        } else {
            account.id.clone()
        };
        let model_quotas = account
            .source
            .strip_prefix("cle:antigravity:")
            .and_then(|managed_id| antigravity_model_quotas.get(managed_id))
            .cloned()
            .unwrap_or_default();
        account_auth_ids.insert(account.id.clone(), manifest_auth_id.clone());
        let mut manifest_headers = account.headers.clone();
        if provider == "doubao-web" {
            if let (Some(bridge), Some(bridge_id)) = (bridge.as_ref(), native_bridge_id.as_ref()) {
                manifest_headers.insert("X-Cle-Doubao-Credential-URL".into(), bridge.url(bridge_id));
            }
        }
        manifest_accounts.push(json!({
            "id": account.id,
            "email": account.name,
            "authId": manifest_auth_id,
            "upstreamApiKey": if provider == "claude-web" { claude_web_internal_key.as_str() } else { key },
            "cliPath": if provider == "doubao-work" { account.cli_path.as_str() } else { "" },
            "cliApp": if provider == "doubao-work" { account.cli_app.as_str() } else { "" },
            "cliProfile": if provider == "doubao-work" { account.cli_profile.as_str() } else { "" },
            "provider": manifest_provider,
            "baseUrl": account.base_url,
            "proxyUrl": if account_proxy.trim().is_empty() { effective_upstream_proxy.as_str() } else { account_proxy.as_str() },
            "headers": manifest_headers,
            "priority": account.priority,
            "modelQuotas": model_quotas,
            "modelLimits": models.iter().flat_map(|model| {
                let limits = json!({"maxInputTokens": model.max_input_tokens, "maxOutputTokens": model.max_output_tokens});
                let mut entries = vec![(model.id.clone(), limits.clone())];
                if !model.alias.trim().is_empty() { entries.push((model.alias.clone(), limits)); }
                entries
            }).collect::<BTreeMap<_, _>>(),
            "models": models.iter().flat_map(|model| {
                let mut ids = vec![model.id.clone()];
                if !model.alias.trim().is_empty() {
                    ids.push(model.alias.clone());
                }
                ids
            }).collect::<Vec<_>>()
        }));
    }

    let claude_web_launch = if claude_web_accounts.is_empty() {
        None
    } else {
        let helper_dir = root.join("claude-web");
        std::fs::create_dir_all(&helper_dir)
            .map_err(|error| format!("创建 Claude Web helper 目录失败: {error}"))?;
        let helper_config_path = helper_dir.join("config.json");
        let helper_runtime_path = helper_dir.join("runtime.json");
        let helper_config = json!({
            "enabled": true,
            "listenHost": "127.0.0.1",
            "listenPort": helper_port,
            "upstreamBaseUrl": "https://claude.ai",
            "transportMode": "direct_http",
            "helperMode": "disabled",
            "probeBeforeStart": false,
            "preferBrowserOn403": false,
            "respectRetryAfter": true,
            "streamFirstChunkTimeoutMs": 12000,
            "maxRetries": config.request_retries.max(1),
            "cooldownMinutes": 15,
            "claudeDailyLimit": 100,
            "requireApiKey": false,
            "localApiKey": claude_web_internal_key,
            "accounts": claude_web_accounts
        });
        write_string_atomic(
            &helper_config_path,
            &serde_json::to_string_pretty(&helper_config).unwrap(),
        )?;
        let helper_model_values = claude_web_models
            .values()
            .map(|model| model_json(model, false))
            .collect::<Vec<_>>();
        compat.push(json!({
            "name": "claude-web",
            "priority": 0,
            "base-url": format!("http://127.0.0.1:{helper_port}/v1"),
            // The global proxy is intended for remote providers.  Explicitly
            // bypass it for the loopback helper or the proxy turns a healthy
            // local Claude response into an immediate 502.
            "api-key-entries": [{"api-key": claude_web_internal_key, "proxy-url": "direct"}],
            "models": helper_model_values
        }));
        Some(ClaudeWebLaunch {
            config_path: helper_config_path,
            runtime_path: helper_runtime_path,
            port: helper_port,
        })
    };

    for entry in builtin_catalog() {
        if entry.provider == "antigravity" {
            continue;
        }
        if providers.contains(&entry.provider)
            || (entry.provider == "gemini" && providers.contains("gemini-cli"))
        {
            model_ids.insert(entry.id);
        }
    }
    cleanup_auth_files(&auths, &expected_auth_files)?;

    let bind = if config.access_scope == "lan" {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    let config_path = root.join("config.json");
    let runtime_path = root.join("runtime_state.json");
    let sidecar_config = json!({
        "host": bind,
        "port": config.port,
        "auth-dir": auths.to_string_lossy(),
        "api-keys": config.api_keys.iter().filter(|item| item.enabled).map(|item| item.key.clone()).collect::<Vec<_>>(),
        "proxy-url": effective_upstream_proxy,
        "request-retry": config.request_retries,
        "nonstream-keepalive-interval": 15,
        "streaming": {
            "keepalive-seconds": 15,
            "bootstrap-retries": config.request_retries.min(2),
            "bootstrap-retry-base-delay-ms": 350,
            "bootstrap-retry-max-delay-ms": 2500,
            "stream-open-timeout-ms": 30000,
            "stream-idle-timeout-ms": 90000,
            "image-stream-open-timeout-ms": 120000,
            "image-stream-idle-timeout-ms": 180000,
            "stream-open-max-attempts": config.request_retries.min(2).saturating_add(1)
        },
        "debug": config.debug_logs,
        "request-log": config.debug_logs,
        "passthrough-headers": true,
        "disable-image-generation": false,
        "routing": {
            "strategy": config.routing_strategy,
            "session-affinity": config.session_affinity,
            "session-affinity-ttl": config.session_affinity_ttl
        },
        "gemini-api-key": gemini_keys,
        "claude-api-key": claude_keys,
        "openai-compatibility": compat
    });
    let runtime_state = json!({
        "apiKeys": config.api_keys.iter().map(|item| json!({
            "id": item.id,
            "label": item.label,
            "key": item.key,
            "allowedModels": item.allowed_models,
            "excludedModels": item.excluded_models,
            "accountIds": item.account_ids.iter().filter_map(|account_id| {
                account_auth_ids.get(account_id).cloned().or_else(|| {
                    account_auth_ids.values().any(|auth_id| auth_id == account_id).then(|| account_id.clone())
                })
            }).collect::<Vec<_>>(),
            "modelPrefix": item.model_prefix,
            "providerGateway": item.provider_gateway,
            "enabled": item.enabled
        })).collect::<Vec<_>>(),
        "accounts": manifest_accounts,
        "modelIds": model_ids,
        "modelAliases": aliases,
        "excludedModels": [],
        "routingStrategy": config.routing_strategy,
        "providers": providers,
        "nativeModelRegistry": true,
        "debugLogs": config.debug_logs
    });
    write_string_atomic(
        &config_path,
        &serde_json::to_string_pretty(&sidecar_config).unwrap(),
    )?;
    write_string_atomic(
        &runtime_path,
        &serde_json::to_string_pretty(&runtime_state).unwrap(),
    )?;
    Ok(MultiModelLaunch {
        config_path,
        runtime_path,
        claude_web: claude_web_launch,
        claude_cli: claude_cli_helpers,
    })
}

fn safe_file_name(id: &str) -> String {
    id.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn write_auth_file(
    dir: &Path,
    id: &str,
    credential: &Value,
    expected: &mut BTreeSet<String>,
) -> Result<(), String> {
    let file = format!("{}.json", safe_file_name(id));
    expected.insert(file.clone());
    let path = dir.join(&file);
    let existing = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let mut credential = credential.clone();
    preserve_project_id(&mut credential, existing.as_ref());
    if let Some(project_id) = project_id_from_credential(&credential) {
        if let Some(account_id) = id.strip_prefix("cle-antigravity-") {
            let _ = account::remember_project_id(account_id, &project_id);
        }
    }
    let raw = serde_json::to_string_pretty(&credential)
        .map_err(|error| format!("序列化账号 credential 失败: {error}"))?;
    write_string_atomic(&path, &raw)
}

fn cleanup_auth_files(dir: &Path, expected: &BTreeSet<String>) -> Result<(), String> {
    for entry in std::fs::read_dir(dir).map_err(|error| format!("读取 auth 目录失败: {error}"))?
    {
        let entry = entry.map_err(|error| format!("读取 auth 文件失败: {error}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.path().is_file() && name.ends_with(".json") && !expected.contains(&name) {
            std::fs::remove_file(entry.path())
                .map_err(|error| format!("清理旧 auth 文件失败: {error}"))?;
        }
    }
    Ok(())
}

fn claude_web_binary_file_names() -> Vec<String> {
    let target = env!("CLE_RUST_TARGET");
    if cfg!(target_os = "windows") {
        vec![
            format!("cockpit-cliproxy-{target}.exe"),
            "cockpit-cliproxy.exe".into(),
        ]
    } else {
        vec![
            format!("cockpit-cliproxy-{target}"),
            "cockpit-cliproxy".into(),
        ]
    }
}

fn push_claude_web_binary_candidates(candidates: &mut Vec<PathBuf>, dir: &Path) {
    for name in claude_web_binary_file_names() {
        let path = dir.join(name);
        if !candidates.iter().any(|candidate| candidate == &path) {
            candidates.push(path);
        }
    }
}

fn claude_web_binary_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| format!("读取当前程序路径失败: {error}"))?;
    let parent = exe.parent().ok_or("当前程序路径没有父目录")?;
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let dev_dir = manifest_dir.join("../sidecars/cockpit-cliproxy/bin");
    let mut candidates = Vec::new();
    if cfg!(debug_assertions) {
        push_claude_web_binary_candidates(&mut candidates, &dev_dir);
    }
    push_claude_web_binary_candidates(&mut candidates, parent);
    if let Some(contents_dir) = parent.parent() {
        push_claude_web_binary_candidates(&mut candidates, &contents_dir.join("Resources"));
    }
    if !cfg!(debug_assertions) {
        push_claude_web_binary_candidates(&mut candidates, &dev_dir);
    }
    candidates
        .iter()
        .find(|path| path.exists())
        .cloned()
        .ok_or_else(|| {
            format!(
                "Claude Web helper 二进制不存在，已检查: {}。请重新构建应用。",
                candidates
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

async fn start_claude_web_helper(launch: &ClaudeWebLaunch) -> Result<Child, String> {
    let binary = claude_web_binary_path()?;
    let mut command = Command::new(&binary);
    command
        .arg("--config")
        .arg(&launch.config_path)
        .arg("--runtime-state")
        .arg(&launch.runtime_path)
        .current_dir(
            launch
                .config_path
                .parent()
                .unwrap_or_else(|| Path::new(".")),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000);
    let mut child = command
        .spawn()
        .map_err(|error| format!("Failed to start Claude Web helper: {error}"))?;
    if let Some(pid) = child.id() {
        crate::modules::windows_job::assign_child_pid(pid);
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                logger::log_warn(&format!("[MultiModelAPI][claude-web] {line}"));
            }
        });
    }
    let address = format!("127.0.0.1:{}", launch.port);
    for _ in 0..100 {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("Claude Web helper 提前退出: {status}"));
        }
        if tokio::net::TcpStream::connect(&address).await.is_ok() {
            return Ok(child);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill().await;
    Err("Claude Web helper 启动超时".into())
}

struct ClaudeCliTools {
    node: PathBuf,
    executable: PathBuf,
    script: Option<PathBuf>,
    bundle: PathBuf,
}

fn claude_cli_tools() -> Result<ClaudeCliTools, String> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        dirs.extend([home.join(".local/bin"), home.join(".volta/bin"), home.join(".npm-global/bin")]);
        if let Ok(entries) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut versions: Vec<_> = entries.flatten().map(|e| e.path().join("bin")).collect();
            versions.sort();
            versions.reverse();
            dirs.extend(versions);
        }
    }
    dirs.extend([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") { dirs.push(PathBuf::from(appdata).join("npm")); }
        if let Some(programs) = std::env::var_os("ProgramFiles") { dirs.push(PathBuf::from(programs).join("nodejs")); }
    }
    let node_name = if cfg!(target_os = "windows") { "node.exe" } else { "node" };
    let node = dirs.iter().map(|d| d.join(node_name)).filter(|p| p.is_file()).find(|candidate| {
        let Ok(version) = std::process::Command::new(candidate).arg("--version").output() else { return false };
        let major = String::from_utf8_lossy(&version.stdout).trim_start_matches('v')
            .split('.').next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
        version.status.success() && major >= 20
    }).ok_or("Claude CLI 订阅通道需要安装 Node.js 20 或更新版本")?;
    let cli_name = if cfg!(target_os = "windows") { "claude.exe" } else { "claude" };
    let native_cli = dirs.iter().map(|d| d.join(cli_name)).find(|p| p.is_file());
    let (executable, script) = if let Some(cli) = native_cli {
        (cli, None)
    } else {
        // npm's Windows shim is a .cmd file; invoke its JS entry through node
        // without a shell so arguments never undergo shell interpolation.
        let script = dirs.iter().map(|d| d.join("node_modules/@anthropic-ai/claude-code/cli.js"))
            .find(|p| p.is_file()).ok_or("Claude CLI 订阅通道需要先安装 Claude Code CLI")?;
        (node.clone(), Some(script))
    };
    let mut bundles = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            bundles.push(dir.join("../Resources/scripts/cle-claude-cli.bundle.cjs"));
            bundles.push(dir.join("resources/scripts/cle-claude-cli.bundle.cjs"));
            bundles.push(dir.join("scripts/cle-claude-cli.bundle.cjs"));
        }
    }
    bundles.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../third_party/claude-cli-proxy/cle-claude-cli.bundle.cjs"));
    let bundle = bundles.into_iter().find(|p| p.is_file()).ok_or("Claude CLI 代理组件不存在，请重新安装 C.le")?;
    Ok(ClaudeCliTools { node, executable, script, bundle })
}

async fn start_claude_cli_helper(launch: &ClaudeCliLaunch, tools: &ClaudeCliTools) -> Result<Child, String> {
    let mut command = Command::new(&tools.node);
    command.arg(&tools.bundle).arg(launch.port.to_string())
        .env("CLE_CREDENTIAL_URL", &launch.credential_url)
        .env("CLE_CREDENTIAL_KEY", &launch.credential_key)
        .env("CLE_PROXY_AUTH_TOKEN", &launch.secret)
        .env("CLE_CLAUDE_CLI", &tools.executable)
        .env("CLAUDE_PROXY_HOST", "127.0.0.1")
        .env("CLAUDE_PROXY_RUNTIME", "print")
        .env("CLAUDE_PROXY_WARM_POOL", "0")
        .env("CLAUDE_PROXY_ALLOW_RUNTIME_OVERRIDE", "0")
        .env("CLAUDE_PROXY_TOOLS_TRANSLATION", "0")
        .env("CLAUDE_PROXY_TRACE_ENABLED", "0")
        .env_remove("CLAUDE_PROXY_TRACE_SQLITE_PATH")
        .env_remove("CLAUDE_PROXY_TRACE_EXPORT_URL")
        .env_remove("DEBUG")
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(script) = &tools.script { command.env("CLE_CLAUDE_CLI_SCRIPT", script); }
    else { command.env_remove("CLE_CLAUDE_CLI_SCRIPT"); }
    if let Some(node_dir) = tools.node.parent() {
        let mut paths = vec![node_dir.to_path_buf()];
        if let Some(path) = std::env::var_os("PATH") { paths.extend(std::env::split_paths(&path)); }
        if let Ok(path) = std::env::join_paths(paths) { command.env("PATH", path); }
    }
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000);
    let mut child = command.spawn().map_err(|error| format!("无法启动 Claude CLI 订阅通道: {error}"))?;
    if let Some(pid) = child.id() {
        crate::modules::windows_job::assign_child_pid(pid);
    }
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(1)).build()
        .map_err(|error| error.to_string())?;
    for _ in 0..100 {
        if let Ok(Some(status)) = child.try_wait() { return Err(format!("Claude CLI 通道启动失败: {status}")); }
        if client.get(format!("http://127.0.0.1:{}/health", launch.port))
            .bearer_auth(&launch.secret).send().await.is_ok_and(|response| response.status().is_success()) {
            return Ok(child);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = child.kill().await;
    Err("Claude CLI 通道启动超时".into())
}

async fn stop_runtime_locked(state: &mut RuntimeState) {
    if let Some(mut child) = state.child.take() {
        let _ = child.kill().await;
        let _ = timeout(Duration::from_secs(5), child.wait()).await;
    }
    for mut helper in state.helpers.drain(..) {
        let _ = helper.kill().await;
        let _ = timeout(Duration::from_secs(5), helper.wait()).await;
    }
    let adopted = std::mem::take(&mut state.adopted_pids);
    if !adopted.is_empty() {
        let _ = process::kill_owned_sidecar_pids(&adopted);
    }
}

fn oauth_expiration(credential: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    for key in ["expired", "expiry", "expires_at", "expiresAt"] {
        if let Some(value) = credential.get(key).and_then(Value::as_str) {
            if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(value.trim()) {
                return Some(parsed);
            }
        }
    }
    None
}

fn hydrate_persisted_xai_credentials(config: &mut MultiModelApiConfig) -> Result<bool, String> {
    let auth_dir = sidecar_dir()?.join("auths");
    let mut changed = false;
    for account in config.accounts.iter_mut().filter(|account| {
        account.enabled
            && normalize_provider(&account.provider) == "xai"
            && (account.auth_mode == "oauth_json" || account.credential_json.is_some())
    }) {
        let path = auth_dir.join(format!("{}.json", safe_file_name(&account.id)));
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(persisted) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if persisted.get("type").and_then(Value::as_str) != Some("xai")
            || persisted
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .is_empty()
        {
            continue;
        }
        let incoming_expiry = account.credential_json.as_ref().and_then(oauth_expiration);
        let persisted_expiry = oauth_expiration(&persisted);
        let persisted_is_newer = match (persisted_expiry, incoming_expiry) {
            (Some(persisted), Some(incoming)) => persisted > incoming,
            (Some(_), None) => true,
            _ => {
                persisted.get("last_refresh").is_some()
                    && account
                        .credential_json
                        .as_ref()
                        .and_then(|value| value.get("last_refresh"))
                        .is_none()
            }
        };
        if persisted_is_newer {
            account.credential_json = Some(persisted);
            changed = true;
        }
    }
    Ok(changed)
}

fn workbench_proxy_option(explicit: &str, system_target: &str) -> Option<String> {
    if let Some(subscription) = crate::modules::subscription_proxy::enabled_local_proxy() {
        return Some(subscription);
    }
    if !explicit.trim().is_empty() {
        return Some(explicit.trim().to_string());
    }
    codex_local_access::system_proxy_url_for_target(system_target)
}

fn subscription_or_explicit(explicit: &str) -> String {
    crate::modules::subscription_proxy::enabled_local_proxy()
        .unwrap_or_else(|| explicit.trim().to_string())
}

fn resolve_workbench_proxy(explicit: &str) -> String {
    if let Some(subscription) = crate::modules::subscription_proxy::enabled_local_proxy() {
        return subscription;
    }
    if !explicit.trim().is_empty() {
        return explicit.trim().to_string();
    }
    let detected =
        codex_local_access::system_proxy_url_for_target("https://api.openai.com").unwrap_or_default();
    if loopback_proxy_is_available(&detected) == Some(false) {
        logger::log_warn(&format!(
            "[MultiModelAPI] 检测到本机系统代理但端口不可用，已自动回退直连: {}",
            detected
        ));
        String::new()
    } else {
        detected
    }
}

async fn refresh_xai_credentials(config: &mut MultiModelApiConfig, force: bool) -> bool {
    const XAI_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
    let system_proxy = if crate::modules::subscription_proxy::enabled_local_proxy().is_some() {
        crate::modules::subscription_proxy::enabled_local_proxy()
    } else {
        codex_local_access::system_proxy_url_for_target("https://auth.x.ai")
    };
    let mut changed = false;

    for account in config.accounts.iter_mut().filter(|account| {
        account.enabled
            && normalize_provider(&account.provider) == "xai"
            && (account.auth_mode == "oauth_json" || account.credential_json.is_some())
    }) {
        let Some(credential) = account.credential_json.as_mut() else {
            continue;
        };
        let due = force
            || oauth_expiration(credential)
                .map(|expiry| {
                    expiry <= chrono::Utc::now().fixed_offset() + chrono::Duration::minutes(5)
                })
                .unwrap_or_else(|| {
                    credential
                        .get("access_token")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .is_empty()
                });
        if !due {
            continue;
        }
        let refresh_token = credential
            .get("refresh_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        if refresh_token.is_empty() {
            logger::log_warn(&format!(
                "[MultiModelAPI][xAI] 账号 {} 已过期但缺少 refresh_token",
                account.name
            ));
            continue;
        }
        let token_endpoint = credential
            .get("token_endpoint")
            .or_else(|| credential.get("token_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("https://auth.x.ai/oauth2/token")
            .to_string();

        let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(20));
        let subscription = crate::modules::subscription_proxy::enabled_local_proxy();
        let proxy_url = subscription.as_deref().unwrap_or_else(|| account
            .proxy_url
            .trim()
            .is_empty()
            .then(|| system_proxy.as_deref())
            .flatten()
            .unwrap_or_else(|| account.proxy_url.trim()));
        if !proxy_url.is_empty() {
            match reqwest::Proxy::all(proxy_url) {
                Ok(proxy) => builder = builder.proxy(proxy),
                Err(error) => {
                    logger::log_warn(&format!(
                        "[MultiModelAPI][xAI] 账号 {} 的代理地址无效: {error}",
                        account.name
                    ));
                    continue;
                }
            }
        }
        let Ok(client) = builder.build() else {
            continue;
        };
        let response = client
            .post(&token_endpoint)
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", XAI_CLIENT_ID),
                ("refresh_token", refresh_token.as_str()),
            ])
            .send()
            .await;
        let Ok(response) = response else {
            logger::log_warn(&format!(
                "[MultiModelAPI][xAI] 账号 {} token 刷新请求失败",
                account.name
            ));
            continue;
        };
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        if !status.is_success() {
            logger::log_warn(&format!(
                "[MultiModelAPI][xAI] 账号 {} token 刷新失败: status={}, body_len={}",
                account.name,
                status,
                body.len()
            ));
            continue;
        }
        let Ok(payload) = serde_json::from_str::<Value>(&body) else {
            logger::log_warn(&format!(
                "[MultiModelAPI][xAI] 账号 {} token 刷新响应不是有效 JSON",
                account.name
            ));
            continue;
        };
        let access_token = payload
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        if access_token.is_empty() {
            continue;
        }
        credential["access_token"] = Value::String(access_token.to_string());
        if let Some(value) = payload
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            credential["refresh_token"] = Value::String(value.to_string());
        }
        for key in ["id_token", "token_type", "scope"] {
            if let Some(value) = payload.get(key).cloned() {
                credential[key] = value;
            }
        }
        let expires_in = payload
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(21_600)
            .max(60);
        credential["expires_in"] = Value::Number(expires_in.into());
        credential["expired"] = Value::String(
            (chrono::Utc::now() + chrono::Duration::seconds(expires_in)).to_rfc3339(),
        );
        credential["last_refresh"] = Value::String(chrono::Utc::now().to_rfc3339());
        credential["token_endpoint"] = Value::String(token_endpoint);
        credential["auth_kind"] = Value::String("oauth".to_string());
        changed = true;
        logger::log_info(&format!(
            "[MultiModelAPI][xAI] 账号 {} token 已刷新",
            account.name
        ));
    }
    changed
}

async fn port_is_listening(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_ok()
}

async fn wait_for_port_release(port: u16) -> Result<(), String> {
    for _ in 0..50 {
        if !port_is_listening(port).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("端口 {port} 未在期限内释放"))
}

/// A TCP listener alone is not enough evidence that the port belongs to our
/// gateway: a stale helper or an unrelated local program can be bound to the
/// configured port.  Keep this probe deliberately unauthenticated so it can
/// be used during startup, before the model catalogue and downstream key are
/// available.
async fn probe_sidecar_health(port: u16) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_millis(800))
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|error| format!("创建 sidecar 健康检查客户端失败: {error}"))?;
    let response = client
        .get(format!("http://127.0.0.1:{port}/healthz"))
        .send()
        .await
        .map_err(|error| format!("sidecar 健康端点连接失败: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("读取 sidecar 健康端点失败: {error}"))?;
    if !status.is_success() {
        return Err(format!("sidecar 健康端点返回 HTTP {}", status.as_u16()));
    }
    let health: Value =
        serde_json::from_str(&body).map_err(|_| "sidecar 健康端点未返回 JSON".to_string())?;
    if health.get("status").and_then(Value::as_str) != Some("ok")
        || health.get("service").and_then(Value::as_str) != Some("cle-cliproxy")
    {
        return Err("监听端口不是 C.le. 多模型 API sidecar".to_string());
    }
    Ok(())
}

async fn start_runtime(config: &MultiModelApiConfig, adopt_existing: bool) -> Result<(), String> {
    // Saving, account synchronization, and startup restoration can all request a
    // restart at nearly the same time.  Serialize the complete stop/start flow so
    // two helpers or sidecars never race for the same ports.
    let _lifecycle_guard = lifecycle().lock().await;
    let mut effective_config = config.clone();
    let mut credential_changed = hydrate_managed_antigravity_credentials(&mut effective_config)
        .unwrap_or_else(|error| {
            logger::log_warn(&format!(
                "[MultiModelAPI] 同步 Antigravity 实时凭据失败，继续使用最近快照: {error}"
            ));
            false
        });
    credential_changed |= hydrate_persisted_xai_credentials(&mut effective_config)?;
    credential_changed |= refresh_xai_credentials(&mut effective_config, false).await;
    credential_changed |= ensure_claude_cli_routes(&mut effective_config);
    if credential_changed {
        save_config_file(&effective_config)?;
    }
    // A missing optional CLI must not take down the other providers.
    let mut claude_cli_error = None;
    CLAUDE_CLI_SUPPRESSED.store(false, Ordering::Relaxed);
    let cli_tools = if effective_config.accounts.iter().any(|account| account.enabled && account.provider == "claude-cli") {
        match claude_cli_tools() {
            Ok(tools) => Some(tools),
            Err(error) => {
                logger::log_warn(&format!("[MultiModelAPI] Claude CLI 通道暂不可用: {error}"));
                claude_cli_error = Some(error);
                CLAUDE_CLI_SUPPRESSED.store(true, Ordering::Relaxed);
                for account in &mut effective_config.accounts {
                    if account.provider == "claude-cli" { account.enabled = false; }
                }
                None
            }
        }
    } else { None };
    {
        let mut state = runtime().lock().await;
        stop_runtime_locked(&mut state).await;
    }
    let has_workbuddy = effective_config.accounts.iter().any(|account| account.enabled
        && (account.provider == "workbuddy" || account.provider == "claude-cli" || managed_provider_api::credential_supported(&account.provider)));
    if has_workbuddy { workbuddy_api::ensure_bridge().await?; }
    let mut launch = write_launch_files(&effective_config)?;
    let helper_port = launch.claude_web.as_ref().map(|helper| helper.port);
    if adopt_existing && !has_workbuddy
        && probe_sidecar_health(effective_config.port).await.is_ok()
        && match helper_port {
            Some(port) => port_is_listening(port).await,
            None => true,
        }
    {
        let mut state = runtime().lock().await;
        state.last_error = None;
        state.claude_cli_error = claude_cli_error;
        state.adopted_pids = process::owned_sidecar_pids_on_port(effective_config.port);
        if let Some(port) = helper_port {
            state.adopted_pids
                .extend(process::owned_sidecar_pids_on_port(port));
        }
        logger::log_info("[MultiModelAPI] 已采用独立后台 API sidecar");
        return Ok(());
    }
    for port in std::iter::once(effective_config.port).chain(helper_port) {
        if port_is_listening(port).await {
            process::kill_owned_sidecar_listeners(port)
                .map_err(|error| format!("停止占用端口 {port} 的旧 API sidecar 失败: {error}"))?;
            wait_for_port_release(port).await?;
        }
    }
    let binary = codex_local_access::sidecar_binary_path()?;
    let mut helper_children = Vec::new();
    if let Some(claude_web) = launch.claude_web.as_ref() {
        helper_children.push(start_claude_web_helper(claude_web).await?);
    }
    if let Some(tools) = cli_tools.as_ref() {
        let cli_start = helper_children.len();
        let mut failure = None;
        for helper in &launch.claude_cli {
            match start_claude_cli_helper(helper, tools).await {
                Ok(child) => helper_children.push(child),
                Err(error) => { failure = Some(error); break; }
            }
        }
        if let Some(error) = failure {
            logger::log_warn(&format!("[MultiModelAPI] Claude CLI 启动失败，其他渠道继续运行: {error}"));
            claude_cli_error = Some(error);
            CLAUDE_CLI_SUPPRESSED.store(true, Ordering::Relaxed);
            for mut helper in helper_children.drain(cli_start..) { let _ = helper.kill().await; }
            for account in &mut effective_config.accounts {
                if account.provider == "claude-cli" { account.enabled = false; }
            }
            launch = write_launch_files(&effective_config)?;
        }
    }
    let config_path = launch.config_path;
    let runtime_path = launch.runtime_path;
    let mut command = Command::new(&binary);
    command
        .arg("--config")
        .arg(&config_path)
        .arg("--manifest")
        .arg(&runtime_path)
        .current_dir(config_path.parent().unwrap_or_else(|| Path::new(".")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    command.creation_flags(0x08000000);
    let mut child = match command.spawn() {
        Ok(child) => {
            if let Some(pid) = child.id() {
                crate::modules::windows_job::assign_child_pid(pid);
            }
            child
        }
        Err(error) => {
            for mut helper in helper_children {
                let _ = helper.kill().await;
            }
            return Err(format!("Failed to start multi-model API sidecar: {error}"));
        }
    };
    let stdout = child.stdout.take().ok_or("sidecar stdout 不可用")?;
    let stderr = child.stderr.take();
    let (ready_tx, ready_rx) = oneshot::channel();
    let startup_stdout = Arc::new(StdMutex::new(Vec::<String>::new()));
    let startup_stderr = Arc::new(StdMutex::new(Vec::<String>::new()));
    let stdout_diagnostics = Arc::clone(&startup_stdout);
    clear_route_dispatches();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        let mut ready_tx = Some(ready_tx);
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if let Ok(mut recent) = stdout_diagnostics.lock() {
                    recent.push(trimmed.to_string());
                    if recent.len() > 12 {
                        recent.remove(0);
                    }
                }
            }
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                record_route_dispatch(&value);
                if value.get("type").and_then(Value::as_str) == Some("ready") {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(());
                    }
                } else if value.get("type").and_then(Value::as_str) == Some("error") {
                    logger::log_warn(&format!("[MultiModelAPI][sidecar] {trimmed}"));
                }
            }
        }
    });
    if let Some(stderr) = stderr {
        let stderr_diagnostics = Arc::clone(&startup_stderr);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(mut recent) = stderr_diagnostics.lock() {
                    recent.push(line.trim().to_string());
                    if recent.len() > 12 {
                        recent.remove(0);
                    }
                }
                logger::log_warn(&format!("[MultiModelAPI][sidecar] {line}"));
            }
        });
    }

    // A successful /healthz response from *our* sidecar is authoritative
    // runtime evidence.  A listening socket or a delayed stdout event alone
    // must not be accepted: that previously allowed a stale foreign process
    // on the configured port to masquerade as a ready API service.
    let address = format!("127.0.0.1:{}", effective_config.port);
    let mut ready_rx = ready_rx;
    let mut ready_channel_open = true;
    let started_at = Instant::now();
    let ready = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("检查多模型 API sidecar 状态失败: {error}"))?
        {
            break Err(format!("多模型 API sidecar 在就绪前退出: {status}"));
        }

        if tokio::net::TcpStream::connect(&address).await.is_ok()
            && probe_sidecar_health(effective_config.port).await.is_ok()
        {
            break Ok(());
        }
        if started_at.elapsed() >= Duration::from_secs(20) {
            break Err("多模型 API sidecar 启动超时".to_string());
        }

        if ready_channel_open {
            tokio::select! {
                result = &mut ready_rx => {
                    match result {
                        // The ready event only shortens the next health probe;
                        // it never bypasses the ownership check above.
                        Ok(()) => {},
                        Err(_) => ready_channel_open = false,
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        } else {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    if ready.is_ok() {
        // Guard against accepting a socket from a process that exits immediately
        // after binding (for example, malformed runtime state).
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Some(status) = child
            .try_wait()
            .map_err(|error| format!("检查多模型 API sidecar 状态失败: {error}"))?
        {
            let stdout = startup_stdout
                .lock()
                .ok()
                .map(|v| v.join(" | "))
                .unwrap_or_default();
            let stderr = startup_stderr
                .lock()
                .ok()
                .map(|v| v.join(" | "))
                .unwrap_or_default();
            for mut helper in helper_children {
                let _ = helper.kill().await;
            }
            return Err(format!(
                "多模型 API sidecar 启动后立即退出: {status}; stdout={stdout}; stderr={stderr}"
            ));
        }
        let mut state = runtime().lock().await;
        state.child = Some(child);
        state.helpers = helper_children;
        state.adopted_pids.clear();
        state.last_error = None;
        state.claude_cli_error = claude_cli_error;
        return Ok(());
    }

    let _ = child.kill().await;
    for mut helper in helper_children {
        let _ = helper.kill().await;
    }
    let stdout = startup_stdout
        .lock()
        .ok()
        .map(|v| v.join(" | "))
        .unwrap_or_default();
    let stderr = startup_stderr
        .lock()
        .ok()
        .map(|v| v.join(" | "))
        .unwrap_or_default();
    Err(format!(
        "{}，未监听 {address}; stdout={stdout}; stderr={stderr}",
        ready
            .err()
            .unwrap_or_else(|| "多模型 API sidecar 启动失败".to_string())
    ))
}

fn normalize_oauth_credential(provider: &str, mut credential: Value) -> Value {
    let Some(object) = credential.as_object_mut() else {
        return credential;
    };

    let credential_type = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or(provider)
        .trim()
        .to_ascii_lowercase();

    if provider == "xai" || credential_type == "xai" {
        object.insert("type".to_string(), Value::String("xai".to_string()));
        object
            .entry("auth_kind".to_string())
            .or_insert_with(|| Value::String("oauth".to_string()));
        if !object.contains_key("token_endpoint") {
            if let Some(token_url) = object.get("token_url").cloned() {
                object.insert("token_endpoint".to_string(), token_url);
            }
        }
        return credential;
    }

    if provider == "gemini" || matches!(credential_type.as_str(), "gemini" | "gemini-cli") {
        object.insert("type".to_string(), Value::String("gemini-cli".to_string()));

        let expiry = object
            .get("expiry")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                object
                    .get("expired")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .or_else(|| {
                let raw = object.get("expiry_date")?;
                let timestamp = raw
                    .as_i64()
                    .or_else(|| raw.as_u64().and_then(|value| i64::try_from(value).ok()))
                    .or_else(|| raw.as_str().and_then(|value| value.parse::<i64>().ok()))?;
                let millis = if timestamp.abs() < 10_000_000_000 {
                    timestamp.saturating_mul(1000)
                } else {
                    timestamp
                };
                chrono::DateTime::from_timestamp_millis(millis).map(|value| value.to_rfc3339())
            });
        if let Some(expiry) = expiry.clone() {
            object.insert("expiry".to_string(), Value::String(expiry));
        }

        if !object.contains_key("token") {
            let mut token = serde_json::Map::new();
            for key in ["access_token", "refresh_token", "token_type"] {
                if let Some(value) = object.get(key).cloned() {
                    token.insert(key.to_string(), value);
                }
            }
            if let Some(expiry) = expiry {
                token.insert("expiry".to_string(), Value::String(expiry));
            }
            if !token.is_empty() {
                object.insert("token".to_string(), Value::Object(token));
            }
        }
    }

    credential
}

fn trimmed_project_id(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

fn project_id_value(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return trimmed_project_id(Some(text));
    }
    trimmed_project_id(value.get("id").and_then(Value::as_str))
}

fn project_id_from_credential(value: &Value) -> Option<String> {
    for key in [
        "project_id",
        "projectId",
        "cloudaicompanionProject",
        "project",
    ] {
        if let Some(project_id) = project_id_value(value.get(key)) {
            return Some(project_id);
        }
    }
    None
}

fn apply_credential_patch(credential: &mut Value, patch: &Value) -> bool {
    let preserved = project_id_from_credential(credential);
    let Some(destination) = credential.as_object_mut() else {
        return false;
    };
    let Some(patch) = patch.as_object() else {
        return false;
    };
    destination.extend(patch.clone());
    if project_id_from_credential(credential).is_none() {
        if let Some(project_id) = preserved {
            credential
                .as_object_mut()
                .expect("credential stayed an object")
                .insert("project_id".to_string(), Value::String(project_id));
        }
    }
    true
}

fn project_id_or_previous(stored: Option<&str>, previous: Option<&str>) -> Option<String> {
    trimmed_project_id(stored).or_else(|| trimmed_project_id(previous))
}

fn antigravity_project_fetch_due(account_id: &str) -> bool {
    let slots = ANTIGRAVITY_PROJECT_FETCH_AT.get_or_init(|| StdMutex::new(BTreeMap::new()));
    let Ok(mut slots) = slots.lock() else {
        return false;
    };
    let now = Instant::now();
    if slots
        .get(account_id)
        .is_some_and(|last| now.duration_since(*last) < Duration::from_secs(60 * 60))
    {
        return false;
    }
    slots.insert(account_id.to_string(), now);
    true
}

/// Accounts whose stored project id is empty fail at Google and the relay
/// silently moves on to the one account that still has an id. Ask once an
/// hour, then keep the answer on the account itself.
async fn fill_missing_antigravity_project_ids() {
    let Ok(accounts) = account::list_accounts() else {
        return;
    };
    for managed in accounts {
        if trimmed_project_id(managed.token.project_id.as_deref()).is_some()
            || managed.token.access_token.trim().is_empty()
            || !antigravity_project_fetch_due(&managed.id)
        {
            continue;
        }
        let token = match super::oauth::ensure_fresh_token(&managed.token).await {
            Ok(token) => token,
            Err(error) => {
                logger::log_warn(&format!(
                    "[MultiModelAPI] Antigravity 账号 {} 刷新令牌失败，无法查询 project_id: {error}",
                    managed.email
                ));
                continue;
            }
        };
        if token.access_token != managed.token.access_token {
            let mut updated = managed.clone();
            updated.token = token.clone();
            if let Err(error) = account::save_account(&updated) {
                logger::log_warn(&format!(
                    "[MultiModelAPI] 保存 Antigravity 刷新令牌失败: email={}, error={error}",
                    managed.email
                ));
            }
        }
        let (fetched, _, _) =
            super::quota::fetch_project_id_for_token(&token, &managed.email).await;
        let Some(project_id) = trimmed_project_id(fetched.as_deref()) else {
            logger::log_warn(&format!(
                "[MultiModelAPI] Antigravity 账号 {} 没有取到 project_id，本小时不再重试",
                managed.email
            ));
            continue;
        };
        if let Err(error) = account::remember_project_id(&managed.id, &project_id) {
            logger::log_warn(&format!(
                "[MultiModelAPI] 保存 Antigravity project_id 失败: email={}, error={error}",
                managed.email
            ));
        }
    }
}

/// An empty project id must not replace one already written to the relay
/// login file. Google rejects the request with no usable error, and the
/// relay then sends all traffic through the one account that still has an id.
fn preserve_project_id(credential: &mut Value, existing: Option<&Value>) {
    if project_id_from_credential(credential).is_some() {
        return;
    }
    let Some(previous) = existing.and_then(project_id_from_credential) else {
        return;
    };
    if let Some(object) = credential.as_object_mut() {
        object.insert("project_id".to_string(), Value::String(previous));
    }
}

/// Refresh the gateway snapshot from the authoritative account-manager store.
/// Antigravity access tokens are short lived and may be rotated by quota refresh
/// after the multi-model service was configured. Without this hydration the
/// account page can be healthy while API model calls still use an old token.
fn hydrate_managed_antigravity_credentials(
    config: &mut MultiModelApiConfig,
) -> Result<bool, String> {
    let managed = account::list_accounts()?;
    let by_id = managed
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<BTreeMap<_, _>>();
    let mut changed = false;
    for upstream in config.accounts.iter_mut().filter(|item| {
        item.provider == "antigravity" && item.source.starts_with("cle:antigravity:")
    }) {
        let managed_id = upstream
            .source
            .strip_prefix("cle:antigravity:")
            .unwrap_or_default();
        let Some(current) = by_id.get(managed_id) else {
            continue;
        };
        let project_id = project_id_or_previous(
            current.token.project_id.as_deref(),
            upstream
                .credential_json
                .as_ref()
                .and_then(project_id_from_credential)
                .as_deref(),
        );
        if trimmed_project_id(current.token.project_id.as_deref()).is_none() {
            if let Some(project_id) = project_id.as_deref() {
                let _ = account::remember_project_id(managed_id, project_id);
            }
        }
        let fresh = json!({
            "type": "antigravity",
            "access_token": current.token.access_token,
            "refresh_token": current.token.refresh_token,
            "expires_in": current.token.expires_in,
            "expired": chrono::DateTime::from_timestamp(current.token.expiry_timestamp, 0)
                .map(|item| item.to_rfc3339()),
            "email": current.email,
            "project_id": project_id
        });
        if upstream.credential_json.as_ref() != Some(&fresh) {
            upstream.credential_json = Some(fresh);
            changed = true;
        }
    }
    Ok(changed)
}

fn write_managed_antigravity_auth_files(config: &MultiModelApiConfig) -> Result<(), String> {
    let auth_dir = sidecar_dir()?.join("auths");
    std::fs::create_dir_all(&auth_dir)
        .map_err(|error| format!("创建多模型 API auth 目录失败: {error}"))?;
    for account in config.accounts.iter().filter(|item| {
        item.enabled
            && item.provider == "antigravity"
            && item.source.starts_with("cle:antigravity:")
    }) {
        let Some(credential) = account.credential_json.as_ref() else {
            continue;
        };
        let path = auth_dir.join(format!("{}.json", safe_file_name(&account.id)));
        let existing = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let mut credential = credential.clone();
        preserve_project_id(&mut credential, existing.as_ref());
        if let Some(project_id) = project_id_from_credential(&credential) {
            if let Some(account_id) = account.source.strip_prefix("cle:antigravity:") {
                let _ = account::remember_project_id(account_id, &project_id);
            }
        }
        let raw = serde_json::to_string_pretty(&credential)
            .map_err(|error| format!("序列化 Antigravity API 凭据失败: {error}"))?;
        write_string_atomic(&path, &raw)?;
    }
    Ok(())
}

async fn apply_config(config: &MultiModelApiConfig) -> Result<(), String> {
    if config.enabled {
        start_runtime(config, false).await
    } else {
        let _lifecycle_guard = lifecycle().lock().await;
        let mut state = runtime().lock().await;
        stop_runtime_locked(&mut state).await;
        state.last_error = None;
        drop(state);
        for port in [
            config.port,
            config.port.saturating_add(CLAUDE_WEB_HELPER_PORT_OFFSET),
        ] {
            if port_is_listening(port).await {
                process::kill_owned_sidecar_listeners(port)
                    .map_err(|error| format!("停止占用端口 {port} 的 API sidecar 失败: {error}"))?;
                wait_for_port_release(port).await?;
            }
        }
        Ok(())
    }
}

fn watchdog_restart_delay(restart_failures: u32) -> Duration {
    let exponent = restart_failures.min(4);
    let seconds = WATCHDOG_RESTART_COOLDOWN_SECONDS
        .saturating_mul(1_u64 << exponent)
        .min(WATCHDOG_MAX_RESTART_COOLDOWN_SECONDS);
    Duration::from_secs(seconds)
}

async fn self_heal_snapshot() -> MultiModelSelfHealState {
    let Ok(state) = self_heal_runtime().try_lock() else {
        return MultiModelSelfHealState {
            status: "recovering".to_string(),
            ..MultiModelSelfHealState::default()
        };
    };
    let status = if state.consecutive_failures == 0 {
        if state.last_success_at.is_some() {
            "healthy"
        } else {
            "idle"
        }
    } else if state.next_restart_after.is_some() {
        "recovering"
    } else {
        "degraded"
    };
    MultiModelSelfHealState {
        status: status.to_string(),
        consecutive_failures: state.consecutive_failures,
        restart_attempts: state.restart_attempts,
        restart_failures: state.restart_failures,
        last_success_at: state.last_success_at.clone(),
        last_repair_at: state.last_repair_at.clone(),
        next_restart_at: state.next_restart_at.clone(),
        last_error: state.last_error.clone(),
    }
}

async fn model_sync_snapshot(interval_minutes: u32) -> MultiModelSyncState {
    let state = model_sync_runtime().lock().await;
    let next_sync_at = state.last_attempt_at.as_deref().and_then(|value| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|time| {
                (time.with_timezone(&chrono::Utc)
                    + chrono::Duration::minutes(interval_minutes.max(15) as i64))
                .to_rfc3339()
            })
    });
    MultiModelSyncState {
        status: if state.status.is_empty() {
            "idle".to_string()
        } else {
            state.status.clone()
        },
        last_attempt_at: state.last_attempt_at.clone(),
        last_success_at: state.last_success_at.clone(),
        next_sync_at,
        discovered: state.discovered,
        added: state.added,
        sources_succeeded: state.sources_succeeded,
        sources_failed: state.sources_failed,
        last_error: state.last_error.clone(),
    }
}

async fn record_health_success(repaired: bool) {
    let mut state = self_heal_runtime().lock().await;
    state.consecutive_failures = 0;
    state.restart_failures = 0;
    state.next_restart_after = None;
    state.next_restart_at = None;
    state.last_error = None;
    state.last_success_at = Some(chrono::Utc::now().to_rfc3339());
    if repaired {
        state.last_repair_at = state.last_success_at.clone();
    }
}

async fn record_health_failure(error: impl Into<String>) -> u32 {
    let mut state = self_heal_runtime().lock().await;
    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
    state.last_error = Some(error.into());
    state.consecutive_failures
}

pub async fn get_state() -> Result<MultiModelApiState, String> {
    let config = load_config()?;
    // This is a read-only UI snapshot.  Service startup/restart may briefly own
    // the runtime lock, so never queue the page behind that lifecycle work.
    let (owned_running, last_error, claude_cli_error) = match runtime().try_lock() {
        Ok(mut state) => {
            let running = if let Some(child) = state.child.as_mut() {
                child
                    .try_wait()
                    .map_err(|error| error.to_string())?
                    .is_none()
            } else {
                false
            };
            let last_error = state.last_error.clone();
            // Reaping belongs to the lifecycle/watchdog path.  Awaiting child
            // shutdown here used to hold page rendering for several seconds.
            (running, last_error, state.claude_cli_error.clone())
        }
        Err(_) => (false, None, None),
    };
    let running = owned_running
        || timeout(Duration::from_millis(400), port_is_listening(config.port))
            .await
            .unwrap_or(false);
    let host = if config.access_scope == "lan" {
        "0.0.0.0"
    } else {
        "127.0.0.1"
    };
    // Account stores can perform index repair/migration while loading.  Do not
    // make the whole service page wait for those disk operations: return the
    // latest snapshot immediately and refresh it on one blocking worker.
    let account_usages = cached_account_usages_snapshot(&config);
    let self_heal = self_heal_snapshot().await;
    let model_sync = model_sync_snapshot(config.model_sync_interval_minutes).await;
    Ok(MultiModelApiState {
        base_url: format!("http://{host}:{}", config.port),
        catalog: catalog_for_config(&config),
        config,
        running,
        last_error,
        claude_cli_error,
        self_heal,
        xai_accounts: load_xai_usage_cache(),
        account_usages,
        route_dispatches: current_route_dispatches(),
        model_sync,
    })
}

pub async fn doubao_work_cli_models() -> Result<DoubaoWorkCliModels, String> {
    let cli_path = find_doubao_cli().ok_or_else(|| {
        "找不到 doubao-cli。请先安装豆包工作 CLI（npm install --global doubao-cli@latest），并确认 Node.js 22+ 可用。".to_string()
    })?;

    let mut errors = Vec::new();
    for app in ["doubao", "work"] {
        let status = match run_doubao_cli(&cli_path, &["--app", app, "status", "--json"]).await {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!("{app}: {error}"));
                continue;
            }
        };
        if status.get("running").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let runtime = match run_doubao_cli(&cli_path, &["--app", app, "runtimes", "--json"]).await {
            Ok(value) => value,
            Err(error) => {
                errors.push(format!("{app}: {error}"));
                continue;
            }
        };
        if !runtime
            .pointer("/runtimes")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            continue;
        }
        let profile = status
            .pointer("/profile/directory")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let profile_name = status
            .pointer("/profile/name")
            .and_then(Value::as_str)
            .unwrap_or(&profile)
            .trim()
            .to_string();
        let mut models = vec!["auto".to_string()];
        if app == "work" {
            if let Ok(catalog) =
                run_doubao_cli(&cli_path, &["--app", app, "models", "--json"]).await
            {
                collect_doubao_model_ids(&catalog, false, &mut models);
            }
        }
        models.sort();
        models.dedup();
        return Ok(DoubaoWorkCliModels {
            cli_path: cli_path.to_string_lossy().into_owned(),
            app: app.to_string(),
            profile,
            profile_name,
            models,
        });
    }
    Err(format!(
        "没有找到已登录且工作任务可用的豆包客户端。请先打开豆包 App 的工作任务页面，再重试。{}",
        if errors.is_empty() {
            String::new()
        } else {
            format!(" 诊断：{}", errors.join("；"))
        }
    ))
}

fn find_doubao_cli() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("DOUBAO_CLI_PATH") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            candidates.push(directory.join("doubao"));
            #[cfg(windows)]
            candidates.push(directory.join("doubao.cmd"));
        }
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for directory in [
            home.join(".volta/bin"),
            home.join(".local/share/pnpm"),
            home.join("Library/pnpm"),
            home.join(".npm-global/bin"),
        ] {
            candidates.push(directory.join("doubao"));
        }
        let nvm_root = home.join(".nvm/versions/node");
        if let Ok(entries) = std::fs::read_dir(nvm_root) {
            let mut versions = entries
                .flatten()
                .map(|entry| entry.path().join("bin/doubao"))
                .collect::<Vec<_>>();
            versions.sort_by(|left, right| right.cmp(left));
            candidates.extend(versions);
        }
    }
    candidates.extend([
        PathBuf::from("/opt/homebrew/bin/doubao"),
        PathBuf::from("/usr/local/bin/doubao"),
    ]);
    candidates.into_iter().find(|path| path.is_file())
}

async fn run_doubao_cli(cli_path: &Path, args: &[&str]) -> Result<Value, String> {
    let mut command = {
        #[cfg(windows)]
        {
            let mut command = Command::new("cmd.exe");
            command.arg("/C").arg(cli_path);
            command
        }
        #[cfg(not(windows))]
        {
            Command::new(cli_path)
        }
    };
    command
        .args(args)
        .kill_on_drop(true)
        .env("DOUBAO_CLI_DISABLE_AUTO_UPDATE", "1");
    if let Some(parent) = cli_path.parent() {
        let mut paths = vec![parent.to_path_buf()];
        if let Some(existing) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&existing));
        }
        if let Ok(path) = std::env::join_paths(paths) {
            command.env("PATH", path);
        }
    }
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .map_err(|_| {
            "豆包工作 CLI 响应超时；请确认豆包工作已打开并且本机 CLI 调试连接可用。".to_string()
        })?
        .map_err(|error| format!("启动豆包工作 CLI 失败: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim().chars().take(500).collect::<String>();
        let detail = if detail.is_empty() {
            stdout.trim().chars().take(500).collect()
        } else {
            detail
        };
        return Err(if detail.is_empty() {
            "豆包工作 CLI 连接失败。请确认豆包工作已安装、登录并通过 `doubao --app work cdp launch` 启动。".into()
        } else {
            format!("豆包工作 CLI 连接失败: {detail}")
        });
    }
    parse_doubao_cli_json(&stdout).map_err(|error| format!("读取豆包工作 CLI 返回值失败: {error}"))
}

fn parse_doubao_cli_json(output: &str) -> Result<Value, String> {
    let output = output.trim();
    let start = output
        .char_indices()
        .find(|(_, character)| *character == '{' || *character == '[')
        .map(|(index, _)| index)
        .ok_or_else(|| "输出中没有 JSON".to_string())?;
    serde_json::from_str(&output[start..]).map_err(|error| error.to_string())
}

fn find_json_string(value: &Value, keys: &[&str]) -> Option<String> {
    match value {
        Value::Object(object) => {
            for key in keys {
                if let Some(text) = object.get(*key).and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        return Some(text.trim().to_string());
                    }
                }
            }
            object
                .values()
                .find_map(|child| find_json_string(child, keys))
        }
        Value::Array(items) => items.iter().find_map(|child| find_json_string(child, keys)),
        _ => None,
    }
}

fn collect_doubao_model_ids(value: &Value, in_model_list: bool, models: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_doubao_model_ids(item, true, models);
            }
        }
        Value::Object(object) => {
            let has_model_shape = ["id", "value", "model", "modelId", "model_id"]
                .iter()
                .any(|key| object.get(*key).and_then(Value::as_str).is_some());
            if in_model_list || has_model_shape {
                let model = ["id", "value", "model", "modelId", "model_id", "name"]
                    .iter()
                    .find_map(|key| object.get(*key).and_then(Value::as_str));
                if let Some(model) = model
                    .map(str::trim)
                    .filter(|model| is_valid_doubao_model_id(model))
                {
                    models.push(model.to_string());
                }
            }
            for (key, child) in object {
                if matches!(
                    key.as_str(),
                    "models" | "data" | "items" | "choices" | "availableModels"
                ) {
                    collect_doubao_model_ids(child, true, models);
                } else if in_model_list && child.is_object() {
                    collect_doubao_model_ids(child, true, models);
                }
            }
        }
        Value::String(model) if in_model_list && is_valid_doubao_model_id(model.trim()) => {
            models.push(model.trim().to_string());
        }
        _ => {}
    }
}

fn is_valid_doubao_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 200
        && model.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-' | ':' | '/')
        })
}

fn account_usage_cache() -> &'static StdMutex<Vec<MultiModelAccountUsage>> {
    ACCOUNT_USAGE_CACHE.get_or_init(|| StdMutex::new(Vec::new()))
}

struct AccountUsageRefreshGuard;

impl Drop for AccountUsageRefreshGuard {
    fn drop(&mut self) {
        ACCOUNT_USAGE_REFRESHING.store(false, Ordering::Release);
    }
}

fn cached_account_usages_snapshot(config: &MultiModelApiConfig) -> Vec<MultiModelAccountUsage> {
    let snapshot = account_usage_cache()
        .lock()
        .map(|items| items.clone())
        .unwrap_or_default();

    if ACCOUNT_USAGE_REFRESHING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let config = config.clone();
        let generation = ACCOUNT_USAGE_GENERATION.load(Ordering::Acquire);
        tokio::task::spawn_blocking(move || {
            let _refresh_guard = AccountUsageRefreshGuard;
            let usages = collect_account_usages(&config);
            if let Ok(mut cache) = account_usage_cache().lock() {
                if ACCOUNT_USAGE_GENERATION.load(Ordering::Acquire) == generation {
                    *cache = usages;
                }
            }
        });
    }

    snapshot
}

fn claude_usage_timestamp(value: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    if value > 100_000_000_000 || value < -100_000_000_000 {
        chrono::DateTime::from_timestamp_millis(value)
    } else {
        chrono::DateTime::from_timestamp(value, 0)
    }
}

fn collect_account_usages(config: &MultiModelApiConfig) -> Vec<MultiModelAccountUsage> {
    let workbuddy = workbuddy_account::list_accounts_checked().unwrap_or_default().into_iter()
        .map(|item| (item.id.clone(), item)).collect::<BTreeMap<_, _>>();
    let antigravity = account::list_accounts()
        .unwrap_or_default()
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<BTreeMap<_, _>>();
    let gemini = gemini_account::list_accounts_checked()
        .unwrap_or_default()
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<BTreeMap<_, _>>();
    let claude = claude_account::list_accounts_checked()
        .unwrap_or_default()
        .into_iter()
        .map(|item| (item.id.clone(), item))
        .collect::<BTreeMap<_, _>>();

    config
        .accounts
        .iter()
        .filter_map(|route| {
            if route.source.starts_with("agent2api:") { return Some(agent_provider_bridge::cached_usage(&route.provider, &route.id)); }
            if managed_provider_api::supported(&route.provider) {
                if let Some(id) = route.source.strip_prefix(&format!("cle:{}:",route.provider)) {
                    return managed_provider_api::usage(&route.provider,id,&route.id);
                }
            }
            if let Some(id) = route.source.strip_prefix("cle:doubao-web:") {
                return crate::modules::doubao_chat_api::usage(id, &route.id);
            }
            if let Some(id) = route.source.strip_prefix(aws_quick::SOURCE_PREFIX) {
                return aws_quick::usage(id, &route.id);
            }
            if let Some(id) = route.source.strip_prefix("cle:workbuddy:") {
                let item = workbuddy.get(id)?;
                return Some(MultiModelAccountUsage {
                    account_id: route.id.clone(),
                    updated_at: item.usage_updated_at.and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0)).map(|value| value.to_rfc3339()),
                    status: item.status.clone().unwrap_or_else(|| "normal".into()),
                    status_reason: item.quota_query_last_error.clone().or_else(|| item.status_reason.clone()),
                    buckets: workbuddy_api::credit_bucket(item).into_iter().collect(),
                });
            }
            if let Some(id) = route.source.strip_prefix("cle:antigravity:") {
                let item = antigravity.get(id)?;
                let Some(quota) = item.quota.as_ref() else {
                    return Some(MultiModelAccountUsage {
                        account_id: route.id.clone(), updated_at: None,
                        status: if item.disabled { "reauth_required" } else { "unknown" }.into(),
                        status_reason: item.quota_error.as_ref().map(|error| error.message.clone()).or_else(|| item.disabled_reason.clone()),
                        buckets: Vec::new(),
                    });
                };
                return Some(MultiModelAccountUsage {
                    account_id: route.id.clone(),
                    updated_at: chrono::DateTime::from_timestamp(quota.last_updated, 0)
                        .map(|value| value.to_rfc3339()),
                    status: if quota.is_forbidden {
                        "forbidden"
                    } else {
                        "normal"
                    }
                    .into(),
                    status_reason: item.quota_error.as_ref().map(|error| error.message.clone()).or_else(|| item.disabled_reason.clone()),
                    buckets: quota
                        .models
                        .iter()
                        .filter(|model| is_routable_antigravity_model(&model.name))
                        .map(|model| MultiModelUsageBucket {
                            id: model.name.clone(),
                            label: model
                                .display_name
                                .clone()
                                .unwrap_or_else(|| model.name.clone()),
                            remaining_percent: model.percentage.clamp(0, 100),
                            remaining: None,
                            total: None,
                            reset_at: (!model.reset_time.trim().is_empty())
                                .then(|| model.reset_time.clone()),
                        })
                        .collect(),
                });
            }
            if let Some(id) = route.source.strip_prefix("cle:gemini:") {
                let item = gemini.get(id)?;
                return Some(MultiModelAccountUsage {
                    account_id: route.id.clone(),
                    updated_at: item.usage_updated_at.and_then(|value| chrono::DateTime::from_timestamp(value, 0)).map(|value| value.to_rfc3339()),
                    status: item.status.clone().unwrap_or_else(|| "normal".into()),
                    status_reason: item.quota_query_last_error.clone().or_else(|| item.status_reason.clone()),
                    buckets: gemini_account::extract_account_model_remaining(item)
                        .into_iter()
                        .map(|(model, remaining)| MultiModelUsageBucket {
                            id: model.clone(),
                            label: model,
                            remaining_percent: remaining.clamp(0, 100),
                            remaining: None,
                            total: None,
                            reset_at: None,
                        })
                        .collect(),
                });
            }
            if let Some(id) = route.source.strip_prefix("cle:claude:").or_else(|| route.source.strip_prefix("cle:claude-web:")).or_else(|| route.source.strip_prefix("cle:claude-cli:")) {
                let item = claude.get(id)?;
                let Some(quota) = item.quota.as_ref() else {
                    return Some(MultiModelAccountUsage {
                        account_id: route.id.clone(), updated_at: None,
                        status: item.status.clone().unwrap_or_else(|| "unknown".into()),
                        status_reason: item.quota_error.as_ref().map(|error| error.message.clone()).or_else(|| item.status_reason.clone()),
                        buckets: Vec::new(),
                    });
                };
                let reset = |timestamp: Option<i64>| {
                    timestamp
                        .and_then(|value| chrono::DateTime::from_timestamp(value, 0))
                        .map(|value| value.to_rfc3339())
                };
                let mut buckets = vec![
                    MultiModelUsageBucket {
                        id: "five-hour".into(),
                        label: "5 小时".into(),
                        // Claude stores API utilization (used percentage), while
                        // the unified quota card is normalized to remaining.
                        remaining_percent: (100 - quota.five_hour_percentage).clamp(0, 100),
                        remaining: None,
                        total: None,
                        reset_at: reset(quota.five_hour_reset_time),
                    },
                    MultiModelUsageBucket {
                        id: "seven-day".into(),
                        label: "7 天".into(),
                        remaining_percent: (100 - quota.seven_day_percentage).clamp(0, 100),
                        remaining: None,
                        total: None,
                        reset_at: reset(quota.seven_day_reset_time),
                    },
                ];
                if let Some(value) = quota.seven_day_sonnet_percentage {
                    buckets.push(MultiModelUsageBucket {
                        id: "seven-day-sonnet".into(),
                        label: "Sonnet 7 天".into(),
                        remaining_percent: (100 - value).clamp(0, 100),
                        remaining: None,
                        total: None,
                        reset_at: reset(quota.seven_day_sonnet_reset_time),
                    });
                }
                return Some(MultiModelAccountUsage {
                    account_id: route.id.clone(),
                    updated_at: item
                        .usage_updated_at
                        .and_then(claude_usage_timestamp)
                        .map(|value| value.to_rfc3339()),
                    status: item.status.clone().unwrap_or_else(|| "normal".into()),
                    status_reason: item.quota_error.as_ref().map(|error| error.message.clone()).or_else(|| item.status_reason.clone()),
                    buckets,
                });
            }
            None
        })
        .collect()
}

fn quota_refresh_supported(route: &MultiModelAccount) -> bool {
    (route.provider == "xai" && route.auth_mode == "oauth_json")
        || route.source.starts_with("agent2api:")
        || route.source.starts_with("cle:workbuddy:")
        || route.source.starts_with("cle:doubao-web:")
        || route.source.starts_with("cle:antigravity:")
        || route.source.starts_with("cle:gemini:")
        || route.source.starts_with("cle:claude-cli:")
        || (route.source.starts_with(aws_quick::SOURCE_PREFIX) && route.source != aws_quick::POOL_SOURCE)
        || (managed_provider_api::supported(&route.provider) && route.source.starts_with(&format!("cle:{}:",route.provider)))
        || (route.auth_mode == "oauth_json" && (route.source.starts_with("cle:claude:") || route.source.starts_with("cle:claude-web:")))
}

fn quota_refresh_targets(config: &MultiModelApiConfig, provider: Option<&str>, ids: Option<&[String]>) -> Vec<MultiModelAccount> {
    config.accounts.iter().filter(|route| {
        provider.is_none_or(|provider| provider == "all" || provider == route.provider)
            && match ids {
                Some(ids) => ids.contains(&route.id),
                None => route.enabled,
            }
    }).cloned().collect()
}

// Quota endpoints only: no inference request, no paid "test" and no restart.
pub async fn refresh_quotas(provider: Option<String>, account_ids: Option<Vec<String>>) -> Result<MultiModelQuotaRefreshResult, String> {
    use futures::{stream, StreamExt};
    let _guard = QUOTA_REFRESH_LOCK.get_or_init(|| Mutex::new(())).try_lock()
        .map_err(|_| "额度正在刷新，请稍后再试".to_string())?;
    let config = load_config()?;
    let selected = quota_refresh_targets(&config, provider.as_deref(), account_ids.as_deref());
    let skipped = selected.iter().filter(|route| !quota_refresh_supported(route)).count();
    let xai_ids = selected.iter().filter(|route| quota_refresh_supported(route) && route.provider == "xai")
        .map(|route| route.id.clone()).collect::<BTreeSet<_>>();
    let mut succeeded = 0;
    let mut failed = 0;
    let mut errors = Vec::new();
    if !xai_ids.is_empty() {
        match refresh_xai_accounts_selected(false, Some(&xai_ids)).await {
            Ok(state) => {
                for id in &xai_ids {
                    match state.xai_accounts.iter().find(|usage| &usage.account_id == id) {
                        Some(usage) if usage.status == "normal" => succeeded += 1,
                        usage => {
                            failed += 1;
                            errors.push(usage.and_then(|usage| usage.status_reason.clone()).unwrap_or_else(|| "Grok 额度暂时无法获取".into()));
                        }
                    }
                }
            }
            Err(error) => { failed += xai_ids.len(); errors.push(error); }
        }
    }
    let mut sources = BTreeSet::new();
    let managed = selected.into_iter().filter(|route| route.provider != "xai" && quota_refresh_supported(route))
        .filter(|route| sources.insert(route.source.clone())).collect::<Vec<_>>();
    let results = stream::iter(managed.into_iter().map(|route| async move {
        let result = timeout(Duration::from_secs(90), refresh_managed_quota(&route)).await
            .unwrap_or_else(|_| Err("额度查询超时，保留上次余额".into()));
        (route, result)
    })).buffer_unordered(4).collect::<Vec<_>>().await;

    // Merge only rotated credentials into the latest config, never overwrite
    // concurrent edits to models, enabled state or downstream key permissions.
    let mut latest = load_config()?;
    let mut credentials_changed = false;
    for (route, result) in &results {
        match result {
            Ok(()) => succeeded += 1,
            Err(error) => { failed += 1; errors.push(error.clone()); }
        }
        if let Some(credential) = refreshed_managed_credential(route) {
            if let Some(current) = latest.accounts.iter_mut().find(|item| item.id == route.id && item.source == route.source) {
                if current.credential_json.as_ref() != Some(&credential) {
                    current.credential_json = Some(credential);
                    credentials_changed = true;
                }
            }
        }
    }
    if credentials_changed {
        save_config_file(&latest)?;
        if latest.enabled {
            if let Err(error) = write_launch_files(&latest) {
                errors.push(format!("额度已更新，但凭证热更新失败：{error}"));
            }
        }
    }
    // Prevent an older disk-read worker overwriting these fresh results.
    let usages = collect_account_usages(&latest);
    if let Ok(mut cache) = account_usage_cache().lock() {
        ACCOUNT_USAGE_GENERATION.fetch_add(1, Ordering::AcqRel);
        *cache = usages;
    }
    Ok(MultiModelQuotaRefreshResult { state: get_state().await?, succeeded, failed, skipped, errors })
}

async fn refresh_managed_quota(route: &MultiModelAccount) -> Result<(), String> {
    if route.source.starts_with("agent2api:") { return agent_provider_bridge::refresh_quota(&route.provider).await; }
    if managed_provider_api::supported(&route.provider) {
        if let Some(id) = route.source.strip_prefix(&format!("cle:{}:",route.provider)) {
            return managed_provider_api::refresh_quota(&route.provider,id).await;
        }
    }
    if let Some(id) = route.source.strip_prefix("cle:doubao-web:") {
        return crate::modules::doubao_chat_api::refresh_quota(id, &route.proxy_url).await;
    }
    if let Some(id) = route.source.strip_prefix(aws_quick::SOURCE_PREFIX) {
        return aws_quick::refresh_quota(id).await;
    }
    if let Some(id) = route.source.strip_prefix("cle:workbuddy:") {
        let (_, diagnostics) = workbuddy_account::refresh_account_detailed(id).await?;
        return if diagnostics.quota_refreshed { Ok(()) } else {
            Err(diagnostics.error_message().unwrap_or_else(|| "WorkBuddy 未返回额度".into()))
        };
    }
    if let Some(id) = route.source.strip_prefix("cle:gemini:") {
        let item = gemini_account::refresh_account_token(id).await?;
        return match item.quota_query_last_error { Some(error) => Err(error), None if item.usage_updated_at.is_some() => Ok(()), _ => Err("Gemini 未返回额度".into()) };
    }
    if let Some(id) = route.source.strip_prefix("cle:antigravity:") {
        let mut item = account::load_account(id)?;
        let quota = account::fetch_quota_with_fresh_token(&mut item, true).await.map_err(|error| error.to_string())?;
        account::update_account_quota(id, quota)?;
        return item.quota_error.map_or(Ok(()), |error| Err(error.message));
    }
    if let Some(id) = route.source.strip_prefix("cle:claude:").or_else(|| route.source.strip_prefix("cle:claude-web:")).or_else(|| route.source.strip_prefix("cle:claude-cli:")) {
        let item = claude_account::refresh_account_quota(id).await?;
        return match item.quota_error { Some(error) => Err(error.message), None if item.quota.is_some() => Ok(()), _ => Err("Claude 未返回订阅额度".into()) };
    }
    Err("该账号没有可用的额度查询接口，请到供应商后台查看".into())
}

fn refreshed_managed_credential(route: &MultiModelAccount) -> Option<Value> {
    let mut credential = route.credential_json.clone()?;
    let patch = if let Some(id) = route.source.strip_prefix("cle:gemini:") {
        let item = gemini_account::load_account(id)?;
        json!({"access_token": item.access_token, "refresh_token": item.refresh_token.unwrap_or_default(), "id_token": item.id_token.unwrap_or_default(), "expiry_date": item.expiry_date, "project_id": item.project_id})
    } else if let Some(id) = route.source.strip_prefix("cle:antigravity:") {
        let item = account::load_account(id).ok()?;
        json!({"access_token": item.token.access_token, "refresh_token": item.token.refresh_token, "expires_in": item.token.expires_in, "expired": chrono::DateTime::from_timestamp(item.token.expiry_timestamp, 0).map(|date| date.to_rfc3339()), "project_id": item.token.project_id})
    } else if let Some(id) = route.source.strip_prefix("cle:claude:") {
        let item = claude_account::load_account(id)?;
        let oauth = item.claude_credentials_raw.as_ref()?.get("claudeAiOauth")?;
        json!({"access_token": oauth.get("accessToken"), "refresh_token": oauth.get("refreshToken"), "expired": oauth.get("expiresAt")})
    } else { return None; };
    if !apply_credential_patch(&mut credential, &patch) {
        return None;
    }
    Some(credential)
}

fn repair_check(
    id: &str,
    label: &str,
    status: &str,
    detail: impl Into<String>,
    action: Option<&str>,
) -> MultiModelRepairCheck {
    MultiModelRepairCheck {
        id: id.to_string(),
        label: label.to_string(),
        status: status.to_string(),
        detail: detail.into(),
        action: action.map(ToOwned::to_owned),
    }
}

async fn probe_gateway(config: &MultiModelApiConfig) -> Result<String, String> {
    let base_url = format!("http://127.0.0.1:{}", config.port);
    let key = config
        .api_keys
        .iter()
        .find(|item| item.enabled && !item.key.trim().is_empty())
        .map(|item| item.key.trim())
        .ok_or("没有启用的下游 API Key")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| format!("创建本地健康检查客户端失败: {error}"))?;

    let health = client
        .get(format!("{base_url}/healthz"))
        .send()
        .await
        .map_err(|error| format!("健康端点连接失败: {error}"))?;
    let health_status = health.status();
    let health_body = health
        .text()
        .await
        .map_err(|error| format!("读取健康端点失败: {error}"))?;
    if !health_status.is_success() {
        return Err(format!("健康端点返回 HTTP {}", health_status.as_u16()));
    }
    let health: Value =
        serde_json::from_str(&health_body).map_err(|_| "健康端点未返回有效 JSON".to_string())?;
    if health.get("status").and_then(Value::as_str) != Some("ok")
        || health.get("service").and_then(Value::as_str) != Some("cle-cliproxy")
    {
        return Err("健康端点不属于 C.le. 多模型 API sidecar".to_string());
    }

    let models = client
        .get(format!("{base_url}/v1/models"))
        .bearer_auth(key)
        .send()
        .await
        .map_err(|error| format!("模型目录连接失败: {error}"))?;
    let status = models.status();
    let body = models
        .text()
        .await
        .map_err(|error| format!("读取模型目录失败: {error}"))?;
    if !status.is_success() {
        return Err(format!("模型目录返回 HTTP {}", status.as_u16()));
    }
    let count = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|value| value.get("data").and_then(Value::as_array).map(Vec::len))
        .ok_or("模型目录不是有效的 OpenAI-compatible 响应")?;
    if count == 0 {
        return Err("模型目录为空".into());
    }
    Ok(format!("健康端点正常，模型目录包含 {count} 个模型"))
}

async fn probe_route_contract(config: &MultiModelApiConfig, path: &str) -> Result<u16, String> {
    let key = config
        .api_keys
        .iter()
        .find(|item| item.enabled && !item.key.trim().is_empty())
        .map(|item| item.key.trim())
        .ok_or("没有启用的下游 API Key")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .post(format!("http://127.0.0.1:{}{path}", config.port))
        .bearer_auth(key)
        .json(&json!({}))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if matches!(status, 404 | 405) {
        return Err(format!("端点 {path} 未注册（HTTP {status}）"));
    }
    if matches!(status, 401 | 403) {
        return Err(format!("端点 {path} 拒绝本地 API Key（HTTP {status}）"));
    }
    if status >= 500 {
        let summary = body
            .chars()
            .filter(|character| !character.is_control())
            .take(180)
            .collect::<String>();
        return Err(format!(
            "端点 {path} 返回上游/服务错误（HTTP {status}）{}",
            if summary.is_empty() {
                String::new()
            } else {
                format!("：{summary}")
            }
        ));
    }
    Ok(status)
}

pub async fn diagnose_and_repair(deep: bool) -> Result<MultiModelRepairReport, String> {
    // Multiple UI clicks, startup recovery and the background watchdog must not
    // run overlapping repair passes against the same ports and auth files.
    let _repair_guard = repair_lifecycle().lock().await;
    let started = Instant::now();
    let mut checks = Vec::new();
    let mut repaired = 0usize;
    let mut restarted = false;
    let mut credential_runtime_changed = false;
    let mut config = load_config()?;

    let root = sidecar_dir()?;
    std::fs::create_dir_all(&root).map_err(|error| format!("创建 API 服务目录失败: {error}"))?;
    let write_probe = root.join(".self-repair-write-test");
    match std::fs::write(&write_probe, b"ok").and_then(|_| std::fs::remove_file(&write_probe)) {
        Ok(()) => checks.push(repair_check(
            "storage",
            "配置与运行目录",
            "ok",
            format!("目录可读写：{}", root.display()),
            None,
        )),
        Err(error) => checks.push(repair_check(
            "storage",
            "配置与运行目录",
            "error",
            format!("目录不可写：{error}"),
            None,
        )),
    }

    if config
        .api_keys
        .iter()
        .all(|item| !item.enabled || item.key.trim().is_empty())
    {
        config.api_keys.push(MultiModelApiKey {
            id: uuid::Uuid::new_v4().to_string(),
            label: "自动修复 Key".into(),
            key: random_key(),
            allowed_models: Vec::new(),
            excluded_models: Vec::new(),
            account_ids: Vec::new(),
            model_prefix: String::new(),
            provider_gateway: None,
            source: "cle:self-repair".into(),
            enabled: true,
        });
        save_config_file(&config)?;
        repaired += 1;
        checks.push(repair_check(
            "api-key",
            "下游 API Key",
            "repaired",
            "未发现可用 Key，已生成新的本地下游 Key",
            Some("生成 Key"),
        ));
    } else {
        checks.push(repair_check(
            "api-key",
            "下游 API Key",
            "ok",
            "至少有一个启用的下游 Key",
            None,
        ));
    }

    match hydrate_managed_antigravity_credentials(&mut config) {
        Ok(true) => {
            save_config_file(&config)?;
            write_managed_antigravity_auth_files(&config)?;
            repaired += 1;
            checks.push(repair_check(
                "antigravity-credential",
                "Antigravity 实时凭据",
                "repaired",
                "已从账号管理同步最新 access token 到多模型 API 运行账号",
                Some("同步实时凭据"),
            ));
        }
        Ok(false) => checks.push(repair_check(
            "antigravity-credential",
            "Antigravity 实时凭据",
            "ok",
            "多模型 API 凭据已与账号管理保持一致",
            None,
        )),
        Err(error) => checks.push(repair_check(
            "antigravity-credential",
            "Antigravity 实时凭据",
            "warning",
            format!("读取账号管理凭据失败，暂用最近快照：{error}"),
            None,
        )),
    }

    match hydrate_persisted_xai_credentials(&mut config) {
        Ok(hydrated) => {
            let refreshed = refresh_xai_credentials(&mut config, true).await;
            if hydrated || refreshed {
                save_config_file(&config)?;
                repaired += 1;
                credential_runtime_changed = true;
                checks.push(repair_check(
                    "xai-credential",
                    "xAI OAuth 凭据",
                    "repaired",
                    "已从持久化登录恢复或刷新到期的 xAI OAuth 凭据",
                    Some("刷新 OAuth"),
                ));
            } else {
                checks.push(repair_check(
                    "xai-credential",
                    "xAI OAuth 凭据",
                    "ok",
                    "已检查 xAI OAuth 持久化记录与有效期",
                    None,
                ));
            }
        }
        Err(error) => checks.push(repair_check(
            "xai-credential",
            "xAI OAuth 凭据",
            "error",
            error,
            Some("重新授权 xAI 账号"),
        )),
    }

    match codex_local_access::sidecar_binary_path() {
        Ok(path) if path.is_file() => checks.push(repair_check(
            "binary",
            "API sidecar 可执行文件",
            "ok",
            format!("已找到 {}", path.display()),
            None,
        )),
        Ok(path) => checks.push(repair_check(
            "binary",
            "API sidecar 可执行文件",
            "error",
            format!("文件不存在：{}", path.display()),
            None,
        )),
        Err(error) => checks.push(repair_check(
            "binary",
            "API sidecar 可执行文件",
            "error",
            error,
            None,
        )),
    }

    let enabled_accounts = config.accounts.iter().filter(|item| item.enabled).count();
    let enabled_models = config
        .accounts
        .iter()
        .filter(|item| item.enabled)
        .flat_map(|item| item.models.iter())
        .filter(|item| item.enabled)
        .count();
    let account_status = if enabled_accounts == 0 || enabled_models == 0 {
        "warning"
    } else {
        "ok"
    };
    checks.push(repair_check(
        "accounts",
        "账号池与模型声明",
        account_status,
        format!("{enabled_accounts} 个启用账号，{enabled_models} 条启用模型声明"),
        None,
    ));

    let runtime_files_were_missing = !root.join("config.json").is_file()
        || !root.join("runtime_state.json").is_file()
        || !root.join("auths").is_dir();
    match write_launch_files(&config) {
        Ok(_) => {
            if runtime_files_were_missing {
                repaired += 1;
            }
            checks.push(repair_check(
                "runtime-files",
                "运行配置与认证索引",
                if runtime_files_were_missing {
                    "repaired"
                } else {
                    "ok"
                },
                "已重新生成并校验 sidecar 配置、模型清单和认证文件",
                runtime_files_were_missing.then_some("重建运行文件"),
            ));
        }
        Err(error) => checks.push(repair_check(
            "runtime-files",
            "运行配置与认证索引",
            "error",
            error,
            None,
        )),
    }

    if !config.upstream_proxy.trim().is_empty()
        && loopback_proxy_is_available(&config.upstream_proxy) == Some(false)
    {
        checks.push(repair_check(
            "upstream-proxy",
            "上游代理",
            "warning",
            "配置的本机代理端口当前不可连接；保留显式配置，请启动代理或改为留空自动检测",
            None,
        ));
    } else {
        checks.push(repair_check(
            "upstream-proxy",
            "上游代理",
            "ok",
            if config.upstream_proxy.trim().is_empty() {
                "使用自动检测；无可用本机代理时自动回退直连"
            } else {
                "显式代理端口可连接"
            },
            None,
        ));
    }

    if config.enabled {
        let initial_probe = probe_gateway(&config).await;
        if credential_runtime_changed || initial_probe.is_err() {
            match start_runtime(&config, false).await {
                Ok(()) => {
                    restarted = true;
                    repaired += 1;
                    checks.push(repair_check(
                        "runtime",
                        "服务进程与端口",
                        "repaired",
                        if credential_runtime_changed {
                            "OAuth 凭据已更新，已重新启动独立 sidecar 使其立即生效"
                        } else {
                            "检测到服务未就绪，已清理冲突进程并重新启动独立 sidecar"
                        },
                        Some("重启 sidecar"),
                    ));
                }
                Err(error) => checks.push(repair_check(
                    "runtime",
                    "服务进程与端口",
                    "error",
                    format!("自动重启失败：{error}"),
                    None,
                )),
            }
        } else {
            checks.push(repair_check(
                "runtime",
                "服务进程与端口",
                "ok",
                "独立 sidecar 正在监听配置端口",
                None,
            ));
        }

        match probe_gateway(&config).await {
            Ok(detail) => {
                record_health_success(restarted).await;
                checks.push(repair_check(
                    "gateway",
                    "健康端点与模型目录",
                    "ok",
                    detail,
                    None,
                ));
            }
            Err(error) => {
                record_health_failure(error.clone()).await;
                checks.push(repair_check(
                    "gateway",
                    "健康端点与模型目录",
                    "error",
                    error,
                    None,
                ));
            }
        }

        for (id, label, path) in [
            ("chat-route", "文本生成端点", "/v1/chat/completions"),
            ("image-route", "图片生成端点", "/v1/images/generations"),
            ("video-route", "视频生成端点", "/v1/videos/generations"),
        ] {
            match probe_route_contract(&config, path).await {
                Ok(status) => checks.push(repair_check(
                    id,
                    label,
                    "ok",
                    format!("路由已注册，空载校验返回 HTTP {status}"),
                    None,
                )),
                Err(error) => checks.push(repair_check(id, label, "error", error, None)),
            }
        }

        if deep {
            let provider_models = provider_chat_test_models(&config);
            if provider_models.is_empty() {
                checks.push(repair_check(
                    "upstream-call",
                    "真实上游调用",
                    "error",
                    "账号池中没有可测试的文本模型",
                    None,
                ));
            } else {
                // Probe providers serially.  A repair action must not turn into
                // a burst against every upstream account and trigger a shared
                // rate-limit/cooldown window.
                for (index, (provider, model)) in provider_models.into_iter().enumerate() {
                    if index > 0 {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    let result = test_chat(
                        Some(model.clone()),
                        Some("Reply with exactly: gateway-ok".into()),
                    )
                    .await;
                    let check_id = format!(
                        "upstream-{}",
                        provider
                            .chars()
                            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
                            .collect::<String>()
                    );
                    match result {
                        Ok(result) if result.ok => checks.push(repair_check(
                            &check_id,
                            &format!("{} 真实上游", provider),
                            "ok",
                            format!(
                                "模型 {} 调用成功，延迟 {}ms",
                                result.model, result.latency_ms
                            ),
                            None,
                        )),
                        Ok(result) => checks.push(repair_check(
                            &check_id,
                            &format!("{} 真实上游", provider),
                            "error",
                            format!(
                                "模型 {} 返回 HTTP {}：{}",
                                result.model, result.status, result.response
                            ),
                            Some("检查账号授权、额度或上游代理"),
                        )),
                        Err(error) => checks.push(repair_check(
                            &check_id,
                            &format!("{} 真实上游", provider),
                            "error",
                            format!("模型 {model} 调用失败：{error}"),
                            Some("重新授权该供应商账号"),
                        )),
                    }
                }
            }
        }
    } else {
        checks.push(repair_check(
            "runtime",
            "服务进程与端口",
            "warning",
            "服务配置为停用；已完成静态检查但未自动启动",
            None,
        ));
    }

    let self_heal = self_heal_snapshot().await;
    checks.push(repair_check(
        "self-heal-policy",
        "后台自愈与熔断策略",
        if self_heal.status == "degraded" {
            "warning"
        } else {
            "ok"
        },
        format!(
            "状态 {}，连续故障 {} 次，累计恢复 {} 次，恢复失败 {} 次；连续 {} 次探测失败后才重启，失败退避最长 {} 秒",
            self_heal.status,
            self_heal.consecutive_failures,
            self_heal.restart_attempts,
            self_heal.restart_failures,
            WATCHDOG_FAILURE_THRESHOLD,
            WATCHDOG_MAX_RESTART_COOLDOWN_SECONDS,
        ),
        None,
    ));

    let state = get_state().await?;
    let ok = !checks.iter().any(|item| item.status == "error");
    Ok(MultiModelRepairReport {
        ok,
        repaired,
        restarted,
        checked_at: chrono::Utc::now().to_rfc3339(),
        duration_ms: started.elapsed().as_millis() as u64,
        checks,
        state,
    })
}

pub(crate) async fn reload_runtime_config() -> Result<(), String> {
    let config = load_config()?;
    if config.enabled {
        apply_config(&config).await?;
    }
    Ok(())
}

pub async fn save_config(mut config: MultiModelApiConfig) -> Result<MultiModelApiState, String> {
    normalize_config(&mut config)?;
    save_config_file(&config)?;
    if let Err(error) = apply_config(&config).await {
        let mut state = runtime().lock().await;
        state.last_error = Some(error.clone());
        return Err(error);
    }
    get_state().await
}

pub async fn set_enabled(enabled: bool) -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    config.enabled = enabled;
    save_config(config).await
}

fn test_provider_priority(provider: &str) -> u8 {
    match provider.trim().to_ascii_lowercase().as_str() {
        "claude-web" => 0,
        "openai" | "claude" | "custom" => 2,
        "antigravity" => 3,
        "gemini" => 4,
        "xai" => 5,
        _ => 6,
    }
}

fn test_model_priority(model: &str) -> u8 {
    let normalized = model.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "gpt-5.4-mini" | "claude-haiku-4-5" => 0,
        _ if normalized.contains("mini")
            || normalized.contains("flash")
            || normalized.contains("haiku") =>
        {
            1
        }
        _ => 2,
    }
}

fn is_chat_test_model(model: &str) -> bool {
    let normalized = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    !matches!(
        normalized.as_str(),
        "codex-auto-review"
            | "gpt-image-2"
            | "grok-imagine-image"
            | "grok-imagine-image-quality"
            | "grok-imagine-video"
    )
}

fn provider_chat_test_models(config: &MultiModelApiConfig) -> Vec<(String, String)> {
    let mut providers_by_model = BTreeMap::<String, BTreeSet<String>>::new();
    for account in config.accounts.iter().filter(|account| account.enabled) {
        let provider = account.provider.trim().to_ascii_lowercase();
        for model in account.models.iter().filter(|model| model.enabled) {
            let supports_text = model.capabilities.is_empty()
                || model
                    .capabilities
                    .iter()
                    .any(|capability| capability.eq_ignore_ascii_case("text"));
            let client_model = if model.alias.trim().is_empty() {
                model.id.trim()
            } else {
                model.alias.trim()
            };
            if supports_text && is_chat_test_model(client_model) && !client_model.is_empty() {
                providers_by_model
                    .entry(client_model.to_ascii_lowercase())
                    .or_default()
                    .insert(provider.clone());
            }
        }
    }

    let mut candidates = BTreeMap::<String, Vec<(u8, u8, String, String)>>::new();
    for account in config.accounts.iter().filter(|account| account.enabled) {
        let provider = account.provider.trim().to_ascii_lowercase();
        for model in account.models.iter().filter(|model| model.enabled) {
            let supports_text = model.capabilities.is_empty()
                || model
                    .capabilities
                    .iter()
                    .any(|capability| capability.eq_ignore_ascii_case("text"));
            let client_model = if model.alias.trim().is_empty() {
                model.id.trim()
            } else {
                model.alias.trim()
            };
            if !supports_text || !is_chat_test_model(client_model) || client_model.is_empty() {
                continue;
            }
            let normalized = client_model.to_ascii_lowercase();
            let shared = providers_by_model
                .get(&normalized)
                .map(|providers| providers.len() > 1)
                .unwrap_or(false);
            candidates.entry(provider.clone()).or_default().push((
                u8::from(shared),
                test_model_priority(client_model),
                normalized,
                client_model.to_string(),
            ));
        }
    }

    candidates
        .into_iter()
        .filter_map(|(provider, mut models)| {
            models.sort();
            models
                .into_iter()
                .next()
                .map(|(_, _, _, model)| (provider, model))
        })
        .collect()
}

fn automatic_chat_test_models(config: &MultiModelApiConfig) -> Vec<String> {
    let mut candidates = config
        .accounts
        .iter()
        .filter(|account| account.enabled)
        .flat_map(|account| {
            account.models.iter().filter_map(move |model| {
                let supports_text = model.capabilities.is_empty()
                    || model
                        .capabilities
                        .iter()
                        .any(|capability| capability.eq_ignore_ascii_case("text"));
                if !model.enabled || !supports_text {
                    return None;
                }
                let client_model = if model.alias.trim().is_empty() {
                    model.id.trim()
                } else {
                    model.alias.trim()
                };
                if client_model.is_empty() {
                    return None;
                }
                if !is_chat_test_model(client_model) {
                    return None;
                }
                Some((
                    test_provider_priority(&account.provider),
                    test_model_priority(client_model),
                    client_model.to_ascii_lowercase(),
                    client_model.to_string(),
                ))
            })
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(&right.2))
    });

    let mut seen = BTreeSet::new();
    candidates
        .into_iter()
        .filter_map(|(_, _, normalized, model)| seen.insert(normalized).then_some(model))
        .take(3)
        .collect()
}

fn test_response_text(body: &str) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    parsed
        .as_ref()
        .and_then(|value| value.pointer("/choices/0/message/content"))
        .and_then(Value::as_str)
        .or_else(|| {
            parsed
                .as_ref()
                .and_then(|value| value.pointer("/output/0/content/0/text"))
                .and_then(Value::as_str)
        })
        .unwrap_or(body)
        .chars()
        .take(2_000)
        .collect()
}

pub async fn test_chat(
    requested_model: Option<String>,
    requested_prompt: Option<String>,
) -> Result<MultiModelApiTestResult, String> {
    let mut state = get_state().await?;
    if !state.running {
        return Err("多模型 API 服务尚未启动".into());
    }
    if hydrate_managed_antigravity_credentials(&mut state.config).unwrap_or(false) {
        save_config_file(&state.config)?;
        write_managed_antigravity_auth_files(&state.config)?;
        // The sidecar watches auth files. Give it one short debounce window so
        // the UI's immediate test cannot race the credential reload.
        tokio::time::sleep(Duration::from_millis(180)).await;
    }
    let key = state
        .config
        .api_keys
        .iter()
        .find(|item| item.enabled && !item.key.trim().is_empty())
        .map(|item| item.key.trim().to_string())
        .ok_or("没有可用的下游 API Key")?;
    let requested_model = requested_model.unwrap_or_default().trim().to_string();
    let automatic = requested_model.is_empty();
    let models = if automatic {
        let models = automatic_chat_test_models(&state.config);
        if models.is_empty() {
            return Err("账号池中没有可测试的文本模型，请先同步或添加账号".into());
        }
        models
    } else {
        vec![requested_model]
    };
    let prompt = requested_prompt.unwrap_or_else(|| "Reply with exactly: gateway-ok".into());
    let endpoint = format!(
        "{}/v1/chat/completions",
        state.base_url.replace("0.0.0.0", "127.0.0.1")
    );
    let client = reqwest::Client::builder()
        // Loopback self-tests must bypass system/global proxies. Otherwise a
        // desktop proxy can turn a healthy local gateway into a false 502.
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|error| format!("创建网关测试客户端失败: {error}"))?;
    let overall_started = Instant::now();
    let mut failures = Vec::new();
    for model in &models {
        let started = Instant::now();
        let response = client
            .post(&endpoint)
            .bearer_auth(&key)
            .json(&json!({
                "model": model,
                "stream": false,
                "messages": [{"role": "user", "content": &prompt}]
            }))
            .send()
            .await
            .map_err(|error| format!("请求本地网关失败: {error}"))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|error| format!("读取网关测试响应失败: {error}"))?;
        let response_text = test_response_text(&body);
        let error = (!(200..300).contains(&status)).then(|| response_text.clone());
        let result = MultiModelApiTestResult {
            ok: error.is_none(),
            status,
            latency_ms: started.elapsed().as_millis() as u64,
            model: model.clone(),
            response: response_text,
            error,
        };
        if result.ok || !automatic {
            return Ok(result);
        }
        failures.push(result);
    }

    let mut result = failures
        .pop()
        .ok_or("账号池中没有可测试的文本模型，请先同步或添加账号")?;
    let attempted = models.join(", ");
    let detail = result
        .error
        .clone()
        .unwrap_or_else(|| result.response.clone());
    result.latency_ms = overall_started.elapsed().as_millis() as u64;
    result.response = format!("自动测试已依次尝试 {attempted}。最后响应：{detail}");
    result.error = Some(result.response.clone());
    Ok(result)
}

fn xai_default_models() -> Vec<MultiModelDefinition> {
    builtin_catalog()
        .into_iter()
        .filter(|model| model.provider == "xai")
        .map(|model| MultiModelDefinition {
            id: model.id,
            alias: String::new(),
            capabilities: model.capabilities,
            max_input_tokens: model.max_input_tokens,
            max_output_tokens: model.max_output_tokens,
            enabled: true,
        })
        .collect()
}

fn credential_identity(credential: &Value) -> Option<String> {
    ["principal_id", "user_id", "sub", "email"]
        .into_iter()
        .find_map(|key| {
            credential
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.to_ascii_lowercase())
        })
}

fn upsert_xai_credential(
    config: &mut MultiModelApiConfig,
    email: &str,
    credential: Value,
    source: &str,
) -> bool {
    let identity = credential_identity(&credential);
    let email = email.trim();
    let existing = config.accounts.iter_mut().find(|account| {
        if normalize_provider(&account.provider) != "xai" {
            return false;
        }
        let existing_identity = account
            .credential_json
            .as_ref()
            .and_then(credential_identity);
        match (&identity, existing_identity) {
            (Some(identity), Some(existing)) => identity == &existing,
            _ => {
                !email.is_empty()
                    && account
                        .credential_json
                        .as_ref()
                        .and_then(|value| value.get("email"))
                        .and_then(Value::as_str)
                        .is_some_and(|value| value.eq_ignore_ascii_case(email))
            }
        }
    });
    if let Some(account) = existing {
        account.credential_json = Some(normalize_oauth_credential("xai", credential));
        account.auth_mode = "oauth_json".into();
        account.api_key.clear();
        account.enabled = true;
        account.source = source.to_string();
        if !email.is_empty() {
            account.name = format!("Grok · {email}");
        }
        if account.models.is_empty() {
            account.models = xai_default_models();
        }
        return false;
    }
    config.accounts.push(MultiModelAccount {
        id: format!("grok-{}", uuid::Uuid::new_v4()),
        name: if email.is_empty() {
            "Grok OAuth 账号".into()
        } else {
            format!("Grok · {email}")
        },
        provider: "xai".into(),
        auth_mode: "oauth_json".into(),
        base_url: String::new(),
        api_key: String::new(),
        cli_path: String::new(),
        cli_app: String::new(),
        cli_profile: String::new(),
        credential_json: Some(normalize_oauth_credential("xai", credential)),
        proxy_url: String::new(),
        prefix: String::new(),
        priority: 0,
        headers: BTreeMap::new(),
        models: xai_default_models(),
        enabled: true,
        source: source.to_string(),
    });
    true
}

pub async fn xai_oauth_start() -> Result<XaiOAuthStartResponse, String> {
    let config = load_config()?;
    let proxy = workbench_proxy_option(&config.upstream_proxy, "https://auth.x.ai");
    multi_model_xai::start_oauth(proxy.as_deref()).await
}

pub async fn xai_oauth_complete(login_id: &str) -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    let proxy = workbench_proxy_option(&config.upstream_proxy, "https://auth.x.ai");
    let result = multi_model_xai::complete_oauth(login_id, proxy.as_deref()).await?;
    upsert_xai_credential(
        &mut config,
        &result.email,
        result.credential,
        "grok:device-oauth",
    );
    let state = save_config(config).await?;
    refresh_xai_accounts(false).await.or(Ok(state))
}

pub fn xai_oauth_cancel(login_id: Option<&str>) -> Result<(), String> {
    multi_model_xai::cancel_oauth(login_id)
}

pub async fn import_local_xai_accounts() -> Result<MultiModelApiState, String> {
    let credentials = multi_model_xai::import_local_credentials()?;
    let mut config = load_config()?;
    for item in credentials {
        let source = format!("grok:local:{}", item.source_path.display());
        upsert_xai_credential(&mut config, &item.email, item.credential, &source);
    }
    save_config(config).await?;
    refresh_xai_accounts(false).await
}

pub async fn import_xai_accounts_json(raw: &str) -> Result<MultiModelApiState, String> {
    let credentials = multi_model_xai::import_credentials_json(raw)?;
    let mut config = load_config()?;
    for item in credentials {
        upsert_xai_credential(
            &mut config,
            &item.email,
            item.credential,
            "grok:json-import",
        );
    }
    save_config(config).await?;
    refresh_xai_accounts(false).await
}

pub async fn refresh_xai_accounts(force_credentials: bool) -> Result<MultiModelApiState, String> {
    refresh_xai_accounts_selected(force_credentials, None).await
}

async fn refresh_xai_accounts_selected(force_credentials: bool, ids: Option<&BTreeSet<String>>) -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    let original = config.clone();
    if let Some(ids) = ids {
        config.accounts.retain(|account| ids.contains(&account.id));
    }
    let mut credentials_changed = hydrate_persisted_xai_credentials(&mut config)?;
    credentials_changed |= refresh_xai_credentials(&mut config, force_credentials).await;
    if credentials_changed {
        let mut latest = load_config()?;
        for route in &mut latest.accounts {
            if let Some(updated) = config.accounts.iter().find(|item| item.id == route.id && item.source == route.source) {
                route.credential_json = updated.credential_json.clone();
            }
        }
        save_config_file(&latest)?;
        // CLIProxyAPI watches the auth directory; rewriting the launch files updates
        // rotated tokens without stopping the local API service.
        if latest.enabled { let _ = write_launch_files(&latest)?; }
    }

    let previous = load_xai_usage_cache()
        .into_iter()
        .map(|item| (item.account_id.clone(), item))
        .collect::<BTreeMap<_, _>>();
    let mut usage = previous.values().filter(|item| {
        original.accounts.iter().any(|account| account.id == item.account_id)
            && ids.is_some_and(|ids| !ids.contains(&item.account_id))
    }).cloned().collect::<Vec<_>>();
    for account in config.accounts.iter().filter(|account| {
        normalize_provider(&account.provider) == "xai" && account.auth_mode == "oauth_json"
    }) {
        let mut cached = previous.get(&account.id).cloned();
        let Some(credential) = account.credential_json.as_ref() else {
            usage.push(XaiAccountUsage {
                account_id: account.id.clone(),
                email: account.name.clone(),
                plan: cached.as_ref().and_then(|item| item.plan.clone()),
                status: "reauth_required".into(),
                status_reason: Some("缺少 OAuth credential".into()),
                has_grok_code_access: cached.as_ref().and_then(|item| item.has_grok_code_access),
                token_expires_at: None,
                updated_at: cached.as_ref().map(|item| item.updated_at.clone()).unwrap_or_default(),
                buckets: cached.take().map(|item| item.buckets).unwrap_or_default(),
            });
            continue;
        };
        if credential.get("status").and_then(Value::as_str) == Some("oauth_pending") {
            usage.push(XaiAccountUsage {
                account_id: account.id.clone(),
                email: credential
                    .get("email")
                    .and_then(Value::as_str)
                    .unwrap_or(&account.name)
                    .to_string(),
                plan: None,
                status: "pending".into(),
                status_reason: Some("等待完成 xAI Device Flow 授权".into()),
                has_grok_code_access: None,
                token_expires_at: None,
                updated_at: String::new(),
                buckets: Vec::new(),
            });
            continue;
        }
        let proxy = if let Some(subscription) = crate::modules::subscription_proxy::enabled_local_proxy() {
            Some(subscription)
        } else if !account.proxy_url.trim().is_empty() && account.proxy_url != "direct" {
            Some(account.proxy_url.clone())
        } else if account.proxy_url == "direct" {
            None
        } else {
            workbench_proxy_option(&config.upstream_proxy, "https://cli-chat-proxy.grok.com")
        };
        match multi_model_xai::query_usage(&account.id, &account.name, credential, proxy.as_deref())
            .await
        {
            Ok(item) => usage.push(item),
            Err(error) => {
                let normalized = error.to_ascii_lowercase();
                let status = if normalized.contains("401")
                    || normalized.contains("refresh_token")
                    || normalized.contains("access_token")
                {
                    "reauth_required"
                } else {
                    "error"
                };
                let mut item = cached.unwrap_or(XaiAccountUsage {
                    account_id: account.id.clone(),
                    email: credential
                        .get("email")
                        .and_then(Value::as_str)
                        .unwrap_or(&account.name)
                        .to_string(),
                    plan: None,
                    status: status.into(),
                    status_reason: None,
                    has_grok_code_access: None,
                    token_expires_at: oauth_expiration(credential).map(|value| value.to_rfc3339()),
                    updated_at: String::new(),
                    buckets: Vec::new(),
                });
                item.status = status.into();
                item.status_reason = Some(error);
                // Keep the timestamp of the last successful quota fetch.
                usage.push(item);
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    save_xai_usage_cache(&usage)?;
    get_state().await
}

fn upstream_models_url(account: &MultiModelAccount) -> Option<String> {
    let provider = normalize_provider(&account.provider);
    if matches!(
        provider.as_str(),
        "antigravity" | "claude-web" | "doubao-seedance" | "aws-quick"
    ) {
        return None;
    }
    let base = if account.base_url.trim().is_empty() {
        match provider.as_str() {
            "xai" => "https://api.x.ai/v1",
            "openai" => "https://api.openai.com/v1",
            "claude" => "https://api.anthropic.com/v1",
            "gemini" => "https://generativelanguage.googleapis.com/v1beta",
            _ => return None,
        }
    } else {
        account.base_url.trim().trim_end_matches('/')
    };
    if base.ends_with("/models") {
        Some(base.to_string())
    } else if base.ends_with("/v1") || base.ends_with("/v1beta") {
        Some(format!("{base}/models"))
    } else {
        Some(format!("{base}/v1/models"))
    }
}

fn model_ids_from_upstream_payload(value: &Value) -> Vec<String> {
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array())
        .cloned()
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut models = Vec::new();
    for item in items {
        let raw = item
            .as_str()
            .or_else(|| item.get("id").and_then(Value::as_str))
            .or_else(|| item.get("name").and_then(Value::as_str))
            .or_else(|| item.get("model").and_then(Value::as_str))
            .unwrap_or_default()
            .trim();
        let id = raw.strip_prefix("models/").unwrap_or(raw).trim();
        if id.is_empty() || id.len() > 180 || id.chars().any(char::is_whitespace) {
            continue;
        }
        if seen.insert(id.to_ascii_lowercase()) {
            models.push(id.to_string());
        }
    }
    models
}

fn model_definitions_from_upstream_payload(_provider: &str, value: &Value) -> Vec<MultiModelDefinition> {
    let empty = Vec::new();
    let items = value.get("data").and_then(Value::as_array)
        .or_else(|| value.get("models").and_then(Value::as_array))
        .or_else(|| value.as_array()).unwrap_or(&empty);
    model_ids_from_upstream_payload(value).into_iter().map(|id| {
        let item = items.iter().find(|item| {
            item.as_str().or_else(|| item.get("id").and_then(Value::as_str))
                .or_else(|| item.get("name").and_then(Value::as_str))
                .or_else(|| item.get("model").and_then(Value::as_str))
                .is_some_and(|raw| raw.trim().strip_prefix("models/").unwrap_or(raw.trim()).eq_ignore_ascii_case(&id))
        });
        let mut model = model_definition(id);
        let (input, output) = item.map(super::model_capacity::declared).unwrap_or_default();
        model.max_input_tokens = input;
        model.max_output_tokens = output;
        model
    }).collect()
}

fn cached_antigravity_capacities(route: &MultiModelAccount) -> BTreeMap<String, (Option<u32>, Option<u32>)> {
    route.source.strip_prefix("cle:antigravity:")
        .and_then(|id| account::load_account(id).ok())
        .and_then(|managed| super::quota::cached_model_catalog(&managed.email, managed.token.project_id.as_deref()))
        .map(|payload| super::model_capacity::antigravity_catalog(&payload))
        .unwrap_or_default()
}

fn antigravity_model_definitions(payload: &Value) -> Vec<MultiModelDefinition> {
    super::model_capacity::antigravity_catalog(payload).into_iter()
        .filter(|(id, _)| is_routable_antigravity_model(id))
        .map(|(id, (input, output))| {
            let mut model = model_definition(id);
            // Missing fields must not overwrite a previously confirmed limit
            // with an older bundled fallback. Defaults fill only empty slots.
            model.max_input_tokens = input;
            model.max_output_tokens = output;
            model
        }).collect()
}

fn managed_model_snapshots() -> BTreeMap<String, Vec<MultiModelDefinition>> {
    let mut snapshots = BTreeMap::new();
    if let Ok(accounts) = account::list_accounts() {
        for managed in accounts {
            let models = managed
                .quota
                .as_ref()
                .map(|quota| {
                    quota
                        .models
                        .iter()
                        .map(|model| model.name.clone())
                        .filter(|model| is_routable_antigravity_model(model))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut definitions = models.into_iter().map(model_definition).collect::<Vec<_>>();
            if let Some(payload) = super::quota::cached_model_catalog(&managed.email, managed.token.project_id.as_deref()) {
                merge_discovered_model_definitions(&mut definitions, antigravity_model_definitions(&payload));
            }
            if !definitions.is_empty() {
                snapshots.insert(format!("cle:antigravity:{}", managed.id), definitions);
            }
        }
    }
    if let Ok(accounts) = gemini_account::list_accounts_checked() {
        for account in accounts {
            let models = gemini_account::extract_account_model_remaining(&account)
                .into_iter()
                .map(|(model, _)| model)
                .collect::<Vec<_>>();
            if !models.is_empty() {
                snapshots.insert(format!("cle:gemini:{}", account.id), models.into_iter().map(model_definition).collect());
            }
        }
    }
    if let Ok(accounts) = claude_account::list_accounts_checked() {
        for account in accounts {
            let models = account.api_model_catalog.clone().unwrap_or_default();
            if !models.is_empty() {
                snapshots.insert(format!("cle:claude:{}", account.id), models.into_iter().map(model_definition).collect());
            }
        }
    }
    snapshots
}

/// Google OAuth is maintained by the existing proxy/CLI. A background model
/// query may read its current access token without becoming a second refresh
/// owner or copying a refresh token back over the account manager's record.
fn runtime_model_catalog_access(route: &MultiModelAccount, email: &str) -> Option<(String, i64)> {
    if !matches!(route.provider.as_str(), "antigravity" | "gemini") { return None; }
    let path = sidecar_dir().ok()?.join("auths").join(format!("{}.json", safe_file_name(&route.id)));
    let value: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    let kind = value.get("type")?.as_str()?;
    let matches_kind = match route.provider.as_str() {
        "antigravity" => kind == "antigravity",
        "gemini" => matches!(kind, "gemini" | "gemini-cli"),
        _ => false,
    };
    if !matches_kind || value.get("disabled").and_then(Value::as_bool) == Some(true)
        || !value.get("email")?.as_str()?.eq_ignore_ascii_case(email) { return None; }
    let expiry = oauth_expiration(&value).map(|expiry| expiry.timestamp()).or_else(|| {
        let expiry = value.get("expiry_date")?.as_i64()?;
        Some(if expiry > 10_000_000_000 { expiry / 1000 } else { expiry })
    })?;
    if expiry <= chrono::Utc::now().timestamp() + 15 { return None; }
    let access = value.get("access_token")?.as_str()?.trim();
    (!access.is_empty()).then(|| (access.to_string(), expiry))
}

async fn fetch_upstream_models(
    mut account: MultiModelAccount,
    global_proxy: String,
) -> Result<Vec<MultiModelDefinition>, String> {
    let provider = normalize_provider(&account.provider);
    if provider == "gemini" && account.source.starts_with("cle:gemini:") {
        let id = account.source.strip_prefix("cle:gemini:").ok_or("Gemini 账号缺少来源")?;
        let active = gemini_account::load_account(id)
            .and_then(|managed| runtime_model_catalog_access(&account, &managed.email));
        let payload = timeout(Duration::from_secs(25), gemini_account::fetch_model_catalog(id, active))
            .await.map_err(|_| "Gemini 模型目录查询超时，保留上次容量".to_string())??;
        let models = antigravity_model_definitions(&payload).into_iter()
            .filter(|model| model.id.to_ascii_lowercase().starts_with("gemini-"))
            .collect::<Vec<_>>();
        return if models.is_empty() { Err("Gemini CLI 未返回可调用模型".into()) } else { Ok(models) };
    }
    if provider == "antigravity" {
        let id = account.source.strip_prefix("cle:antigravity:").ok_or("Antigravity 账号缺少托管来源")?;
        let mut managed = account::load_account(id)?;
        if managed.token.expiry_timestamp <= chrono::Utc::now().timestamp() + 15 {
            if let Some((access, expiry)) = runtime_model_catalog_access(&account, &managed.email) {
                managed.token.access_token = access;
                managed.token.expiry_timestamp = expiry;
            } else {
                // Delegate expired Google credentials to the existing account
                // manager, which saves any replacement before reading quota.
                // Do not add a second OAuth implementation to model syncing.
                let quota = account::fetch_quota_with_fresh_token(&mut managed, false).await
                    .map_err(|_| "Antigravity 账号管理器暂时无法更新凭证，保留上次模型容量".to_string())?;
                account::update_account_quota(&managed.id, quota)?;
            }
        }
        let payload = timeout(Duration::from_secs(25), super::quota::fetch_model_catalog(&managed.token, &managed.email))
            .await.map_err(|_| "Antigravity 模型目录查询超时，保留上次容量".to_string())??;
        let models = antigravity_model_definitions(&payload);
        return if models.is_empty() { Err("Antigravity 未返回可调用模型".into()) } else { Ok(models) };
    }
    if provider == "workbuddy" {
        let id = account.source.strip_prefix("cle:workbuddy:").ok_or("WorkBuddy 账号缺少来源")?;
        let proxy = if account.proxy_url.trim().is_empty() { &global_proxy } else { &account.proxy_url };
        return workbuddy_api::fetch_models(id, proxy).await;
    }
    if managed_provider_api::supported(&provider) {
        let id = account.source.strip_prefix(&format!("cle:{provider}:")).ok_or("账号缺少来源")?;
        return managed_provider_api::fetch_models(&provider,id,if account.proxy_url.trim().is_empty() {&global_proxy} else {&account.proxy_url}).await;
    }
    if provider == "claude" && account.auth_mode == "oauth_json" {
        if let Some(id) = account.source.strip_prefix("cle:claude:") {
            // Use the same credential owner as inference and quota reads;
            // never independently renew a copied OAuth grant for model sync.
            let payload = managed_provider_api::credential_payload("claude", id, false).await?;
            account.credential_json = payload.get("metadata").cloned();
        }
    }
    let endpoint = upstream_models_url(&account)
        .ok_or_else(|| format!("{} 不提供标准模型目录", account.name))?;
    let mut client_builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15));
    let proxy_url = if !account.proxy_url.trim().is_empty() {
        Some(account.proxy_url.trim().to_string())
    } else if !global_proxy.trim().is_empty() {
        Some(global_proxy.trim().to_string())
    } else {
        codex_local_access::system_proxy_url_for_target(&endpoint)
    };
    if let Some(proxy_url) = proxy_url.filter(|value| !value.is_empty()) {
        if loopback_proxy_is_available(&proxy_url) == Some(false) {
            return Err(format!("{} 的代理端口不可用", account.name));
        }
        client_builder = client_builder.proxy(
            reqwest::Proxy::all(&proxy_url)
                .map_err(|error| format!("{} 的代理无效: {error}", account.name))?,
        );
    }
    let client = client_builder
        .build()
        .map_err(|error| format!("创建 {} 模型客户端失败: {error}", account.name))?;
    let access_token = account
        .credential_json
        .as_ref()
        .and_then(|value| value.get("access_token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let api_key = account.api_key.trim();
    let mut request = client.get(&endpoint);
    if provider == "claude" { request = request.query(&[("limit", "1000")]); }
    if provider == "gemini" { request = request.query(&[("pageSize", "1000")]); }
    match provider.as_str() {
        "gemini" if !api_key.is_empty() => {
            request = request.query(&[("key", api_key)]);
        }
        "claude" if !api_key.is_empty() => {
            request = request
                .header("x-api-key", api_key)
                .header("anthropic-version", "2026-10-21");
        }
        "claude" if access_token.is_some() => {
            request = request
                .bearer_auth(access_token.unwrap_or_default())
                .header("anthropic-version", "2026-10-21")
                .header("anthropic-beta", "oauth-2025-04-20");
        }
        _ if access_token.is_some() => {
            request = request.bearer_auth(access_token.unwrap_or_default());
        }
        _ if !api_key.is_empty() => {
            request = request.bearer_auth(api_key);
        }
        _ => return Err(format!("{} 缺少可用于模型同步的凭证", account.name)),
    }
    for (key, value) in &account.headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let mut models = Vec::new();
    let mut cursor: Option<(String, String)> = None;
    let mut seen_cursors = BTreeSet::new();
    for _ in 0..20 {
        let mut page = request.try_clone().ok_or("无法创建模型目录分页请求")?;
        if let Some((key, value)) = cursor.take() { page = page.query(&[(key, value)]); }
        let response = page.send().await.map_err(|_| format!("{} 模型目录请求失败", account.name))?;
        if !response.status().is_success() {
            return Err(format!("{} 模型目录返回 HTTP {}", account.name, response.status().as_u16()));
        }
        let payload: Value = response.json().await
            .map_err(|_| format!("{} 模型目录不是有效 JSON", account.name))?;
        merge_discovered_model_definitions(&mut models, model_definitions_from_upstream_payload(&provider, &payload));
        cursor = super::model_capacity::next_catalog_page(&payload);
        let Some(next) = cursor.as_ref() else {
            if payload.get("has_more").and_then(Value::as_bool) == Some(true) {
                return Err(format!("{} 模型目录缺少分页游标，保留上次数据", account.name));
            }
            return if models.is_empty() { Err(format!("{} 模型目录为空", account.name)) } else { Ok(models) };
        };
        if !seen_cursors.insert(next.clone()) { return Err(format!("{} 模型目录分页重复，保留上次数据", account.name)); }
    }
    Err(format!("{} 模型目录分页超出上限，保留上次数据", account.name))
}

fn merge_discovered_models(
    existing: &mut Vec<MultiModelDefinition>,
    discovered: Vec<String>,
) -> usize {
    merge_discovered_model_definitions(existing, discovered.into_iter().map(model_definition).collect())
}

fn merge_discovered_model_definitions(existing: &mut Vec<MultiModelDefinition>, discovered: Vec<MultiModelDefinition>) -> usize {
    let mut seen = existing
        .iter()
        .map(|model| model.id.trim().to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let mut added = 0usize;
    for model in discovered {
        if seen.insert(model.id.trim().to_ascii_lowercase()) {
            existing.push(model);
            added += 1;
        } else if let Some(old) = existing.iter_mut().find(|old| old.id.eq_ignore_ascii_case(&model.id)) {
            // Keep aliases, toggles and existing metadata when an upstream omits
            // limits. A successful refresh must also update old low defaults.
            if model.max_input_tokens.is_some() { old.max_input_tokens = model.max_input_tokens; }
            if model.max_output_tokens.is_some() { old.max_output_tokens = model.max_output_tokens; }
        }
    }
    added
}

async fn finish_model_sync(
    status: &str,
    discovered: usize,
    added: usize,
    sources_succeeded: usize,
    sources_failed: usize,
    error: Option<String>,
) {
    let mut runtime = model_sync_runtime().lock().await;
    runtime.status = status.to_string();
    runtime.discovered = discovered;
    runtime.added = added;
    runtime.sources_succeeded = sources_succeeded;
    runtime.sources_failed = sources_failed;
    runtime.last_error = error;
    if sources_succeeded > 0 {
        runtime.last_success_at = Some(chrono::Utc::now().to_rfc3339());
    }
}

pub async fn sync_upstream_models() -> Result<MultiModelApiState, String> {
    {
        let mut runtime = model_sync_runtime().lock().await;
        runtime.status = "syncing".to_string();
        runtime.last_attempt = Some(Instant::now());
        runtime.last_attempt_at = Some(chrono::Utc::now().to_rfc3339());
        runtime.last_error = None;
    }
    let mut config = match load_config() {
        Ok(config) => config,
        Err(error) => {
            finish_model_sync("failed", 0, 0, 0, 1, Some(error.clone())).await;
            return Err(error);
        }
    };
    let snapshots = managed_model_snapshots();
    let mut discoveries = BTreeMap::<String, Vec<MultiModelDefinition>>::new();
    let mut errors = Vec::new();
    let mut sources_succeeded = 0usize;
    let mut sources_failed = 0usize;

    if config.accounts.iter().any(|route| route.enabled && route.source.starts_with("agent2api:")) {
        let pools = match agent_provider_bridge::pools(true).await {
            Ok(pools) => Ok(pools),
            Err(error) => {
                // A failed extension provider must not hide successful updates
                // from every other provider in the same refresh response.
                sources_failed += 1;
                errors.push(error);
                agent_provider_bridge::pools(false).await
            }
        };
        match pools {
            Ok(pools) => for pool in pools {
                if let Some(route) = config.accounts.iter().find(|route| route.source == format!("agent2api:{}", pool.provider)) {
                    discoveries.insert(route.id.clone(), pool.models.iter().filter_map(|model| extension_model(&pool.provider, model)).collect());
                    sources_succeeded += 1;
                }
            },
            Err(error) => { sources_failed += 1; errors.push(error); },
        }
    }

    for account in config.accounts.iter().filter(|item| item.enabled) {
        if let Some(models) = snapshots
            .get(&account.source)
            .filter(|items| !items.is_empty())
        {
            discoveries.insert(account.id.clone(), models.clone());
            sources_succeeded += 1;
        }
    }

    let remote_accounts = config
        .accounts
        .iter()
        .filter(|item| {
            item.enabled
                && !item.source.starts_with("agent2api:")
                && (item.provider == "workbuddy" || (item.provider == "antigravity" && item.source.starts_with("cle:antigravity:")) || managed_provider_api::supported(&item.provider) || upstream_models_url(item).is_some())
        })
        .cloned()
        .collect::<Vec<_>>();
    let proxy = subscription_or_explicit(&config.upstream_proxy);
    let results = futures::future::join_all(remote_accounts.into_iter().map(|account| {
        let proxy = proxy.clone();
        async move {
            let id = account.id.clone();
            let name = account.name.clone();
            let result = if account.provider == "workbuddy" {
                match account.source.strip_prefix("cle:workbuddy:") {
                    Some(source_id) => workbuddy_api::fetch_models(source_id, if account.proxy_url.trim().is_empty() { &proxy } else { &account.proxy_url }).await,
                    None => Err("WorkBuddy 账号缺少来源".into()),
                }
            } else if managed_provider_api::supported(&account.provider) {
                match account.source.strip_prefix(&format!("cle:{}:",account.provider)) {
                    Some(source_id) => managed_provider_api::fetch_models(&account.provider,source_id,if account.proxy_url.trim().is_empty() {&proxy} else {&account.proxy_url}).await,
                    None => Err("账号缺少来源".into()),
                }
            } else {
                fetch_upstream_models(account, proxy).await
            };
            (id, name, result)
        }
    }))
    .await;
    for (id, name, result) in results {
        match result {
            Ok(models) => {
                discoveries.insert(id, models);
                sources_succeeded += 1;
            }
            Err(error) => {
                sources_failed += 1;
                errors.push(format!("{name}: {error}"));
            }
        }
    }

    let discovered = discoveries.values().map(Vec::len).sum::<usize>();
    let mut added = 0usize;
    let before_models = serde_json::to_value(&config.accounts).ok();
    for account in &mut config.accounts {
        if let Some(models) = discoveries.remove(&account.id) {
            if account.provider == "workbuddy" || managed_provider_api::supported(&account.provider) || account.source.starts_with("agent2api:") {
                added += merge_workbuddy_models(&mut account.models, models);
            } else {
                added += merge_discovered_model_definitions(&mut account.models, models);
            }
        }
    }
    ensure_claude_cli_routes(&mut config);
    let status = if sources_failed == 0 {
        "success"
    } else if sources_succeeded > 0 {
        "partial"
    } else {
        "failed"
    };
    let error =
        (!errors.is_empty()).then(|| errors.into_iter().take(4).collect::<Vec<_>>().join("；"));
    finish_model_sync(
        status,
        discovered,
        added,
        sources_succeeded,
        sources_failed,
        error,
    )
    .await;
    if added > 0 || before_models != serde_json::to_value(&config.accounts).ok() {
        logger::log_info(&format!(
            "[MultiModelAPI][models] 自动发现 {discovered} 个模型，新增 {added} 个"
        ));
        save_config(config).await
    } else {
        get_state().await
    }
}

pub async fn sync_managed_accounts() -> Result<MultiModelApiState, String> {
    fill_missing_antigravity_project_ids().await;
    let mut config = load_config()?;
    // A provider account can be healthy enough for quota reads while its model
    // endpoint still requires an extra verification step. If the user disables
    // that route in the API account pool, a later "同步账号" must not silently
    // enable it again and reintroduce failed model calls.
    let previous_managed_enabled = config
        .accounts
        .iter()
        .filter(|account| account.source.starts_with("cle:"))
        .map(|account| (account.source.clone(), account.enabled))
        .collect::<BTreeMap<_, _>>();
    // Keep the user's verified/pruned model selection for managed accounts.
    // Quota discovery is intentionally broad and can contain experimental or
    // retired model IDs. Replacing the saved list on every sync makes models
    // that were already proven unusable reappear in the gateway catalog.
    let previous_managed_models = config
        .accounts
        .iter()
        .filter(|account| account.source.starts_with("cle:"))
        .map(|account| (account.source.clone(), account.models.clone()))
        .collect::<BTreeMap<_, _>>();
    let previous_project_ids = config
        .accounts
        .iter()
        .filter(|account| account.source.starts_with("cle:antigravity:"))
        .filter_map(|account| {
            account
                .credential_json
                .as_ref()
                .and_then(project_id_from_credential)
                .map(|project_id| (account.source.clone(), project_id))
        })
        .collect::<BTreeMap<_, _>>();
    config
        .accounts
        .retain(|account| !account.source.starts_with("cle:") || account.source.starts_with("cle:workbuddy:") || account.source.starts_with("cle:claude-cli:") || account.source.starts_with("cle:doubao-web:") || managed_provider_api::supported(&account.provider));

    if let Ok(accounts) = account::list_accounts() {
        for managed in accounts.into_iter().filter(|item| {
            !item.disabled
                && !item.quota.as_ref().is_some_and(|quota| quota.is_forbidden)
                && !item.quota_error.as_ref().is_some_and(|error| {
                    is_blocking_managed_route_error(None, Some(error.message.as_str()))
                })
        }) {
            if managed.token.access_token.trim().is_empty() {
                continue;
            }
            // The quota payload also contains aggregate buckets such as `3p-5h`
            // and `gemini-weekly`.  Those are counters, not routable model IDs.
            // Advertising them through /v1/models makes the UI look populated but
            // every request fails at the sidecar.  Keep only real model-shaped
            // entries and fall back to the models embedded in the active runtime.
            let discovered_models = managed
                .quota
                .as_ref()
                .map(|quota| {
                    quota
                        .models
                        .iter()
                        .map(|model| model.name.clone())
                        .filter(|model| is_routable_antigravity_model(model))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let source = format!("cle:antigravity:{}", managed.id);
            let project_id = project_id_or_previous(
                managed.token.project_id.as_deref(),
                previous_project_ids.get(&source).map(String::as_str),
            );
            if trimmed_project_id(managed.token.project_id.as_deref()).is_none() {
                if let Some(project_id) = project_id.as_deref() {
                    let _ = account::remember_project_id(&managed.id, project_id);
                }
            }
            let models = managed_models_or_previous_selection(
                discovered_models,
                DEFAULT_ANTIGRAVITY_MODELS,
                previous_managed_models.get(&source),
            );
            config.accounts.push(MultiModelAccount {
                id: format!("cle-antigravity-{}", managed.id),
                name: format!("Antigravity · {}", managed.email),
                provider: "antigravity".into(),
                auth_mode: "oauth_json".into(),
                base_url: String::new(),
                api_key: String::new(),
                cli_path: String::new(),
                cli_app: String::new(),
                cli_profile: String::new(),
                credential_json: Some(json!({
                    "type": "antigravity",
                    "access_token": managed.token.access_token,
                    "refresh_token": managed.token.refresh_token,
                    "expires_in": managed.token.expires_in,
                    "expired": chrono::DateTime::from_timestamp(managed.token.expiry_timestamp, 0).map(|item| item.to_rfc3339()),
                    "email": managed.email,
                    "project_id": project_id
                })),
                proxy_url: String::new(),
                prefix: String::new(),
                priority: 0,
                headers: BTreeMap::new(),
                models,
                enabled: previous_managed_enabled
                    .get(&source)
                    .copied()
                    .unwrap_or(true),
                source,
            });
        }
    }

    if let Ok(accounts) = gemini_account::list_accounts_checked() {
        for account in accounts {
            if is_blocking_managed_account_status(account.status.as_deref()) {
                logger::log_warn(&format!(
                    "[MultiModelAPI] 跳过需要验证或重新登录的 Gemini 账号: id={}, email={}",
                    account.id, account.email
                ));
                continue;
            }
            let discovered_models = gemini_account::extract_account_model_remaining(&account)
                .into_iter()
                .map(|(model, _remaining)| model)
                .collect::<Vec<_>>();
            let source = format!("cle:gemini:{}", account.id);
            config.accounts.push(MultiModelAccount {
                id: format!("cle-gemini-{}", account.id),
                name: format!("Gemini · {}", account.email),
                provider: "gemini".into(),
                auth_mode: "oauth_json".into(),
                base_url: String::new(),
                api_key: String::new(),
                cli_path: String::new(),
                cli_app: String::new(),
                cli_profile: String::new(),
                credential_json: Some(json!({
                    "type": "gemini-cli",
                    "access_token": account.access_token,
                    "refresh_token": account.refresh_token.unwrap_or_default(),
                    "id_token": account.id_token.unwrap_or_default(),
                    "expiry_date": account.expiry_date,
                    "project_id": account.project_id,
                    "email": account.email.clone()
                })),
                proxy_url: String::new(),
                prefix: String::new(),
                priority: 0,
                headers: BTreeMap::new(),
                models: models_or_defaults(discovered_models, DEFAULT_GEMINI_MODELS),
                enabled: previous_managed_enabled
                    .get(&source)
                    .copied()
                    .unwrap_or(true),
                source,
            });
        }
    }
    if let Ok(accounts) = claude_account::list_accounts_checked() {
        for account in accounts {
            if is_blocking_managed_account_status(account.status.as_deref()) {
                logger::log_warn(&format!(
                    "[MultiModelAPI] 跳过需要验证或重新登录的 Claude 账号: id={}, email={}",
                    account.id, account.email
                ));
                continue;
            }
            if matches!(
                account.auth_mode,
                ClaudeAuthMode::DesktopOAuth | ClaudeAuthMode::DesktopGateway
            ) {
                let Some(profile_dir) = account.desktop_profile_dir.as_deref() else {
                    continue;
                };
                let auth_export_path =
                    Path::new(profile_dir).join("claude_desktop_auth_export.json");
                if !auth_export_path.is_file() {
                    continue;
                }
                let source = format!("cle:claude-web:{}", account.id);
                config.accounts.push(MultiModelAccount {
                    id: format!("cle-claude-web-{}", account.id),
                    name: format!("Claude Web 路 {}", account.email),
                    provider: "claude-web".into(),
                    auth_mode: "oauth_json".into(),
                    base_url: "https://claude.ai".into(),
                    api_key: String::new(),
                    cli_path: String::new(),
                    cli_app: String::new(),
                    cli_profile: String::new(),
                    credential_json: Some(json!({
                        "type": "claude-web",
                        "auth_export_path": auth_export_path.to_string_lossy()
                    })),
                    proxy_url: String::new(),
                    prefix: String::new(),
                    priority: 0,
                    headers: BTreeMap::new(),
                    models: models_or_defaults(Vec::new(), DEFAULT_CLAUDE_WEB_MODELS),
                    enabled: previous_managed_enabled
                        .get(&source)
                        .copied()
                        .unwrap_or(true),
                    source,
                });
                continue;
            }
            let is_api_key = matches!(account.auth_mode, ClaudeAuthMode::ApiKey);
            let credential_json = if is_api_key {
                None
            } else {
                account.claude_credentials_raw.as_ref().and_then(|raw| {
                    let oauth = raw.get("claudeAiOauth")?;
                    Some(json!({
                        "type": "claude",
                        "access_token": oauth.get("accessToken").cloned().unwrap_or(Value::Null),
                        "refresh_token": oauth.get("refreshToken").cloned().unwrap_or(Value::Null),
                        "expired": oauth.get("expiresAt").cloned().unwrap_or(Value::Null),
                        "email": account.email.clone()
                    }))
                })
            };
            let api_key = account.api_key.clone().unwrap_or_default();
            if api_key.trim().is_empty() && credential_json.is_none() {
                continue;
            }
            let source = format!("cle:claude:{}", account.id);
            config.accounts.push(MultiModelAccount {
                id: format!("cle-claude-{}", account.id),
                name: format!("Claude · {}", account.email),
                provider: "claude".into(),
                auth_mode: if is_api_key {
                    "api_key".into()
                } else {
                    "oauth_json".into()
                },
                base_url: account.api_base_url.unwrap_or_default(),
                api_key,
                cli_path: String::new(),
                cli_app: String::new(),
                cli_profile: String::new(),
                credential_json,
                proxy_url: String::new(),
                prefix: String::new(),
                priority: 0,
                headers: BTreeMap::new(),
                models: models_or_defaults(
                    account.api_model_catalog.unwrap_or_default(),
                    DEFAULT_CLAUDE_MODELS,
                ),
                enabled: previous_managed_enabled
                    .get(&source)
                    .copied()
                    .unwrap_or(true),
                source,
            });
        }
    }
    if let Err(error) = import_workbuddy_routes(&mut config).await {
        logger::log_warn(&format!("[MultiModelAPI] WorkBuddy 账号同步: {error}"));
    }
    ensure_claude_cli_routes(&mut config);
    if let Err(error) = import_doubao_web_routes(&mut config).await {
        logger::log_warn(&format!("[MultiModelAPI] 豆包对话账号同步: {error}"));
    }
    import_native_routes(&mut config).await?;
    if let Err(error) = import_aws_quick_routes(&mut config).await {
        logger::log_warn(&format!("[MultiModelAPI] AWS Quick 账号同步: {error}"));
    }
    if config.accounts.iter().any(|route| route.source.starts_with("agent2api:")) {
        import_extension_routes(&mut config, false).await?;
    }
    save_config(config).await
}

pub async fn sync_aws_quick_accounts() -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    import_aws_quick_routes(&mut config).await?;
    save_config(config).await
}

// AWS Quick's models under their real names (aws_quick::MODELS). Amazon
// Quick takes about 63000 bytes per request (its 64 KB frame) and keeps the
// rest of a conversation in its own thread, which is lost when a turn moves
// to another account and the conversation is sent again from the start: a
// window of 128K tokens is what a conversation can be sent again in (with
// its oldest parts in an attachment), not the model's 1M. Images and
// thinking levels (reasoning_effort low/medium/high) pass through the bridge.
const AWS_QUICK_MAX_INPUT_TOKENS: u32 = 128_000;
const AWS_QUICK_MAX_OUTPUT_TOKENS: u32 = 64_000;

fn aws_quick_models() -> Vec<MultiModelDefinition> {
    aws_quick::MODELS.iter().map(|(model, _)| MultiModelDefinition {
        id: format!("{}/{model}", aws_quick::PROVIDER), alias: String::new(),
        capabilities: vec!["text".into(), "vision".into(), "reasoning".into()],
        max_input_tokens: Some(AWS_QUICK_MAX_INPUT_TOKENS), max_output_tokens: Some(AWS_QUICK_MAX_OUTPUT_TOKENS), enabled: true,
    }).collect()
}

/// 1.1.57 listed AWS Quick by mode (aws-quick/smart …): routes and the
/// model lists of API keys move to the real model names, keeping aliases and
/// toggles.
fn rename_aws_quick_models(config: &mut MultiModelApiConfig) {
    for route in config.accounts.iter_mut().filter(|route| route.source.starts_with(aws_quick::SOURCE_PREFIX)) {
        let mut seen = BTreeSet::new();
        route.models.retain_mut(|model| {
            if let Some(name) = aws_quick::renamed(&model.id) { model.id = name; }
            seen.insert(model.id.clone())
        });
    }
    for key in &mut config.api_keys {
        for list in [&mut key.allowed_models, &mut key.excluded_models] {
            let mut seen = BTreeSet::new();
            list.retain_mut(|model| {
                if let Some(name) = aws_quick::renamed(model) { *model = name; }
                seen.insert(model.clone())
            });
        }
    }
}

#[cfg(test)]
pub(crate) fn aws_quick_models_for_test() -> Vec<MultiModelDefinition> { aws_quick_models() }

// AWS Quick goes through one route: the sidecar's pool address, which picks
// an account with allowance left for each turn, rests one that is used up and
// keeps a conversation on its account (by the x-aws-quick-conversation header
// the API fills with its conversation id). Only where there is no pool (an old
// sidecar without `multi`) is every account a route of its own, as before.
async fn import_aws_quick_routes(config: &mut MultiModelApiConfig) -> Result<(), String> {
    let accounts = aws_quick::ensure_all().await?;
    apply_aws_quick_routes(config, accounts, aws_quick::pool());
    Ok(())
}

fn apply_aws_quick_routes(config: &mut MultiModelApiConfig, accounts: Vec<aws_quick::AwsQuickAccount>, pool: Option<aws_quick::Pool>) {
    rename_aws_quick_models(config);
    let serving = accounts.iter().filter(|account| account.port != 0 && !account.api_key.is_empty()).count();
    if let Some(pool) = pool.filter(|_| serving > 0) {
        // the toggles and aliases of the route(s) it replaces stay
        let previous = config.accounts.iter().find(|route| route.source == aws_quick::POOL_SOURCE)
            .or_else(|| config.accounts.iter().find(|route| route.source.starts_with(aws_quick::SOURCE_PREFIX)))
            .map(|route| (route.models.clone(), route.enabled, route.priority));
        let replaced = config.accounts.iter()
            .filter(|route| route.source.starts_with(aws_quick::SOURCE_PREFIX) && route.source != aws_quick::POOL_SOURCE)
            .map(|route| route.id.clone()).collect::<BTreeSet<_>>();
        config.accounts.retain(|route| !route.source.starts_with(aws_quick::SOURCE_PREFIX) || route.source == aws_quick::POOL_SOURCE);
        // a key limited to some AWS Quick accounts keeps AWS Quick through the pool
        for key in &mut config.api_keys {
            if key.account_ids.iter().any(|id| replaced.contains(id)) {
                key.account_ids.retain(|id| !replaced.contains(id));
                if !key.account_ids.iter().any(|id| id == aws_quick::POOL_ROUTE_ID) { key.account_ids.push(aws_quick::POOL_ROUTE_ID.into()); }
            }
        }
        let name = format!("AWS Quick 账号池 · {serving} 个账号");
        let base_url = format!("http://127.0.0.1:{}/v1", pool.port);
        let mut headers = BTreeMap::new();
        headers.insert(aws_quick::CONVERSATION_HEADER.to_string(), "$CPA-SESSION-ID".to_string());
        if let Some(route) = config.accounts.iter_mut().find(|route| route.source == aws_quick::POOL_SOURCE) {
            route.name = name; route.base_url = base_url; route.api_key = pool.api_key;
            route.headers.extend(headers);
            merge_workbuddy_models(&mut route.models, aws_quick_models());
        } else {
            let (mut models, enabled, priority) = previous.unwrap_or_else(|| (Vec::new(), true, 0));
            merge_workbuddy_models(&mut models, aws_quick_models());
            config.accounts.push(MultiModelAccount { id: aws_quick::POOL_ROUTE_ID.into(), name,
                provider: aws_quick::PROVIDER.into(), auth_mode: "api_key".into(), base_url, api_key: pool.api_key,
                cli_path: String::new(), cli_app: String::new(), cli_profile: String::new(), credential_json: None, proxy_url: String::new(),
                prefix: String::new(), priority, headers, models, enabled, source: aws_quick::POOL_SOURCE.into() });
        }
        return;
    }
    let sources = accounts.iter().map(|account| format!("{}{}", aws_quick::SOURCE_PREFIX, account.id)).collect::<BTreeSet<_>>();
    config.accounts.retain(|route| !route.source.starts_with(aws_quick::SOURCE_PREFIX) || sources.contains(&route.source));
    for account in accounts {
        if account.port == 0 || account.api_key.is_empty() { continue; }
        let source = format!("{}{}", aws_quick::SOURCE_PREFIX, account.id);
        let name = format!("AWS Quick{} · {}", if account.enterprise { " 企业" } else { "" },
            if account.account_id.is_empty() { &account.id } else { &account.account_id });
        let base_url = format!("http://127.0.0.1:{}/v1", account.port);
        if let Some(route) = config.accounts.iter_mut().find(|route| route.source == source) {
            route.name = name; route.base_url = base_url; route.api_key = account.api_key;
            merge_workbuddy_models(&mut route.models, aws_quick_models());
        } else {
            config.accounts.push(MultiModelAccount { id: format!("cle-aws-quick-{}", account.id), name,
                provider: aws_quick::PROVIDER.into(), auth_mode: "api_key".into(), base_url, api_key: account.api_key,
                cli_path: String::new(), cli_app: String::new(), cli_profile: String::new(), credential_json: None, proxy_url: String::new(),
                prefix: String::new(), priority: 0, headers: BTreeMap::new(), models: aws_quick_models(), enabled: true, source });
        }
    }
}

#[cfg(test)]
pub(crate) fn apply_aws_quick_routes_for_test(config: &mut MultiModelApiConfig, accounts: Vec<aws_quick::AwsQuickAccount>, pool: Option<aws_quick::Pool>) {
    apply_aws_quick_routes(config, accounts, pool)
}

pub async fn sync_extension_accounts() -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    import_extension_routes(&mut config, true).await?;
    save_config(config).await
}

fn extension_model(provider: &str, model: &Value) -> Option<MultiModelDefinition> {
    let id = model.get("id")?.as_str()?.trim();
    if id.is_empty() { return None; }
    let caps = model.get("capabilities").unwrap_or(&Value::Null);
    let (max_input_tokens, max_output_tokens) = super::model_capacity::declared(model);
    let mut capabilities = vec!["text".to_string()];
    if caps.get("supportsImages").and_then(Value::as_bool) == Some(true) { capabilities.push("vision".into()); }
    if caps.get("supportsReasoning").and_then(Value::as_bool) == Some(true) { capabilities.push("reasoning".into()); }
    Some(MultiModelDefinition { id: format!("{provider}/{id}"), alias: String::new(), capabilities,
        max_input_tokens, max_output_tokens, enabled: true })
}

async fn import_extension_routes(config: &mut MultiModelApiConfig, refresh: bool) -> Result<(), String> {
    let pools = agent_provider_bridge::pools(refresh).await?;
    let sources = pools.iter().map(|pool| format!("agent2api:{}", pool.provider)).collect::<BTreeSet<_>>();
    config.accounts.retain(|route| !route.source.starts_with("agent2api:") || sources.contains(&route.source));
    for pool in pools {
        let source = format!("agent2api:{}", pool.provider);
        let models = pool.models.iter().filter_map(|model| extension_model(&pool.provider, model)).collect();
        if let Some(route) = config.accounts.iter_mut().find(|route| route.source == source) {
            route.name = format!("{} 账号池 · {} 个启用账号", pool.provider, pool.count);
            route.base_url = pool.base_url; route.api_key = pool.key;
            merge_workbuddy_models(&mut route.models, models);
        } else {
            config.accounts.push(MultiModelAccount { id: format!("extension-{}", pool.provider), name: format!("{} 账号池 · {} 个启用账号", pool.provider, pool.count),
                provider: pool.provider, auth_mode: "api_key".into(), base_url: pool.base_url, api_key: pool.key,
                cli_path: String::new(), cli_app: String::new(), cli_profile: String::new(), credential_json: None, proxy_url: String::new(),
                prefix: String::new(), priority: 0, headers: BTreeMap::new(), models, enabled: true, source });
        }
    }
    Ok(())
}

async fn import_native_routes(config: &mut MultiModelApiConfig) -> Result<(),String> {
    let mut identities = Vec::new();
    for item in kiro_account::list_accounts_checked()? {
        if !item.access_token.trim().is_empty() { identities.push(("kiro",item.id,item.email)); }
    }
    for item in github_copilot_account::list_accounts_checked()? {
        if !item.github_access_token.trim().is_empty() { identities.push(("github-copilot",item.id,item.github_login)); }
    }
    let sources = identities.iter().map(|(provider,id,_)|format!("cle:{provider}:{id}")).collect::<BTreeSet<_>>();
    config.accounts.retain(|route|!managed_provider_api::supported(&route.provider) || sources.contains(&route.source));
    for (provider,id,name) in identities {
        let source = format!("cle:{provider}:{id}");
        let proxy = config.accounts.iter().find(|route|route.source==source).filter(|route|!route.proxy_url.trim().is_empty()).map(|route|route.proxy_url.clone()).unwrap_or_else(||subscription_or_explicit(&config.upstream_proxy));
        let discovery = managed_provider_api::fetch_models(provider,&id,&proxy).await;
        if let Some(route) = config.accounts.iter_mut().find(|route|route.source==source) {
            route.name=format!("{provider} · {name}");
            if let Ok(models)=discovery { merge_workbuddy_models(&mut route.models,models); }
            continue;
        }
        let models = discovery.unwrap_or_default();
        config.accounts.push(MultiModelAccount {id:format!("cle-{provider}-{id}"),name:format!("{provider} · {name}"),provider:provider.into(),
            auth_mode:"oauth_json".into(),base_url:String::new(),api_key:String::new(),cli_path:String::new(),cli_app:String::new(),cli_profile:String::new(),
            credential_json:None,proxy_url:String::new(),prefix:String::new(),priority:0,headers:BTreeMap::new(),models,enabled:true,source});
    }
    Ok(())
}

// Doubao web chat accounts signed in through C.le's own browser window. The
// gateway emulates tool calls on top of the plain chat, so one model is enough;
// Doubao picks its default chat model.
async fn import_doubao_web_routes(config: &mut MultiModelApiConfig) -> Result<(), String> {
    let managed = crate::modules::doubao_web::pool_accounts().await?;
    let sources = managed.iter().map(|(id, _)| format!("cle:doubao-web:{id}")).collect::<BTreeSet<_>>();
    config.accounts.retain(|route| !route.source.starts_with("cle:doubao-web:") || sources.contains(&route.source));
    let default_proxy = subscription_or_explicit(&config.upstream_proxy);
    for (id, name) in managed {
        let source = format!("cle:doubao-web:{id}");
        let label = format!("豆包对话 · {name}");
        let proxy = config.accounts.iter().find(|route| route.source == source)
            .map(|route| route.proxy_url.trim().to_string()).filter(|url| !url.is_empty()).unwrap_or_else(|| default_proxy.clone());
        let discovered = match crate::modules::doubao_chat_api::fetch_models(&id, &proxy).await {
            Ok(models) => Some(models),
            Err(error) => { logger::log_warn(&format!("[MultiModelAPI] 豆包对话模型目录 {name}: {error}")); None }
        };
        if let Some(route) = config.accounts.iter_mut().find(|route| route.source == source) {
            route.name = label;
            // A catalog that cannot be read still leaves the account its fixed models.
            match discovered {
                Some(models) => { merge_workbuddy_models(&mut route.models, models); }
                None => for model in crate::modules::doubao_chat_api::base_models() {
                    if !route.models.iter().any(|known| known.id == model.id) { route.models.push(model); }
                },
            }
            continue;
        }
        config.accounts.push(MultiModelAccount {
            id: format!("cle-doubao-web-{id}"), name: label, provider: "doubao-web".into(),
            auth_mode: "oauth_json".into(), base_url: String::new(), api_key: String::new(),
            cli_path: String::new(), cli_app: String::new(), cli_profile: String::new(),
            credential_json: None, proxy_url: String::new(), prefix: String::new(), priority: 0,
            headers: BTreeMap::new(),
            models: discovered.unwrap_or_else(crate::modules::doubao_chat_api::base_models),
            enabled: true, source,
        });
    }
    Ok(())
}

async fn import_workbuddy_routes(config: &mut MultiModelApiConfig) -> Result<(), String> {
    let managed = workbuddy_account::list_accounts_checked()?;
    let sources = managed.iter().map(|account| format!("cle:workbuddy:{}", account.id)).collect::<BTreeSet<_>>();
    config.accounts.retain(|account| !account.source.starts_with("cle:workbuddy:") || sources.contains(&account.source));
    let mut successes = 0;
    let mut errors = Vec::new();
    let proxy = subscription_or_explicit(&config.upstream_proxy);
    let results = futures::future::join_all(managed.into_iter().map(|account| {
        let proxy = config.accounts.iter().find(|route| route.source == format!("cle:workbuddy:{}", account.id))
            .map(|route| route.proxy_url.trim()).filter(|url| !url.is_empty()).unwrap_or(&proxy).to_string();
        async move { let result = workbuddy_api::fetch_models(&account.id, &proxy).await; (account, result) }
    })).await;
    for (account, result) in results {
        let source = format!("cle:workbuddy:{}", account.id);
        let models = match result {
            Ok(models) => models,
            Err(error) => { errors.push(error); continue; }
        };
        successes += 1;
        if let Some(existing) = config.accounts.iter_mut().find(|route| route.source == source) {
            merge_workbuddy_models(&mut existing.models, models);
            continue;
        }
        config.accounts.push(MultiModelAccount {
            id: format!("cle-workbuddy-{}", account.id),
            name: format!("WorkBuddy{} · {}",
                if workbuddy_oauth::is_intl_domain(account.domain.as_deref()) { " 国际版" } else { "" },
                account.nickname.as_deref().filter(|s| !s.is_empty()).unwrap_or(&account.email)),
            provider: "workbuddy".into(), auth_mode: "oauth_json".into(),
            base_url: String::new(), api_key: String::new(), cli_path: String::new(),
            cli_app: String::new(), cli_profile: String::new(), credential_json: None,
            proxy_url: String::new(), prefix: String::new(), priority: 0,
            headers: BTreeMap::new(), models, enabled: true, source,
        });
    }
    if successes == 0 && !errors.is_empty() { return Err(errors.into_iter().take(3).collect::<Vec<_>>().join("；")); }
    for error in errors { logger::log_warn(&format!("[MultiModelAPI] WorkBuddy 部分账号模型读取失败：{error}")); }
    Ok(())
}

// WorkBuddy's catalog is an authorization list. Removed models must not remain
// callable, but a user's disabled models and aliases survive a successful sync.
fn merge_workbuddy_models(existing: &mut Vec<MultiModelDefinition>, discovered: Vec<MultiModelDefinition>) -> usize {
    let mut previous = existing.drain(..).map(|model| (model.id.clone(), model)).collect::<BTreeMap<_, _>>();
    let mut added = 0;
    *existing = discovered.into_iter().map(|mut model| {
        if let Some(old) = previous.remove(&model.id) {
            model.enabled = old.enabled;
            model.alias = old.alias;
        } else { added += 1; }
        model
    }).collect();
    added
}

pub async fn sync_doubao_web_accounts() -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    import_doubao_web_routes(&mut config).await?;
    save_config(config).await
}

pub async fn sync_workbuddy_accounts() -> Result<MultiModelApiState, String> {
    let mut config = load_config()?;
    import_workbuddy_routes(&mut config).await?;
    save_config(config).await
}

const DEFAULT_ANTIGRAVITY_MODELS: &[&str] = &[
    "claude-opus-4-6-thinking",
    "claude-sonnet-4-6",
    "gemini-3-flash",
    "gemini-3-flash-agent",
    "gemini-3-pro-high",
    "gemini-3-pro-low",
    "gemini-3.1-flash-image",
    "gemini-pro-agent",
    "gemini-3.1-pro-low",
    "gpt-oss-120b-medium",
    "gemini-3.1-flash-lite",
    "gemini-3.5-flash-low",
    "gemini-3.5-flash-lite",
    "gemini-3.8-flash-high",
    "gemini-4-argon-high",
    "claude-opus-5-5-high",
    "claude-sonnet-5-5-high",
    "veo-3.1-generate-preview",
];

const DEFAULT_GEMINI_MODELS: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-3-pro-preview",
    "gemini-3.1-pro-preview",
    "gemini-3-flash-preview",
    "gemini-3.1-flash-lite-preview",
    "gemini-3.6-flash",
    "gemini-3.8-flash",
    "gemini-4-argon",
    "veo-3.1-generate-preview",
    "veo-3.0-generate-preview",
];

const DEFAULT_CLAUDE_MODELS: &[&str] = &[
    "claude-haiku-4-5-20251001",
    "claude-sonnet-4-5-20250929",
    "claude-sonnet-4-6",
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-5-20251101",
    "claude-opus-4-1-20250805",
    "claude-opus-4-20250514",
    "claude-sonnet-4-20250514",
    "claude-3-7-sonnet-20250219",
    "claude-3-5-haiku-20241022",
];

const DEFAULT_CLAUDE_WEB_MODELS: &[&str] = &[
    "claude-sonnet-5",
    "claude-haiku-4-5",
    "claude-3-7-sonnet-latest",
    "claude-3-5-haiku-latest",
];

fn models_or_defaults(models: Vec<String>, defaults: &[&str]) -> Vec<MultiModelDefinition> {
    let source = if models.is_empty() {
        defaults.iter().map(|model| (*model).to_string()).collect()
    } else {
        models
    };
    source.into_iter().map(model_definition).collect()
}

fn managed_models_or_previous_selection(
    discovered_models: Vec<String>,
    defaults: &[&str],
    previous_models: Option<&Vec<MultiModelDefinition>>,
) -> Vec<MultiModelDefinition> {
    let discovered_was_empty = discovered_models.is_empty();
    let candidates = models_or_defaults(discovered_models, defaults);
    let Some(previous_models) = previous_models else {
        return candidates;
    };
    if previous_models.is_empty() {
        return Vec::new();
    }
    if discovered_was_empty {
        return previous_models.clone();
    }

    let mut merged = previous_models.clone();
    let mut seen = merged
        .iter()
        .map(|model| model.id.trim().to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    // Preserve the user's enabled/disabled choices and old aliases, but append
    // newly advertised upstream models immediately. Missing models are kept as
    // a safe cache because a transient provider response must not erase them.
    for model in candidates {
        if seen.insert(model.id.trim().to_ascii_lowercase()) {
            merged.push(model);
        }
    }
    merged
}

fn is_routable_antigravity_model(model: &str) -> bool {
    let normalized = model.trim().to_ascii_lowercase();
    !(normalized.is_empty()
        || normalized.starts_with("chat_")
        || normalized.starts_with("3p-")
        || normalized.ends_with("-weekly")
        || normalized.ends_with("-5h"))
}

fn is_blocking_managed_account_status(status: Option<&str>) -> bool {
    status.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "verification_required"
                | "login_required"
                | "reauth_required"
                | "forbidden"
                | "banned"
                | "deactivated"
        )
    })
}

fn is_blocking_managed_route_error(code: Option<&str>, message: Option<&str>) -> bool {
    let combined = format!(
        "{} {}",
        code.unwrap_or_default(),
        message.unwrap_or_default()
    )
    .to_ascii_lowercase();
    [
        "deactivated_workspace",
        "validation_required",
        "verification_required",
        "login_required",
        "invalid_grant",
        "workspace has been deactivated",
        "工作区已停用",
        "需要验证",
    ]
    .iter()
    .any(|marker| combined.contains(marker))
}

fn model_definition(id: String) -> MultiModelDefinition {
    let normalized = id.to_ascii_lowercase();
    let capabilities = if normalized.contains("video")
        || normalized.starts_with("veo-")
        || normalized.contains("seedance")
    {
        vec!["video".into()]
    } else if normalized.contains("image") || normalized.contains("imagen") {
        vec!["image".into(), "vision".into()]
    } else if normalized.contains("thinking")
        || normalized.contains("reasoning")
        || normalized.contains("pro")
        || normalized.contains("argon")
        || normalized.contains("gpt-5")
    {
        vec!["text".into(), "vision".into(), "reasoning".into()]
    } else {
        vec!["text".into(), "vision".into()]
    };
    MultiModelDefinition {
        id,
        alias: String::new(),
        capabilities,
        max_input_tokens: None,
        max_output_tokens: None,
        enabled: true,
    }
}

pub async fn restore() {
    match load_config() {
        Ok(config) if config.enabled => {
            if let Err(error) = start_runtime(&config, true).await {
                logger::log_warn(&format!("[MultiModelAPI] 恢复失败: {error}"));
                runtime().lock().await.last_error = Some(error);
            }
        }
        Ok(_) => {}
        Err(error) => logger::log_warn(&format!("[MultiModelAPI] 读取配置失败: {error}")),
    }
    start_runtime_watchdog();
    start_model_sync_worker();
}

fn start_model_sync_worker() {
    if MODEL_SYNC_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        // Let account stores and network state settle before the first pull.
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let config = match load_config() {
                Ok(config) => config,
                Err(error) => {
                    logger::log_warn(&format!(
                        "[MultiModelAPI][models] 读取自动同步配置失败: {error}"
                    ));
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    continue;
                }
            };
            if config.auto_sync_models {
                let interval =
                    Duration::from_secs(u64::from(config.model_sync_interval_minutes.max(15)) * 60);
                let due = {
                    let runtime = model_sync_runtime().lock().await;
                    runtime
                        .last_attempt
                        .map_or(true, |last_attempt| last_attempt.elapsed() >= interval)
                };
                if due {
                    if let Err(error) = sync_upstream_models().await {
                        logger::log_warn(&format!(
                            "[MultiModelAPI][models] 自动同步失败，将保留现有模型: {error}"
                        ));
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

/// Whether the background gateway owns application lifetime after the main UI
/// is closed. Reading the persisted flag keeps this check synchronous and does
/// not depend on the UI window being mounted.
pub fn should_keep_app_alive() -> bool {
    load_config().map(|config| config.enabled).unwrap_or(false)
}

pub fn start_runtime_watchdog() {
    if WATCHDOG_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(WATCHDOG_INTERVAL_SECONDS)).await;
            let mut config = match load_config() {
                Ok(config) if config.enabled => config,
                Ok(_) => continue,
                Err(error) => {
                    logger::log_warn(&format!(
                        "[MultiModelAPI][watchdog] 读取配置失败，等待下一轮自动恢复: {error}"
                    ));
                    continue;
                }
            };
            fill_missing_antigravity_project_ids().await;
            match hydrate_managed_antigravity_credentials(&mut config) {
                Ok(true) => {
                    if let Err(error) = save_config_file(&config)
                        .and_then(|_| write_managed_antigravity_auth_files(&config))
                    {
                        logger::log_warn(&format!(
                            "[MultiModelAPI][watchdog] 更新 Antigravity 运行凭据失败: {error}"
                        ));
                    } else {
                        logger::log_info(
                            "[MultiModelAPI][watchdog] 已热同步 Antigravity 最新账号凭据",
                        );
                    }
                }
                Ok(false) => {}
                Err(error) => logger::log_warn(&format!(
                    "[MultiModelAPI][watchdog] 读取 Antigravity 最新账号凭据失败: {error}"
                )),
            }
            let helper_exited = {
                let mut state = runtime().lock().await;
                state.helpers.iter_mut().any(|child| child.try_wait().is_ok_and(|status| status.is_some()))
            };
            let probe = if helper_exited { Err("API 辅助进程意外退出".to_string()) }
                else { probe_gateway(&config).await };
            let probe_error = match probe {
                Ok(_) => {
                    record_health_success(false).await;
                    continue;
                }
                Err(error) => error,
            };
            let consecutive_failures = record_health_failure(probe_error.clone()).await;
            logger::log_warn(&format!(
                "[MultiModelAPI][watchdog] 健康检查失败 {consecutive_failures}/{WATCHDOG_FAILURE_THRESHOLD}: {probe_error}"
            ));
            if consecutive_failures < WATCHDOG_FAILURE_THRESHOLD {
                continue;
            }

            let should_restart = {
                let mut state = self_heal_runtime().lock().await;
                if state
                    .next_restart_after
                    .is_some_and(|deadline| deadline > Instant::now())
                {
                    false
                } else {
                    let delay = watchdog_restart_delay(state.restart_failures);
                    state.restart_attempts = state.restart_attempts.saturating_add(1);
                    state.next_restart_after = Some(Instant::now() + delay);
                    state.next_restart_at = Some(
                        (chrono::Utc::now() + chrono::Duration::seconds(delay.as_secs() as i64))
                            .to_rfc3339(),
                    );
                    true
                }
            };
            if !should_restart {
                continue;
            }

            let _repair_guard = repair_lifecycle().lock().await;
            logger::log_warn(
                "[MultiModelAPI][watchdog] 连续健康检查失败，正在串行自动恢复 sidecar",
            );
            match start_runtime(&config, false).await {
                Ok(()) => {
                    record_health_success(true).await;
                    logger::log_info("[MultiModelAPI][watchdog] sidecar 已自动恢复并重新监听");
                }
                Err(error) => {
                    logger::log_warn(&format!("[MultiModelAPI][watchdog] 自动恢复失败: {error}"));
                    {
                        let mut heal = self_heal_runtime().lock().await;
                        heal.restart_failures = heal.restart_failures.saturating_add(1);
                        heal.last_error = Some(error.clone());
                        let delay = watchdog_restart_delay(heal.restart_failures);
                        heal.next_restart_after = Some(Instant::now() + delay);
                        heal.next_restart_at = Some(
                            (chrono::Utc::now()
                                + chrono::Duration::seconds(delay.as_secs() as i64))
                            .to_rfc3339(),
                        );
                    }
                    runtime().lock().await.last_error = Some(error);
                }
            }
        }
    });
}

pub async fn shutdown() {
    let _lifecycle_guard = lifecycle().lock().await;
    let mut state = runtime().lock().await;
    stop_runtime_locked(&mut state).await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn aws_quick_routes_from_1_1_57_get_real_model_names_on_load() {
        let mut config = super::default_config();
        let old = |id: &str| super::MultiModelDefinition { id: id.into(), alias: if id.ends_with("/fast") { "quick-fast".into() } else { String::new() },
            capabilities: vec!["text".into(), "reasoning".into()], max_input_tokens: None, max_output_tokens: None, enabled: !id.ends_with("/balanced") };
        config.accounts.push(super::MultiModelAccount { id: "cle-aws-quick-ab".into(), name: "AWS Quick · a".into(), provider: "aws-quick".into(),
            auth_mode: "api_key".into(), base_url: "http://127.0.0.1:1/v1".into(), api_key: "k".into(), cli_path: String::new(), cli_app: String::new(),
            cli_profile: String::new(), credential_json: None, proxy_url: String::new(), prefix: String::new(), priority: 0,
            headers: Default::default(), models: ["smart", "balanced", "fast", "auto"].iter().map(|m| old(&format!("aws-quick/{m}"))).collect(),
            enabled: true, source: "cle:aws-quick:ab".into() });
        config.api_keys[0].allowed_models = vec!["aws-quick/smart".into(), "aws-quick/auto".into(), "doubao-web/fast".into()];
        super::normalize_config(&mut config).unwrap();
        let route = config.accounts.iter().find(|route| route.id == "cle-aws-quick-ab").unwrap();
        assert_eq!(route.models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["aws-quick/claude-opus-5-5", "aws-quick/claude-sonnet-5-5", "aws-quick/claude-haiku-5-5"]);
        let sonnet = &route.models[1];
        assert!(!sonnet.enabled, "a model the user switched off stays off");
        assert_eq!(route.models[2].alias, "quick-fast");
        assert!(route.models.iter().all(|m| m.capabilities.iter().any(|c| c == "vision") && m.max_input_tokens == Some(128_000) && m.max_output_tokens == Some(64_000)));
        assert_eq!(config.api_keys[0].allowed_models, ["aws-quick/claude-opus-5-5", "doubao-web/fast"]);
    }

    fn quick_account(id: &str, port: u16) -> crate::modules::aws_quick::AwsQuickAccount {
        crate::modules::aws_quick::AwsQuickAccount { id: id.into(), account_id: format!("acct-{id}"), tenant_url: String::new(), enterprise: false,
            port, running: true, api_key: format!("key-{id}") }
    }

    fn quick_route(id: &str, port: u16) -> super::MultiModelAccount {
        let mut models = super::aws_quick_models_for_test();
        models[1].enabled = false;
        super::MultiModelAccount { id: format!("cle-aws-quick-{id}"), name: format!("AWS Quick · {id}"), provider: "aws-quick".into(),
            auth_mode: "api_key".into(), base_url: format!("http://127.0.0.1:{port}/v1"), api_key: format!("key-{id}"), cli_path: String::new(),
            cli_app: String::new(), cli_profile: String::new(), credential_json: None, proxy_url: String::new(), prefix: String::new(), priority: 0,
            headers: Default::default(), models, enabled: true, source: format!("cle:aws-quick:{id}") }
    }

    #[test]
    fn aws_quick_with_a_pool_is_one_route_to_the_pool() {
        let mut config = super::default_config();
        // 28 single-account routes, as 1.1.60 wrote them
        for i in 0..28u16 { config.accounts.push(quick_route(&format!("{i:02x}"), 20_000 + i)); }
        config.api_keys[0].account_ids = vec!["cle-aws-quick-00".into(), "cle-aws-quick-01".into(), "other".into()];
        let accounts = (0..36u16).map(|i| quick_account(&format!("{i:02x}"), 20_000 + i)).collect::<Vec<_>>();
        let pool = crate::modules::aws_quick::Pool { port: 4400, api_key: "sk-quick-pool-x".into() };
        super::apply_aws_quick_routes_for_test(&mut config, accounts.clone(), Some(pool.clone()));
        let quick = config.accounts.iter().filter(|route| route.source.starts_with("cle:aws-quick:")).collect::<Vec<_>>();
        assert_eq!(quick.len(), 1);
        let route = quick[0];
        assert_eq!((route.id.as_str(), route.source.as_str()), ("cle-aws-quick-pool", "cle:aws-quick:pool"));
        assert_eq!((route.base_url.as_str(), route.api_key.as_str()), ("http://127.0.0.1:4400/v1", "sk-quick-pool-x"));
        assert_eq!(route.headers.get("x-aws-quick-conversation").map(String::as_str), Some("$CPA-SESSION-ID"));
        assert!(route.name.contains("36"));
        assert!(!route.models[1].enabled, "a model switched off on the old routes stays off");
        assert_eq!(config.api_keys[0].account_ids, ["other", "cle-aws-quick-pool"]);
        // opening the console again does not bring the single routes back
        super::normalize_config(&mut config).unwrap();
        super::apply_aws_quick_routes_for_test(&mut config, accounts, Some(pool));
        assert_eq!(config.accounts.iter().filter(|route| route.source.starts_with("cle:aws-quick:")).count(), 1);
    }

    #[test]
    fn aws_quick_without_a_pool_keeps_one_route_per_account() {
        let mut config = super::default_config();
        let accounts = vec![quick_account("aa", 20_001), quick_account("bb", 20_002), quick_account("cc", 0)];
        super::apply_aws_quick_routes_for_test(&mut config, accounts.clone(), None);
        let ids = config.accounts.iter().filter(|route| route.source.starts_with("cle:aws-quick:")).map(|route| route.id.as_str()).collect::<Vec<_>>();
        assert_eq!(ids, ["cle-aws-quick-aa", "cle-aws-quick-bb"]);
        assert!(config.accounts.iter().all(|route| !route.headers.contains_key("x-aws-quick-conversation")));
        // and a pool with no account serving yet is not used either
        let pool = crate::modules::aws_quick::Pool { port: 4400, api_key: "k".into() };
        let mut empty = super::default_config();
        super::apply_aws_quick_routes_for_test(&mut empty, vec![quick_account("cc", 0)], Some(pool));
        assert!(empty.accounts.iter().all(|route| !route.source.starts_with("cle:aws-quick:")));
    }

    #[test]
    fn blank_antigravity_project_id_keeps_the_previous_value() {
        let mut credential = serde_json::json!({
            "type": "antigravity",
            "project_id": ""
        });
        let existing = serde_json::json!({"project_id": "  projects/abc  "});
        super::preserve_project_id(&mut credential, Some(&existing));
        assert_eq!(credential["project_id"], "projects/abc");

        let mut explicit = serde_json::json!({"project_id": "projects/new"});
        super::preserve_project_id(&mut explicit, Some(&existing));
        assert_eq!(explicit["project_id"], "projects/new");
        assert_eq!(
            super::project_id_or_previous(Some("   "), Some("projects/kept")),
            Some("projects/kept".to_string())
        );

        let mut missing = serde_json::json!({"type": "antigravity", "project_id": null});
        let alternate = serde_json::json!({"cloudaicompanionProject": {"id": "projects/from-google"}});
        super::preserve_project_id(&mut missing, Some(&alternate));
        assert_eq!(missing["project_id"], "projects/from-google");
    }

    #[test]
    fn credential_refresh_does_not_erase_project_id_with_null() {
        let mut credential = serde_json::json!({
            "type": "antigravity",
            "access_token": "old",
            "project_id": "projects/kept"
        });
        let patch = serde_json::json!({
            "access_token": "new",
            "project_id": null
        });
        assert!(super::apply_credential_patch(&mut credential, &patch));
        assert_eq!(credential["access_token"], "new");
        assert_eq!(credential["project_id"], "projects/kept");
    }

    #[test]
    fn auth_file_rewrite_keeps_project_id_already_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "cle-auth-project-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp auth dir");
        let id = "cle-antigravity-missing-account";
        let mut expected = std::collections::BTreeSet::new();
        super::write_auth_file(
            &dir,
            id,
            &serde_json::json!({"type":"antigravity","project_id":"projects/kept","access_token":"old"}),
            &mut expected,
        )
        .expect("seed auth file");
        super::write_auth_file(
            &dir,
            id,
            &serde_json::json!({"type":"antigravity","project_id":null,"access_token":"new"}),
            &mut expected,
        )
        .expect("rewrite auth file");
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join(format!("{id}.json"))).expect("read auth file"),
        )
        .expect("parse auth file");
        assert_eq!(saved["project_id"], "projects/kept");
        assert_eq!(saved["access_token"], "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_models_preserve_real_capacity_and_isolate_names() {
        let model = super::extension_model("trae", &serde_json::json!({"id":"current","capabilities":{"maxInputTokens":960000,"maxOutputTokens":128000,"supportsImages":true}})).unwrap();
        assert_eq!(model.id, "trae/current");
        assert_eq!(model.max_input_tokens, Some(960000));
        assert_eq!(model.max_output_tokens, Some(128000));
        assert_eq!(model.capabilities, ["text", "vision"]);
        let unknown = super::extension_model("qoder", &serde_json::json!({"id":"unknown"})).unwrap();
        assert_eq!(unknown.max_input_tokens, None);
        assert!(super::extension_model("trae", &serde_json::json!({"id":""})).is_none());
    }
    #[test]
    fn workbuddy_sync_removes_revoked_models_and_preserves_user_selection() {
        let mut existing = vec![
            super::MultiModelDefinition {id:"workbuddy/kept".into(), alias:"my-model".into(), capabilities:vec!["text".into()], max_input_tokens:Some(8000), max_output_tokens:Some(4096), enabled:false},
            super::model_definition("workbuddy/revoked".into()),
        ];
        let discovered = vec![
            super::MultiModelDefinition {id:"workbuddy/kept".into(), alias:String::new(), capabilities:vec!["text".into(), "vision".into()], max_input_tokens:Some(1000000), max_output_tokens:Some(128000), enabled:true},
            super::MultiModelDefinition {id:"workbuddy/new".into(), alias:String::new(), capabilities:vec!["text".into()], max_input_tokens:None, max_output_tokens:None, enabled:true},
        ];
        assert_eq!(super::merge_workbuddy_models(&mut existing, discovered), 1);
        assert_eq!(existing.len(), 2);
        assert!(!existing[0].enabled);
        assert_eq!(existing[0].alias, "my-model");
        assert_eq!(existing[0].capabilities, ["text", "vision"]);
        assert_eq!(existing[0].max_input_tokens, Some(1000000));
        assert_eq!(existing[0].max_output_tokens, Some(128000));
        assert!(!existing.iter().any(|model| model.id == "workbuddy/revoked"));
    }

    use super::{
        builtin_catalog, catalog_for_config, collect_doubao_model_ids, default_config,
        is_blocking_managed_account_status, is_blocking_managed_route_error,
        is_routable_antigravity_model, managed_models_or_previous_selection,
        merge_discovered_models, model_definition, model_ids_from_upstream_payload,
        normalize_config, normalize_oauth_credential, normalize_provider, parse_doubao_cli_json,
        provider_chat_test_models, watchdog_restart_delay, MultiModelAccount, MultiModelDefinition,
        DEFAULT_ANTIGRAVITY_MODELS,
    };
    use serde_json::json;
    use std::time::Duration;

    fn quota_test_account(provider: &str, source: &str) -> MultiModelAccount {
        serde_json::from_value(json!({
            "id": source, "name": "fixture", "provider": provider,
            "authMode": "oauth_json", "source": source,
            "credentialJson": {"access_token": "fixture"}
        })).unwrap()
    }

    #[test]
    fn claude_cli_routes_preserve_accounts_credentials_and_user_choices() {
        let mut config = default_config();
        let mut parent = quota_test_account("claude", "cle:claude:fixture");
        parent.name = "Claude · fixture".into();
        parent.models = vec![MultiModelDefinition {
            id: "claude-haiku-5-5".into(), alias: "old-alias".into(),
            capabilities: vec!["text".into(), "reasoning".into()],
            max_input_tokens: Some(100_000), max_output_tokens: Some(8192), enabled: true,
        }];
        let original = serde_json::to_value(&parent).unwrap();
        config.accounts.push(parent);
        assert!(super::ensure_claude_cli_routes(&mut config));
        assert_eq!(serde_json::to_value(&config.accounts[0]).unwrap(), original);
        let route = &mut config.accounts[1];
        assert_eq!(route.source, "cle:claude-cli:fixture");
        assert_eq!(route.models[0].id, "claude-cli/claude-haiku-5-5");
        assert_eq!(route.models[0].capabilities, ["text", "reasoning"]);
        assert!(route.credential_json.is_none());
        assert_eq!(route.models[0].max_input_tokens, Some(100_000));
        route.enabled = false;
        route.models[0].enabled = false;
        assert!(!super::ensure_claude_cli_routes(&mut config));
        assert!(!config.accounts[1].enabled && !config.accounts[1].models[0].enabled);
        assert!(super::quota_refresh_supported(&config.accounts[1]));
        normalize_config(&mut config).expect("managed CLI route validates without duplicating credentials");
    }

    #[test]
    fn claude_usage_timestamp_accepts_milliseconds_and_legacy_seconds() {
        let seconds = 1_793_078_560;
        let millis = 1_793_078_560_000;
        assert_eq!(super::claude_usage_timestamp(seconds), super::claude_usage_timestamp(millis));
    }

    #[test]
    fn quota_refresh_respects_filter_ids_and_disabled_accounts() {
        let mut config = default_config();
        let enabled = quota_test_account("workbuddy", "cle:workbuddy:enabled");
        let mut disabled = quota_test_account("workbuddy", "cle:workbuddy:disabled");
        disabled.enabled = false;
        config.accounts = vec![enabled, disabled, quota_test_account("gemini", "cle:gemini:fixture")];
        let targets = super::quota_refresh_targets(&config, Some("workbuddy"), None);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].id, "cle:workbuddy:enabled");
        let ids = vec!["cle:workbuddy:disabled".into()];
        assert_eq!(super::quota_refresh_targets(&config, Some("workbuddy"), Some(&ids))[0].id, ids[0]);
        assert!(super::quota_refresh_targets(&config, Some("gemini"), Some(&ids)).is_empty());
        assert!(super::quota_refresh_targets(&config, None, Some(&[])).is_empty());
    }

    #[test]
    fn quota_refresh_does_not_claim_manual_api_keys_support_balance_queries() {
        for (provider, source) in [("workbuddy", "cle:workbuddy:fixture"), ("antigravity", "cle:antigravity:fixture"), ("gemini", "cle:gemini:fixture"), ("claude-web", "cle:claude-web:fixture")] {
            assert!(super::quota_refresh_supported(&quota_test_account(provider, source)));
        }
        let mut route = quota_test_account("xai", "manual");
        assert!(super::quota_refresh_supported(&route));
        route.auth_mode = "api_key".into();
        assert!(!super::quota_refresh_supported(&route));
        assert!(!super::quota_refresh_supported(&quota_test_account("custom", "manual")));
    }

    #[test]
    fn removing_duplicate_openai_entry_preserves_compatible_routes_and_key_permissions() {
        let mut config = default_config();
        let mut route = quota_test_account("openai", "manual");
        route.auth_mode = "api_key".into();
        route.api_key = "fixture-key".into();
        route.models = vec![model_definition("user-model".into())];
        config.accounts = vec![route];
        config.api_keys[0].account_ids = vec!["manual".into()];
        normalize_config(&mut config).unwrap();
        assert_eq!(config.accounts[0].provider, "custom");
        assert_eq!(config.accounts[0].base_url, "https://api.openai.com/v1");
        assert_eq!(config.accounts[0].api_key, "fixture-key");
        assert_eq!(config.accounts[0].models[0].id, "user-model");
        assert_eq!(config.api_keys[0].account_ids, ["manual"]);
        assert!(!builtin_catalog().iter().any(|model| model.provider == "openai"));
        normalize_config(&mut config).unwrap();
        assert_eq!(config.accounts.len(), 1);
    }

    #[test]
    fn clamps_retry_budget_to_safe_failover_range() {
        let mut disabled = default_config();
        disabled.request_retries = 0;
        normalize_config(&mut disabled).expect("normalize zero retries");
        assert_eq!(disabled.request_retries, 1);

        let mut excessive = default_config();
        excessive.request_retries = u8::MAX;
        normalize_config(&mut excessive).expect("normalize excessive retries");
        assert_eq!(excessive.request_retries, 4);
    }

    #[test]
    fn new_multi_model_gateway_does_not_pin_sessions_by_default() {
        let config = default_config();
        assert_eq!(config.routing_strategy, "round-robin");
        assert!(!config.session_affinity);
    }

    #[test]
    fn seedance_is_a_native_video_provider_in_the_unified_gateway() {
        assert_eq!(normalize_provider("doubao_seedance"), "doubao-seedance");
        let models = builtin_catalog()
            .into_iter()
            .filter(|item| item.provider == "doubao-seedance")
            .collect::<Vec<_>>();
        assert_eq!(models.len(), 2);
        assert!(models.iter().all(|item| item.capabilities == ["video"]));
    }

    #[test]
    fn doubao_work_cli_models_are_discovered_from_json_output() {
        let payload = parse_doubao_cli_json(
            "models from local app:\n{\"models\":[{\"id\":\"gpt-6-astra\"},{\"value\":\"doubao-2.1-turbo\"},{\"id\":\"bad model\"}]}",
        )
        .expect("parse CLI output");
        let mut models = Vec::new();
        collect_doubao_model_ids(&payload, false, &mut models);
        models.sort();
        assert_eq!(models, ["doubao-2.1-turbo", "gpt-6-astra"]);
    }

    #[test]
    fn doubao_work_local_cli_account_does_not_require_an_api_key() {
        let mut config = default_config();
        config.accounts.push(MultiModelAccount {
            id: "doubao-work-test".into(),
            name: "豆包工作账号".into(),
            provider: "doubao-work".into(),
            auth_mode: "local_cli".into(),
            base_url: String::new(),
            api_key: String::new(),
            cli_path: "/usr/local/bin/doubao".into(),
            cli_app: "doubao".into(),
            cli_profile: " Profile 1 ".into(),
            credential_json: None,
            proxy_url: String::new(),
            prefix: String::new(),
            priority: 0,
            headers: Default::default(),
            models: vec![model_definition("doubao-work/gpt-6-astra".into())],
            enabled: true,
            source: "local:doubao-work".into(),
        });

        normalize_config(&mut config).expect("local CLI account should be valid");

        assert_eq!(config.accounts[0].auth_mode, "local_cli");
        assert_eq!(config.accounts[0].cli_profile, "Profile 1");
    }

    #[test]
    fn antigravity_sync_keeps_new_official_models_but_rejects_aggregate_buckets() {
        assert!(is_routable_antigravity_model("imagen-4-ultra"));
        assert!(is_routable_antigravity_model("future-provider-model-v1"));
        assert!(!is_routable_antigravity_model("chat_20706"));
        assert!(!is_routable_antigravity_model("3p-5h"));
        assert!(!is_routable_antigravity_model("gemini-weekly"));
        assert!(!is_routable_antigravity_model("claude-5h"));

        let image = model_definition("imagen-4-ultra".to_string());
        assert_eq!(image.capabilities, ["image", "vision"]);
    }

    #[test]
    fn antigravity_sync_preserves_selection_and_appends_new_models() {
        let previous = vec![
            model_definition("gemini-3-flash".to_string()),
            MultiModelDefinition {
                enabled: false,
                ..model_definition("claude-sonnet-4-6".to_string())
            },
        ];
        let models = managed_models_or_previous_selection(
            vec![
                "gemini-3-flash".to_string(),
                "claude-sonnet-4-6".to_string(),
                "gemini-2.5-pro".to_string(),
            ],
            DEFAULT_ANTIGRAVITY_MODELS,
            Some(&previous),
        );

        assert_eq!(models.len(), 3);
        assert_eq!(models[0].id, "gemini-3-flash");
        assert_eq!(models[1].id, "claude-sonnet-4-6");
        assert!(!models[1].enabled);
        assert_eq!(models[2].id, "gemini-2.5-pro");
        assert!(models[2].enabled);
    }

    #[test]
    fn upstream_model_payload_supports_openai_and_gemini_shapes() {
        let openai = json!({
            "data": [
                { "id": "gpt-new" },
                { "id": "gpt-new" },
                { "id": "bad model" }
            ]
        });
        assert_eq!(model_ids_from_upstream_payload(&openai), ["gpt-new"]);

        let gemini = json!({
            "models": [
                { "name": "models/gemini-new" },
                { "name": "models/gemini-image" }
            ]
        });
        assert_eq!(
            model_ids_from_upstream_payload(&gemini),
            ["gemini-new", "gemini-image"]
        );
    }

    #[test]
    fn antigravity_limits_refresh_existing_models_and_preserve_user_choices() {
        let mut old = model_definition("claude-opus-5-5-medium".into());
        old.alias = "my-opus".into();
        old.enabled = false;
        old.max_input_tokens = Some(8000);
        let mut existing = vec![old];
        let discovered = super::antigravity_model_definitions(&json!({"models": {
            "claude-opus-5-5-medium": {"maxTokens":1000000,"maxOutputTokens":128000},
            "claude-sonnet-4-6": {"maxTokens":250000,"maxOutputTokens":64000},
            "3p-5h": {"maxTokens":9999999}
        }}));
        assert_eq!(discovered.len(), 2);
        super::merge_discovered_model_definitions(&mut existing, discovered);
        assert_eq!(existing[0].max_input_tokens, Some(1000000));
        assert_eq!(existing[0].max_output_tokens, Some(128000));
        assert_eq!(existing[0].alias, "my-opus");
        assert!(!existing[0].enabled);
        assert_eq!(existing[1].max_input_tokens, Some(250000));
        super::merge_discovered_model_definitions(&mut existing,
            super::antigravity_model_definitions(&json!({"models":{"claude-opus-5-5-medium":{},"claude-sonnet-4-6":{}}})));
        assert_eq!(existing[0].max_input_tokens, Some(1000000));
        assert_eq!(existing[1].max_input_tokens, Some(250000));
    }

    #[test]
    fn upstream_limits_reach_existing_models_without_resetting_aliases_or_toggles() {
        let discovered = super::model_definitions_from_upstream_payload("claude", &json!({"data":[
            {"id":"claude-sonnet-5-5", "max_input_tokens":1000000, "max_tokens":128000},
            {"id":"claude-opus-5-5"}
        ]}));
        assert_eq!(discovered[0].max_input_tokens, Some(1000000));
        // An omitted field cannot replace a previously confirmed capacity
        // with a bundled suggestion. New empty slots are filled on save.
        assert_eq!(discovered[1].max_input_tokens, None);
        let mut old = model_definition("claude-sonnet-5-5".into());
        old.alias = "my-sonnet".into(); old.enabled = false; old.max_input_tokens = Some(8000);
        let mut existing = vec![old];
        assert_eq!(super::merge_discovered_model_definitions(&mut existing, discovered), 1);
        assert_eq!(existing[0].max_input_tokens, Some(1000000));
        assert_eq!(existing[0].alias, "my-sonnet");
        assert!(!existing[0].enabled);
        super::merge_discovered_model_definitions(&mut existing, vec![model_definition("claude-sonnet-5-5".into())]);
        assert_eq!(existing[0].max_input_tokens, Some(1000000));
    }

    #[test]
    fn legacy_missing_capacities_get_provider_defaults_but_custom_gateways_are_not_guessed() {
        let mut config = default_config();
        let mut claude = quota_test_account("claude", "fixture:claude");
        claude.models = vec![model_definition("claude-opus-5-5".into())];
        let mut custom = quota_test_account("custom", "fixture:custom");
        custom.models = claude.models.clone();
        config.accounts = vec![claude, custom];
        assert!(super::apply_model_capacity_defaults(&mut config));
        assert_eq!(config.accounts[0].models[0].max_input_tokens, Some(1000000));
        assert_eq!(config.accounts[1].models[0].max_input_tokens, None);
        assert!(!super::apply_model_capacity_defaults(&mut config));
    }

    #[test]
    fn configured_capacity_is_not_hidden_by_a_builtin_suggestion() {
        let mut config = default_config();
        let mut account = quota_test_account("claude", "fixture:catalog");
        account.models = super::model_definitions_from_upstream_payload("claude", &json!({"data":[
            {"id":"claude-sonnet-4-6","max_input_tokens":1000000,"max_tokens":128000}
        ]}));
        config.accounts = vec![account];
        let catalog = catalog_for_config(&config);
        let model = catalog.iter().find(|entry| entry.provider == "claude" && entry.id == "claude-sonnet-4-6").unwrap();
        assert_eq!(model.max_input_tokens, Some(1000000));
        assert_eq!(model.max_output_tokens, Some(128000));
    }

    #[test]
    fn model_merge_keeps_user_state_and_only_appends_unknown_ids() {
        let mut existing = vec![MultiModelDefinition {
            enabled: false,
            ..model_definition("model-a".to_string())
        }];
        let added = merge_discovered_models(
            &mut existing,
            vec!["model-a".to_string(), "model-b".to_string()],
        );

        assert_eq!(added, 1);
        assert_eq!(existing.len(), 2);
        assert!(!existing[0].enabled);
        assert_eq!(existing[1].id, "model-b");
        assert!(existing[1].enabled);
    }

    #[test]
    fn antigravity_catalog_uses_only_enabled_account_models() {
        let mut config = default_config();
        config.accounts.push(MultiModelAccount {
            id: "enabled-antigravity".to_string(),
            name: "enabled".to_string(),
            provider: "antigravity".to_string(),
            auth_mode: "oauth_json".to_string(),
            base_url: String::new(),
            api_key: String::new(),
            cli_path: String::new(),
            cli_app: String::new(),
            cli_profile: String::new(),
            credential_json: None,
            proxy_url: String::new(),
            prefix: String::new(),
            priority: 0,
            headers: Default::default(),
            models: vec![model_definition("gemini-3-flash".to_string())],
            enabled: true,
            source: "test".to_string(),
        });
        config.accounts.push(MultiModelAccount {
            id: "disabled-antigravity".to_string(),
            name: "disabled".to_string(),
            provider: "antigravity".to_string(),
            auth_mode: "oauth_json".to_string(),
            base_url: String::new(),
            api_key: String::new(),
            cli_path: String::new(),
            cli_app: String::new(),
            cli_profile: String::new(),
            credential_json: None,
            proxy_url: String::new(),
            prefix: String::new(),
            priority: 0,
            headers: Default::default(),
            models: vec![model_definition("gemini-2.5-pro".to_string())],
            enabled: false,
            source: "test-disabled".to_string(),
        });

        let antigravity = catalog_for_config(&config)
            .into_iter()
            .filter(|entry| entry.provider == "antigravity")
            .map(|entry| entry.id)
            .collect::<Vec<_>>();
        assert_eq!(antigravity, ["gemini-3-flash"]);
    }

    #[test]
    fn managed_sync_excludes_accounts_blocked_by_auth_or_workspace_state() {
        assert!(is_blocking_managed_account_status(Some(
            "verification_required"
        )));
        assert!(is_blocking_managed_account_status(Some("login_required")));
        assert!(!is_blocking_managed_account_status(Some("normal")));
        assert!(is_blocking_managed_route_error(
            Some("deactivated_workspace"),
            None
        ));
        assert!(is_blocking_managed_route_error(
            None,
            Some("Google returned VALIDATION_REQUIRED")
        ));
        assert!(!is_blocking_managed_route_error(
            None,
            Some("temporary upstream HTTP 503")
        ));
    }

    #[test]
    fn watchdog_restart_backoff_is_bounded() {
        assert_eq!(watchdog_restart_delay(0), Duration::from_secs(30));
        assert_eq!(watchdog_restart_delay(1), Duration::from_secs(60));
        assert_eq!(watchdog_restart_delay(3), Duration::from_secs(240));
        assert_eq!(watchdog_restart_delay(10), Duration::from_secs(300));
    }

    #[test]
    fn normalizes_xai_oauth_for_native_executor() {
        let credential = normalize_oauth_credential(
            "xai",
            json!({
                "type": "xai",
                "access_token": "access",
                "refresh_token": "refresh",
                "token_url": "https://auth.x.ai/oauth2/token"
            }),
        );
        assert_eq!(credential["type"], "xai");
        assert_eq!(credential["auth_kind"], "oauth");
        assert_eq!(
            credential["token_endpoint"],
            "https://auth.x.ai/oauth2/token"
        );
    }

    #[test]
    fn normalizes_gemini_expiry_and_nested_token() {
        let credential = normalize_oauth_credential(
            "gemini",
            json!({
                "type": "gemini-cli",
                "access_token": "access",
                "refresh_token": "refresh",
                "expiry_date": 1_784_609_282_222_i64
            }),
        );
        assert_eq!(credential["type"], "gemini-cli");
        assert_eq!(credential["expiry"], "2026-07-21T04:48:02.222+00:00");
        assert_eq!(credential["token"]["access_token"], "access");
        assert_eq!(credential["token"]["refresh_token"], "refresh");
        assert_eq!(
            credential["token"]["expiry"],
            "2026-07-21T04:48:02.222+00:00"
        );
    }

    #[test]
    fn normalization_removes_codex_accounts_from_the_multi_model_pool() {
        let account = |provider: &str| MultiModelAccount {
            id: provider.to_string(),
            name: provider.to_string(),
            provider: provider.to_string(),
            auth_mode: "oauth_json".to_string(),
            base_url: String::new(),
            api_key: String::new(),
            cli_path: String::new(),
            cli_app: String::new(),
            cli_profile: String::new(),
            credential_json: Some(json!({"access_token": "test"})),
            proxy_url: String::new(),
            prefix: String::new(),
            priority: 0,
            headers: Default::default(),
            models: vec![model_definition("text-model".to_string())],
            enabled: true,
            source: format!("cle:{provider}:account"),
        };
        let mut config = default_config();
        config.accounts = vec![account("xai"), account("codex")];
        config.api_keys[0].account_ids = vec!["xai".into(), "codex".into()];

        normalize_config(&mut config).expect("normalize config");

        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.accounts[0].provider, "xai");
        assert_eq!(config.api_keys[0].account_ids, vec!["xai"]);
    }

    #[test]
    fn provider_chat_tests_choose_one_unique_text_model_per_provider() {
        let model = |id: &str, capabilities: &[&str]| MultiModelDefinition {
            id: id.to_string(),
            alias: String::new(),
            capabilities: capabilities.iter().map(|value| value.to_string()).collect(),
            max_input_tokens: None,
            max_output_tokens: None,
            enabled: true,
        };
        let account = |provider: &str, models: Vec<MultiModelDefinition>| MultiModelAccount {
            id: provider.to_string(),
            name: provider.to_string(),
            provider: provider.to_string(),
            auth_mode: "oauth_json".to_string(),
            base_url: String::new(),
            api_key: String::new(),
            cli_path: String::new(),
            cli_app: String::new(),
            cli_profile: String::new(),
            credential_json: None,
            proxy_url: String::new(),
            prefix: String::new(),
            priority: 0,
            headers: Default::default(),
            models,
            enabled: true,
            source: String::new(),
        };
        let mut config = default_config();
        config.accounts = vec![
            account(
                "claude",
                vec![
                    model("shared-chat", &["text"]),
                    model("claude-haiku-4-5", &["text"]),
                ],
            ),
            account(
                "gemini",
                vec![
                    model("shared-chat", &["text"]),
                    model("gemini-3-flash", &["text"]),
                ],
            ),
        ];

        assert_eq!(
            provider_chat_test_models(&config),
            vec![
                ("claude".to_string(), "claude-haiku-4-5".to_string()),
                ("gemini".to_string(), "gemini-3-flash".to_string()),
            ]
        );
    }
}
