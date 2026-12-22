//! Credential ownership and renewal. Quota I/O never runs in the rotation worker.
use super::*;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, thiserror::Error)]
pub(crate) enum AccessError {
    #[error("WorkBuddy 登录已失效，请在账号页重新授权")]
    Login,
    #[error("请在 WorkBuddy 桌面端更新登录，或在控制台独立授权")]
    External,
    #[error("{0}")]
    Temporary(String),
}

impl From<String> for AccessError {
    fn from(message: String) -> Self {
        Self::Temporary(message)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Trigger<'a> {
    Demand,
    Keeper,
    Rejected(&'a str),
}

lazy_static::lazy_static! {
    static ref ROTATIONS: SingleFlight<Result<WorkbuddyAccount, AccessError>> = SingleFlight::default();
    static ref ROTATING: Mutex<HashSet<String>> = Mutex::new(HashSet::new());
    static ref BACKOFF: Mutex<HashMap<String, Instant>> = Mutex::new(HashMap::new());
}

pub(crate) fn generation(account: &WorkbuddyAccount) -> Result<String, String> {
    Ok(format!(
        "{:?}-{}",
        account.credential_owner,
        workbuddy_store::fingerprint(&account_value(account)?)
    ))
}

fn revoked(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    workbuddy_store::refresh_rejected(message)
        || lower.contains("refresh token revoked")
        || lower.contains("session has been revoked")
        || lower.contains("12153:")
}

pub(crate) fn paused(account: &WorkbuddyAccount) -> bool {
    account
        .token_refresh_last_error
        .as_deref()
        .is_some_and(revoked)
        || (account.status.as_deref() == Some(LOGIN_REQUIRED_STATUS)
            && account.quota_query_last_error.is_none())
}

fn expiry(account: &WorkbuddyAccount) -> Option<i64> {
    workbuddy_oauth::token_expires_at(
        &serde_json::json!({"expiresAt":account.expires_at}),
        &account.access_token,
        now_ts(),
    )
}

fn can_rotate(account: &WorkbuddyAccount) -> bool {
    account.credential_owner == CredentialOwner::Console
        && account
            .refresh_token
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
}

/// The UI immediately reads the index again. Confirm the same login through
/// that path before acknowledging it, even if the optional quota call failed.
pub(crate) fn confirm_console_login(
    expected: &WorkbuddyAccount,
) -> Result<WorkbuddyAccount, String> {
    let current = list_accounts_checked()?
        .into_iter()
        .find(|item| item.id == expected.id)
        .ok_or("登录记录未出现在账号列表中，请检查本机存储")?;
    if !same_credentials(expected, &current)?
        || current.credential_owner != CredentialOwner::Console
    {
        return Err("登录记录已被其他操作更新，请查看最新账号状态".into());
    }
    if paused(&current)
        || current.access_token.trim().is_empty()
        || expiry(&current).is_some_and(|t| t <= now_ts())
    {
        return Err("登录凭证未通过本机有效性检查，未确认登录成功".into());
    }
    Ok(current)
}

fn shares_refresh_family_with_external_client(account: &WorkbuddyAccount) -> bool {
    let Some(refresh) = account
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    else {
        return false;
    };
    if let Ok(Some(local)) = import_payload_from_local() {
        if local
            .refresh_token
            .as_deref()
            .map(str::trim)
            .is_some_and(|rt| rt == refresh)
        {
            return true;
        }
    }
    if !workbuddy_oauth::is_intl_domain(account.domain.as_deref()) {
        if let Ok(cn_accounts) = crate::modules::codebuddy_cn_account::list_accounts_checked() {
            if cn_accounts.iter().any(|cn| {
                cn.refresh_token
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|rt| rt == refresh)
            }) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn renewal_due(account: &WorkbuddyAccount, now: i64) -> bool {
    can_rotate(account)
        && !paused(account)
        && !shares_refresh_family_with_external_client(account)
        && expiry(account).is_some_and(|at| at <= now + 120)
        && account.token_refreshed_at.is_none_or(|at| at <= now - 120)
}

fn should_rotate(
    account: &WorkbuddyAccount,
    trigger: Trigger<'_>,
    now: i64,
) -> Result<bool, AccessError> {
    if paused(account) || account.access_token.trim().is_empty() {
        return Err(AccessError::Login);
    }
    let expired = expiry(account).is_some_and(|at| at <= now);
    let rejected = match trigger {
        Trigger::Rejected(previous) => previous == generation(account)?,
        _ => false,
    };
    if !can_rotate(account) {
        return if expired || rejected {
            Err(AccessError::External)
        } else {
            Ok(false)
        };
    }
    if rejected && account.token_refreshed_at.is_some_and(|at| at > now - 60) {
        return Err(AccessError::Temporary(
            "新凭证暂未被接受，请稍后重试".into(),
        ));
    }
    Ok(expired || rejected || (matches!(trigger, Trigger::Keeper) && renewal_due(account, now)))
}

// Synchronous hand-off and rotation registration both hold the account index lock.
struct Rotation(String);
impl Drop for Rotation {
    fn drop(&mut self) {
        if let Ok(mut active) = ROTATING.lock() {
            active.remove(&self.0);
        }
    }
}

pub(super) fn hand_off(account: &WorkbuddyAccount) -> Result<(), String> {
    let mut latest = load_account_checked(&account.id)?;
    if paused(&latest)
        || !same_credentials(account, &latest)?
        || ROTATING
            .lock()
            .map_err(|_| "WorkBuddy 续期锁不可用")?
            .contains(&account.id)
    {
        return Err("WorkBuddy 登录已变化或正在续期，请稍后重新选择账号".into());
    }
    if latest.credential_owner != CredentialOwner::Desktop {
        latest.credential_owner = CredentialOwner::Desktop;
        save_account_file(&latest)?;
    }
    Ok(())
}

pub(super) fn matches_desktop(
    account: &WorkbuddyAccount,
    payload: &WorkbuddyOAuthCompletePayload,
) -> bool {
    account.credential_owner == CredentialOwner::Desktop
        && account.uid.as_deref().is_some_and(|v| !v.trim().is_empty())
        && account.uid == payload.uid
        && same_desktop_scope(account, payload)
        && !payload.access_token.trim().is_empty()
        && (payload.access_token != account.access_token
            || (payload.refresh_token.is_some() && payload.refresh_token != account.refresh_token))
        && payload.expires_at.is_none_or(|at| at > now_ts())
}

pub(super) fn follow_desktop(account: WorkbuddyAccount) -> Result<WorkbuddyAccount, String> {
    if account.credential_owner != CredentialOwner::Desktop {
        return Ok(account);
    }
    let Some(payload) = import_payload_from_local()
        .ok()
        .flatten()
        .filter(|p| matches_desktop(&account, p))
    else {
        return Ok(account);
    };
    let _guard = WORKBUDDY_ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|_| "获取 WorkBuddy 账号锁失败")?;
    let mut current = load_account_checked(&account.id)?;
    if same_credentials(&account, &current)? {
        accept_session(&mut current, payload, CredentialOwner::Desktop);
        save_account_file(&current)?;
    }
    Ok(current)
}

pub(crate) async fn access(
    id: &str,
    trigger: Trigger<'_>,
) -> Result<WorkbuddyAccount, AccessError> {
    access_with(id, trigger, |account| async move {
        workbuddy_oauth::refresh_credentials_for_account(&account).await
    })
    .await
}

async fn access_with<F, Fut>(
    id: &str,
    trigger: Trigger<'_>,
    refresh: F,
) -> Result<WorkbuddyAccount, AccessError>
where
    F: FnOnce(WorkbuddyAccount) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<WorkbuddyAccount, String>> + Send + 'static,
{
    let account = follow_desktop(load_account_checked(id)?)?;
    if !should_rotate(&account, trigger, now_ts())? {
        return Ok(account);
    }
    let key = generation(&account)?;
    ROTATIONS
        .run(key.clone(), move || rotate(account, key, refresh))
        .await?
}

fn mark_error(account: &mut WorkbuddyAccount, message: String) -> AccessError {
    if revoked(&message) {
        account.token_refresh_last_error = Some("invalid_grant: WorkBuddy 授权已失效".into());
        account.status = Some(LOGIN_REQUIRED_STATUS.into());
        account.status_reason = Some(AccessError::Login.to_string());
        AccessError::Login
    } else {
        account.token_refresh_last_error = Some("WorkBuddy 暂时无法续期，请稍后重试".into());
        AccessError::Temporary("WorkBuddy 暂时无法续期，请稍后重试".into())
    }
}

// A rejected request can finish after the user has signed in again. Only
// reuse the replacement when it is the same identity, scope and region.
fn replacement(
    original: &WorkbuddyAccount,
    current: WorkbuddyAccount,
) -> Result<WorkbuddyAccount, AccessError> {
    if current.id == original.id
        && current.uid == original.uid
        && current.enterprise_id == original.enterprise_id
        && workbuddy_oauth::is_intl_domain(current.domain.as_deref())
            == workbuddy_oauth::is_intl_domain(original.domain.as_deref())
        && !paused(&current)
        && !current.access_token.trim().is_empty()
        && current.access_token != original.access_token
        && expiry(&current).is_none_or(|at| at > now_ts())
    {
        return Ok(current);
    }
    Err(AccessError::Temporary(
        "WorkBuddy 登录已更新，请重试".into(),
    ))
}

async fn rotate<F, Fut>(
    original: WorkbuddyAccount,
    key: String,
    refresh: F,
) -> Result<WorkbuddyAccount, AccessError>
where
    F: FnOnce(WorkbuddyAccount) -> Fut,
    Fut: std::future::Future<Output = Result<WorkbuddyAccount, String>>,
{
    let id = &original.id;
    let _rotation = {
        let _guard = WORKBUDDY_ACCOUNT_INDEX_LOCK
            .lock()
            .map_err(|_| "获取 WorkBuddy 账号锁失败".to_string())?;
        let current = load_account_checked(id)?;
        if !same_credentials(&original, &current)? || paused(&current) {
            return replacement(&original, current);
        }
        let mut retry = BACKOFF.lock().map_err(|_| "续期状态不可用".to_string())?;
        retry.retain(|_, at| at.elapsed() < Duration::from_secs(60));
        if retry.contains_key(&key) {
            return Err(AccessError::Temporary(
                "WorkBuddy 续期冷却中，请稍后重试".into(),
            ));
        }
        workbuddy_store::prepare_refresh(
            &resolve_account_file_path(id)?,
            &account_value(&current)?,
        )?;
        if !ROTATING
            .lock()
            .map_err(|_| "续期锁不可用".to_string())?
            .insert(id.clone())
        {
            return Err(AccessError::Temporary(
                "上次登录仍在续期，请稍后重试".into(),
            ));
        }
        Rotation(id.clone())
    };
    let result = refresh(original.clone()).await;
    let _guard = WORKBUDDY_ACCOUNT_INDEX_LOCK
        .lock()
        .map_err(|_| "获取 WorkBuddy 账号锁失败".to_string())?;
    let mut current = load_account_checked(id)?;
    if !same_credentials(&original, &current)? {
        return replacement(&original, current);
    }
    match result {
        Ok(rotated) => {
            current.access_token = rotated.access_token;
            current.refresh_token = rotated.refresh_token;
            current.expires_at = rotated.expires_at;
            current.refresh_expires_at = rotated.refresh_expires_at;
            current.domain = rotated.domain;
            current.token_type = rotated.token_type;
            current.auth_raw = rotated.auth_raw;
            current.token_refreshed_at = rotated.token_refreshed_at;
            current.token_refresh_last_error = None;
            current.status = rotated.status;
            current.status_reason = None;
            save_account_file(&current)?;
            Ok(current)
        }
        Err(message) => {
            let error = mark_error(&mut current, message);
            if let Ok(mut retry) = BACKOFF.lock() {
                retry.insert(key, Instant::now());
            }
            workbuddy_store::save_runtime(
                &resolve_account_file_path(id)?,
                &account_value(&current)?,
                false,
            )?;
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> WorkbuddyAccount {
        serde_json::from_value(json!({
            "id":"fixture-wb", "email":"wb@example.invalid", "uid":"fixture",
            "access_token":"access-1", "refresh_token":"refresh-1",
            "expires_at": 1000, "created_at":1, "last_used":2
        }))
        .unwrap()
    }

    #[test]
    fn valid_tokens_and_unknown_expiry_are_lazy() {
        let mut account = fixture();
        account.credential_owner = CredentialOwner::Console;
        for at in [None, Some(1000)] {
            account.expires_at = at;
            assert!(!should_rotate(&account, Trigger::Demand, 999).unwrap());
            assert!(!should_rotate(&account, Trigger::Keeper, 100).unwrap());
        }
        assert!(should_rotate(&account, Trigger::Keeper, 880).unwrap());
        assert!(should_rotate(&account, Trigger::Demand, 1000).unwrap());
        account.token_refreshed_at = Some(995);
        assert!(matches!(
            should_rotate(
                &account,
                Trigger::Rejected(&generation(&account).unwrap()),
                999
            ),
            Err(AccessError::Temporary(_))
        ));
        account.token_refreshed_at = Some(881);
        assert!(!should_rotate(&account, Trigger::Keeper, 900).unwrap());
    }

    #[test]
    fn never_rotate_desktop_or_legacy_credentials() {
        let mut account = fixture();
        assert_eq!(account.credential_owner, CredentialOwner::Imported);
        for owner in [CredentialOwner::Desktop, CredentialOwner::Imported] {
            account.credential_owner = owner;
            assert!(!renewal_due(&account, 999));
            assert!(!should_rotate(&account, Trigger::Demand, 999).unwrap());
            assert!(matches!(
                should_rotate(&account, Trigger::Demand, 1001),
                Err(AccessError::External)
            ));
            assert!(matches!(
                should_rotate(
                    &account,
                    Trigger::Rejected(&generation(&account).unwrap()),
                    1
                ),
                Err(AccessError::External)
            ));
        }
    }

    #[test]
    fn desktop_update_requires_same_user_scope_and_region() {
        let mut account = fixture();
        let mut payload =
            payload_from_import_value(json!({"uid":"fixture","access_token":"desktop-next"}))
                .unwrap();
        assert!(!matches_desktop(&account, &payload));
        account.credential_owner = CredentialOwner::Desktop;
        assert!(matches_desktop(&account, &payload));
        payload.uid = Some("other".into());
        assert!(!matches_desktop(&account, &payload));
        payload.uid = account.uid.clone();
        payload.enterprise_id = Some("other".into());
        assert!(!matches_desktop(&account, &payload));
        payload.enterprise_id = None;
        payload.domain = Some("www.workbuddy.ai".into());
        assert!(!matches_desktop(&account, &payload));
    }

    #[test]
    fn only_explicit_revocation_stops_the_account() {
        for error in ["http=401", "http=403", "http=503", "timeout"] {
            let mut account = fixture();
            assert!(matches!(
                mark_error(&mut account, error.into()),
                AccessError::Temporary(_)
            ));
            assert!(!paused(&account));
        }
        for error in ["invalid_grant", "code=12153", "refresh token revoked"] {
            let mut account = fixture();
            assert!(matches!(
                mark_error(&mut account, error.into()),
                AccessError::Login
            ));
            assert!(paused(&account));
            let next =
                payload_from_import_value(json!({"uid":"fixture","access_token":"new"})).unwrap();
            accept_session(&mut account, next, CredentialOwner::Console);
            assert!(!paused(&account));
            assert!(account.refresh_token.is_none());
            assert!(account.expires_at.is_none());
        }
    }

    #[test]
    fn delayed_rejection_never_selects_a_different_identity_or_scope() {
        let old = fixture();
        let mut next = old.clone();
        next.access_token = "new".into();
        next.expires_at = Some(now_ts() + 4000);
        for field in ["uid", "enterprise_id", "domain", "expires_at", "status"] {
            let mut changed = next.clone();
            match field {
                "uid" => changed.uid = Some("another".into()),
                "enterprise_id" => changed.enterprise_id = Some("another".into()),
                "domain" => changed.domain = Some("www.workbuddy.ai".into()),
                "expires_at" => changed.expires_at = Some(1),
                _ => changed.status = Some("login_required".into()),
            }
            assert!(replacement(&old, changed).is_err());
        }
    }

    #[tokio::test]
    async fn reauthorize_revoked_account_then_restart() {
        let phase = "CLE_WB_RELOGIN_TEST_PHASE";
        let Some(step) = std::env::var_os(phase) else {
            let dir = std::env::temp_dir().join(format!("cle-wb-relogin-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            for step in ["reauthorize", "restart"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("workbuddy_account::session::tests::reauthorize_revoked_account_then_restart")
                    .env("CLE_CONSOLE_DATA_DIR", &dir)
                    .env(phase, step)
                    .output().unwrap();
                assert!(
                    output.status.success(),
                    "{step}: {}",
                    String::from_utf8_lossy(&output.stdout)
                );
            }
            fs::remove_dir_all(dir).unwrap();
            return;
        };
        let dir = get_data_dir().unwrap();
        assert!(dir.starts_with(std::env::temp_dir()));
        assert!(dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("cle-wb-relogin-"));
        if step == "reauthorize" {
            for (i, domain) in ["www.codebuddy.cn", "www.workbuddy.ai"].iter().enumerate() {
                let payload = |token: &str| {
                    payload_from_import_value(json!({
                    "uid":"fixture", "email":"fixture@example.invalid",
                    "access_token":format!("{token}-{i}"), "refresh_token":format!("renew-{token}-{i}"),
                    "domain":domain, "expires_at":now_ts()+3600, "status":"normal"
                })).unwrap()
                };
                let mut old = upsert_account(payload("old")).unwrap();
                mark_error(&mut old, "12153:refresh token revoked".into());
                old.quota_query_last_error = Some("http=401".into());
                save_account_file(&old).unwrap();
                assert!(paused(&load_account_checked(&old.id).unwrap()));
                let new = upsert_with_owner(payload("new"), CredentialOwner::Console).unwrap();
                assert_eq!(old.id, new.id);
                assert!(confirm_console_login(&old).is_err());
                confirm_console_login(&new).unwrap();
                assert!(workbuddy_store::save_runtime(
                    &resolve_account_file_path(&old.id).unwrap(),
                    &account_value(&old).unwrap(),
                    false
                )
                .is_err());
            }
        }
        let accounts = list_accounts_checked().unwrap();
        assert_eq!(accounts.len(), 2);
        for a in accounts {
            let i = workbuddy_oauth::is_intl_domain(a.domain.as_deref()) as usize;
            assert_eq!(a.access_token, format!("new-{i}"));
            assert_eq!(a.refresh_token, Some(format!("renew-new-{i}")));
            confirm_console_login(&a).unwrap();
            assert!(can_rotate(&a) && !paused(&a));
            assert!(a.quota_query_last_error.is_none() && a.token_refresh_last_error.is_none());
            let checked = access_with(&a.id, Trigger::Demand, |_| async {
                panic!("do not rotate a fresh login")
            })
            .await
            .unwrap();
            assert!(same_credentials(&a, &checked).unwrap());
        }
    }

    #[tokio::test]
    async fn isolated_concurrent_rotation_and_relogin() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        // Run in a child process so no other test can observe our temporary data root.
        let flag = "CLE_WORKBUDDY_TEST_ROOT";
        if std::env::var_os(flag).is_none() {
            let dir = std::env::temp_dir().join(format!("wb-session-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            let outcome = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("workbuddy_account::session::tests::isolated_concurrent_rotation_and_relogin")
                .env("CLE_CONSOLE_DATA_DIR", &dir)
                .env(flag, &dir)
                .output()
                .unwrap();
            fs::remove_dir_all(&dir).unwrap();
            assert!(
                outcome.status.success(),
                "{}",
                String::from_utf8_lossy(&outcome.stdout)
            );
            return;
        }
        assert_eq!(
            get_data_dir().unwrap(),
            PathBuf::from(std::env::var_os(flag).unwrap())
        );
        let mut account = fixture();
        account.credential_owner = CredentialOwner::Console;
        let old = generation(&account).unwrap();
        save_account_file(&account).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let requests = (0..16).map(|_| {
            let calls = calls.clone();
            access_with(
                &account.id,
                Trigger::Demand,
                move |mut current| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    current.access_token = "access-2".into();
                    current.refresh_token = Some("refresh-2".into());
                    current.expires_at = Some(now_ts() + 3600);
                    Ok(current)
                },
            )
        });
        for result in futures::future::join_all(requests).await {
            assert_eq!(result.unwrap().access_token, "access-2");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let fresh = access_with(&account.id, Trigger::Rejected(&old), |_| async {
            panic!("a late 401 must not rotate the fresh pair")
        })
        .await
        .unwrap();
        assert_eq!(fresh.refresh_token.as_deref(), Some("refresh-2"));
        let previous = generation(&fresh).unwrap();
        let result = access_with(
            &account.id,
            Trigger::Rejected(&previous),
            |mut current| async move {
                current.access_token = "relogin".into();
                current.refresh_token = Some("refresh-3".into());
                save_account_file(&current).unwrap();
                Err("invalid_grant".into())
            },
        )
        .await;
        assert_eq!(result.unwrap().access_token, "relogin");
        let latest = load_account_checked(&account.id).unwrap();
        assert!(!paused(&latest));
        assert_eq!(latest.access_token, "relogin");
        let result = access_with(
            &account.id,
            Trigger::Rejected(&generation(&latest).unwrap()),
            |_| async { Err("invalid_grant".into()) },
        )
        .await;
        assert!(matches!(result, Err(AccessError::Login)));
        assert!(paused(&load_account_checked(&account.id).unwrap()));
        assert!(matches!(
            access_with(&account.id, Trigger::Demand, |_| async {
                panic!("a revoked grant may not be retried")
            })
            .await,
            Err(AccessError::Login)
        ));
    }
}

/// Interactive smoke test. The caller provides a fresh private temporary
/// directory; no account file, token or login URL is printed.
#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
#[ignore = "interactive authorization in a fresh CLE_CONSOLE_DATA_DIR"]
async fn live_workbuddy_login_reuse() {
    use std::os::unix::fs::PermissionsExt;
    let root =
        PathBuf::from(std::env::var_os("CLE_CONSOLE_DATA_DIR").expect("isolated root required"));
    assert!(root.parent() == Some(std::env::temp_dir().as_path()));
    assert!(root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("cle-wb-live-"));
    let meta = fs::symlink_metadata(&root).unwrap();
    assert!(meta.is_dir() && meta.permissions().mode() & 0o077 == 0);
    assert!(fs::read_dir(&root).unwrap().next().is_none());
    let intl = match std::env::var("CLE_WB_LIVE_REGION").as_deref() {
        Ok("cn") => false,
        Ok("intl") => true,
        _ => panic!("set CLE_WB_LIVE_REGION to cn or intl"),
    };
    let start = if intl {
        workbuddy_oauth::start_login_intl().await
    } else {
        workbuddy_oauth::start_login().await
    };
    let start = start.expect("could not start official login");
    let url = url::Url::parse(&start.verification_uri).expect("invalid authorization URL");
    assert_eq!(url.scheme(), "https");
    assert!(url.username().is_empty() && url.password().is_none() && url.port().is_none());
    match (intl, url.host_str()) {
        (
            false,
            Some("www.codebuddy.cn" | "www.workbuddy.cn" | "codebuddy.cn" | "workbuddy.cn"),
        )
        | (true, Some("www.workbuddy.ai" | "workbuddy.ai")) => {}
        _ => panic!("unexpected authorization site"),
    }
    assert!(std::process::Command::new("/usr/bin/open")
        .arg(url.as_str())
        .status()
        .unwrap()
        .success());
    println!("WB_AUTH_PAGE_OPEN");
    let payload = workbuddy_oauth::complete_login(&start.login_id)
        .await
        .unwrap_or_else(|_| panic!("authorization not completed"));
    workbuddy_oauth::clear_pending_oauth_login(&start.login_id).unwrap();
    assert_eq!(
        workbuddy_oauth::is_intl_domain(payload.domain.as_deref()),
        intl
    );
    let first = upsert_with_owner(payload, CredentialOwner::Console).unwrap();
    println!("WB_AUTH_SAVED");
    assert!(can_rotate(&first), "missing renewal credential");
    for round in 1..=3 {
        if round > 1 {
            tokio::time::sleep(Duration::from_secs(15)).await;
        }
        let (snapshot, diagnostics) = refresh_account_detailed(&first.id)
            .await
            .unwrap_or_else(|_| panic!("quota access failed"));
        assert!(diagnostics.quota_refreshed, "quota was not accepted");
        assert!(same_credentials(&snapshot, &first).unwrap() && !paused(&snapshot));
        let reread = load_account_checked(&first.id).unwrap();
        assert!(same_credentials(&reread, &first).unwrap() && !paused(&reread));
        println!("WB_QUOTA_READ_{round}_OK");
    }
}
