//! Official WorkBuddy 5.13.x client identity, trace headers, and Windows Turing device token.
//!
//! Keeps login, token refresh, model catalog, and chat requests aligned on one
//! version/header contract so domestic sessions are not revoked as non-official clients.

use base64::Engine;
use std::collections::BTreeMap;
#[cfg(windows)]
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::models::workbuddy::WorkbuddyAccount;
use crate::modules::{logger, workbuddy_oauth};

pub const DESKTOP_VERSION_FALLBACK: &str = "5.13.2";
pub const DESKTOP_CLI_VERSION: &str = "2.185.0";
pub const CN_CHAT_ENDPOINT: &str = "https://www.workbuddy.cn";
pub const CN_CHAT_DOMAIN: &str = "www.workbuddy.cn";
pub const INTL_CHAT_ENDPOINT: &str = "https://www.workbuddy.ai";
pub const INTL_CHAT_DOMAIN: &str = "www.workbuddy.ai";
pub const DEVICE_TOKEN_ERROR_UNAVAILABLE: &str = "TURING_UNAVAILABLE";

#[cfg(windows)]
const DEFAULT_TURING_CHANNEL_ID: u64 = 109144;
const DEVICE_TOKEN_CACHE_TTL: Duration = Duration::from_secs(240);
#[cfg(windows)]
const DEVICE_TOKEN_FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const DEVICE_TOKEN_FAILURE_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Default)]
struct DeviceTokenCache {
    token: Option<String>,
    at: Option<Instant>,
    failed_at: Option<Instant>,
    last_error: Option<String>,
}

static DEVICE_TOKEN_CACHE: Mutex<DeviceTokenCache> = Mutex::new(DeviceTokenCache {
    token: None,
    at: None,
    failed_at: None,
    last_error: None,
});

static DEVICE_TOKEN_FETCH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn is_valid_version_tag(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-')
        && value.chars().any(|c| c.is_ascii_digit())
}

#[cfg(windows)]
fn extract_version_from_exe_path(exe: &Path) -> Option<String> {
    let parent = exe.parent()?;
    let grandparent = parent.parent()?;
    if !grandparent
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("versions"))
    {
        return None;
    }
    let candidate = parent.file_name()?.to_str()?.trim();
    is_valid_version_tag(candidate).then(|| candidate.to_string())
}

#[cfg(windows)]
fn parse_version_tuple(tag: &str) -> Vec<u64> {
    tag.split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse::<u64>().ok())
        .collect()
}

#[cfg(windows)]
fn find_latest_versioned_app_exe(install_root: &Path) -> Option<PathBuf> {
    let versions_dir = install_root.join("versions");
    let entries = std::fs::read_dir(versions_dir).ok()?;
    let mut candidates: Vec<(Vec<u64>, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let exe = dir.join("WorkBuddy-app.exe");
        if !exe.is_file() {
            continue;
        }
        let tag = entry.file_name().to_string_lossy().trim().to_string();
        if is_valid_version_tag(&tag) {
            candidates.push((parse_version_tuple(&tag), exe));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));
    candidates.pop().map(|(_, path)| path)
}

#[cfg(windows)]
pub fn windows_workbuddy_app_exe() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(custom) = crate::modules::config::get_user_config()
        .workbuddy_app_path
        .parse::<PathBuf>()
    {
        let trimmed = custom.to_string_lossy().trim().to_string();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            if path.is_file() {
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case("WorkBuddy-app.exe"))
                {
                    return Some(path);
                }
                if let Some(parent) = path.parent() {
                    let sibling = parent.join("WorkBuddy-app.exe");
                    if sibling.is_file() {
                        return Some(sibling);
                    }
                    if let Some(versioned) = find_latest_versioned_app_exe(parent) {
                        return Some(versioned);
                    }
                    roots.push(parent.to_path_buf());
                }
            } else if path.is_dir() {
                roots.push(path);
            }
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        roots.push(local.join("Programs").join("WorkBuddy"));
        roots.push(local.join("WorkBuddy"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        roots.push(PathBuf::from(pf).join("WorkBuddy"));
    }
    if let Some(pf86) = std::env::var_os("ProgramFiles(x86)") {
        roots.push(PathBuf::from(pf86).join("WorkBuddy"));
    }

    for root in &roots {
        if let Some(versioned) = find_latest_versioned_app_exe(root) {
            return Some(versioned);
        }
        let direct = root.join("WorkBuddy-app.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    for root in &roots {
        let launcher = root.join("WorkBuddy.exe");
        if launcher.is_file() {
            return Some(launcher);
        }
    }
    None
}

pub fn desktop_version() -> &'static str {
    static VERSION: OnceLock<String> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            #[cfg(target_os = "macos")]
            if let Ok(output) = std::process::Command::new("/usr/libexec/PlistBuddy")
                .args([
                    "-c",
                    "Print :CFBundleShortVersionString",
                    "/Applications/WorkBuddy.app/Contents/Info.plist",
                ])
                .output()
            {
                let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if output.status.success() && is_valid_version_tag(&version) {
                    return version;
                }
            }
            #[cfg(windows)]
            if let Some(exe) = windows_workbuddy_app_exe() {
                if let Some(version) = extract_version_from_exe_path(&exe) {
                    return version;
                }
            }
            DESKTOP_VERSION_FALLBACK.to_string()
        })
        .as_str()
}

pub fn desktop_user_agent() -> String {
    let version = desktop_version();
    format!("WorkBuddy/{version} WorkBuddy/{version} CLI/{DESKTOP_CLI_VERSION}")
}

pub fn trace_id() -> String {
    format!("{:032x}", uuid::Uuid::new_v4().as_u128())
}

pub fn span_id() -> String {
    let bytes = uuid::Uuid::new_v4();
    let mut out = String::with_capacity(16);
    for b in bytes.as_bytes().iter().take(8) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn trace_headers() -> BTreeMap<String, String> {
    let trace = trace_id();
    let span = span_id();
    BTreeMap::from([
        ("traceparent".into(), format!("00-{trace}-{span}-01")),
        ("b3".into(), format!("{trace}-{span}-1")),
        ("X-B3-TraceId".into(), trace.clone()),
        ("X-B3-SpanId".into(), span),
        ("X-B3-Sampled".into(), "1".into()),
        ("X-Trace-ID".into(), trace),
    ])
}

pub fn userinfo_header(uid: Option<&str>) -> Option<String> {
    let uid = uid.map(str::trim).filter(|v| !v.is_empty())?;
    let raw = serde_json::json!({ "uin": uid }).to_string();
    Some(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()))
}

pub fn apply_device_token_header(
    headers: &mut BTreeMap<String, String>,
    intl: bool,
    device_token: Option<&str>,
) {
    if intl {
        return;
    }
    match device_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => {
            headers.insert("X-Device-Token".into(), token.to_string());
        }
        None => {
            headers.insert(
                "X-Device-Token-Error".into(),
                DEVICE_TOKEN_ERROR_UNAVAILABLE.into(),
            );
        }
    }
}

pub fn login_headers(
    intl: bool,
    authorized: bool,
    domain: Option<&str>,
    device_token: Option<&str>,
) -> BTreeMap<String, String> {
    let api_domain = domain
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(if intl {
            INTL_CHAT_DOMAIN
        } else {
            "www.codebuddy.cn"
        });
    let mut headers = BTreeMap::from([
        ("Accept".into(), "application/json".into()),
        ("User-Agent".into(), desktop_user_agent()),
        ("X-Product".into(), "SaaS".into()),
        ("X-Domain".into(), api_domain.into()),
    ]);
    apply_device_token_header(&mut headers, intl, device_token);
    if !authorized {
        for key in [
            "X-No-Authorization",
            "X-No-User-Id",
            "X-No-Enterprise-Id",
            "X-No-Department-Info",
            "X-No-Tenant-Id",
        ] {
            headers.insert(key.into(), "true".into());
        }
    }
    headers.extend(trace_headers());
    headers
}

pub fn refresh_headers(
    access_token: &str,
    refresh_token: &str,
    uid: Option<&str>,
    enterprise_id: Option<&str>,
    domain: Option<&str>,
    device_token: Option<&str>,
) -> BTreeMap<String, String> {
    let intl = workbuddy_oauth::is_intl_domain(domain);
    let origin = workbuddy_oauth::api_endpoint(domain);
    let api_domain = domain
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .unwrap_or(if intl {
            INTL_CHAT_DOMAIN
        } else {
            "www.codebuddy.cn"
        });
    let mut headers = BTreeMap::from([
        ("Accept".into(), "application/json, text/plain, */*".into()),
        ("User-Agent".into(), desktop_user_agent()),
        ("Origin".into(), origin.into()),
        ("Referer".into(), format!("{origin}/")),
        ("X-Requested-With".into(), "XMLHttpRequest".into()),
        (
            "X-Auth-Refresh-Source".into(),
            if intl { "plugin" } else { "workbuddy" }.into(),
        ),
        ("X-CodeBuddy-Request".into(), "1".into()),
        (
            "Accept-Language".into(),
            if intl { "en-US" } else { "zh-CN" }.into(),
        ),
        ("X-Domain".into(), api_domain.into()),
        ("X-Refresh-Token".into(), refresh_token.into()),
    ]);
    if !access_token.trim().is_empty() {
        headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    }
    if let Some(u) = uid.map(str::trim).filter(|v| !v.is_empty()) {
        headers.insert("X-User-Id".into(), u.into());
    }
    if let Some(eid) = enterprise_id.map(str::trim).filter(|v| !v.is_empty()) {
        headers.insert("X-Enterprise-Id".into(), eid.into());
        headers.insert("X-Tenant-Id".into(), eid.into());
    }
    apply_device_token_header(&mut headers, intl, device_token);
    headers.extend(trace_headers());
    headers
}

pub fn chat_headers(
    account: &WorkbuddyAccount,
    device_token: Option<&str>,
) -> BTreeMap<String, String> {
    let intl = workbuddy_oauth::is_intl_domain(account.domain.as_deref());
    let version = desktop_version();
    let uid = account
        .uid
        .as_deref()
        .map(str::trim)
        .unwrap_or_default();

    if intl {
        let mut headers = BTreeMap::from([
            (
                "Authorization".into(),
                format!("Bearer {}", account.access_token),
            ),
            ("User-Agent".into(), desktop_user_agent()),
            ("Accept".into(), "application/json, text/event-stream".into()),
            ("X-Requested-With".into(), "XMLHttpRequest".into()),
            ("Origin".into(), INTL_CHAT_ENDPOINT.into()),
            ("Referer".into(), format!("{INTL_CHAT_ENDPOINT}/")),
            ("X-CodeBuddy-Request".into(), "1".into()),
            ("Accept-Language".into(), "zh-CN".into()),
            ("X-IDE-Name".into(), "WorkBuddy AI".into()),
            ("X-IDE-Type".into(), "WorkBuddy".into()),
            ("X-IDE-Version".into(), version.into()),
            ("X-Product".into(), "WorkBuddy AI".into()),
            ("X-Agent-Purpose".into(), "conversation".into()),
            ("X-Domain".into(), INTL_CHAT_DOMAIN.into()),
            ("X-User-Id".into(), uid.into()),
        ]);
        if let Some(enterprise) = account.enterprise_id.as_ref().filter(|id| !id.is_empty()) {
            headers.insert("X-Enterprise-Id".into(), enterprise.clone());
            headers.insert("X-Tenant-Id".into(), enterprise.clone());
        }
        headers.extend(trace_headers());
        return headers;
    }

    let mut headers = BTreeMap::from([
        (
            "Authorization".into(),
            format!("Bearer {}", account.access_token),
        ),
        ("Accept".into(), "text/event-stream".into()),
        ("Accept-Encoding".into(), "identity".into()),
        ("User-Agent".into(), desktop_user_agent()),
        ("X-Domain".into(), CN_CHAT_DOMAIN.into()),
        ("X-Product".into(), "SaaS".into()),
        ("X-Private-Data".into(), "true".into()),
        ("X-Agent-Intent".into(), "craft".into()),
        ("X-Agent-Type".into(), "main".into()),
        ("X-Agent-Runtime".into(), "local-agent".into()),
        ("X-Agent-Core".into(), "agent-cli".into()),
        ("X-Agent-Purpose".into(), "conversation".into()),
        ("X-IDE-Type".into(), "WorkBuddy".into()),
        ("X-IDE-Name".into(), "WorkBuddy".into()),
        ("X-IDE-Version".into(), version.into()),
    ]);
    if !uid.is_empty() {
        headers.insert("X-User-Id".into(), uid.into());
    }
    if let Some(userinfo) = userinfo_header(Some(uid)) {
        headers.insert("X-Userinfo".into(), userinfo);
    }
    if let Some(enterprise) = account.enterprise_id.as_ref().filter(|id| !id.is_empty()) {
        headers.insert("X-Enterprise-Id".into(), enterprise.clone());
        headers.insert("X-Tenant-Id".into(), enterprise.clone());
    }
    apply_device_token_header(&mut headers, false, device_token);
    headers.extend(trace_headers());
    headers
}

pub async fn current_device_token() -> Option<String> {
    if std::env::var_os("CLE_WORKBUDDY_DISABLE_DEVICE_TOKEN").is_some()
        || cfg!(test)
    {
        return None;
    }
    if let Some(token) = fresh_cached_device_token() {
        return Some(token);
    }
    let _guard = DEVICE_TOKEN_FETCH_LOCK.lock().await;
    if let Some(token) = fresh_cached_device_token() {
        return Some(token);
    }
    if in_device_token_failure_backoff() {
        return None;
    }
    match fetch_device_token().await {
        Ok(token) => {
            if let Ok(mut cache) = DEVICE_TOKEN_CACHE.lock() {
                cache.token = Some(token.clone());
                cache.at = Some(Instant::now());
                cache.failed_at = None;
                cache.last_error = None;
            }
            Some(token)
        }
        Err(error) => {
            if let Ok(mut cache) = DEVICE_TOKEN_CACHE.lock() {
                cache.failed_at = Some(Instant::now());
                cache.last_error = Some(error.clone());
            }
            logger::log_info(&format!(
                "[WorkBuddy][DeviceToken] 跳过 Turing 设备令牌（降级为 {}）: {}",
                DEVICE_TOKEN_ERROR_UNAVAILABLE, error
            ));
            None
        }
    }
}

fn fresh_cached_device_token() -> Option<String> {
    let cache = DEVICE_TOKEN_CACHE.lock().ok()?;
    match (&cache.token, cache.at) {
        (Some(token), Some(at)) if at.elapsed() < DEVICE_TOKEN_CACHE_TTL => Some(token.clone()),
        _ => None,
    }
}

fn in_device_token_failure_backoff() -> bool {
    let Ok(cache) = DEVICE_TOKEN_CACHE.lock() else {
        return false;
    };
    cache
        .failed_at
        .is_some_and(|at| at.elapsed() < DEVICE_TOKEN_FAILURE_BACKOFF)
}

#[cfg(any(windows, test))]
const TURING_HELPER_SCRIPT: &str = r#"'use strict';
const path = require('node:path');
const [, , moduleDir, channelId, productName, productVersion] = process.argv;

function finish(payload) {
  try { process.stdout.write(JSON.stringify(payload)); } catch {}
  process.exit(0);
}

(async () => {
  try {
    const binding = require(path.join(moduleDir, 'index.cjs'));
    if (!binding.isSupported || !binding.isSupported()) {
      finish({ ok: false, error: binding.getLoadError ? binding.getLoadError() : 'unsupported' });
      return;
    }
    binding.configure(Number(channelId), productName, productVersion);
    const token = await binding.fetchDeviceToken({
      usingCachedMessage: true,
      includesOutdatedMessage: false,
      includesDeviceInfo: true,
      timeoutMs: 10000,
    });
    if (typeof token !== 'string' || token.trim() === '') {
      finish({ ok: false, error: 'empty token' });
      return;
    }
    finish({ ok: true, token: token.trim() });
  } catch (error) {
    finish({ ok: false, error: String((error && (error.message || error)) || error) });
  }
})();
"#;

#[cfg(windows)]
fn turing_sdk_dir(exe: &Path) -> Option<PathBuf> {
    let dir = exe
        .parent()?
        .join("resources")
        .join("app.asar.unpacked")
        .join("native")
        .join("turing-sdk");
    dir.join("index.cjs").is_file().then_some(dir)
}

#[cfg(windows)]
fn ensure_turing_helper_script() -> Result<PathBuf, String> {
    let path = crate::modules::account::get_data_dir()?
        .join("workbuddy_runtime")
        .join("turing_device_token.cjs");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == TURING_HELPER_SCRIPT {
            return Ok(path);
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建设备令牌脚本目录失败: {e}"))?;
    }
    crate::modules::atomic_write::write_private_string_atomic(&path, TURING_HELPER_SCRIPT)?;
    Ok(path)
}

async fn fetch_device_token() -> Result<String, String> {
    #[cfg(not(windows))]
    {
        Err("非 Windows 平台无 Turing SDK".into())
    }

    #[cfg(windows)]
    {
        let exe = windows_workbuddy_app_exe()
            .ok_or_else(|| "未检测到本机 WorkBuddy 客户端".to_string())?;
        let module_dir = turing_sdk_dir(&exe)
            .ok_or_else(|| format!("{} 缺少 native/turing-sdk", exe.display()))?;
        let script = ensure_turing_helper_script()?;
        let channel = std::env::var("CLE_WORKBUDDY_TURING_CHANNEL_ID")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_TURING_CHANNEL_ID);
        let version = desktop_version();

        let mut cmd = tokio::process::Command::new(&exe);
        cmd.arg(&script)
            .arg(&module_dir)
            .arg(channel.to_string())
            .arg("WorkBuddy")
            .arg(version)
            .env("ELECTRON_RUN_AS_NODE", "1")
            .env("ELECTRON_NO_ATTACH_CONSOLE", "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        cmd.creation_flags(0x0800_0000);

        let output = tokio::time::timeout(DEVICE_TOKEN_FETCH_TIMEOUT, cmd.output())
            .await
            .map_err(|_| "Turing SDK 辅助进程超时".to_string())?
            .map_err(|e| format!("拉起 Turing SDK 辅助进程失败: {e}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let line = stdout
            .lines()
            .rev()
            .find(|l| l.trim_start().starts_with('{'))
            .ok_or_else(|| format!("Turing SDK 未输出 JSON (exit={:?})", output.status.code()))?;
        let parsed: serde_json::Value =
            serde_json::from_str(line.trim()).map_err(|e| format!("Turing SDK 输出无效: {e}"))?;
        if parsed.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
            let err = parsed
                .get("error")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            return Err(format!("Turing SDK 错误: {err}"));
        }
        let token = parsed
            .get("token")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| "Turing SDK 返回空令牌".to_string())?;
        Ok(token.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn desktop_ua_matches_official_three_part_format() {
        let ua = desktop_user_agent();
        assert!(ua.starts_with("WorkBuddy/"));
        assert!(ua.contains(" CLI/"));
        assert!(!ua.contains("C.le"));
    }

    #[test]
    fn login_headers_include_official_unauth_and_device_degradation_headers() {
        let headers = login_headers(false, false, None, None);
        assert_eq!(headers.get("X-Product").map(String::as_str), Some("SaaS"));
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some("www.codebuddy.cn")
        );
        assert_eq!(
            headers.get("X-No-Authorization").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            headers.get("X-Device-Token-Error").map(String::as_str),
            Some(DEVICE_TOKEN_ERROR_UNAVAILABLE)
        );
        assert!(headers.contains_key("traceparent"));
        assert!(headers.contains_key("b3"));

        let authed = login_headers(false, true, None, Some("v3:test-token"));
        assert!(!authed.contains_key("X-No-Authorization"));
        assert_eq!(
            authed.get("X-Device-Token").map(String::as_str),
            Some("v3:test-token")
        );
        assert!(!authed.contains_key("X-Device-Token-Error"));
    }

    #[test]
    fn refresh_headers_distinguish_domestic_and_intl_sources() {
        let cn = refresh_headers(
            "at",
            "rt",
            Some("u1"),
            Some("e1"),
            Some("www.codebuddy.cn"),
            Some("v3:dev"),
        );
        assert_eq!(
            cn.get("X-Auth-Refresh-Source").map(String::as_str),
            Some("workbuddy")
        );
        assert_eq!(
            cn.get("X-Device-Token").map(String::as_str),
            Some("v3:dev")
        );
        assert_eq!(
            cn.get("Origin").map(String::as_str),
            Some("https://www.codebuddy.cn")
        );
        assert_eq!(cn.get("X-User-Id").map(String::as_str), Some("u1"));
        assert_eq!(cn.get("X-Enterprise-Id").map(String::as_str), Some("e1"));
        assert_eq!(cn.get("X-Tenant-Id").map(String::as_str), Some("e1"));
        assert!(cn.contains_key("traceparent"));

        let intl = refresh_headers(
            "at",
            "rt",
            Some("u2"),
            None,
            Some("www.workbuddy.ai"),
            None,
        );
        assert_eq!(
            intl.get("X-Auth-Refresh-Source").map(String::as_str),
            Some("plugin")
        );
        assert_eq!(
            intl.get("Origin").map(String::as_str),
            Some("https://www.workbuddy.ai")
        );
        assert!(!intl.contains_key("X-Device-Token"));
        assert!(!intl.contains_key("X-Device-Token-Error"));
    }

    #[test]
    fn domestic_chat_headers_use_workbuddy_cn_domain_and_official_identity() {
        let account: WorkbuddyAccount = serde_json::from_value(json!({
            "id": "wb-1",
            "email": "u@example.invalid",
            "uid": "uid-123",
            "access_token": "tok-1",
            "domain": "www.codebuddy.cn",
            "created_at": 1,
            "last_used": 2
        }))
        .unwrap();
        let headers = chat_headers(&account, None);
        assert_eq!(
            headers.get("X-Domain").map(String::as_str),
            Some(CN_CHAT_DOMAIN)
        );
        assert_eq!(headers.get("X-Product").map(String::as_str), Some("SaaS"));
        assert_eq!(
            headers.get("X-Private-Data").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            headers.get("X-Device-Token-Error").map(String::as_str),
            Some(DEVICE_TOKEN_ERROR_UNAVAILABLE)
        );
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("text/event-stream")
        );
        assert_eq!(
            headers.get("Accept-Encoding").map(String::as_str),
            Some("identity")
        );
        assert!(headers.contains_key("X-Userinfo"));
        assert!(headers.contains_key("traceparent"));
    }

    #[test]
    fn turing_helper_script_loads_index_cjs() {
        assert!(TURING_HELPER_SCRIPT.contains("index.cjs"));
        assert!(TURING_HELPER_SCRIPT.contains("fetchDeviceToken"));
        assert!(TURING_HELPER_SCRIPT.contains("configure"));
    }
}
