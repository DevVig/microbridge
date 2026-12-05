//! Supported T3 Code pairing + HTTP orchestration adapter.
//!
//! T3's HTTP snapshot and dispatch endpoints share the same typed contracts as
//! its WebSocket client and avoid depending on private desktop state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mb_protocol::{
    Action, AdapterCapabilities, AdapterConnectionState, AgentState, ServerMessage, SessionStatus,
};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, warn};
use url::Url;

use crate::state::DaemonState;

pub const T3_OWNER: u64 = u64::MAX - 1;
#[cfg(target_os = "macos")]
const KEYCHAIN_SERVICE: &str = "ai.microbridge.t3code";
#[cfg(target_os = "macos")]
const KEYCHAIN_ACCOUNT: &str = "paired-environment";
/// Base server versions whose paired HTTP orchestration contract Microbridge
/// has verified. Nightly builds of these bases (`0.0.29-nightly.…`) are also
/// accepted — T3 ships nightlies with the same shell/dispatch surface.
const SUPPORTED_SERVER_VERSIONS: &[&str] = &["0.0.28", "0.0.29"];
const PINNED_CONTRACT_COMMIT: &str = "5d34f9ff235115d43a6cb4b4561d10badf218b87";
/// The shell contract verified against upstream tag v0.1.14-nightly.20261204.5734.
const V2_SERVER_VERSION: &str = "0.1.14-nightly.20261204.5734";
const V2_PROTOCOL_HEADER: &str = "x-t3-orchestration-protocol";
const V2_POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contract {
    Legacy,
    V2Shell,
}

impl Contract {
    fn capabilities(self) -> AdapterCapabilities {
        match self {
            Self::Legacy => capabilities(),
            Self::V2Shell => AdapterCapabilities::lifecycle_only(),
        }
    }
}
/// How long to wait before re-reading the Keychain while unpaired. Short enough
/// that pairing feels immediate, long enough not to poll a secure store on the
/// adapter's normal tick.
const UNPAIRED_RECHECK: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct T3Credential {
    pub http_base_url: String,
    pub bearer_token: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EnvironmentDescriptor {
    server_version: String,
    environment_id: String,
    orchestration_protocol_version: Option<u32>,
    /// Feature flags the environment advertises for its own build. Absent on
    /// older servers, hence `default`.
    #[serde(default)]
    capabilities: EnvironmentCapabilities,
}

impl EnvironmentDescriptor {
    fn contract(&self) -> Option<Contract> {
        if self.server_version == V2_SERVER_VERSION
            && self.orchestration_protocol_version == Some(2)
        {
            Some(Contract::V2Shell)
        } else if legacy_version_is_supported(&self.server_version) {
            Some(Contract::Legacy)
        } else {
            None
        }
    }
}

/// What the paired environment says it supports.
///
/// Read so Microbridge advertises what *this* environment can do rather than
/// what the pinned contract version could do in general — a nightly can gain or
/// lose a surface without the base version moving.
///
/// Unknown keys are ignored, so new flags are additive.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct EnvironmentCapabilities {
    /// `thread.settle` / `thread.unsettle` are accepted.
    thread_settlement: bool,
    /// `thread.snooze` / `thread.unsnooze` are accepted.
    thread_snooze: bool,
    /// The environment exposes a cheap liveness probe.
    connection_probe: bool,
    /// Threads carry repository identity.
    repository_identity: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShellSnapshot {
    threads: Vec<ThreadShell>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadShell {
    id: String,
    title: String,
    #[serde(rename = "modelSelection")]
    _model_selection: Value,
    latest_turn: Option<LatestTurn>,
    session: Option<T3Session>,
    has_pending_approvals: bool,
    updated_at: String,
    #[serde(skip)]
    observed_state: Option<AgentState>,
}

#[derive(Debug, Deserialize)]
struct V2ShellSnapshot {
    threads: Vec<V2ThreadShell>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct V2ThreadShell {
    id: String,
    title: String,
    status: String,
    activity_run_status: Option<String>,
    pending_runtime_request: Option<V2RuntimeRequest>,
    updated_at: String,
}

#[derive(Debug, Deserialize)]
struct V2RuntimeRequest {
    kind: String,
}

impl From<V2ThreadShell> for ThreadShell {
    fn from(thread: V2ThreadShell) -> Self {
        let has_pending_approvals =
            thread
                .pending_runtime_request
                .as_ref()
                .is_some_and(|request| {
                    matches!(
                        request.kind.as_str(),
                        "command" | "file-read" | "file-change" | "permission"
                    )
                });
        let observed_state = match thread
            .activity_run_status
            .as_deref()
            .unwrap_or(&thread.status)
        {
            "preparing" | "queued" | "starting" => AgentState::Thinking,
            "running" => AgentState::Working,
            "completed" => AgentState::Done,
            "failed" => AgentState::Error,
            _ => AgentState::Idle,
        };
        Self {
            id: thread.id,
            title: thread.title,
            _model_selection: Value::Null,
            latest_turn: None,
            session: None,
            has_pending_approvals,
            updated_at: thread.updated_at,
            observed_state: Some(observed_state),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LatestTurn {
    turn_id: String,
    state: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct T3Session {
    status: String,
}

#[derive(Debug, Clone)]
struct RuntimeThread {
    shell: ThreadShell,
}

pub fn capabilities() -> AdapterCapabilities {
    AdapterCapabilities {
        lifecycle_observation: true,
        approval_acceptance: true,
        approval_rejection: true,
        interrupt: true,
        new_session: false,
        // T3 publishes a stable, semantic deep link for a specific environment
        // and thread. This deliberately avoids synthesizing UI keybindings.
        focus_open: true,
        // Enabled dynamically only when provider option descriptors become
        // available over the paired HTTP contract.
        reasoning_effort: false,
        ..AdapterCapabilities::default()
    }
}

pub async fn pair(pairing_url: &str) -> Result<T3Credential, String> {
    if !cfg!(target_os = "macos") {
        return Err("T3 credential storage currently requires macOS Keychain.".into());
    }
    let (base_url, one_time_token) = parse_pairing_url(pairing_url)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let descriptor = fetch_descriptor(&client, &base_url).await?;
    let scope = match descriptor.contract() {
        Some(Contract::Legacy) => "orchestration:read orchestration:operate review:write",
        Some(Contract::V2Shell) => "orchestration:read",
        None => {
            return Err(format!(
                "T3 Code server {} is incompatible with this version of Microbridge.",
                descriptor.server_version
            ))
        }
    };
    let token_url = base_url
        .join("oauth/token")
        .map_err(|error| format!("invalid T3 token endpoint: {error}"))?;
    let response = client
        .post(token_url)
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:token-exchange",
            ),
            ("subject_token", one_time_token.as_str()),
            (
                "subject_token_type",
                "urn:t3:params:oauth:token-type:environment-bootstrap",
            ),
            (
                "requested_token_type",
                "urn:ietf:params:oauth:token-type:access_token",
            ),
            ("scope", scope),
            ("client_label", "Microbridge"),
            ("client_device_type", "desktop"),
            ("client_os", "macos"),
        ])
        .send()
        .await
        .map_err(|error| format!("could not reach T3 Code: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "T3 Code rejected the one-time pairing link ({})",
            response.status()
        ));
    }
    let token: TokenResponse = response
        .json()
        .await
        .map_err(|error| format!("invalid T3 Code pairing response: {error}"))?;
    let credential = T3Credential {
        http_base_url: base_url.to_string(),
        bearer_token: token.access_token,
    };
    store_credential(&credential)?;
    Ok(credential)
}

fn parse_pairing_url(input: &str) -> Result<(Url, String), String> {
    let mut url = Url::parse(input.trim())
        .map_err(|_| "Enter a complete T3 Code pairing URL.".to_string())?;
    validate_pairing_base(&url)?;
    let fragment = url.fragment().unwrap_or_default();
    let fragment_token = url::form_urlencoded::parse(fragment.as_bytes())
        .find_map(|(key, value)| (key == "token").then(|| value.into_owned()));
    let query_token = url
        .query_pairs()
        .find_map(|(key, value)| (key == "token").then(|| value.into_owned()));
    let hosted_host = url
        .query_pairs()
        .find_map(|(key, value)| (key == "host").then(|| value.into_owned()));
    let token = fragment_token
        .or(query_token)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| "The pairing URL does not contain its one-time token.".to_string())?;
    if let Some(host) = hosted_host {
        url = Url::parse(&host)
            .map_err(|_| "The hosted pairing URL contains an invalid backend.".to_string())?;
        validate_pairing_base(&url)?;
    } else {
        url.set_query(None);
        url.set_fragment(None);
        if url.path().trim_end_matches('/').ends_with("/pair") {
            url.set_path("/");
        }
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok((url, token))
}

fn validate_pairing_base(url: &Url) -> Result<(), String> {
    let loopback = match url.host_str() {
        Some(host) if host.eq_ignore_ascii_case("localhost") => true,
        Some(host) => host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false),
        None => false,
    };
    if !matches!(url.scheme(), "http" | "https")
        || (url.scheme() == "http" && !loopback)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err(
            "Pairing URLs must use HTTPS, or HTTP for a loopback development endpoint, without embedded credentials."
                .into(),
        );
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn store_credential(credential: &T3Credential) -> Result<(), String> {
    let value = serde_json::to_string(credential).map_err(|error| error.to_string())?;
    keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|error| error.to_string())?
        .set_password(&value)
        .map_err(|error| format!("could not save T3 credential in Keychain: {error}"))
}

#[cfg(not(target_os = "macos"))]
pub fn store_credential(_: &T3Credential) -> Result<(), String> {
    Err("T3 credential storage currently requires macOS Keychain.".into())
}

#[cfg(target_os = "macos")]
fn load_credential() -> Result<Option<T3Credential>, String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|error| error.to_string())?;
    match entry.get_password() {
        Ok(value) => serde_json::from_str(&value)
            .map(Some)
            .map_err(|_| "The stored T3 Code credential has an invalid format.".into()),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(format!(
            "Could not read the T3 Code credential from Keychain: {error}"
        )),
    }
}

#[cfg(not(target_os = "macos"))]
fn load_credential() -> Result<Option<T3Credential>, String> {
    Err("T3 credential storage currently requires macOS Keychain.".into())
}

#[cfg(target_os = "macos")]
pub fn forget_credential() -> Result<(), String> {
    let entry = keyring::Entry::new(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT)
        .map_err(|error| error.to_string())?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(format!(
            "could not remove T3 credential from Keychain: {error}"
        )),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn forget_credential() -> Result<(), String> {
    Ok(())
}

pub fn spawn(
    shared: Arc<Mutex<DaemonState>>,
    mut action_rx: mpsc::UnboundedReceiver<ServerMessage>,
) {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(error) => {
                warn!(%error, "could not create T3 HTTP client");
                return;
            }
        };
        let mut runtime = HashMap::<String, RuntimeThread>::new();
        let mut credential: Option<T3Credential> = None;
        let mut verified_contract: Option<Contract> = None;
        let mut environment_id: Option<String> = None;
        let mut environment_capabilities = EnvironmentCapabilities::default();
        let mut was_enabled = false;
        let mut failures = 0u32;
        let mut retry_after = tokio::time::Instant::now();
        let mut interval = tokio::time::interval(Duration::from_millis(900));
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let enabled = shared.lock().await.adapter_enabled("t3code");
                    if !enabled {
                        if was_enabled {
                            shared.lock().await.remove_owner_sessions(T3_OWNER);
                        }
                        was_enabled = false;
                        credential = None;
                        verified_contract = None;
                        environment_id = None;
                        environment_capabilities = EnvironmentCapabilities::default();
                        runtime.clear();
                        continue;
                    }
                    was_enabled = true;
                    if tokio::time::Instant::now() < retry_after {
                        continue;
                    }
                    if credential.is_none() {
                        match load_credential() {
                            Ok(Some(loaded)) => credential = Some(loaded),
                            Ok(None) => {
                                retry_after = tokio::time::Instant::now() + UNPAIRED_RECHECK;
                                continue;
                            }
                            Err(error) => {
                                retry_after = tokio::time::Instant::now() + Duration::from_secs(30);
                                warn!(%error, "could not load T3 credential");
                                shared.lock().await.set_adapter_runtime(
                                    "t3code",
                                    AdapterConnectionState::Error,
                                    AdapterCapabilities::default(),
                                    error,
                                );
                                continue;
                            }
                        }
                    }
                    let Some(active) = credential.as_ref() else { continue };
                    if verified_contract.is_none() {
                        let descriptor = match Url::parse(&active.http_base_url) {
                            Ok(base) => fetch_descriptor(&client, &base).await,
                            Err(error) => Err(error.to_string()),
                        };
                        match descriptor {
                            Ok(descriptor) => {
                                let contract = descriptor.contract();
                                let mut state = shared.lock().await;
                                state.set_adapter_version("t3code", Some(descriptor.server_version.clone()));
                                if let Some(contract) = contract {
                                    verified_contract = Some(contract);
                                    environment_id = Some(descriptor.environment_id);
                                    environment_capabilities = descriptor.capabilities;
                                } else {
                                    retry_after = tokio::time::Instant::now() + Duration::from_secs(30);
                                    runtime.clear();
                                    state.remove_owner_sessions(T3_OWNER);
                                    state.set_adapter_runtime(
                                        "t3code",
                                        AdapterConnectionState::Incompatible,
                                        AdapterCapabilities::default(),
                                        format!(
                                            "T3 Code server {} is incompatible. Supported versions are {} (commit {}) and {} with orchestration protocol 2.",
                                            descriptor.server_version,
                                            SUPPORTED_SERVER_VERSIONS.join(" / "),
                                            &PINNED_CONTRACT_COMMIT[..12],
                                            V2_SERVER_VERSION,
                                        ),
                                    );
                                    continue;
                                }
                            }
                            Err(error) => {
                                failures = failures.saturating_add(1);
                                let delay = 1u64 << failures.min(5);
                                retry_after = tokio::time::Instant::now() + Duration::from_secs(delay.min(30));
                                debug!(%error, "T3 Code descriptor unavailable");
                                shared.lock().await.set_adapter_runtime(
                                    "t3code",
                                    AdapterConnectionState::Connecting,
                                    AdapterCapabilities::default(),
                                    "Checking the paired T3 Code contract version…",
                                );
                                continue;
                            }
                        }
                    }
                    let Some(contract) = verified_contract else { continue };
                    match fetch_shell(&client, active, contract).await {
                        Ok(snapshot) => {
                            failures = 0;
                            retry_after = tokio::time::Instant::now();
                            if contract == Contract::V2Shell {
                                retry_after += V2_POLL_INTERVAL;
                            }
                            apply_snapshot(&shared, snapshot, &mut runtime, contract, environment_capabilities).await
                        },
                        Err(T3HttpError::Unauthorized) => {
                            let _ = forget_credential();
                            credential = None;
                            verified_contract = None;
                            environment_id = None;
                            environment_capabilities = EnvironmentCapabilities::default();
                            runtime.clear();
                            let mut state = shared.lock().await;
                            state.remove_owner_sessions(T3_OWNER);
                            state.set_adapter_runtime(
                                "t3code",
                                AdapterConnectionState::NeedsSetup,
                                AdapterCapabilities::default(),
                                "The paired T3 Code credential was revoked. Pair again.",
                            );
                        }
                        Err(T3HttpError::Other(error)) => {
                            failures = failures.saturating_add(1);
                            let delay = 1u64 << failures.min(5);
                            retry_after = tokio::time::Instant::now() + Duration::from_secs(delay.min(30));
                            debug!(%error, "T3 Code snapshot unavailable");
                            let mut state = shared.lock().await;
                            state.set_internal_capabilities(T3_OWNER, AdapterCapabilities::default());
                            state.set_adapter_runtime(
                                "t3code",
                                AdapterConnectionState::Connecting,
                                AdapterCapabilities::default(),
                                "Reconnecting to the paired T3 Code environment…",
                            );
                        }
                    }
                }
                Some(message) = action_rx.recv() => {
                    let ServerMessage::Action { session_id, action } = message else { continue };
                    if verified_contract != Some(Contract::Legacy) {
                        continue;
                    }
                    let Some(active) = credential.as_ref() else { continue };
                    let Some(thread) = runtime.get(&session_id).cloned() else { continue };
                    if let Err(error) = dispatch_action(
                        &client,
                        active,
                        environment_id.as_deref(),
                        &thread.shell,
                        action,
                    ).await {
                        warn!(%error, ?action, session_id, "T3 action failed");
                    }
                }
            }
        }
    });
}

enum T3HttpError {
    Unauthorized,
    Other(String),
}

async fn fetch_descriptor(
    client: &reqwest::Client,
    base: &Url,
) -> Result<EnvironmentDescriptor, String> {
    let url = base
        .join(".well-known/t3/environment")
        .map_err(|error| error.to_string())?;
    client
        .get(url)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())
}

fn legacy_version_is_supported(server_version: &str) -> bool {
    SUPPORTED_SERVER_VERSIONS.iter().any(|base| {
        server_version == *base
            || server_version
                .strip_prefix(base)
                .is_some_and(|rest| rest.starts_with("-nightly."))
    })
}

async fn fetch_shell(
    client: &reqwest::Client,
    credential: &T3Credential,
    contract: Contract,
) -> Result<ShellSnapshot, T3HttpError> {
    let url = Url::parse(&credential.http_base_url)
        .and_then(|base| base.join("api/orchestration/shell"))
        .map_err(|error| T3HttpError::Other(error.to_string()))?;
    let mut request = client.get(url).bearer_auth(&credential.bearer_token);
    if contract == Contract::V2Shell {
        request = request
            .header(V2_PROTOCOL_HEADER, "2")
            .query(&[("omitIdleSubagents", "1"), ("omitOlderSettled", "1")]);
    }
    let response = request
        .send()
        .await
        .map_err(|error| T3HttpError::Other(error.to_string()))?;
    if matches!(
        response.status(),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ) {
        return Err(T3HttpError::Unauthorized);
    }
    let response = response
        .error_for_status()
        .map_err(|error| T3HttpError::Other(error.to_string()))?;
    match contract {
        Contract::Legacy => response.json().await,
        Contract::V2Shell => {
            response
                .json::<V2ShellSnapshot>()
                .await
                .map(|snapshot| ShellSnapshot {
                    threads: snapshot
                        .threads
                        .into_iter()
                        .map(ThreadShell::from)
                        .collect(),
                })
        }
    }
    .map_err(|error| T3HttpError::Other(error.to_string()))
}

async fn apply_snapshot(
    shared: &Arc<Mutex<DaemonState>>,
    snapshot: ShellSnapshot,
    runtime: &mut HashMap<String, RuntimeThread>,
    contract: Contract,
    environment: EnvironmentCapabilities,
) {
    let mut state = shared.lock().await;
    let incoming: HashSet<String> = snapshot
        .threads
        .iter()
        .map(|thread| format!("t3code:{}", thread.id))
        .collect();
    let stale: Vec<String> = runtime
        .keys()
        .filter(|id| !incoming.contains(*id))
        .cloned()
        .collect();
    for id in stale {
        runtime.remove(&id);
        state.remove_session(&id);
    }
    for thread in snapshot.threads {
        let id = format!("t3code:{}", thread.id);
        let changed = runtime
            .get(&id)
            .map(|current| current.shell != thread)
            .unwrap_or(true);
        let session = SessionStatus {
            id: id.clone(),
            app: "T3 Code".into(),
            title: thread.title.clone(),
            state: map_state(&thread),
            updated_at_ms: parse_iso_ms(&thread.updated_at).unwrap_or_else(now_ms),
            focus_uri: None,
        };
        if changed {
            state.upsert_session(session, T3_OWNER);
        }
        runtime.insert(id, RuntimeThread { shell: thread });
    }
    let capabilities = contract.capabilities();
    state.set_internal_capabilities(T3_OWNER, capabilities.clone());
    state.set_adapter_runtime(
        "t3code",
        AdapterConnectionState::Limited,
        capabilities,
        match contract {
            Contract::Legacy => environment_diagnostic(environment),
            Contract::V2Shell => "Paired lifecycle monitoring is ready. Hardware commands are unavailable with this server protocol.".into(),
        },
    );
}

/// Report what the paired environment advertises, not just what we drive.
///
/// `capabilities()` deliberately stays the set `dispatch_action` implements. But
/// the environment now advertises thread-lifecycle surfaces (settle / snooze)
/// that Microbridge has no lever for yet, and silently omitting them makes the
/// card read as though T3 offers nothing more. Naming them keeps the card
/// truthful and records what a future lever would bind to.
fn environment_diagnostic(environment: EnvironmentCapabilities) -> String {
    let mut unwired = Vec::new();
    if environment.thread_settlement {
        unwired.push("settle");
    }
    if environment.thread_snooze {
        unwired.push("snooze");
    }
    let mut diagnostic = String::from(
        "Paired lifecycle, approvals, interrupt, and native thread focus are ready. \
         Effort remains disabled until T3 advertises provider option descriptors.",
    );
    if !unwired.is_empty() {
        diagnostic.push_str(&format!(
            " This environment also advertises thread {} — not yet bound to a key.",
            unwired.join(" / ")
        ));
    }
    diagnostic
}

fn map_state(thread: &ThreadShell) -> AgentState {
    if thread.has_pending_approvals {
        return AgentState::AwaitingApproval;
    }
    if let Some(observed) = thread.observed_state {
        return observed;
    }
    if let Some(turn) = &thread.latest_turn {
        match turn.state.as_str() {
            "running" => return AgentState::Working,
            "error" => return AgentState::Error,
            "completed" => return AgentState::Done,
            "interrupted" => return AgentState::Idle,
            _ => {}
        }
    }
    match thread
        .session
        .as_ref()
        .map(|session| session.status.as_str())
    {
        Some("starting") => AgentState::Thinking,
        Some("running") => AgentState::Working,
        Some("error") => AgentState::Error,
        _ => AgentState::Idle,
    }
}

async fn dispatch_action(
    client: &reqwest::Client,
    credential: &T3Credential,
    environment_id: Option<&str>,
    thread: &ThreadShell,
    action: Action,
) -> Result<(), String> {
    if action == Action::OpenFocusedThread {
        return open_thread(environment_id, &thread.id);
    }
    let command_id = format!("microbridge-{}", now_ms());
    let created_at = now_iso();
    let command = match action {
        Action::Interrupt => {
            let turn_id = thread
                .latest_turn
                .as_ref()
                .map(|turn| turn.turn_id.clone())
                .ok_or_else(|| "T3 Code has no active turn to interrupt.".to_string())?;
            json!({
                "type": "thread.turn.interrupt",
                "commandId": command_id,
                "threadId": thread.id,
                "turnId": turn_id,
                "createdAt": created_at,
            })
        }
        Action::Approve | Action::Reject => {
            let request_id = fetch_pending_approval_id(client, credential, &thread.id).await?;
            json!({
                "type": "thread.approval.respond",
                "commandId": command_id,
                "threadId": thread.id,
                "requestId": request_id,
                "decision": if action == Action::Approve { "accept" } else { "decline" },
                "createdAt": created_at,
            })
        }
        _ => {
            return Err(format!(
                "T3 Code does not advertise {action:?} over the paired HTTP contract."
            ))
        }
    };
    let url = Url::parse(&credential.http_base_url)
        .and_then(|base| base.join("api/orchestration/dispatch"))
        .map_err(|error| error.to_string())?;
    client
        .post(url)
        .bearer_auth(&credential.bearer_token)
        .json(&command)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn open_thread(environment_id: Option<&str>, thread_id: &str) -> Result<(), String> {
    let environment_id = environment_id
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "T3 Code did not expose its environment id.".to_string())?;
    let mut url = Url::parse("t3code://threads/").map_err(|error| error.to_string())?;
    url.path_segments_mut()
        .map_err(|_| "could not construct the T3 Code thread link".to_string())?
        .push(environment_id)
        .push(thread_id);
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(url.as_str())
            .status()
            .map_err(|error| format!("could not open T3 Code: {error}"))?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| "macOS could not open the T3 Code thread link.".into())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
        Err("T3 Code thread focus is currently available on macOS only.".into())
    }
}

async fn fetch_pending_approval_id(
    client: &reqwest::Client,
    credential: &T3Credential,
    thread_id: &str,
) -> Result<String, String> {
    let url = Url::parse(&credential.http_base_url)
        .and_then(|base| base.join(&format!("api/orchestration/threads/{thread_id}")))
        .map_err(|error| error.to_string())?;
    let detail: Value = client
        .get(url)
        .bearer_auth(&credential.bearer_token)
        .send()
        .await
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?
        .json()
        .await
        .map_err(|error| error.to_string())?;
    detail
        .get("activities")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .find(|activity| activity.get("tone").and_then(Value::as_str) == Some("approval"))
        .and_then(|activity| find_string_key(activity, "requestId"))
        .ok_or_else(|| "T3 reports a pending approval but did not expose its request id.".into())
}

fn find_string_key(value: &Value, wanted: &str) -> Option<String> {
    match value {
        Value::Object(map) => map.iter().find_map(|(key, value)| {
            if key == wanted {
                value.as_str().map(str::to_string)
            } else {
                find_string_key(value, wanted)
            }
        }),
        Value::Array(values) => values
            .iter()
            .find_map(|value| find_string_key(value, wanted)),
        _ => None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn now_iso() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

fn parse_iso_ms(value: &str) -> Option<u64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|timestamp| u64::try_from(timestamp.unix_timestamp_nanos() / 1_000_000).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_and_hosted_pairing_urls_without_retaining_token() {
        let (direct, token) = parse_pairing_url("http://127.0.0.1:3773/#token=secret").unwrap();
        assert_eq!(direct.as_str(), "http://127.0.0.1:3773/");
        assert_eq!(token, "secret");
        assert!(!direct.as_str().contains("secret"));

        let (direct_with_slash, _) =
            parse_pairing_url("http://localhost:3773/pair/#token=secret").unwrap();
        assert_eq!(direct_with_slash.as_str(), "http://localhost:3773/");

        let (hosted, token) = parse_pairing_url(
            "https://app.t3.codes/pair?host=https%3A%2F%2Ft3.example.test%2F#token=once",
        )
        .unwrap();
        assert_eq!(hosted.as_str(), "https://t3.example.test/");
        assert_eq!(token, "once");

        assert!(parse_pairing_url(
            "https://app.t3.codes/pair?host=file%3A%2F%2F%2Ftmp%2Fsocket#token=once"
        )
        .is_err());
        assert!(parse_pairing_url("http://t3.example.test/pair#token=once").is_err());
    }

    #[test]
    fn maps_pending_approval_before_running_state() {
        let thread = ThreadShell {
            id: "thread-1".into(),
            title: "Test".into(),
            _model_selection: json!({}),
            latest_turn: Some(LatestTurn {
                turn_id: "turn-1".into(),
                state: "running".into(),
            }),
            session: None,
            has_pending_approvals: true,
            updated_at: "2026-07-18T12:00:00Z".into(),
            observed_state: None,
        };
        assert_eq!(map_state(&thread), AgentState::AwaitingApproval);
    }

    /// Redacted example from T3 Code 0.0.29-nightly.20260725.899. Older
    /// descriptors without capabilities still decode.
    #[test]
    fn decodes_the_live_environment_descriptor_with_capabilities() {
        let body = r#"{
            "environmentId": "00000000-0000-0000-0000-000000000001",
            "label": "Example Mac",
            "platform": { "os": "darwin", "arch": "arm64" },
            "serverVersion": "0.0.29-nightly.20260725.899",
            "capabilities": {
                "repositoryIdentity": true,
                "connectionProbe": true,
                "threadSettlement": true,
                "threadSnooze": true,
                "serverSelfUpdate": "desktop-managed"
            }
        }"#;
        let descriptor: EnvironmentDescriptor = serde_json::from_str(body).unwrap();
        assert_eq!(descriptor.server_version, "0.0.29-nightly.20260725.899");
        assert!(legacy_version_is_supported(&descriptor.server_version));
        assert!(descriptor.capabilities.thread_settlement);
        assert!(descriptor.capabilities.thread_snooze);
        assert!(descriptor.capabilities.connection_probe);
        assert!(descriptor.capabilities.repository_identity);

        // `serverSelfUpdate` is a string, not a bool — unknown keys must not
        // break decoding, or one new flag takes the whole adapter offline.
        let legacy: EnvironmentDescriptor =
            serde_json::from_str(r#"{"environmentId":"e","serverVersion":"0.0.28"}"#).unwrap();
        assert!(!legacy.capabilities.thread_settlement);
    }

    #[test]
    fn diagnostic_names_advertised_but_unwired_surfaces() {
        let none = environment_diagnostic(EnvironmentCapabilities::default());
        assert!(!none.contains("also advertises"), "{none}");

        let both = environment_diagnostic(EnvironmentCapabilities {
            thread_settlement: true,
            thread_snooze: true,
            ..Default::default()
        });
        assert!(both.contains("thread settle / snooze"), "{both}");
        // Reading a capability from the descriptor must never be mistaken for
        // implementing the lever: T3 exposes no effort concept, and thread
        // creation needs a project + model registry we do not have.
        assert!(!capabilities().reasoning_effort);
        assert!(!capabilities().new_session);
    }

    #[test]
    fn pins_the_supported_t3_contract_version() {
        assert!(legacy_version_is_supported("0.0.28"));
        assert!(legacy_version_is_supported("0.0.28-nightly.1"));
        assert!(legacy_version_is_supported("0.0.29"));
        assert!(legacy_version_is_supported("0.0.29-nightly.20260720.859"));
        assert!(!legacy_version_is_supported("0.0.27"));
        assert!(!legacy_version_is_supported("0.0.30"));
        assert!(!legacy_version_is_supported("0.0.290"));
        assert!(!legacy_version_is_supported("0.0.29-beta.1"));
        assert_eq!(PINNED_CONTRACT_COMMIT.len(), 40);
    }

    #[test]
    fn the_current_nightly_requires_its_verified_protocol_version() {
        for (version, protocol, expected) in [
            (V2_SERVER_VERSION, Some(2), Some(Contract::V2Shell)),
            (V2_SERVER_VERSION, None, None),
            (V2_SERVER_VERSION, Some(3), None),
            ("0.1.15-nightly.1", Some(2), None),
            ("0.0.29", None, Some(Contract::Legacy)),
        ] {
            let descriptor = EnvironmentDescriptor {
                server_version: version.into(),
                environment_id: "local-test".into(),
                orchestration_protocol_version: protocol,
                capabilities: EnvironmentCapabilities::default(),
            };
            assert_eq!(descriptor.contract(), expected);
        }
    }

    #[tokio::test]
    async fn modern_shell_requests_versioned_lifecycle_without_enabling_controls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        let response = tokio::spawn(async move {
            let (mut stream, _) = server.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let read = stream.read(&mut buffer).await.unwrap();
                assert!(read > 0);
                request.extend_from_slice(&buffer[..read]);
            }
            let request = String::from_utf8(request).unwrap();
            assert!(request.starts_with(
                "GET /api/orchestration/shell?omitIdleSubagents=1&omitOlderSettled=1 HTTP/1.1\r\n"
            ));
            assert!(request
                .to_ascii_lowercase()
                .contains("\r\nx-t3-orchestration-protocol: 2\r\n"));
            let body = r#"{"threads":[
                {"id":"running", "title":"Test run", "status":"running",
                 "pendingRuntimeRequest":{"kind":"command"},
                 "updatedAt":"2026-12-04T10:00:00.000Z"},
                {"id":"prompt", "title":"Test question", "status":"waiting",
                 "pendingRuntimeRequest":{"kind":"user_input"},
                 "updatedAt":"2026-12-04T10:00:00.000Z"},
                {"id":"failed", "title":"Test failure", "status":"failed",
                 "pendingRuntimeRequest":null,
                 "updatedAt":"2026-12-04T10:00:00.000Z"}]}"#;
            stream.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len(),
            ).as_bytes()).await.unwrap();
        });

        let credential = T3Credential {
            http_base_url: format!("http://{address}/"),
            bearer_token: "fixture-only".into(),
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let snapshot = fetch_shell(&client, &credential, Contract::V2Shell)
            .await
            .unwrap_or_else(|_| panic!("modern shell snapshot should decode"));
        response.await.unwrap();
        let states: Vec<_> = snapshot.threads.iter().map(map_state).collect();
        assert_eq!(
            states,
            [
                AgentState::AwaitingApproval,
                AgentState::Idle,
                AgentState::Error
            ]
        );
        assert_eq!(
            Contract::V2Shell.capabilities(),
            AdapterCapabilities::lifecycle_only()
        );
    }

    #[tokio::test]
    async fn interrupt_requires_an_active_turn_id() {
        let thread = ThreadShell {
            id: "thread-1".into(),
            title: "Test".into(),
            _model_selection: json!({}),
            latest_turn: None,
            session: None,
            has_pending_approvals: false,
            updated_at: "2026-07-18T12:00:00Z".into(),
            observed_state: None,
        };
        let credential = T3Credential {
            http_base_url: "https://t3.example.test/".into(),
            bearer_token: "unused".into(),
        };

        let error = dispatch_action(
            &reqwest::Client::new(),
            &credential,
            Some("environment-1"),
            &thread,
            Action::Interrupt,
        )
        .await
        .unwrap_err();

        assert_eq!(error, "T3 Code has no active turn to interrupt.");
    }

    #[test]
    fn constructs_the_official_t3_thread_deep_link() {
        let mut url = Url::parse("t3code://threads/").unwrap();
        url.path_segments_mut()
            .unwrap()
            .push("environment 1")
            .push("thread/1");
        assert_eq!(url.as_str(), "t3code://threads/environment%201/thread%2F1");
    }
}
