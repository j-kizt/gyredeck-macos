use std::{
    collections::{BTreeMap, HashMap, HashSet},
    error::Error as StdError,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime},
};

use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Manager,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

mod agy_statusline;
mod app_files;
mod app_stream;
mod broker;
mod discord;
mod github;
mod heavy_watch;
mod keep_awake;
mod local_services;
mod local_usage;
mod notification;
mod session_store;
mod sleep_wake;
mod standalone_bridge;

use github::{
    device_poll, device_start, get_sync_identity, github_accounts, github_available_repos,
    github_credential_helper_disable, github_credential_helper_enable,
    github_credential_helper_status, github_import_from_gh, github_remove_account,
    github_repo_status, github_switch_account, import_from_glab, set_sync_identity,
};

use keep_awake::KeepAwakeState;
use local_services::{control_local_service, local_services, LocalServicesControlState};
use notification::{deliver_notification, notification_permission_state, open_notification_settings, request_notification_permission};
use standalone_bridge::StandaloneBridgeState;

#[cfg(target_os = "macos")]
use objc2::{msg_send, rc::Retained, MainThreadMarker};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSScreen, NSWindow};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};

const TRAY_ID: &str = "gyredeck";
const TRAY_SHOW: &str = "show";
const TRAY_HIDE: &str = "hide";
const TRAY_QUIT: &str = "quit";
const DISPLAY_PREFERENCE_FILE: &str = "display-preference.json";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CODEX_RESET_CREDITS_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CODEX_KEYCHAIN_SERVICE: &str = "Codex Auth";
const CODEX_CREDIT_USD_RATE: f64 = 0.04;
const CCUSAGE_PACKAGE: &str = "ccusage@20.0.18";
const CCUSAGE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const CCUSAGE_TIMEOUT: Duration = Duration::from_secs(15);
const OPENUSAGE_PROXY_CONFIG_PATH: &str = ".openusage/config.json";
const AGY_LS_SERVICE: &str = "exa.language_server_pb.LanguageServerService";
const AGY_KEYCHAIN_SERVICE: &str = "gemini";
const AGY_KEYCHAIN_ACCOUNT: &str = "antigravity";
const AGY_CLOUD_CODE_BASE_URLS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];
const AGY_CLOUD_QUOTA_SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";
const AGY_CLOUD_LOAD_CODE_ASSIST_PATH: &str = "/v1internal:loadCodeAssist";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_KEYCHAIN_SERVICE_PREFIX: &str = "Claude Code";
const CLAUDE_DEFAULT_HOME: &str = ".claude";
const CLAUDE_CREDENTIALS_FILE: &str = ".credentials.json";
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DisplayPreference {
    id: String,
    fingerprint: String,
    #[serde(default)]
    name: String,
}

#[derive(Default)]
pub(crate) struct DisplayPreferenceState {
    selection: Mutex<Option<DisplayPreference>>,
}

impl DisplayPreferenceState {
    pub(crate) fn get(&self) -> Option<DisplayPreference> {
        self.selection
            .lock()
            .ok()
            .and_then(|selection| selection.clone())
    }

    fn set(&self, selection: Option<DisplayPreference>) {
        if let Ok(mut current) = self.selection.lock() {
            *current = selection;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DisplayOption {
    pub(crate) id: String,
    pub(crate) fingerprint: String,
    pub(crate) name: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) scale_factor: f64,
    pub(crate) is_primary: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DisplayStateSnapshot {
    displays: Vec<DisplayOption>,
    preferred_display_id: Option<String>,
    preferred_display_name: Option<String>,
    selected_display_id: Option<String>,
    active_display_id: Option<String>,
    fallback_active: bool,
}

#[cfg(any(test, not(target_os = "macos")))]
fn preferred_display_index(
    displays: &[DisplayOption],
    preference: Option<&DisplayPreference>,
) -> Option<usize> {
    let preference = preference?;
    displays
        .iter()
        .position(|display| display.id == preference.id)
        .or_else(|| {
            displays
                .iter()
                .position(|display| display.fingerprint == preference.fingerprint)
        })
}
#[derive(Debug, Clone, Deserialize)]
struct CodexAuthFile {
    #[serde(rename = "OPENAI_API_KEY")]
    openai_api_key: Option<String>,
    tokens: Option<CodexAuthTokens>,
}

#[derive(Debug, Clone, Deserialize)]
struct CodexAuthTokens {
    access_token: Option<String>,
    refresh_token: Option<String>,
    account_id: Option<String>,
}

#[derive(Debug, Clone)]
enum CodexAuthSource {
    File(PathBuf),
    Keychain(String),
}

#[derive(Debug, Clone)]
struct CodexAuthState {
    auth: CodexAuthFile,
    source: CodexAuthSource,
}

#[derive(Debug, Deserialize)]
struct OpenUsageProxyConfigFile {
    proxy: Option<OpenUsageProxyConfig>,
}

#[derive(Debug, Deserialize)]
struct OpenUsageProxyConfig {
    enabled: Option<bool>,
    url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodexUsageSnapshot {
    provider_id: String,
    display_name: String,
    plan: Option<String>,
    lines: Vec<CodexMetricLine>,
    fetched_at: String,
    source: UsageSource,
}

/// Where a reading came from (#398): the provider's API, the agent's status line, or the
/// agent's own session log. `fetched_at` is always when that source recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum UsageSource {
    Api,
    #[serde(rename = "statusline")]
    StatusLine,
    Log,
}

/// The labels and periods of the two windows every source reports. The bridge compares a
/// reading with the last one by label (D66), so the local readers use these too (#398).
const SESSION_LABEL: &str = "Session";
const WEEKLY_LABEL: &str = "Weekly";
const SESSION_PERIOD_MS: u64 = 5 * 60 * 60 * 1000;
const WEEKLY_PERIOD_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const CODEX_LIMIT_LABELS: (&str, &str) = (SESSION_LABEL, WEEKLY_LABEL);

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum CodexMetricLine {
    #[serde(rename_all = "camelCase")]
    Progress {
        label: String,
        used: f64,
        limit: f64,
        format: CodexProgressFormat,
        resets_at: Option<String>,
        period_duration_ms: Option<u64>,
    },
    Text {
        label: String,
        value: String,
    },
    #[serde(rename_all = "camelCase")]
    BarChart {
        label: String,
        points: Vec<CodexBarChartPoint>,
        note: Option<String>,
        color: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodexBarChartPoint {
    label: String,
    value: f64,
    value_label: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum CodexProgressFormat {
    Percent,
}

#[derive(Debug, Deserialize)]
struct CodexUsageEnvelope {
    plan_type: Option<String>,
    rate_limit: Option<CodexRateLimit>,
    additional_rate_limits: Option<Vec<CodexAdditionalRateLimit>>,
    code_review_rate_limit: Option<CodexReviewRateLimit>,
    credits: Option<CodexCredits>,
    rate_limit_reset_credits: Option<CodexResetCredits>,
}

#[derive(Debug, Deserialize)]
struct CodexAdditionalRateLimit {
    limit_name: Option<String>,
    metered_feature: Option<String>,
    rate_limit: Option<CodexRateLimit>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimit {
    primary_window: Option<CodexRateLimitWindow>,
    secondary_window: Option<CodexRateLimitWindow>,
}

#[derive(Debug, Deserialize)]
struct CodexReviewRateLimit {
    primary_window: Option<CodexRateLimitWindow>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimitWindow {
    used_percent: Option<Value>,
    reset_at: Option<Value>,
    reset_after_seconds: Option<Value>,
    limit_window_seconds: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CodexWindowKind {
    Session,
    Weekly,
}

#[derive(Debug, Clone, Copy)]
struct CodexWindowCandidate<'a> {
    window: Option<&'a CodexRateLimitWindow>,
    header_percent: Option<f64>,
    fallback_kind: CodexWindowKind,
}

#[derive(Debug, Deserialize)]
struct CodexCredits {
    balance: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct CodexResetCredits {
    available_count: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct CodexResetCreditsEnvelope {
    available_count: Option<Value>,
    credits: Option<Vec<CodexResetCredit>>,
}

#[derive(Debug, Deserialize)]
struct CodexResetCredit {
    status: Option<String>,
    expires_at: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
struct CcusageDailyUsage {
    daily: Vec<CcusageDay>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CcusageDay {
    date: String,
    total_tokens: Option<Value>,
    cost_usd: Option<Value>,
    total_cost: Option<Value>,
    models: Option<BTreeMap<String, CcusageModelUsage>>,
    model_breakdowns: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CcusageModelUsage {
    total_tokens: Option<Value>,
    input_tokens: Option<Value>,
    cached_input_tokens: Option<Value>,
    cache_creation_tokens: Option<Value>,
    cache_read_tokens: Option<Value>,
    output_tokens: Option<Value>,
    reasoning_output_tokens: Option<Value>,
}

#[derive(Debug, Clone)]
struct CcusageCacheEntry {
    key: String,
    fetched_at: Instant,
    usage: CcusageDailyUsage,
}

static CLAUDE_LAST_GOOD_USAGE: OnceLock<Mutex<HashMap<String, CodexUsageSnapshot>>> =
    OnceLock::new();
static CODEX_LAST_GOOD_USAGE: OnceLock<Mutex<HashMap<String, CodexUsageSnapshot>>> =
    OnceLock::new();

/// When Claude's usage endpoint said to come back, per account. A refresh before then asks
/// nothing and answers from the last good reading: asking again inside Retry-After is what
/// turns one 429 into a run of them (#192).
static CLAUDE_RETRY_NOT_BEFORE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
/// Used when a 429 names no Retry-After: about the interval reported safe for this endpoint.
const CLAUDE_RETRY_FALLBACK_SECONDS: u64 = 180;

static CODEX_CCUSAGE_CACHE: OnceLock<Mutex<Option<CcusageCacheEntry>>> = OnceLock::new();
static CODEX_CCUSAGE_IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
// Claude Code's local history (#276): its own cache, so a Claude read never serves Codex's
// days or the reverse.
static CLAUDE_CCUSAGE_CACHE: OnceLock<Mutex<Option<CcusageCacheEntry>>> = OnceLock::new();
static CLAUDE_CCUSAGE_IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[derive(Debug, Clone, Deserialize)]
struct ClaudeCredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    claude_ai_oauth: Option<ClaudeOauth>,
}

#[derive(Debug, Clone, Deserialize)]
struct ClaudeOauth {
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<String>,
    #[serde(rename = "expiresAt")]
    expires_at: Option<i64>,
    #[serde(rename = "subscriptionType")]
    subscription_type: Option<String>,
    #[serde(rename = "rateLimitTier")]
    rate_limit_tier: Option<String>,
    scopes: Option<Vec<String>>,
}

#[derive(Debug, Clone)]
struct ClaudeAuthState {
    credentials: ClaudeCredentialsFile,
    service_name: Option<String>,
    file_path: Option<PathBuf>,
    inference_only: bool,
    oauth_config: ClaudeOauthConfig,
}

#[derive(Debug, Clone)]
struct ClaudeOauthConfig {
    usage_url: String,
    oauth_file_suffix: String,
}

fn claude_hook_install_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("gyredeck")
        .join("gyredeck-claude-hook.mjs"))
}

fn claude_settings_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".claude").join("settings.json"))
}

/// Read `~/.claude/settings.json` as an object, or an empty one if it is missing.
///
/// A file that will not parse is an error rather than something to replace: it holds
/// the person's own hooks and permissions.
fn read_claude_settings(path: &Path) -> Result<serde_json::Value, String> {
    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let content = fs::read_to_string(path)
        .map_err(|error| format!("Failed to read settings.json: {error}"))?;
    if content.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&content)
        .map_err(|error| format!("Failed to parse settings.json: {error}"))
}

fn write_claude_settings(path: &Path, settings: &serde_json::Value) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err("Failed to resolve Claude settings directory".to_string());
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create Claude settings directory: {error}"))?;
    let json = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("Failed to stringify settings.json: {error}"))?;
    fs::write(path, format!("{json}\n"))
        .map_err(|error| format!("Failed to write settings.json: {error}"))
}

/// The permission rules that let a session answer its room without being asked.
///
/// Every reply and every wait is a `curl` whose text differs each time, so a session in
/// a mode that asks is asked again for each one — and a feature whose point is that
/// nobody relays messages by hand cannot also need a keypress per message.
///
/// Prefix rules are safe here: Claude Code splits a command on `&&`, `||`, `;`, `|`,
/// `|&`, `&` and newlines and requires every subcommand to match a rule of its own, so
/// an allowed prefix cannot carry something else in after it.
///
/// The endpoint is baked in, which means these go stale if the bridge port changes —
/// so they are rewritten whenever the port is set, not only at install.
fn sync_reply_rules(host: &str, port: u16) -> Vec<String> {
    let token = "TOKEN=$(cat ~/.config/gyredeck/gyredeck.ingest-token);";
    vec![
        format!("Bash({token} curl -s -X POST http://{host}:{port}/mail/:*)"),
        format!("Bash({token} curl -s \"http://{host}:{port}/mail/:*)"),
        // The compound form is what the adapters emit, but a matcher that judges the
        // subcommands separately sees only the curl. Both shapes are listed rather than
        // guessed between.
        format!("Bash(curl -s -X POST http://{host}:{port}/mail/:*)"),
        format!("Bash(curl -s \"http://{host}:{port}/mail/:*)"),
        // The WAIT the Claude hook prints (#137): through the broker, by the installed
        // hook's own path, which is why the instruction names it under `~`.
        "Bash(node ~/.config/gyredeck/gyredeck-claude-hook.mjs wait:*)".to_string(),
    ]
}

/// Rules we have ever written, so turning the switch off removes them even after the
/// port changed underneath.
fn is_sync_reply_rule(rule: &str) -> bool {
    rule.starts_with("Bash(TOKEN=$(cat ~/.config/gyredeck/gyredeck.ingest-token); curl ")
        || (rule.starts_with("Bash(curl -s") && rule.contains("/mail/:*)"))
        || rule.starts_with("Bash(node ~/.config/gyredeck/gyredeck-claude-hook.mjs wait")
}

/// Add or remove the rules in a parsed settings document. Other entries are untouched:
/// this is somebody else's file and only our own lines are ours to move.
fn apply_sync_reply_rules(settings: &mut serde_json::Value, enabled: bool, host: &str, port: u16) {
    if !settings.is_object() {
        *settings = serde_json::json!({});
    }
    let root = settings.as_object_mut().expect("settings is object");
    let permissions = root
        .entry("permissions".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !permissions.is_object() {
        *permissions = serde_json::json!({});
    }
    let permissions = permissions.as_object_mut().expect("permissions is object");
    let allow = permissions
        .entry("allow".to_string())
        .or_insert_with(|| serde_json::json!([]));
    if !allow.is_array() {
        *allow = serde_json::json!([]);
    }
    let list = allow.as_array_mut().expect("allow is array");

    list.retain(|entry| !entry.as_str().is_some_and(is_sync_reply_rule));
    if enabled {
        for rule in sync_reply_rules(host, port) {
            list.push(serde_json::Value::String(rule));
        }
    }
}

const SYNC_REPLIES_FLAG: &str = "allowSyncReplies";

fn rules_present(settings: &serde_json::Value) -> bool {
    settings
        .get("permissions")
        .and_then(|value| value.get("allow"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|list| {
            list.iter()
                .any(|entry| entry.as_str().is_some_and(is_sync_reply_rule))
        })
}

fn write_sync_reply_rules_at(path: &Path, enabled: bool, port: u16) -> Result<(), String> {
    let mut settings = read_claude_settings(path)?;
    apply_sync_reply_rules(&mut settings, enabled, standalone_bridge::BRIDGE_HOST, port);
    write_claude_settings(path, &settings)
}

/// Antigravity's half of "answer rooms without asking" (#261): its own switch, off by
/// default, writing `command(regex:…)` rules into `~/.gemini/antigravity-cli/settings.json`.
///
/// agy's plain `command(prefix)` is a literal word-prefix match, and `*` is a wildcard only
/// as the whole target, so a printed command whose id, password and body differ every time
/// can only be allowed by a `regex:` rule (Antigravity's permissions guide).
///
/// Invariants, each pinned by a test that was made to fail:
/// - A1  On writes exactly [`agy_sync_reply_rules`]: regexes anchored at both ends, whose
///       only variable parts are strict classes — the session id a UUID, the room
///       `sync-` and four of its letters, the password 32 hex digits, and the body a JSON
///       object of `{"from":"<id>",` and then no `'`, `;`, `&`, `|`, backtick, `$` or line
///       break. Each one matches the command the hook or the bridge prints, read from their
///       sources, and nothing in front of it, behind it, or smuggled into a slot.
/// - A2  Off removes exactly our rules, for any port they were written with. Every other
///       entry stays where it was: the person's own rules, broad ones included, are theirs.
/// - A3  Either way, a rule that embeds a room password (a run of exactly 32 hex digits)
///       is removed. Runs of any other length are not passwords and stay.
/// - A4  Only `permissions.allow` changes. Every other key of the file and of
///       `permissions` is kept, through [`agy_statusline::merge_json_key`] (atomic, mode
///       kept, retried when agy writes meanwhile). A `permissions` that is not an object,
///       or an `allow` that is not a list, is refused rather than replaced.
/// - A5  Applying what is already there writes nothing.
/// - A6  The switch is off until the person turns it on; Claude Code's stays on by default.
/// - A7  The switch reads On only when the whole set for the current port is in the file.
///       A missing rule, a stale port or a leftover password rule is repaired on reading
///       when the intent is On (and the hook is in), and leftover rules are removed when
///       it is Off. A write that fails is an error, never a state.
/// - A8  Turning it on or off changes the intent only after the file did, so a failed
///       write leaves both where they were.
const AGY_SYNC_REPLIES_FLAG: &str = "allowAgySyncReplies";

const AGY_ID: &str = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
const AGY_BODY: &str = r#"\{"from":"$ID",[^'`;&|$\r\n]*\}"#;

/// `$PORT` is the only part [`is_agy_sync_reply_rule`] lets vary.
const AGY_SYNC_REPLY_TEMPLATES: [&str; 4] = [
    // HEAR, as the hook and the bridge print it (#228).
    r#"command(regex:^while :; do node ~/\.config/gyredeck/gyredeck-agy-hook\.mjs wait 300 $ID; rc=\$\?; \[ \$rc -eq 4 \] \|\| break; done$)"#,
    // WAIT, as the bridge's howTo prints it.
    r#"command(regex:^node ~/\.config/gyredeck/gyredeck-agy-hook\.mjs wait 60 $ID$)"#,
    // REPLY, as the hook prints it: the poster's own key, and no room password (#331).
    r#"command(regex:^curl -s -X POST http://$HOST:$PORT/mail/$ROOM -H 'content-type: application/json' -H "x-gyredeck-member: $KEY" -d '$BODY'$)"#,
    // READ again, as the hook prints it: the reader's own key, and no room password (#331).
    r#"command(regex:^curl -s "http://$HOST:$PORT/mail/$ROOM\?as=$ID&since=[0-9]+&until=[0-9]+" -H "x-gyredeck-member: $KEY"$)"#,
];

/// Rules no longer written but still ours to remove: READ before it took a key (#274), REPLY
/// before it did, the howTo's SEND, which no longer prints a ready command (#294), and REPLY
/// and READ while they still carried the room's password beside the key (#331).
const AGY_RETIRED_TEMPLATES: [&str; 5] = [
    r#"command(regex:^curl -s -X POST http://$HOST:$PORT/mail/$ROOM -H 'content-type: application/json' -H "x-gyredeck-token: $PW" -H "x-gyredeck-member: $KEY" -d '$BODY'$)"#,
    r#"command(regex:^curl -s "http://$HOST:$PORT/mail/$ROOM\?as=$ID&since=[0-9]+&until=[0-9]+" -H "x-gyredeck-token: $PW" -H "x-gyredeck-member: $KEY"$)"#,
    r#"command(regex:^curl -s "http://$HOST:$PORT/mail/$ROOM\?as=$ID&since=[0-9]+&until=[0-9]+" -H "x-gyredeck-token: $PW"$)"#,
    r#"command(regex:^curl -s -X POST http://$HOST:$PORT/mail/$ROOM -H 'content-type: application/json' -H "x-gyredeck-token: $PW" -d '$BODY'$)"#,
    r#"command(regex:^curl -s -X POST http://$HOST:$PORT/mail/$ROOM -H 'content-type: application/json' -H 'x-gyredeck-token: $PW' -d '$BODY'$)"#,
];

/// Every template with everything but the port filled in.
fn agy_sync_reply_templates(host: &str) -> Vec<String> {
    fill_agy_templates(&AGY_SYNC_REPLY_TEMPLATES, host)
}

fn fill_agy_templates(templates: &[&str], host: &str) -> Vec<String> {
    templates
        .iter()
        .map(|template| {
            template
                .replace("$BODY", AGY_BODY)
                .replace("$ID", AGY_ID)
                .replace("$ROOM", "sync-[a-z2-9]{4}")
                .replace("$PW", "[0-9a-f]{32}")
                .replace("$KEY", "[0-9a-f]{64}")
                .replace("$HOST", &host.replace('.', r"\."))
        })
        .collect()
}

fn agy_sync_reply_rules(host: &str, port: u16) -> Vec<String> {
    agy_sync_reply_templates(host)
        .iter()
        .map(|template| template.replace("$PORT", &port.to_string()))
        .collect()
}

fn is_agy_sync_reply_rule(rule: &str) -> bool {
    let host = standalone_bridge::BRIDGE_HOST;
    let mut known = agy_sync_reply_templates(host);
    known.extend(fill_agy_templates(&AGY_RETIRED_TEMPLATES, host));
    known.iter().any(|template| {
        match template.split_once("$PORT") {
            None => rule == template,
            Some((before, after)) => rule
                .strip_prefix(before)
                .and_then(|rest| rest.strip_suffix(after))
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())),
        }
    })
}

fn embeds_room_password(rule: &str) -> bool {
    rule.split(|c: char| !c.is_ascii_hexdigit()).any(|run| run.len() == 32)
}

/// The new `permissions` value, or the old one unchanged when there is nothing to do.
fn apply_agy_sync_reply_rules(
    permissions: Option<&serde_json::Value>,
    enabled: bool,
    host: &str,
    port: u16,
) -> Result<Option<serde_json::Value>, String> {
    let mut permissions = match permissions {
        None if !enabled => return Ok(None),
        None => serde_json::Map::new(),
        Some(serde_json::Value::Object(map)) => map.clone(),
        Some(_) => return Err("Refusing to rewrite agy's permissions: it is not an object".to_string()),
    };
    let before = match permissions.get("allow") {
        None => Vec::new(),
        Some(serde_json::Value::Array(list)) => list.clone(),
        Some(_) => return Err("Refusing to rewrite agy's permissions.allow: it is not a list".to_string()),
    };
    let ours = if enabled { agy_sync_reply_rules(host, port) } else { Vec::new() };
    let mut kept = std::collections::HashSet::new();
    let mut allow: Vec<serde_json::Value> = before
        .iter()
        .filter(|entry| {
            !entry.as_str().is_some_and(|rule| {
                embeds_room_password(rule)
                    || (is_agy_sync_reply_rule(rule)
                        && !(ours.iter().any(|own| own == rule) && kept.insert(rule.to_string())))
            })
        })
        .cloned()
        .collect();
    for rule in ours {
        if !allow.iter().any(|entry| entry.as_str() == Some(rule.as_str())) {
            allow.push(serde_json::Value::String(rule));
        }
    }
    if allow != before {
        permissions.insert("allow".to_string(), serde_json::Value::Array(allow));
    }
    Ok(Some(serde_json::Value::Object(permissions)))
}

fn agy_settings_path() -> Result<PathBuf, String> {
    Ok(agy_statusline::AgyStatusLinePaths::agy_from_home()?.settings)
}

fn write_agy_sync_reply_rules_at(path: &Path, enabled: bool, port: u16) -> Result<(), String> {
    agy_statusline::merge_json_key(path, "permissions", |permissions| {
        apply_agy_sync_reply_rules(permissions, enabled, standalone_bridge::BRIDGE_HOST, port)
    })
    .map(drop)
}

fn agy_permissions_at(path: &Path) -> Result<Option<serde_json::Value>, String> {
    Ok(agy_statusline::read_json_object(path)?.get("permissions").cloned())
}

/// What Antigravity's switch shows, after bringing the file in line with the intent (A7).
///
/// On only when every rule for the current port is in the file. When the file is not what
/// the intent asks for, it is rewritten: towards On only once the hook is in (without it
/// nothing sends a reply to permit), towards Off always, since removing our own rules
/// reaches no further than the person asked. A failed rewrite is returned as the error.
fn agy_sync_replies_state(path: &Path, wanted: bool, port: u16, hook_installed: bool) -> Result<bool, String> {
    let permissions = agy_permissions_at(path)?;
    let host = standalone_bridge::BRIDGE_HOST;
    if apply_agy_sync_reply_rules(permissions.as_ref(), wanted, host, port)? != permissions
        && (hook_installed || !wanted)
    {
        write_agy_sync_reply_rules_at(path, wanted, port)?;
    }
    let permissions = agy_permissions_at(path)?;
    let allow = permissions
        .as_ref()
        .and_then(|value| value.get("allow"))
        .and_then(serde_json::Value::as_array);
    Ok(agy_sync_reply_rules(host, port)
        .iter()
        .all(|rule| allow.is_some_and(|list| list.iter().any(|entry| entry.as_str() == Some(rule.as_str()))))
    )
}

/// Which agent's "answer rooms without asking" switch a call is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum SyncReplyAgent {
    Claude,
    Agy,
}

impl SyncReplyAgent {
    /// The preference's key and its default: Claude Code's is on, Antigravity's off (A6).
    fn flag(self) -> (&'static str, bool) {
        match self {
            Self::Claude => (SYNC_REPLIES_FLAG, true),
            Self::Agy => (AGY_SYNC_REPLIES_FLAG, false),
        }
    }

    fn wanted(self) -> bool {
        let (key, fallback) = self.flag();
        standalone_bridge::config_flag(key, fallback)
    }

    fn settings_path(self) -> Result<PathBuf, String> {
        match self {
            Self::Claude => claude_settings_path(),
            Self::Agy => agy_settings_path(),
        }
    }

    fn hook_installed(self) -> bool {
        match self {
            Self::Claude => claude_hook_state(),
            Self::Agy => agy_hook_state(),
        }
        .is_ok_and(|(_, installed)| installed)
    }

    fn write_at(self, path: &Path, enabled: bool, port: u16) -> Result<(), String> {
        match self {
            Self::Claude => write_sync_reply_rules_at(path, enabled, port),
            Self::Agy => write_agy_sync_reply_rules_at(path, enabled, port),
        }
    }

    fn write(self, enabled: bool) -> Result<(), String> {
        self.write_at(&self.settings_path()?, enabled, standalone_bridge::configured_bridge_port())
    }

    /// The file first (A8), for both agents (#267): a failed write leaves the intent as it
    /// was, so the switch never reads Off while our rules are still in the file.
    fn set_at(
        self,
        path: &Path,
        enabled: bool,
        port: u16,
        record_intent: impl FnOnce(bool) -> Result<(), String>,
    ) -> Result<(), String> {
        self.write_at(path, enabled, port)?;
        record_intent(enabled)
    }

    /// Whether a port change rewrites this agent's rules: only while it is on and its hook
    /// is in, the same gate its read path has (A7). Claude Code's read path does not notice
    /// a stale port, so rules already in its file follow the move even without the hook;
    /// rules that are not there are never created by it (#267 stand-in).
    fn rules_follow_port(self, wanted: bool, hook_installed: bool, rules_in_file: bool) -> bool {
        wanted && (hook_installed || (self == Self::Claude && rules_in_file))
    }

    /// Whether this agent's settings file holds Gyredeck's rules, for any port.
    fn rules_in_file(self) -> bool {
        self == Self::Claude
            && claude_settings_path()
                .and_then(|path| read_claude_settings(&path))
                .is_ok_and(|settings| rules_present(&settings))
    }
}

/// The switch's state, reconciling the preference with what is actually in the file.
///
/// The preference is the intent; Claude Code's defaults to on, so an install that predates
/// this setting is opted in rather than silently left out. The rules are the effect, and
/// they can be missing for reasons the preference knows nothing about — an older
/// install, a hand-edited settings file, a port that moved. When intent and effect
/// disagree and the hook is installed, the effect is brought back into line.
#[tauri::command]
fn sync_replies_allowed(agent: SyncReplyAgent) -> Result<bool, String> {
    let wanted = agent.wanted();
    if agent == SyncReplyAgent::Agy {
        return agy_sync_replies_state(
            &agy_settings_path()?,
            wanted,
            standalone_bridge::configured_bridge_port(),
            agent.hook_installed(),
        );
    }
    let path = claude_settings_path()?;
    let settings = read_claude_settings(&path)?;
    if wanted && !rules_present(&settings) {
        // Only once the hook is in: without it nothing sends a reply to permit, and
        // writing permissions for a integration the person has not set up would be
        // reaching further than they asked.
        if agent.hook_installed() {
            agent.write(true)?;
        }
        return Ok(wanted);
    }
    Ok(wanted && rules_present(&settings))
}

#[tauri::command]
fn set_sync_replies_allowed(agent: SyncReplyAgent, enabled: bool) -> Result<(), String> {
    let (flag, _) = agent.flag();
    agent.set_at(
        &agent.settings_path()?,
        enabled,
        standalone_bridge::configured_bridge_port(),
        |enabled| standalone_bridge::write_config_flag(flag, enabled),
    )
}

fn agy_hook_install_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("gyredeck")
        .join("gyredeck-agy-hook.mjs"))
}

fn agy_hooks_json_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home)
        .join(".gemini")
        .join("config")
        .join("hooks.json"))
}


fn codex_hook_install_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("gyredeck")
        .join("gyredeck-codex-hook.mjs"))
}

/// Where Codex keeps its own files: `CODEX_HOME` when set, `~/.codex` otherwise.
///
/// One rule, used for every Codex file this app reads or writes and matched by the
/// bridge, which asks Codex about the same `hooks.json`. With two rules a person who sets
/// `CODEX_HOME` would have hooks installed in one place and their approval read from
/// another, and the two halves of the settings row would describe different files.
fn codex_home() -> Result<PathBuf, String> {
    codex_home_from(
        std::env::var("CODEX_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

/// The rule itself, with the environment passed in, so it can be tested without setting
/// variables a parallel test run would race over.
fn codex_home_from(codex_home: Option<&str>, home: Option<&str>) -> Result<PathBuf, String> {
    if let Some(trimmed) = codex_home.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(trimmed));
    }
    let home = home.ok_or_else(|| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home).join(".codex"))
}

fn codex_hooks_json_path() -> Result<PathBuf, String> {
    Ok(codex_home()?.join("hooks.json"))
}

/// Codex's matcher is a regex over the tool name.
const CODEX_HOOK_MATCHED_EVENTS: [&str; 3] = ["PreToolUse", "PostToolUse", "PermissionRequest"];
const CODEX_HOOK_PLAIN_EVENTS: [&str; 7] = [
    "SessionStart",
    "SessionEnd",
    "UserPromptSubmit",
    "Stop",
    // Not in the published hook list; found on Codex's own /hooks screen. Without it a
    // turn the user aborts leaves the session showing as working until it goes stale.
    "Interrupt",
    "PreCompact",
    "PostCompact",
];

const CLAUDE_HOOK_MATCHED_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUse"];
const CLAUDE_HOOK_PLAIN_EVENTS: [&str; 7] = [
    "UserPromptSubmit",
    "Notification",
    "Stop",
    "SubagentStop",
    "SessionStart",
    "SessionEnd",
    "PreCompact",
];


/// The command an agent runs for a hook.
///
/// Node is resolved to an absolute path at install time rather than left as bare
/// `node`. Agents are not always launched from a shell: from the Dock or Spotlight the
/// process inherits launchd's PATH, which is /usr/bin:/bin:/usr/sbin:/sbin and holds no
/// node on a machine that installed it through nvm or Homebrew. The hook would then
/// fail to spawn, and because hooks report failures nowhere visible, presence would
/// simply stop with no error anywhere.
///
/// Falls back to bare `node` only when the binary cannot be found at all, which at
/// least works for agents started from a shell that has it.
fn node_hook_command(installed_path: &str, event: &str) -> String {
    let node = standalone_bridge::find_node_binary()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|| "node".to_string());
    format!("{node} {installed_path} --event {event}")
}

/// The event a command runs our adapter for, when it is one the installer wrote for
/// `installed_path`: exactly `{node} {installed_path} --event {event}`, `{node}` either `node`
/// or an absolute path to `…/node` with no whitespace, quote, escape, or character the shell
/// would expand or split on (`; & | < > ( ) $` backtick `* ? [ ] { } !`), `{event}` an event
/// name (ASCII letters only). Starting at `/` also rules out a leading `~`, `#` or `X=`. Every installer
/// since the first wrote that shape and nothing else.
///
/// Anything else is theirs: a `.backup` of our script, a path that ends with ours, a quoted
/// path, a script of someone's handed ours as an argument, a runner that is not `node`, or
/// shell before the runner or after the event (`true;/usr/bin/node …`, `--event Stop;true`).
/// This decides what an install replaces or removes and whether it may skip adding ours, so
/// what it cannot prove is ours it leaves alone and does not count (#77, #121).
fn our_hook_event<'a>(command: &'a str, installed_path: &str) -> Option<&'a str> {
    let (head, event) = command.rsplit_once(" --event ")?;
    let node = head.strip_suffix(installed_path)?.strip_suffix(' ')?;
    let literal = |c: char| !c.is_whitespace() && !c.is_control() && !"\\'\";&|<>()$`*?[]{}!".contains(c);
    let runner = node == "node"
        || (node.starts_with('/') && node.ends_with("/node") && node.chars().all(literal));
    let named = !event.is_empty() && event.chars().all(|c| c.is_ascii_alphabetic());
    (runner && named).then_some(event)
}

/// Whether one of our hooks for this event is already registered.
///
/// Matched on the script and the event rather than on the whole command line, because
/// the rest of that line is not stable. The installer writes an absolute path to the
/// node binary it found; `pnpm hooks:install` writes a bare `node` and lets the shell
/// resolve it; and either becomes wrong the moment the person switches nvm version.
/// Comparing the strings whole made all three of those look like "not installed", which
/// is worse than it sounds: the hook goes on working and delivering events, while the
/// app reports the agent unhooked and hides the sync panel entirely.
fn commands_installed_hook(entry: &serde_json::Value, event: &str, installed_path: &str) -> bool {
    entry
        .get("command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|command| our_hook_event(command, installed_path) == Some(event))
}

/// Whether an agent's own config will run *this* installation's adapter for `event`.
///
/// The file existing says nothing about what the agent calls: a copy left behind by an
/// older version, registered at its own path, is what the agent still runs, and reporting
/// that as installed leaves a person with no way to find out they need to reinstall.
///
/// Two shapes, because the agents disagree. Claude and Codex nest the commands under a
/// matcher group (`[{matcher, hooks: [{type, command}]}]`); Antigravity writes some events
/// as the commands themselves (`[{type, command}]`). Handled in one place rather than one
/// probe per agent, because the probe Antigravity had instead — "is there a key named
/// gyredeck" — is exactly the check that cannot tell the two installations apart.
/// Whether `~/.gemini/config/hooks.json` will run *this* installation's adapter.
///
/// A whole file rather than a flag, because the thing that goes wrong is the file
/// disagreeing with itself: a `gyredeck` namespace left by an older version, whose
/// commands name that version's path. Asking only whether the namespace exists answers
/// yes to that, and it is the answer nobody can act on.
fn agy_registration_present(hooks_json: &serde_json::Value, installed_path: &str) -> bool {
    hooks_json
        .get("gyredeck")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|hooks| hook_entry_present(hooks, "Stop", installed_path))
}

/// Whether every event this build's Codex installer registers is in `hooks.json`.
///
/// Read off the same two lists the installer writes from, so the check and the install
/// cannot disagree about what "all of them" is.
fn codex_hook_registration_complete(
    hooks: &serde_json::Map<String, serde_json::Value>,
    installed_path: &str,
) -> bool {
    CODEX_HOOK_MATCHED_EVENTS
        .iter()
        .chain(CODEX_HOOK_PLAIN_EVENTS.iter())
        .all(|event| hook_entry_present(hooks, event, installed_path))
}

fn hook_entry_present(
    hooks: &serde_json::Map<String, serde_json::Value>,
    event: &str,
    installed_path: &str,
) -> bool {
    hooks
        .get(event)
        .and_then(serde_json::Value::as_array)
        .is_some_and(|entries| {
            entries.iter().any(|entry| match entry.get("hooks") {
                // The nested shape: the commands are inside, and an outer `command`
                // beside them is not one of them.
                Some(serde_json::Value::Array(inner)) => inner
                    .iter()
                    .any(|hook| commands_installed_hook(hook, event, installed_path)),
                // Declared `hooks` and got something else. Reading the entry as the flat
                // shape here would let a malformed group hand its outer `command` to the
                // fallback, which is a registration we cannot vouch for being counted as
                // one we can.
                Some(_) => false,
                // The flat shape Antigravity writes for some events.
                None => commands_installed_hook(entry, event, installed_path),
            })
        })
}

/// Remove any hook entries whose command `matches` (e.g. an old brand's adapter path),
/// pruning emptied matcher groups and events. Used to clean up a prior install so it
/// can't fire alongside the current one.
fn prune_hook_entries(
    hooks: &mut serde_json::Map<String, serde_json::Value>,
    matches: impl Fn(&str) -> bool,
) {
    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        let Some(groups) = hooks.get_mut(&event).and_then(serde_json::Value::as_array_mut) else {
            continue;
        };
        groups.retain_mut(|group| {
            let Some(list) = group.get_mut("hooks").and_then(serde_json::Value::as_array_mut) else {
                return true;
            };
            list.retain(|hook| {
                hook.get("command")
                    .and_then(serde_json::Value::as_str)
                    .map(|command| !matches(command))
                    .unwrap_or(true)
            });
            !list.is_empty()
        });
        if groups.is_empty() {
            hooks.remove(&event);
        }
    }
}

/// Write each of our entries where the last install left it, and append only to an event we
/// were never in. Codex keys an approval by position (`<event>:<group>:<handler>`), so
/// pruning ours and appending again moved it behind a person's own hook on the same event
/// and shifted theirs into our old slot: both lost their approval though neither had
/// changed (#121). Every other copy of ours — a duplicate, an event we no longer
/// register — is still removed; the first copy is the one kept, so removing the rest
/// never shifts it. Ours is only what `our_hook_event` proves is ours.
fn place_hook_entries(
    hooks: &mut serde_json::Map<String, serde_json::Value>,
    installed_path: &str,
    wanted: &[(&str, serde_json::Value)],
) {
    let is_ours = |hook: &serde_json::Value| {
        hook.get("command")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|command| our_hook_event(command, installed_path).is_some())
    };
    let mut kept: HashSet<(String, usize, usize)> = HashSet::new();
    for (event, entry) in wanted {
        let groups = hooks
            .entry((*event).to_string())
            .or_insert_with(|| serde_json::json!([]));
        if !groups.is_array() {
            *groups = serde_json::json!([]);
        }
        let groups = groups.as_array_mut().expect("event is an array");
        let found = groups.iter().enumerate().find_map(|(g, group)| {
            group
                .get("hooks")
                .and_then(serde_json::Value::as_array)
                .and_then(|list| list.iter().position(|hook| is_ours(hook)))
                .map(|h| (g, h))
        });
        let place = match found {
            // Alone in its group, the whole group is ours and is rewritten; sharing one,
            // only our handler is, so the other handlers and the matcher stay as they were.
            Some((g, h)) if groups[g]["hooks"].as_array().is_some_and(|list| list.len() == 1) => {
                groups[g] = entry.clone();
                (g, h)
            }
            Some((g, h)) => {
                groups[g]["hooks"][h] = entry["hooks"][0].clone();
                (g, h)
            }
            None => {
                groups.push(entry.clone());
                (groups.len() - 1, 0)
            }
        };
        kept.insert(((*event).to_string(), place.0, place.1));
    }

    let events: Vec<String> = hooks.keys().cloned().collect();
    for event in events {
        let Some(groups) = hooks.get_mut(&event).and_then(serde_json::Value::as_array_mut) else {
            continue;
        };
        // Only what removing ours emptied goes: a group or an event someone left empty keeps its
        // slot, or everything after it would move and lose its approval too.
        let before = groups.len();
        let mut g = 0;
        groups.retain_mut(|group| {
            let here = g;
            g += 1;
            let Some(list) = group.get_mut("hooks").and_then(serde_json::Value::as_array_mut) else {
                return true;
            };
            let had = list.len();
            let mut h = 0;
            list.retain(|hook| {
                let at = h;
                h += 1;
                !is_ours(hook) || kept.contains(&(event.clone(), here, at))
            });
            list.len() == had || !list.is_empty()
        });
        if groups.is_empty() && groups.len() < before {
            hooks.remove(&event);
        }
    }
}

#[tauri::command]
fn bridge_health() -> bool {
    standalone_bridge::bridge_health()
}

/// Mail rooms and how much is waiting in each, so a session card can show that a
/// message arrived without the webview holding the ingest token.
#[tauri::command]
fn mail_rooms(broker: tauri::State<'_, broker::BrokerState>) -> Result<Vec<standalone_bridge::MailRoom>, String> {
    standalone_bridge::mail_rooms(&broker.secret()?)
}

/// Which sync room a session is in, so its panel can show the room instead of the
/// buttons that would put it in one.
#[tauri::command]
fn sync_room(broker: tauri::State<'_, broker::BrokerState>, conversation_id: String) -> Result<standalone_bridge::SyncRoom, String> {
    standalone_bridge::sync_room(&conversation_id, &broker.secret()?)
}

#[tauri::command]
fn sync_create(broker: tauri::State<'_, broker::BrokerState>, conversation_id: String) -> Result<standalone_bridge::SyncRoom, String> {
    standalone_bridge::sync_create(&conversation_id, &broker.secret()?)
}

/// Off the main thread: a closed room's Discord reader is stopped and waited for (#377).
#[tauri::command]
async fn sync_close(app: tauri::AppHandle, code: String, conversation_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let secret = app.state::<broker::BrokerState>().secret()?;
        app.state::<discord::DiscordState>()
            .room_closed(&code, || standalone_bridge::sync_close(&code, &conversation_id, &secret))
    })
    .await
    .map_err(|error| format!("Closing the room did not finish: {error}"))?
}

#[tauri::command]
fn sync_issue_join_code(broker: tauri::State<'_, broker::BrokerState>, code: String, conversation_id: String) -> Result<String, String> {
    standalone_bridge::sync_issue_join_code(&code, &conversation_id, &broker.secret()?)
}

/// Every name the person has given a session, keyed by conversation id.
#[tauri::command]
fn session_names() -> Result<serde_json::Value, String> {
    standalone_bridge::session_names()
}

/// Whether Codex will run Gyredeck's hooks — `approved`, `untrusted`, `modified`,
/// `disabled` or `unknown`, as Codex's own app-server reports it.
///
/// Async so the couple of seconds it takes to start Codex's app-server and ask are spent
/// off the main thread; the window would otherwise freeze while Settings opens.
#[tauri::command]
async fn codex_hook_trust() -> Result<serde_json::Value, String> {
    tauri::async_runtime::spawn_blocking(standalone_bridge::codex_hook_trust)
        .await
        .map_err(|error| format!("Hook trust check did not finish: {error}"))?
}

/// Name a session, or clear the name with an empty string. Answers with what was kept,
/// which is not always what was typed — it is trimmed, flattened and capped.
#[tauri::command]
fn set_session_name(conversation_id: String, name: String) -> Result<Option<String>, String> {
    standalone_bridge::set_session_name(&conversation_id, &name)
}

/// The heavy-run slot and its queue, for the Settings row (#223).
#[tauri::command]
fn heavy_status() -> Result<serde_json::Value, String> {
    standalone_bridge::heavy_status()
}

/// Stop the run holding the heavy-run slot, named by the holder id the person saw. Answers
/// "stopping", "freed" (a reservation that had run nothing) or "none".
#[tauri::command]
fn heavy_stop(holder_id: String, broker: tauri::State<'_, broker::BrokerState>) -> Result<String, String> {
    standalone_bridge::heavy_stop(&holder_id, &broker.secret()?)
}

/// Take a waiting run out of the heavy-run line, named by the queue entry id the person saw.
#[tauri::command]
fn heavy_remove(entry_id: String, broker: tauri::State<'_, broker::BrokerState>) -> Result<(), String> {
    standalone_bridge::heavy_remove(&entry_id, &broker.secret()?)
}

/// The heavy commands the app observes outside the helper (#245): the defaults, and the
/// person's own.
#[tauri::command]
fn heavy_patterns(watch: tauri::State<'_, heavy_watch::HeavyWatchState>) -> serde_json::Value {
    watch.listing()
}

/// Replace the person's own heavy patterns; answers the listing as it now stands.
#[tauri::command]
fn set_heavy_patterns(patterns: Vec<String>, watch: tauri::State<'_, heavy_watch::HeavyWatchState>) -> Result<serde_json::Value, String> {
    watch.set(&patterns)
}

/// Discord as Settings → Permission → Remote access shows it (#199).
#[tauri::command]
fn discord_status(discord: tauri::State<'_, discord::DiscordState>) -> discord::DiscordStatus {
    discord.status()
}

/// Keep a bot token in the Keychain and (re)start the connector with it. Off the main thread:
/// stopping a running connector waits for it.
#[tauri::command]
async fn discord_set_token(app: tauri::AppHandle, token: String) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = app.state::<broker::BrokerState>().secret().ok();
        app.state::<discord::DiscordState>().set_token(&token, word.as_deref())
    })
        .await
        .map_err(|error| format!("Saving the token did not finish: {error}"))?
}

#[tauri::command]
fn discord_set_forum(discord: tauri::State<'_, discord::DiscordState>, forum_id: String) -> Result<discord::DiscordStatus, String> {
    discord.set_forum(&forum_id)
}

/// A fresh six-digit code the owner sends the bot in a direct message.
#[tauri::command]
fn discord_start_pairing(discord: tauri::State<'_, discord::DiscordState>) -> Result<String, String> {
    discord.start_pairing()
}

/// Restart the connector now, rooms left open (#459).
#[tauri::command]
async fn discord_reconnect(app: tauri::AppHandle) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().reconnect())
        .await
        .map_err(|error| format!("Reconnecting Discord did not finish: {error}"))?
}

/// Stop the connector and forget its token, forum and owner. Posts already made stay.
#[tauri::command]
async fn discord_remove(app: tauri::AppHandle) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = app.state::<broker::BrokerState>().secret().ok();
        app.state::<discord::DiscordState>().remove(word.as_deref())
    })
    .await
    .map_err(|error| format!("Removing Discord did not finish: {error}"))?
}

/// Follow a room this app founded on Discord.
#[tauri::command]
async fn discord_connect(app: tauri::AppHandle, code: String) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = app.state::<broker::BrokerState>().secret()?;
        app.state::<discord::DiscordState>().connect(&code, &word)
    })
    .await
    .map_err(|error| format!("Connecting the room did not finish: {error}"))?
}

#[tauri::command]
async fn discord_disconnect(app: tauri::AppHandle, code: String) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = app.state::<broker::BrokerState>().secret().ok();
        app.state::<discord::DiscordState>().disconnect(&code, word.as_deref())
    })
    .await
    .map_err(|error| format!("Disconnecting the room did not finish: {error}"))?
}

/// The approval code (#207). Each asks the Keychain, so each runs off the main thread.
#[tauri::command]
async fn discord_approvals(app: tauri::AppHandle) -> Result<discord::ApprovalState, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().approvals_state())
        .await
        .map_err(|error| format!("Reading the approval code did not finish: {error}"))?
}

/// A new secret, shown once as a QR code; the saved one is deleted first.
#[tauri::command]
async fn discord_approvals_setup(app: tauri::AppHandle) -> Result<discord::ApprovalSetup, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().setup_approvals())
        .await
        .map_err(|error| format!("Setting up the approval code did not finish: {error}"))?
}

#[tauri::command]
async fn discord_approvals_confirm(app: tauri::AppHandle, code: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().confirm_approvals(&code))
        .await
        .map_err(|error| format!("Checking the code did not finish: {error}"))?
}

#[tauri::command]
async fn discord_approvals_unlock(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().unlock_approvals())
        .await
        .map_err(|error| format!("Unlocking approvals did not finish: {error}"))?
}

#[tauri::command]
async fn discord_approvals_remove(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<discord::DiscordState>().remove_approvals())
        .await
        .map_err(|error| format!("Removing multi-factor authentication did not finish: {error}"))?
}

/// Take the Discord member out of a room again after a leave the bridge refused. Needs only
/// the broker's word, so it works after Remove, with no token kept.
#[tauri::command]
async fn discord_retry_leave(app: tauri::AppHandle, code: String) -> Result<discord::DiscordStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let word = app.state::<broker::BrokerState>().secret()?;
        app.state::<discord::DiscordState>().disconnect(&code, Some(&word))
    })
    .await
    .map_err(|error| format!("Leaving the room did not finish: {error}"))?
}

#[tauri::command]
fn sync_join(broker: tauri::State<'_, broker::BrokerState>, code: String, conversation_id: String) -> Result<standalone_bridge::SyncRoom, String> {
    standalone_bridge::sync_join(&code, &conversation_id, &broker.secret()?)
}

#[tauri::command]
fn sync_leave(broker: tauri::State<'_, broker::BrokerState>, code: String, conversation_id: String) -> Result<(), String> {
    standalone_bridge::sync_leave(&code, &conversation_id, &broker.secret()?)
}

#[tauri::command]
fn get_bridge_port() -> u16 {
    standalone_bridge::configured_bridge_port()
}

#[tauri::command]
fn set_bridge_port(
    state: tauri::State<'_, StandaloneBridgeState>,
    port: u16,
) -> Result<(), String> {
    if port < 1024 {
        return Err("Port must be between 1024 and 65535".to_string());
    }
    if !standalone_bridge::port_available_for_bridge(port) {
        return Err(format!("Port {port} is already in use by another process"));
    }
    standalone_bridge::write_configured_port(port)?;
    // The rules name the endpoint, so leaving them behind would silently stop matching.
    // The bridge still moves when one cannot be rewritten; the failure is reported rather
    // than swallowed, and the next look at Settings tries again.
    let failed: Vec<String> = [SyncReplyAgent::Claude, SyncReplyAgent::Agy]
        .into_iter()
        .filter(|agent| agent.rules_follow_port(agent.wanted(), agent.hook_installed(), agent.rules_in_file()))
        .filter_map(|agent| agent.write(true).err())
        .collect();
    port_change_result(port, state.restart(), failed)
}

/// Both failures are reported: a bridge that would not restart does not hide rules that
/// were not rewritten (#267).
fn port_change_result(port: u16, restarted: Result<(), String>, failed: Vec<String>) -> Result<(), String> {
    if failed.is_empty() {
        return restarted;
    }
    let rules = format!("the rules that let agents answer rooms were not updated: {}", failed.join("; "));
    Err(match restarted {
        Ok(()) => format!("Port {port} is set, but {rules}"),
        Err(error) => format!("{error}; and {rules}"),
    })
}

/// Whether the app is set to start when the machine is unlocked.
///
/// Read from the launch agent rather than remembered: it is a fact about the system,
/// and a person can change it in System Settings without telling the app. A value cached
/// here would go on claiming whatever it was told last — the same way the notification
/// permission did until it stopped being remembered.
#[tauri::command]
fn launch_at_login_enabled(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch()
        .is_enabled()
        .map_err(|error| format!("Could not read the login item: {error}"))
}

#[tauri::command]
fn set_launch_at_login(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    let outcome = if enabled {
        manager.enable()
    } else {
        manager.disable()
    };
    outcome.map_err(|error| {
        format!(
            "Could not {} launching at login: {error}",
            if enabled { "enable" } else { "disable" }
        )
    })?;
    // Answered from the system again rather than echoing the request, so the switch
    // shows what is true rather than what was asked for.
    manager
        .is_enabled()
        .map_err(|error| format!("Could not confirm the login item: {error}"))
}

#[tauri::command]
fn set_keep_awake(state: tauri::State<'_, KeepAwakeState>, active: bool, enabled: bool, page: u64, seq: u64) -> Result<keep_awake::Held, String> {
    state.set_active(enabled, active, (page, seq))
}

/// The page's number for its keep-awake calls, asked once per load (#211).
#[tauri::command]
fn keep_awake_page(state: tauri::State<'_, KeepAwakeState>) -> Result<u64, String> {
    state.new_page()
}

/// The session-event registry lives in the app's data folder, not localStorage (#280).
fn session_store_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path().app_data_dir().map_err(|error| format!("no app data folder: {error}"))
}

#[tauri::command]
fn session_registry_load(
    app: tauri::AppHandle,
    state: tauri::State<'_, session_store::SessionStoreState>,
) -> Result<session_store::Loaded, String> {
    Ok(session_store::load(&session_store_dir(&app)?, &state))
}

#[tauri::command]
fn session_registry_save(
    app: tauri::AppHandle,
    state: tauri::State<'_, session_store::SessionStoreState>,
    registry: Value,
) -> Result<u64, String> {
    session_store::save(&session_store_dir(&app)?, &state, &registry)
}

/// The app's rewritten caches live in files too, not localStorage (#300).
#[tauri::command]
fn app_file_load(
    app: tauri::AppHandle,
    state: tauri::State<'_, app_files::AppFilesState>,
    name: String,
) -> Result<app_files::Loaded, String> {
    app_files::load(&app_files::dir_in(&session_store_dir(&app)?), &state, &name)
}

#[tauri::command]
fn app_file_save(
    app: tauri::AppHandle,
    state: tauri::State<'_, app_files::AppFilesState>,
    name: String,
    text: String,
) -> Result<(), String> {
    app_files::save(&app_files::dir_in(&session_store_dir(&app)?), &state, &name, &text)
}

/// Hands each usage reading to the bridge, so agents in a room can be told when their own
/// limit runs low and can ask for it (#158). Best effort: a bridge that is down misses one
/// reading, and the next refresh carries it.
fn relay_usage(snapshot: &CodexUsageSnapshot, account: Option<&str>) {
    if let Ok(body) = serde_json::to_string(&relay_body(
        snapshot,
        account,
        local_usage::settings().refresh,
    )) {
        let _ = standalone_bridge::bridge_request("POST", "/usage", Some(body));
    }
}

/// The snapshot, plus what only the bridge needs: whose reading it is (a short tag, never
/// the id) and the interval it was taken at, which bounds when the bridge calls it stale.
fn relay_body(snapshot: &CodexUsageSnapshot, account: Option<&str>, refresh: Duration) -> Value {
    let mut body = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    if let Some(object) = body.as_object_mut() {
        if let Some(account) = account {
            object.insert("account".to_string(), Value::String(account.to_string()));
        }
        object.insert("refreshMs".to_string(), Value::from(refresh.as_millis() as u64));
    }
    body
}

/// The interval and display mode the panel uses; the chooser and the bridge read them
/// from here (#398).
#[tauri::command]
fn usage_settings_set(refresh_ms: Value, usage_mode: Value) {
    local_usage::set_settings(local_usage::settings_from(&refresh_ms, &usage_mode));
}

#[tauri::command]
async fn codex_usage() -> Result<CodexUsageSnapshot, String> {
    tauri::async_runtime::spawn_blocking(|| codex_refresh().map(|(snapshot, _)| snapshot))
        .await
        .map_err(|error| format!("Codex usage task failed: {error}"))?
}

/// The last reading each provider's refresh answered, for `/usage` to show — marked as not
/// current — when a later refresh fails (#396).
static LAST_USAGE: OnceLock<Mutex<HashMap<&'static str, CodexUsageSnapshot>>> = OnceLock::new();

/// Claude's usage endpoint answers 429 when asked faster than about every 3 minutes
/// (features/usage/settings.ts), and a 429 holds back the next refresh too. `/usage` asks
/// off the panel's schedule, so an account answered less than this long ago, by the wall
/// clock (it runs on through sleep), is answered from that reading instead of being asked
/// again, whichever path asks (#396 audit M2, round 2 M1 and S1).
const CLAUDE_MIN_ASK_GAP: Duration = Duration::from_secs(180);
static CLAUDE_ANSWERED_AT: OnceLock<Mutex<HashMap<String, SystemTime>>> = OnceLock::new();

fn claude_answered_within(fingerprint: &str, gap: Duration, now: SystemTime) -> bool {
    CLAUDE_ANSWERED_AT
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|guard| guard.get(fingerprint).copied())
        .and_then(|at| now.duration_since(at).ok())
        .is_some_and(|since| since < gap)
}

fn note_claude_answered(fingerprint: String, now: SystemTime) {
    if let Ok(mut guard) = CLAUDE_ANSWERED_AT.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        guard.insert(fingerprint, now);
    }
}

/// Whether a snapshot carries any numbers, rather than a status line alone.
pub(crate) fn has_usage_numbers(snapshot: &CodexUsageSnapshot) -> bool {
    snapshot.lines.iter().any(|line| matches!(line, CodexMetricLine::Progress { .. }))
}

fn last_usage(provider: &str) -> Option<CodexUsageSnapshot> {
    LAST_USAGE.get_or_init(|| Mutex::new(HashMap::new())).lock().ok().and_then(|guard| guard.get(provider).cloned())
}

/// One provider's refresh as the panel and `/usage` both take it (#396): the snapshot and
/// whether it was read just now, remembered as that provider's last reading.
fn remember_usage(provider: &'static str, refreshed: Result<(CodexUsageSnapshot, bool), String>) -> Result<(CodexUsageSnapshot, bool), String> {
    if let Ok((snapshot, _)) = &refreshed {
        // A placeholder with no numbers is never kept as a last reading (#396 audit S6).
        if has_usage_numbers(snapshot) {
            if let Ok(mut guard) = LAST_USAGE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
                guard.insert(provider, snapshot.clone());
            }
        }
    }
    refreshed
}

/// Every provider refreshed now, in parallel, each with its last reading when the refresh
/// failed (#396). The same refreshes the panel runs, relayed the same way.
fn refresh_all_usage() -> Vec<discord::UsageRefresh> {
    refresh_usage_from(&[("claude", "Claude Code", claude_refresh_on_demand), ("codex", "Codex", codex_refresh), ("agy", "Antigravity", agy_refresh)])
}

type UsageRun = (&'static str, &'static str, fn() -> Result<(CodexUsageSnapshot, bool), String>);

fn refresh_usage_from(runs: &[UsageRun]) -> Vec<discord::UsageRefresh> {
    let handles: Vec<_> = runs.iter().map(|&(id, display, run)| (id, display, std::thread::spawn(run))).collect();
    handles
        .into_iter()
        .map(|(id, display, handle)| {
            let refreshed = handle.join().unwrap_or_else(|_| Err(format!("{display} usage task failed")));
            let answered_now = matches!(&refreshed, Ok((snapshot, fresh)) if *fresh || has_usage_numbers(snapshot));
            let last = if answered_now { None } else { last_usage(id) };
            discord::UsageRefresh { display: display.to_string(), refreshed, last }
        })
        .collect()
}

fn codex_refresh() -> Result<(CodexUsageSnapshot, bool), String> {
    remember_usage("codex", {
        let auth_candidates = load_codex_auth_candidates()?;
        let account_id = auth_candidates.first().and_then(|auth_state| {
            auth_state.auth.tokens.as_ref().and_then(|tokens| tokens.account_id.clone())
        });
        let base = auth_candidates.first().and_then(read_codex_last_good);
        let account = account_id.clone();
        let local = move |_: &CodexUsageSnapshot, now| {
            let home = codex_home().ok()?;
            local_usage::codex_local(&home, account.as_deref(), now)
        };
        local_usage::choose(
            local,
            base,
            auth_candidates.first().and_then(codex_reading_tag),
            local_usage::settings().refresh,
            agy_statusline::unix_now,
            || codex_usage_blocking(auth_candidates),
        )
        .map(|reading| relay_if_fresh(reading, relay_usage))
    })
}

/// Gyredeck only reads the CLI's login and never renews it: a refresh token is single-use,
/// so one spent here logs out the `codex` that still holds it (#361). An expired login answers
/// with the last good reading, marked, until the CLI writes a new one.
fn codex_usage_blocking(auth_candidates: Vec<CodexAuthState>) -> Result<UsageReading, String> {
    let client = usage_client("Codex")?;

    let mut expired = None;
    for auth_state in auth_candidates {
        if codex_access_token_expired(&auth_state) {
            expired.get_or_insert(auth_state);
            continue;
        }

        match fetch_codex_usage_snapshot(&client, &auth_state) {
            Ok(snapshot) => return Ok(fresh_codex_reading(&auth_state, snapshot)),
            Err(CodexUsageFetchError::Auth) => {
                // The CLI may have written a new login since this one was read.
                if let Ok(reread) = reload_codex_auth_source(&auth_state) {
                    if codex_auth_fingerprint(&reread) != codex_auth_fingerprint(&auth_state) {
                        match fetch_codex_usage_snapshot(&client, &reread) {
                            Ok(snapshot) => return Ok(fresh_codex_reading(&reread, snapshot)),
                            Err(CodexUsageFetchError::Auth) => {}
                            Err(error) => return Err(format_codex_usage_error(error)),
                        }
                    }
                }
                expired.get_or_insert(auth_state);
            }
            Err(error) => return Err(format_codex_usage_error(error)),
        }
    }

    match expired {
        Some(auth_state) => expired_login_reading(read_codex_last_good(&auth_state), codex_reading_tag(&auth_state), "Codex", "codex"),
        None => Err("Codex session expired. Run `codex` to log in again.".to_string()),
    }
}

fn fresh_codex_reading(auth_state: &CodexAuthState, snapshot: CodexUsageSnapshot) -> UsageReading {
    if let Ok(mut guard) = CODEX_LAST_GOOD_USAGE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
        guard.insert(codex_auth_fingerprint(auth_state), snapshot.clone());
    }
    UsageReading { snapshot, fresh: true, account: codex_reading_tag(auth_state) }
}

/// Whose a reading is (#398). Every reading carries the tag of the login that answered,
/// kept ones too: with several logins, the answer can come from a later one than the
/// login the local reading was matched to.
fn codex_reading_tag(auth_state: &CodexAuthState) -> Option<String> {
    auth_state
        .auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.account_id.as_deref())
        .map(local_usage::account_tag)
}

fn claude_reading_tag(auth: &ClaudeAuthState) -> Option<String> {
    Some(local_usage::account_tag(&claude_auth_fingerprint(auth)))
}

fn read_codex_last_good(auth_state: &CodexAuthState) -> Option<CodexUsageSnapshot> {
    CODEX_LAST_GOOD_USAGE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|guard| guard.get(&codex_auth_fingerprint(auth_state)).cloned())
}

/// The last good reading, marked as kept and never relayed, or an error when there is none.
fn expired_login_reading(
    kept: Option<CodexUsageSnapshot>,
    account: Option<String>,
    name: &str,
    cli: &str,
) -> Result<UsageReading, String> {
    let Some(mut snapshot) = kept else {
        return Err(format!("{name} login expired. Run `{cli}` to renew it."));
    };
    snapshot.lines.push(CodexMetricLine::Text {
        label: "Status".to_string(),
        value: format!("Login expired; showing last good values. Run `{cli}` to renew it."),
    });
    Ok(UsageReading { snapshot, fresh: false, account })
}

fn fetch_codex_usage_snapshot(
    client: &reqwest::blocking::Client,
    auth_state: &CodexAuthState,
) -> Result<CodexUsageSnapshot, CodexUsageFetchError> {
    let (usage, headers) = fetch_codex_usage(client, auth_state)?;
    let reset_credits = fetch_codex_reset_credits_best_effort(client, auth_state);
    let mut snapshot = build_codex_usage_snapshot(usage, &headers, reset_credits.as_ref());
    append_codex_local_usage(&mut snapshot, auth_state);
    Ok(snapshot)
}

fn format_codex_usage_error(error: CodexUsageFetchError) -> String {
    match error {
        CodexUsageFetchError::Auth => {
            "Codex session expired. Run `codex` to log in again.".to_string()
        }
        CodexUsageFetchError::RateLimited(_) => {
            "Codex usage is rate limited. Try again shortly.".to_string()
        }
        CodexUsageFetchError::Other(message) => message,
    }
}

#[tauri::command]
async fn agy_usage() -> Result<CodexUsageSnapshot, String> {
    tauri::async_runtime::spawn_blocking(|| agy_refresh().map(|(snapshot, _)| snapshot))
        .await
        .map_err(|error| format!("Antigravity usage task failed: {error}"))?
}

fn agy_refresh() -> Result<(CodexUsageSnapshot, bool), String> {
    remember_usage("agy", (|| {
        let stale_after = local_usage::settings().refresh;
        let status = agy_statusline::AgyStatusLinePaths::agy_from_home().ok().and_then(|paths| {
            agy_statusline::read_reading(&paths.payload(), agy_statusline::unix_now(), stale_after)
        });
        // The status line comes first: the fallback reads agy's token from the Keychain (#230).
        match agy_statusline::choose_usage(status, agy_usage_fallback)? {
            agy_statusline::AgyUsage::StatusLine(reading) => {
                agy_statusline::relay_if_fresh(&reading, |snapshot| relay_usage(snapshot, None));
                Ok((reading.snapshot, !reading.stale))
            }
            agy_statusline::AgyUsage::Fallback(snapshot) => {
                relay_usage(&snapshot, None);
                Ok((snapshot, true))
            }
        }
    })())
}

/// The language server and the cloud path, both of which need agy's credentials. Reached
/// only when agy's status line has nothing fresh (#230).
fn agy_usage_fallback() -> Result<CodexUsageSnapshot, String> {
    if let Some(snapshot) = probe_antigravity_ls_usage() {
        return Ok(snapshot);
    }

    let client = usage_client("Antigravity")?;
    let mut has_local_credentials = false;
    // Read only, never renewed: renewing is agy's own job (#361, as for Claude and Codex).
    if let Some(auth) = load_antigravity_auth() {
        has_local_credentials = true;
        if let Ok(Some(snapshot)) = fetch_antigravity_cloud_snapshot(&client, &auth) {
            return Ok(snapshot);
        }
    }

    if !discover_antigravity_ls_processes().is_empty() {
        return Err(if has_local_credentials {
            "Agy is running, but its local session did not return usage. Check that Agy is signed in, then refresh.".to_string()
        } else {
            "Agy is running, but its session is not signed in. Sign in to Agy or Antigravity, then refresh.".to_string()
        });
    }
    // Nothing is running and the cloud endpoint answered without quota in it. Waiting
    // does not help — that combination means either no active plan, or simply that the
    // numbers only exist while a local session is up. Starting one is the actionable
    // half, so say that rather than "try again shortly".
    Err(if has_local_credentials {
        "Antigravity usage needs a running session. Start `agy` or Antigravity and refresh — signed-in credentials alone do not return quota.".to_string()
    } else {
        "Antigravity usage unavailable. Start `agy` or Antigravity, then refresh.".to_string()
    })
}

#[tauri::command]
async fn claude_usage() -> Result<CodexUsageSnapshot, String> {
    tauri::async_runtime::spawn_blocking(|| claude_refresh().map(|(snapshot, _)| snapshot))
        .await
        .map_err(|error| format!("Claude usage task failed: {error}"))?
}

fn claude_refresh() -> Result<(CodexUsageSnapshot, bool), String> {
    claude_refresh_with(true)
}

/// Claude for `/usage`: the history it would wait on is never shown, so it is not read
/// (#396 audit S3).
fn claude_refresh_on_demand() -> Result<(CodexUsageSnapshot, bool), String> {
    claude_refresh_with(false)
}

fn claude_refresh_with(history: bool) -> Result<(CodexUsageSnapshot, bool), String> {
    remember_usage("claude", {
        let candidates = load_claude_auth_candidates();
        let first = candidates.iter().find(|auth| claude_can_fetch_live_usage(auth));
        let base = first.and_then(read_claude_last_good);
        let account = first.and_then(claude_reading_tag);
        let local = |reference: &CodexUsageSnapshot, now| {
            let paths = agy_statusline::StatusLinePaths::claude_from_home().ok()?;
            local_usage::claude_local_latest(&paths.dir, &claude_config_dir()?, Some(reference), now)
        };
        local_usage::choose(
            local,
            base,
            account,
            local_usage::settings().refresh,
            agy_statusline::unix_now,
            || claude_usage_blocking(candidates),
        )
        .map(|mut reading| {
            if history {
                append_claude_local_usage(&mut reading.snapshot);
            }
            relay_if_fresh(reading, relay_usage)
        })
    })
}

/// A usage answer, and whether it was read just now or kept: from before a 429, or from
/// before the login expired.
struct UsageReading {
    snapshot: CodexUsageSnapshot,
    fresh: bool,
    /// Whose reading it is, as a short tag the bridge keys its comparison on (#398).
    account: Option<String>,
}

/// A reading kept from before a 429 is not news. Relayed, it reached the bridge as a fresh
/// one, so the numbers froze there and a limit crossing 10 % while they were frozen was
/// never announced (#192).
fn relay_if_fresh(
    reading: UsageReading,
    relay: impl FnOnce(&CodexUsageSnapshot, Option<&str>),
) -> (CodexUsageSnapshot, bool) {
    if reading.fresh {
        relay(&reading.snapshot, reading.account.as_deref());
    }
    (reading.snapshot, reading.fresh)
}

/// Seconds left before this account may be asked again, if it was told to wait.
fn claude_retry_remaining(auth: &ClaudeAuthState, now: Instant) -> Option<u64> {
    let guard = CLAUDE_RETRY_NOT_BEFORE.get_or_init(|| Mutex::new(HashMap::new())).lock().ok()?;
    let not_before = *guard.get(&claude_auth_fingerprint(auth))?;
    let left = not_before.checked_duration_since(now)?;
    (!left.is_zero()).then(|| left.as_secs().max(1))
}

/// Remember a 429 and hand back the kept reading, which is never fresh.
fn claude_rate_limited_reading(
    auth: &ClaudeAuthState,
    retry_after_seconds: Option<u64>,
    now: Instant,
) -> UsageReading {
    // Honoured as sent. Only a wait the clock cannot even represent (a u64 parse of a
    // nonsense header) falls back, rather than overflowing (#192 audit).
    let asked = retry_after_seconds.unwrap_or(CLAUDE_RETRY_FALLBACK_SECONDS);
    let (wait, not_before) = match now.checked_add(Duration::from_secs(asked)) {
        Some(not_before) => (asked, Some(not_before)),
        None => (
            CLAUDE_RETRY_FALLBACK_SECONDS,
            now.checked_add(Duration::from_secs(CLAUDE_RETRY_FALLBACK_SECONDS)),
        ),
    };
    if let Some(not_before) = not_before {
        if let Ok(mut guard) = CLAUDE_RETRY_NOT_BEFORE.get_or_init(|| Mutex::new(HashMap::new())).lock() {
            guard.insert(claude_auth_fingerprint(auth), not_before);
        }
    }
    UsageReading {
        snapshot: claude_rate_limited_snapshot(auth, Some(wait)),
        fresh: false,
        account: claude_reading_tag(auth),
    }
}

fn claude_usage_blocking(candidates: Vec<ClaudeAuthState>) -> Result<UsageReading, String> {
    if candidates.is_empty() {
        return Err("Claude Code auth not found. Run `claude` to log in.".to_string());
    }
    let client = usage_client("Claude Code")?;
    let mut last_error = None;
    let mut expired = None;

    for auth in candidates {
        if !claude_can_fetch_live_usage(&auth) {
            last_error =
                Some("Re-login for live usage. Run `claude` and sign in again.".to_string());
            continue;
        }

        match claude_gate(&auth, Instant::now()) {
            ClaudeGate::Expired => {
                expired.get_or_insert(auth);
                continue;
            }
            ClaudeGate::Wait(wait) => {
                return Ok(UsageReading {
                    snapshot: claude_rate_limited_snapshot(&auth, Some(wait)),
                    fresh: false,
                    account: claude_reading_tag(&auth),
                });
            }
            ClaudeGate::Ask => {}
        }
        if let Some(reading) = claude_recent_answer(&auth, SystemTime::now()) {
            return Ok(reading);
        }

        match fetch_claude_usage(&client, &auth) {
            Ok(usage) => return Ok(fresh_claude_reading(&auth, usage)),
            Err(CodexUsageFetchError::Auth) => {
                // The CLI may have written a new login since this one was read.
                if let Ok(reread) = reload_claude_auth_source(&auth) {
                    if claude_auth_fingerprint(&reread) != claude_auth_fingerprint(&auth) {
                        match fetch_claude_usage(&client, &reread) {
                            Ok(usage) => return Ok(fresh_claude_reading(&reread, usage)),
                            Err(CodexUsageFetchError::Auth) => {}
                            Err(CodexUsageFetchError::RateLimited(retry_after)) => {
                                return Ok(claude_rate_limited_reading(&reread, retry_after, Instant::now()));
                            }
                            Err(CodexUsageFetchError::Other(message)) => {
                                last_error = Some(message);
                                continue;
                            }
                        }
                    }
                }
                expired.get_or_insert(auth);
            }
            Err(CodexUsageFetchError::RateLimited(retry_after)) => {
                return Ok(claude_rate_limited_reading(&auth, retry_after, Instant::now()));
            }
            Err(CodexUsageFetchError::Other(message)) => last_error = Some(message),
        }
    }

    if let Some(auth) = expired {
        return expired_login_reading(read_claude_last_good(&auth), claude_reading_tag(&auth), "Claude Code", "claude");
    }
    Err(last_error.unwrap_or_else(|| {
        "Claude Code usage unavailable. Run `claude` to log in again.".to_string()
    }))
}

#[derive(Debug, PartialEq)]
enum ClaudeGate {
    Expired,
    Wait(u64),
    Ask,
}

/// What to do before asking. Expiry comes first: renewing is the CLI's job alone (#361, as for
/// Codex above), and a login that expired inside a long Retry-After must say so rather than
/// keep saying "rate limited" until the wait ends (#361 audit).
fn claude_gate(auth: &ClaudeAuthState, now: Instant) -> ClaudeGate {
    if claude_token_expired(auth) {
        return ClaudeGate::Expired;
    }
    // Before any call: waiting means asking nothing.
    match claude_retry_remaining(auth, now) {
        Some(wait) => ClaudeGate::Wait(wait),
        None => ClaudeGate::Ask,
    }
}

fn claude_recent_answer(auth: &ClaudeAuthState, now: SystemTime) -> Option<UsageReading> {
    if !claude_answered_within(&claude_auth_fingerprint(auth), CLAUDE_MIN_ASK_GAP, now) {
        return None;
    }
    read_claude_last_good(auth).map(|snapshot| UsageReading { snapshot, fresh: true, account: claude_reading_tag(auth) })
}

fn fresh_claude_reading(auth: &ClaudeAuthState, usage: Value) -> UsageReading {
    note_claude_answered(claude_auth_fingerprint(auth), SystemTime::now());
    UsageReading {
        snapshot: store_claude_last_good(auth, build_claude_usage_snapshot(usage, auth)),
        fresh: true,
        account: claude_reading_tag(auth),
    }
}

#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err("Only http(s) URLs can be opened".to_string());
    }

    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(trimmed);
        command
    };

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/C", "start", "", trimmed]);
        command
    };

    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(trimmed);
        command
    };

    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Failed to open link: {error}"))
}

#[derive(Debug)]
enum CodexUsageFetchError {
    Auth,
    RateLimited(Option<u64>),
    Other(String),
}

fn load_codex_auth_candidates() -> Result<Vec<CodexAuthState>, String> {
    let mut candidates = Vec::new();
    let mut api_key_auth_state: Option<CodexAuthState> = None;

    for path in codex_auth_paths()? {
        if !path.exists() {
            continue;
        }

        let text = fs::read_to_string(&path).map_err(|error| {
            format!("Failed to read Codex auth file {}: {error}", path.display())
        })?;
        if let Some(auth) = parse_codex_auth_payload(&text) {
            if has_codex_oauth_token(&auth) {
                candidates.push(CodexAuthState {
                    auth: auth.clone(),
                    source: CodexAuthSource::File(path.clone()),
                });
            }
            if has_codex_api_key(&auth) && api_key_auth_state.is_none() {
                api_key_auth_state = Some(CodexAuthState {
                    auth,
                    source: CodexAuthSource::File(path),
                });
            }
        }
    }

    if let Some(auth) = load_codex_auth_from_keychain() {
        candidates.push(CodexAuthState {
            auth,
            source: CodexAuthSource::Keychain(CODEX_KEYCHAIN_SERVICE.to_string()),
        });
    }

    if let Some(auth_state) = api_key_auth_state {
        candidates.push(auth_state);
    }

    if candidates.is_empty() {
        Err("Codex auth not found. Run `codex` to authenticate.".to_string())
    } else {
        Ok(candidates)
    }
}

fn codex_auth_paths() -> Result<Vec<PathBuf>, String> {
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let trimmed = codex_home.trim();
        if !trimmed.is_empty() {
            return Ok(vec![PathBuf::from(trimmed).join("auth.json")]);
        }
    }

    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(vec![
        PathBuf::from(&home)
            .join(".config")
            .join("codex")
            .join("auth.json"),
        PathBuf::from(home).join(".codex").join("auth.json"),
    ])
}

fn load_codex_auth_from_keychain() -> Option<CodexAuthFile> {
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("security")
            .args(["find-generic-password", "-s", CODEX_KEYCHAIN_SERVICE, "-w"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8(output.stdout).ok()?;
        parse_codex_auth_payload(text.trim()).filter(has_codex_auth_token)
    }

    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn parse_codex_auth_payload(text: &str) -> Option<CodexAuthFile> {
    serde_json::from_str::<CodexAuthFile>(text)
        .ok()
        .or_else(|| {
            decode_hex_utf8(text)
                .and_then(|decoded| serde_json::from_str::<CodexAuthFile>(&decoded).ok())
        })
}

fn decode_hex_utf8(text: &str) -> Option<String> {
    let hex = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.chars().all(|char| char.is_ascii_hexdigit()) {
        return None;
    }

    let bytes = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    String::from_utf8(bytes).ok()
}

fn has_codex_auth_token(auth: &CodexAuthFile) -> bool {
    has_codex_oauth_token(auth) || has_codex_api_key(auth)
}

fn has_codex_oauth_token(auth: &CodexAuthFile) -> bool {
    auth.tokens
        .as_ref()
        .and_then(|tokens| tokens.access_token.as_deref())
        .is_some_and(|token| !token.trim().is_empty())
}

fn has_codex_api_key(auth: &CodexAuthFile) -> bool {
    auth.openai_api_key
        .as_deref()
        .is_some_and(|token| !token.trim().is_empty())
}

fn codex_access_token(auth_state: &CodexAuthState) -> Result<String, String> {
    let Some(tokens) = auth_state.auth.tokens.as_ref() else {
        if auth_state
            .auth
            .openai_api_key
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
        {
            return Err("Codex usage is not available for API-key auth. Run `codex` to authenticate with ChatGPT.".to_string());
        }
        return Err("Codex OAuth token missing. Run `codex` to authenticate.".to_string());
    };

    tokens
        .access_token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "Codex access token missing. Run `codex` to authenticate.".to_string())
}

fn codex_access_token_expired(auth_state: &CodexAuthState) -> bool {
    let Some(token) = auth_state
        .auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.access_token.as_deref())
    else {
        return false;
    };
    let Some(expires_at) = jwt_expiry_seconds(token) else {
        return false;
    };
    expires_at <= time::OffsetDateTime::now_utc().unix_timestamp()
}

fn jwt_expiry_seconds(token: &str) -> Option<i64> {
    let payload = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| URL_SAFE.decode(payload))
        .ok()?;
    let payload = serde_json::from_slice::<Value>(&decoded).ok()?;
    value_to_i64(payload.get("exp"))
}

fn fetch_codex_usage(
    client: &reqwest::blocking::Client,
    auth_state: &CodexAuthState,
) -> Result<(CodexUsageEnvelope, reqwest::header::HeaderMap), CodexUsageFetchError> {
    let token = codex_access_token(auth_state).map_err(CodexUsageFetchError::Other)?;
    let mut request = client
        .get(CODEX_USAGE_URL)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json");

    if let Some(account_id) = auth_state
        .auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.account_id.as_deref())
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
    {
        request = request.header("ChatGPT-Account-Id", account_id);
    }

    let response = request.send().map_err(|error| {
        CodexUsageFetchError::Other(format_http_send_error("Codex usage", &error))
    })?;

    let status = response.status();
    let headers = response.headers().clone();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(CodexUsageFetchError::Auth);
    }
    if !status.is_success() {
        return Err(CodexUsageFetchError::Other(format!(
            "Codex usage request failed (HTTP {})",
            status.as_u16()
        )));
    }

    response
        .json::<CodexUsageEnvelope>()
        .map(|usage| (usage, headers))
        .map_err(|error| {
            CodexUsageFetchError::Other(format!("Codex usage response invalid: {error}"))
        })
}

fn fetch_codex_reset_credits_best_effort(
    client: &reqwest::blocking::Client,
    auth_state: &CodexAuthState,
) -> Option<CodexResetCreditsEnvelope> {
    let token = codex_access_token(auth_state).ok()?;
    let mut request = client
        .get(CODEX_RESET_CREDITS_URL)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("OpenAI-Beta", "codex-1")
        .header("originator", "Codex Desktop");

    if let Some(account_id) = auth_state
        .auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.account_id.as_deref())
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
    {
        request = request.header("ChatGPT-Account-Id", account_id);
    }

    let response = request.send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<CodexResetCreditsEnvelope>().ok()
}

fn reload_codex_auth_source(auth_state: &CodexAuthState) -> Result<CodexAuthState, String> {
    let auth = match &auth_state.source {
        CodexAuthSource::File(path) => {
            let text = fs::read_to_string(path).map_err(|error| {
                format!(
                    "Failed to re-read Codex auth file {}: {error}",
                    path.display()
                )
            })?;
            parse_codex_auth_payload(&text)
                .filter(has_codex_auth_token)
                .ok_or_else(|| {
                    format!(
                        "Codex auth file {} no longer contains valid credentials.",
                        path.display()
                    )
                })?
        }
        CodexAuthSource::Keychain(service) => read_keychain_password(service, None)
            .and_then(|text| parse_codex_auth_payload(&text))
            .filter(has_codex_auth_token)
            .ok_or_else(|| {
                "Codex Keychain credentials are unavailable. Run `codex` to log in again."
                    .to_string()
            })?,
    };
    Ok(CodexAuthState {
        auth,
        source: auth_state.source.clone(),
    })
}

fn codex_auth_fingerprint(auth_state: &CodexAuthState) -> String {
    let mut hasher = Sha256::new();
    if let Some(tokens) = auth_state.auth.tokens.as_ref() {
        for value in [
            &tokens.access_token,
            &tokens.refresh_token,
            &tokens.account_id,
        ] {
            hasher.update(value.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
        }
    }
    hex_lower(hasher.finalize())
}

fn build_codex_usage_snapshot(
    usage: CodexUsageEnvelope,
    headers: &reqwest::header::HeaderMap,
    reset_credits: Option<&CodexResetCreditsEnvelope>,
) -> CodexUsageSnapshot {
    let mut lines = Vec::new();
    lines.extend(codex_classified_window_lines(
        usage.rate_limit.as_ref(),
        (
            read_percent_header(headers, "x-codex-primary-used-percent"),
            read_percent_header(headers, "x-codex-secondary-used-percent"),
        ),
        CODEX_LIMIT_LABELS,
    ));
    if let Some(additional_limits) = usage.additional_rate_limits.as_ref() {
        if let Some(entry) = additional_limits
            .iter()
            .find(|entry| is_codex_spark_entry(entry))
        {
            lines.extend(codex_classified_window_lines(
                entry.rate_limit.as_ref(),
                (None, None),
                ("Spark", "Spark Weekly"),
            ));
        }
    }
    if let Some(window) = usage
        .code_review_rate_limit
        .as_ref()
        .and_then(|limit| limit.primary_window.as_ref())
    {
        if let Some(value) = value_to_f64(window.used_percent.as_ref()) {
            lines.push(progress_line(
                "Reviews",
                value,
                Some(window),
                Some(7 * 24 * 60 * 60 * 1000),
            ));
        }
    }
    if let Some((available, expiries)) = read_codex_reset_credits(&usage, reset_credits) {
        lines.push(CodexMetricLine::Text {
            label: "Rate Limit Resets".to_string(),
            value: format_reset_credit_value(available, &expiries),
        });
    }
    if let Some(balance) = usage.credits.and_then(|credits| credits.balance) {
        let Some(balance) = value_to_f64(Some(&balance)) else {
            return CodexUsageSnapshot {
                provider_id: "codex".to_string(),
                display_name: "Codex".to_string(),
                plan: usage.plan_type.and_then(format_codex_plan),
                lines,
                fetched_at: now_iso(),
                source: UsageSource::Api,
            };
        };
        let credits = balance.max(0.0).floor() as i64;
        lines.push(CodexMetricLine::Text {
            label: "Credits".to_string(),
            value: format!(
                "${:.2} · {} credits",
                credits as f64 * CODEX_CREDIT_USD_RATE,
                credits
            ),
        });
    }

    CodexUsageSnapshot {
        provider_id: "codex".to_string(),
        display_name: "Codex".to_string(),
        plan: usage.plan_type.and_then(format_codex_plan),
        lines,
        fetched_at: now_iso(),
        source: UsageSource::Api,
    }
}

fn append_codex_local_usage(snapshot: &mut CodexUsageSnapshot, auth_state: &CodexAuthState) {
    if let Some(usage) = codex_ccusage_daily(auth_state) {
        append_local_usage(snapshot, &usage, "Estimated from local Codex logs for this home.", "#74AA9C");
    }
}

/// Claude Code's history beside its limits (#276), the way Codex's is. Totals are ccusage's:
/// input, output, cache writes and cache reads, which is what Codex's card counts too.
/// Without a runner, or with an answer that cannot be read, the card keeps its limits only.
fn append_claude_local_usage(snapshot: &mut CodexUsageSnapshot) {
    if let Some(usage) = claude_ccusage_daily() {
        append_local_usage(
            snapshot,
            &usage,
            "Estimated from local Claude Code logs for this home, cache reads and writes included.",
            "#D97757",
        );
    }
}

fn append_local_usage(snapshot: &mut CodexUsageSnapshot, usage: &CcusageDailyUsage, note: &str, color: &str) {
    // Only days that say something: a readable date and tokens or cost above zero. An answer
    // with none of them is no history at all, so the card keeps its limits alone, and an
    // unusable day never becomes a row, a bar or part of a total (#276 audit).
    let usable = CcusageDailyUsage {
        daily: usage
            .daily
            .iter()
            .filter(|day| {
                ccusage_day_key(&day.date).is_some()
                    && (ccusage_day_tokens(day).is_some_and(|tokens| tokens > 0.0)
                        || ccusage_day_cost(day).is_some_and(|cost| cost > 0.0))
            })
            .cloned()
            .collect(),
    };
    if usable.daily.is_empty() {
        return;
    }
    let usage = &usable;

    let (today_key, yesterday_key) = codex_history_day_keys(local_now());
    let today = usage
        .daily
        .iter()
        .find(|day| ccusage_day_key(&day.date).as_deref() == Some(today_key.as_str()));
    let yesterday = usage
        .daily
        .iter()
        .find(|day| ccusage_day_key(&day.date).as_deref() == Some(yesterday_key.as_str()));

    snapshot.lines.push(CodexMetricLine::Text {
        label: "Today".to_string(),
        value: format_ccusage_optional_day(today),
    });
    snapshot.lines.push(CodexMetricLine::Text {
        label: "Yesterday".to_string(),
        value: format_ccusage_optional_day(yesterday),
    });
    if let Some(latest_day) = ccusage_latest_day(&usage.daily) {
        snapshot.lines.push(CodexMetricLine::Text {
            label: "Latest Token Log".to_string(),
            value: ccusage_day_display_label(&latest_day.date),
        });
    }

    let total_tokens: f64 = usage.daily.iter().filter_map(ccusage_day_tokens).sum();
    let cost_values = usage.daily.iter().filter_map(ccusage_day_cost);
    let mut has_cost = false;
    let mut total_cost = 0.0;
    for cost in cost_values {
        has_cost = true;
        total_cost += cost;
    }
    if total_tokens > 0.0 || has_cost {
        snapshot.lines.push(CodexMetricLine::Text {
            label: "Last 30 Days".to_string(),
            value: format_cost_tokens(if has_cost { Some(total_cost) } else { None }, total_tokens),
        });
    }

    for day in ccusage_recent_days(&usage.daily, 7) {
        snapshot.lines.push(CodexMetricLine::Text {
            label: format!("Daily {}", ccusage_day_display_label(&day.date)),
            value: format_ccusage_day(Some(day)),
        });
    }

    let mut chart_points = ccusage_chart_points(&usage.daily);
    if !chart_points.is_empty() {
        if chart_points.len() > 31 {
            chart_points = chart_points.split_off(chart_points.len() - 31);
        }
        snapshot.lines.push(CodexMetricLine::BarChart {
            label: "Usage Trend".to_string(),
            points: chart_points,
            note: Some(note.to_string()),
            color: Some(color.to_string()),
        });
    }

    for (model, percent) in ccusage_model_shares(&usage.daily) {
        snapshot.lines.push(CodexMetricLine::Text {
            label: model,
            value: format_percent_label(percent),
        });
    }
}

fn codex_ccusage_daily(auth_state: &CodexAuthState) -> Option<CcusageDailyUsage> {
    ccusage_daily_cached(
        CODEX_CCUSAGE_CACHE.get_or_init(|| Mutex::new(None)),
        CODEX_CCUSAGE_IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new())),
        codex_ccusage_cache_key(auth_state),
        &|| {
            let home_path = codex_home_for_ccusage(auth_state);
            run_ccusage_daily(
                &ccusage_runners(&codex_ccusage_since_string(30), CcusageTarget::Codex),
                home_path.as_deref().map(|home| ("CODEX_HOME", home)),
                CCUSAGE_TIMEOUT,
            )
        },
    )
}

fn claude_ccusage_cache() -> (&'static Mutex<Option<CcusageCacheEntry>>, &'static Mutex<HashSet<String>>) {
    (
        CLAUDE_CCUSAGE_CACHE.get_or_init(|| Mutex::new(None)),
        CLAUDE_CCUSAGE_IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new())),
    )
}

fn claude_ccusage_daily() -> Option<CcusageDailyUsage> {
    let (cache, in_flight) = claude_ccusage_cache();
    ccusage_daily_cached(
        cache,
        in_flight,
        claude_ccusage_cache_key(),
        &|| {
            run_ccusage_daily(
                &ccusage_runners(&codex_ccusage_since_string(30), CcusageTarget::Claude),
                None,
                CCUSAGE_TIMEOUT,
            )
        },
    )
}

/// The logs are per home, not per account: one ~/.claude holds every account that used it,
/// so the home is the key. ccusage reads CLAUDE_CONFIG_DIR from the environment it inherits.
fn claude_ccusage_cache_key() -> String {
    format!("claude\u{0}{}", env_text("CLAUDE_CONFIG_DIR").unwrap_or_else(|| "default".to_string()))
}

fn ccusage_daily_cached(
    cache: &Mutex<Option<CcusageCacheEntry>>,
    in_flight: &Mutex<HashSet<String>>,
    key: String,
    fetch: &dyn Fn() -> Option<CcusageDailyUsage>,
) -> Option<CcusageDailyUsage> {
    if let Some(usage) = cached_codex_ccusage_usage(cache, &key) {
        return Some(usage);
    }

    let is_leader = in_flight.lock().ok()?.insert(key.clone());
    if !is_leader {
        let deadline = Instant::now() + CCUSAGE_TIMEOUT;
        loop {
            if let Some(usage) = cached_codex_ccusage_usage(cache, &key) {
                return Some(usage);
            }
            let still_running = in_flight
                .lock()
                .ok()
                .is_some_and(|guard| guard.contains(&key));
            if !still_running {
                return ccusage_daily_cached(cache, in_flight, key, fetch);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    let usage = fetch();

    let Some(usage) = usage else {
        if let Ok(mut guard) = in_flight.lock() {
            guard.remove(&key);
        }
        return None;
    };
    publish_codex_ccusage_usage(cache, in_flight, key, &usage);
    Some(usage)
}

fn cached_codex_ccusage_usage(
    cache: &Mutex<Option<CcusageCacheEntry>>,
    key: &str,
) -> Option<CcusageDailyUsage> {
    cache
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .filter(|entry| entry.key == key && entry.fetched_at.elapsed() < CCUSAGE_CACHE_TTL)
                .cloned()
        })
        .map(|entry| entry.usage)
}

fn publish_codex_ccusage_usage(
    cache: &Mutex<Option<CcusageCacheEntry>>,
    in_flight: &Mutex<HashSet<String>>,
    key: String,
    usage: &CcusageDailyUsage,
) {
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(CcusageCacheEntry {
            key: key.clone(),
            fetched_at: Instant::now(),
            usage: usage.clone(),
        });
    }
    if let Ok(mut guard) = in_flight.lock() {
        guard.remove(&key);
    }
}

fn codex_ccusage_cache_key(auth_state: &CodexAuthState) -> String {
    let home = codex_home_for_ccusage(auth_state).unwrap_or_else(|| "default".to_string());
    let account = auth_state
        .auth
        .tokens
        .as_ref()
        .and_then(|tokens| tokens.account_id.as_deref())
        .map(str::trim)
        .filter(|account| !account.is_empty())
        .unwrap_or("unresolved");
    format!("{home}\u{0}{account}")
}

fn codex_home_for_ccusage(auth_state: &CodexAuthState) -> Option<String> {
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        let trimmed = codex_home.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    match &auth_state.source {
        CodexAuthSource::File(path) => path.parent().map(|path| path.to_string_lossy().to_string()),
        CodexAuthSource::Keychain(_) => None,
    }
}

/// The most of a runner's output that is kept: a month of ccusage JSON is tens of KiB, so
/// past this it is not an answer, and nothing more of it is held (#276 audit).
const CCUSAGE_STDOUT_CAP: u64 = 8 * 1024 * 1024;
const CCUSAGE_STDERR_CAP: u64 = 64 * 1024;

/// Read a pipe to its end, keeping at most `cap` bytes; `None` when it held more. Past the cap
/// the read end is dropped, so the writer meets a closed pipe and stops instead of blocking.
fn drain_capped(pipe: Option<Box<dyn Read + Send>>, cap: u64) -> thread::JoinHandle<Option<String>> {
    thread::spawn(move || {
        let mut pipe = pipe?;
        let mut kept = Vec::new();
        let _ = (&mut pipe).take(cap + 1).read_to_end(&mut kept);
        if kept.len() as u64 > cap {
            return None;
        }
        Some(String::from_utf8_lossy(&kept).into_owned())
    })
}

/// Runs each runner in turn until one answers with ccusage JSON. Both pipes are drained while
/// the process runs (#276 audit): read only after it exited, a month of logs is more than a
/// pipe holds, the child blocks writing, and the wait ends in the timeout with nothing. Each
/// runner is its own process group, and a timeout ends the group: a package manager's child
/// that outlived it would hold the pipes open, and the readers with them.
fn run_ccusage_daily(
    runners: &[CcusageRunnerCommand],
    env: Option<(&str, &str)>,
    timeout: Duration,
) -> Option<CcusageDailyUsage> {
    use std::os::unix::process::CommandExt;
    for runner in runners {
        let child_result = Command::new(&runner.program)
            .args(&runner.args)
            .env("PATH", enriched_cli_path())
            .envs(env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let Ok(mut child) = child_result else {
            continue;
        };
        let stdout = drain_capped(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>), CCUSAGE_STDOUT_CAP);
        let stderr = drain_capped(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>), CCUSAGE_STDERR_CAP);
        // One deadline for the process and both readers: a child the runner left behind
        // keeps the pipes open after the runner itself has exited (#276 audit).
        let deadline = Instant::now() + timeout;
        let mut exited = None;
        let status = loop {
            if exited.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => exited = Some(status),
                    Ok(None) => {}
                    Err(_) => break None,
                }
            }
            if exited.is_some() && stdout.is_finished() && stderr.is_finished() {
                break exited;
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        };
        if status.is_none() {
            // The group's id is the runner's pid (process_group(0)); it outlives the runner.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
        }
        let stdout = stdout.join().ok().flatten();
        let _ = stderr.join();
        let Some(status) = status else {
            return None;
        };
        if !status.success() {
            continue;
        }
        if let Some(usage) = stdout.as_deref().and_then(parse_ccusage_output) {
            return Some(usage);
        }
    }
    None
}

/// Which agent's logs ccusage reads. Its bare `daily` sums every agent it finds, Codex
/// included, so Claude Code is named as Codex is.
#[derive(Clone, Copy)]
enum CcusageTarget {
    Codex,
    Claude,
}

struct CcusageRunnerCommand {
    program: String,
    args: Vec<String>,
}

fn ccusage_runners(since: &str, target: CcusageTarget) -> Vec<CcusageRunnerCommand> {
    let suffix = vec![
        match target {
            CcusageTarget::Codex => "codex",
            CcusageTarget::Claude => "claude",
        }
        .to_string(),
        "daily".to_string(),
        "--json".to_string(),
        "--order".to_string(),
        "desc".to_string(),
        "--since".to_string(),
        since.to_string(),
    ];
    let mut runners = Vec::new();
    if let Some(program) = first_existing_command(&[
        home_join(".bun/bin/bunx"),
        Some("/opt/homebrew/bin/bunx".into()),
        Some("/usr/local/bin/bunx".into()),
        Some("bunx".into()),
    ]) {
        runners.push(CcusageRunnerCommand {
            program,
            args: [
                vec!["--silent".to_string(), CCUSAGE_PACKAGE.to_string()],
                suffix.clone(),
            ]
            .concat(),
        });
    }
    if let Some(program) = first_existing_command(&[
        Some("/opt/homebrew/bin/pnpm".into()),
        Some("/usr/local/bin/pnpm".into()),
        Some("pnpm".into()),
    ]) {
        runners.push(CcusageRunnerCommand {
            program,
            args: [
                vec![
                    "-s".to_string(),
                    "dlx".to_string(),
                    CCUSAGE_PACKAGE.to_string(),
                ],
                suffix.clone(),
            ]
            .concat(),
        });
    }
    if let Some(program) = first_existing_command(&[
        Some("/opt/homebrew/bin/yarn".into()),
        Some("/usr/local/bin/yarn".into()),
        Some("yarn".into()),
    ]) {
        runners.push(CcusageRunnerCommand {
            program,
            args: [
                vec![
                    "dlx".to_string(),
                    "-q".to_string(),
                    CCUSAGE_PACKAGE.to_string(),
                ],
                suffix.clone(),
            ]
            .concat(),
        });
    }
    if let Some(program) = first_existing_command(&[
        Some("/opt/homebrew/bin/npm".into()),
        Some("/usr/local/bin/npm".into()),
        Some("npm".into()),
    ]) {
        runners.push(CcusageRunnerCommand {
            program,
            args: [
                vec![
                    "exec".to_string(),
                    "--yes".to_string(),
                    format!("--package={CCUSAGE_PACKAGE}"),
                    "--".to_string(),
                    "ccusage".to_string(),
                ],
                suffix.clone(),
            ]
            .concat(),
        });
    }
    if let Some(program) = first_existing_command(&[
        Some("/opt/homebrew/bin/npx".into()),
        Some("/usr/local/bin/npx".into()),
        Some("npx".into()),
    ]) {
        runners.push(CcusageRunnerCommand {
            program,
            args: [
                vec!["--yes".to_string(), CCUSAGE_PACKAGE.to_string()],
                suffix,
            ]
            .concat(),
        });
    }
    runners
}

fn parse_ccusage_output(stdout: &str) -> Option<CcusageDailyUsage> {
    serde_json::from_str::<CcusageDailyUsage>(stdout)
        .ok()
        .or_else(|| {
            let start = stdout.find('{')?;
            serde_json::from_str::<CcusageDailyUsage>(&stdout[start..]).ok()
        })
}

fn first_existing_command(candidates: &[Option<String>]) -> Option<String> {
    for candidate in candidates.iter().flatten() {
        if candidate.contains('/') {
            if Path::new(candidate).is_file() {
                return Some(candidate.clone());
            }
        } else {
            return Some(candidate.clone());
        }
    }
    None
}

fn home_join(relative: &str) -> Option<String> {
    home_dir().map(|home| home.join(relative).to_string_lossy().to_string())
}

fn enriched_cli_path() -> String {
    let mut entries = Vec::new();
    if let Some(home) = home_dir() {
        entries.push(home.join(".bun/bin").to_string_lossy().to_string());
        entries.push(home.join(".nvm/current/bin").to_string_lossy().to_string());
        entries.push(home.join(".local/bin").to_string_lossy().to_string());
    }
    entries.push("/opt/homebrew/bin".to_string());
    entries.push("/usr/local/bin".to_string());
    if let Ok(path) = std::env::var("PATH") {
        entries.extend(path.split(':').map(ToOwned::to_owned));
    }
    let mut seen = BTreeMap::new();
    entries
        .into_iter()
        .filter(|entry| !entry.is_empty())
        .filter(|entry| seen.insert(entry.clone(), ()).is_none())
        .collect::<Vec<_>>()
        .join(":")
}

fn codex_ccusage_since_string(days_back: i64) -> String {
    codex_ccusage_since_string_at(local_now(), days_back)
}

fn codex_ccusage_since_string_at(now: time::OffsetDateTime, days_back: i64) -> String {
    let since = now - time::Duration::days(days_back);
    format!(
        "{:04}{:02}{:02}",
        since.year(),
        u8::from(since.month()),
        since.day()
    )
}

fn local_now() -> time::OffsetDateTime {
    let now = time::OffsetDateTime::now_utc();
    time::UtcOffset::current_local_offset()
        .map(|offset| now.to_offset(offset))
        .unwrap_or(now)
}

fn codex_history_day_keys(now: time::OffsetDateTime) -> (String, String) {
    (
        local_day_key(now),
        local_day_key(now - time::Duration::days(1)),
    )
}

fn local_day_key(date: time::OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

/// A ccusage day as `YYYY-MM-DD`, from `YYYY-MM-DD…` or `YYYYMMDD` — only a day the
/// calendar has: a shape alone let 2026-99-99 through as a date (#276 audit).
fn ccusage_day_key(raw: &str) -> Option<String> {
    let value = raw.trim();
    let (year, month, day) = if value.len() >= 10
        && value.as_bytes().get(4) == Some(&b'-')
        && value.as_bytes().get(7) == Some(&b'-')
    {
        (value.get(..4)?, value.get(5..7)?, value.get(8..10)?)
    } else if value.len() == 8 {
        (value.get(..4)?, value.get(4..6)?, value.get(6..8)?)
    } else {
        return None;
    };
    if ![year, month, day].iter().all(|part| part.bytes().all(|byte| byte.is_ascii_digit())) {
        return None;
    }
    let month = time::Month::try_from(month.parse::<u8>().ok()?).ok()?;
    let date = time::Date::from_calendar_date(year.parse().ok()?, month, day.parse().ok()?).ok()?;
    Some(format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day()))
}

fn ccusage_day_tokens(day: &CcusageDay) -> Option<f64> {
    value_to_f64(day.total_tokens.as_ref()).filter(|value| *value >= 0.0)
}

fn ccusage_day_cost(day: &CcusageDay) -> Option<f64> {
    value_to_f64(day.cost_usd.as_ref())
        .or_else(|| value_to_f64(day.total_cost.as_ref()))
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn format_ccusage_day(day: Option<&CcusageDay>) -> String {
    let tokens = day.and_then(ccusage_day_tokens).unwrap_or(0.0);
    let cost = day.and_then(ccusage_day_cost).or(Some(0.0));
    format_cost_tokens(cost, tokens)
}

fn format_ccusage_optional_day(day: Option<&CcusageDay>) -> String {
    day.map(|day| format_ccusage_day(Some(day)))
        .unwrap_or_else(|| "No local token log".to_string())
}

fn format_cost_tokens(cost: Option<f64>, tokens: f64) -> String {
    let mut parts = Vec::new();
    if let Some(cost) = cost {
        parts.push(format!("${:.2}", cost.max(0.0)));
    }
    parts.push(format!("{} tokens", format_compact_number(tokens)));
    parts.join(" · ")
}

fn format_compact_number(value: f64) -> String {
    let abs = value.abs();
    let (divisor, suffix) = if abs >= 1_000_000_000.0 {
        (1_000_000_000.0, "B")
    } else if abs >= 1_000_000.0 {
        (1_000_000.0, "M")
    } else if abs >= 1_000.0 {
        (1_000.0, "K")
    } else {
        return format!("{}", value.round() as i64);
    };
    let scaled = value / divisor;
    if scaled.abs() >= 10.0 {
        format!("{}{suffix}", scaled.round() as i64)
    } else {
        format!("{:.1}{suffix}", scaled).replace(".0", "")
    }
}

fn ccusage_chart_points(days: &[CcusageDay]) -> Vec<CodexBarChartPoint> {
    let mut points = days
        .iter()
        .filter_map(|day| {
            let key = ccusage_day_key(&day.date)?;
            let value = ccusage_day_tokens(day)?;
            Some((key, value))
        })
        .collect::<Vec<_>>();
    points.sort_by(|a, b| a.0.cmp(&b.0));
    points
        .into_iter()
        .map(|(key, value)| CodexBarChartPoint {
            label: format!(
                "{}/{}",
                key[5..7].trim_start_matches('0'),
                key[8..10].trim_start_matches('0')
            ),
            value,
            value_label: format!("{} tokens", format_compact_number(value)),
        })
        .collect()
}

fn ccusage_recent_days(days: &[CcusageDay], limit: usize) -> Vec<&CcusageDay> {
    let mut keyed = days
        .iter()
        .filter_map(|day| ccusage_day_key(&day.date).map(|key| (key, day)))
        .collect::<Vec<_>>();
    keyed.sort_by(|a, b| b.0.cmp(&a.0));
    keyed.into_iter().take(limit).map(|(_, day)| day).collect()
}

fn ccusage_latest_day(days: &[CcusageDay]) -> Option<&CcusageDay> {
    ccusage_recent_days(days, 1).into_iter().next()
}

fn ccusage_day_display_label(raw: &str) -> String {
    ccusage_day_key(raw)
        .map(|key| {
            format!(
                "{}/{}",
                key[5..7].trim_start_matches('0'),
                key[8..10].trim_start_matches('0')
            )
        })
        .unwrap_or_else(|| raw.to_string())
}

fn ccusage_model_shares(days: &[CcusageDay]) -> Vec<(String, f64)> {
    let mut totals: BTreeMap<String, f64> = BTreeMap::new();
    let mut total_tokens = 0.0;
    for day in days {
        if let Some(models) = &day.models {
            for (name, usage) in models {
                if name.trim().is_empty() {
                    continue;
                }
                let tokens = ccusage_model_tokens(usage);
                if tokens <= 0.0 {
                    continue;
                }
                *totals.entry(name.clone()).or_default() += tokens;
                total_tokens += tokens;
            }
        }
        if let Some(breakdowns) = &day.model_breakdowns {
            for breakdown in breakdowns {
                let name = maybe_string(breakdown.get("modelName"))
                    .or_else(|| maybe_string(breakdown.get("name")))
                    .or_else(|| maybe_string(breakdown.get("model")));
                let Some(name) = name else {
                    continue;
                };
                let tokens = ccusage_model_tokens_from_value(breakdown);
                if tokens <= 0.0 {
                    continue;
                }
                *totals.entry(name).or_default() += tokens;
                total_tokens += tokens;
            }
        }
    }
    if total_tokens <= 0.0 {
        return Vec::new();
    }
    let mut shares = totals
        .into_iter()
        .map(|(name, tokens)| (name, (tokens / total_tokens) * 100.0))
        .collect::<Vec<_>>();
    shares.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    shares.truncate(5);
    shares
}

fn ccusage_model_tokens(usage: &CcusageModelUsage) -> f64 {
    value_to_f64(usage.total_tokens.as_ref()).unwrap_or_else(|| {
        [
            usage.input_tokens.as_ref(),
            usage.cached_input_tokens.as_ref(),
            usage.cache_creation_tokens.as_ref(),
            usage.cache_read_tokens.as_ref(),
            usage.output_tokens.as_ref(),
            usage.reasoning_output_tokens.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(|value| value_to_f64(Some(value)))
        .filter(|tokens| *tokens >= 0.0)
        .sum()
    })
    .max(0.0)
}

fn ccusage_model_tokens_from_value(value: &Value) -> f64 {
    value_to_f64(value.get("totalTokens")).unwrap_or_else(|| {
        [
            "inputTokens",
            "cachedInputTokens",
            "cacheCreationTokens",
            "cacheReadTokens",
            "outputTokens",
            "reasoningOutputTokens",
        ]
        .into_iter()
        .filter_map(|key| value_to_f64(value.get(key)))
        .filter(|tokens| *tokens >= 0.0)
        .sum()
    })
    .max(0.0)
}

fn format_percent_label(percent: f64) -> String {
    if percent > 0.0 && percent < 0.1 {
        return "<0.1%".to_string();
    }
    let rounded = (percent * 10.0).round() / 10.0;
    if (rounded.fract()).abs() < f64::EPSILON {
        format!("{}%", rounded as i64)
    } else {
        format!("{rounded:.1}%")
    }
}

fn read_codex_reset_credits(
    usage: &CodexUsageEnvelope,
    dedicated: Option<&CodexResetCreditsEnvelope>,
) -> Option<(i64, Vec<time::OffsetDateTime>)> {
    let dedicated_count = dedicated
        .and_then(|credits| credits.available_count.as_ref())
        .and_then(|value| value_to_f64(Some(value)));
    let embedded_count = usage
        .rate_limit_reset_credits
        .as_ref()
        .and_then(|credits| credits.available_count.as_ref())
        .and_then(|value| value_to_f64(Some(value)));
    let count = dedicated_count.or(embedded_count)?.max(0.0).floor() as i64;
    let expiries = dedicated
        .and_then(|credits| credits.credits.as_ref())
        .map(|credits| {
            let mut expiries = credits
                .iter()
                .filter(|credit| {
                    credit
                        .status
                        .as_deref()
                        .map(|status| status.eq_ignore_ascii_case("available"))
                        .unwrap_or(true)
                })
                .filter_map(|credit| parse_reset_credit_expiry(credit.expires_at.as_ref()))
                .collect::<Vec<_>>();
            expiries.sort();
            expiries
        })
        .unwrap_or_default();
    Some((count, expiries))
}

fn parse_reset_credit_expiry(value: Option<&Value>) -> Option<time::OffsetDateTime> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .and_then(|seconds| time::OffsetDateTime::from_unix_timestamp(seconds).ok()),
        Value::String(text) => {
            time::OffsetDateTime::parse(text.trim(), &time::format_description::well_known::Rfc3339)
                .ok()
        }
        _ => None,
    }
}

fn format_reset_credit_value(count: i64, expiries: &[time::OffsetDateTime]) -> String {
    let base = format!("{count} available");
    let Some(first_expiry) = expiries.first() else {
        return base;
    };
    format!("{base} · expires {}", format_relative_time(*first_expiry))
}

fn format_relative_time(target: time::OffsetDateTime) -> String {
    let seconds = target.unix_timestamp() - time::OffsetDateTime::now_utc().unix_timestamp();
    let abs = seconds.unsigned_abs();
    let (value, unit) = if abs >= 86_400 {
        ((abs as f64 / 86_400.0).ceil() as u64, "d")
    } else if abs >= 3_600 {
        ((abs as f64 / 3_600.0).ceil() as u64, "h")
    } else {
        ((abs as f64 / 60.0).ceil().max(1.0) as u64, "m")
    };
    if seconds >= 0 {
        format!("in {value}{unit}")
    } else {
        format!("{value}{unit} ago")
    }
}

fn is_codex_spark_entry(entry: &CodexAdditionalRateLimit) -> bool {
    [
        entry.limit_name.as_deref(),
        entry.metered_feature.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .any(|value| value.to_ascii_lowercase().contains("spark"))
}

fn codex_window_kind(window: Option<&CodexRateLimitWindow>) -> Option<CodexWindowKind> {
    match value_to_u64(window?.limit_window_seconds.as_ref())? {
        18_000 => Some(CodexWindowKind::Session),
        604_800 => Some(CodexWindowKind::Weekly),
        _ => None,
    }
}

fn codex_classified_window_lines(
    rate_limit: Option<&CodexRateLimit>,
    header_percents: (Option<f64>, Option<f64>),
    labels: (&str, &str),
) -> Vec<CodexMetricLine> {
    let mut candidates = Vec::new();
    if let Some(rate_limit) = rate_limit {
        let primary_window = rate_limit.primary_window.as_ref();
        if primary_window.is_some() || header_percents.0.is_some() {
            candidates.push(CodexWindowCandidate {
                window: primary_window,
                header_percent: header_percents.0,
                fallback_kind: CodexWindowKind::Session,
            });
        }
        let secondary_window = rate_limit.secondary_window.as_ref();
        if secondary_window.is_some() || header_percents.1.is_some() {
            candidates.push(CodexWindowCandidate {
                window: secondary_window,
                header_percent: header_percents.1,
                fallback_kind: CodexWindowKind::Weekly,
            });
        }
    } else {
        if header_percents.0.is_some() {
            candidates.push(CodexWindowCandidate {
                window: None,
                header_percent: header_percents.0,
                fallback_kind: CodexWindowKind::Session,
            });
        }
        if header_percents.1.is_some() {
            candidates.push(CodexWindowCandidate {
                window: None,
                header_percent: header_percents.1,
                fallback_kind: CodexWindowKind::Weekly,
            });
        }
    }

    [
        (CodexWindowKind::Session, labels.0, SESSION_PERIOD_MS),
        (CodexWindowKind::Weekly, labels.1, WEEKLY_PERIOD_MS),
    ]
    .into_iter()
    .filter_map(|(kind, label, fallback_duration_ms)| {
        let candidate = candidates
            .iter()
            .find(|candidate| codex_window_kind(candidate.window) == Some(kind))
            .or_else(|| {
                candidates.iter().find(|candidate| {
                    codex_window_kind(candidate.window).is_none() && candidate.fallback_kind == kind
                })
            })?;
        let used = candidate.header_percent.or_else(|| {
            candidate
                .window
                .and_then(|window| value_to_f64(window.used_percent.as_ref()))
        })?;
        Some(progress_line(
            label,
            used,
            candidate.window,
            Some(fallback_duration_ms),
        ))
    })
    .collect()
}

fn progress_line(
    label: &str,
    used: f64,
    window: Option<&CodexRateLimitWindow>,
    fallback_duration_ms: Option<u64>,
) -> CodexMetricLine {
    let period_duration_ms = window
        .and_then(|window| value_to_u64(window.limit_window_seconds.as_ref()))
        .map(|seconds| seconds * 1000)
        .or(fallback_duration_ms);
    let reset_at = window.and_then(rate_limit_reset_iso);
    let used = normalize_fresh_rate_limit_used(used, window, period_duration_ms);

    CodexMetricLine::Progress {
        label: label.to_string(),
        used: used.clamp(0.0, 100.0),
        limit: 100.0,
        format: CodexProgressFormat::Percent,
        resets_at: reset_at,
        period_duration_ms,
    }
}

fn rate_limit_reset_iso(window: &CodexRateLimitWindow) -> Option<String> {
    if let Some(seconds) = value_to_i64(window.reset_at.as_ref()) {
        return unix_seconds_to_iso(seconds);
    }
    let reset_after = value_to_i64(window.reset_after_seconds.as_ref())?;
    unix_seconds_to_iso(time::OffsetDateTime::now_utc().unix_timestamp() + reset_after)
}

fn normalize_fresh_rate_limit_used(
    used: f64,
    window: Option<&CodexRateLimitWindow>,
    period_duration_ms: Option<u64>,
) -> f64 {
    if used > 1.0 {
        return used;
    }
    let Some(window) = window else { return used };
    let Some(period_ms) = period_duration_ms else {
        return used;
    };
    let Some(reset_after_seconds) = rate_limit_reset_after_seconds(window) else {
        return used;
    };
    let period_seconds = (period_ms / 1000) as i64;
    if period_seconds > 0 && reset_after_seconds >= period_seconds.saturating_sub(60) {
        0.0
    } else {
        used
    }
}

fn rate_limit_reset_after_seconds(window: &CodexRateLimitWindow) -> Option<i64> {
    if let Some(value) = value_to_i64(window.reset_after_seconds.as_ref()) {
        return Some(value);
    }
    value_to_i64(window.reset_at.as_ref())
        .map(|reset_at| reset_at - time::OffsetDateTime::now_utc().unix_timestamp())
}

fn value_to_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

fn value_to_i64(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn value_to_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().map(|value| value as u64)),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn usage_client(provider: &str) -> Result<reqwest::blocking::Client, String> {
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        // Every URL this client is given has been checked before it is sent. A redirect is
        // a URL nobody checked, and reqwest follows them by default — so the one decision
        // about where a credential may travel would be made about the first hop only. 307
        // and 308 also keep the body, which on the refresh call is the refresh token.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Gyredeck");

    if let Some(proxy_url) = openusage_proxy_url() {
        let proxy = reqwest::Proxy::all(&proxy_url)
            .map_err(|error| format!("Invalid OpenUsage proxy config: {error}"))?;
        let no_proxy = reqwest::NoProxy::from_string("localhost,127.0.0.1,::1");
        builder = builder.proxy(proxy.no_proxy(no_proxy));
    }

    builder
        .build()
        .map_err(|error| format!("Failed to create {provider} usage client: {error}"))
}

fn openusage_proxy_url() -> Option<String> {
    static OPENUSAGE_PROXY_URL: OnceLock<Option<String>> = OnceLock::new();
    OPENUSAGE_PROXY_URL
        .get_or_init(|| {
            let path = home_path(OPENUSAGE_PROXY_CONFIG_PATH)?;
            let text = fs::read_to_string(path).ok()?;
            let config = serde_json::from_str::<OpenUsageProxyConfigFile>(&text).ok()?;
            let proxy = config.proxy?;
            if proxy.enabled != Some(true) {
                return None;
            }
            let url = proxy.url?.trim().to_string();
            if is_supported_proxy_url(&url) {
                Some(url)
            } else {
                None
            }
        })
        .clone()
}

fn is_supported_proxy_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("socks5://") || lower.starts_with("http://") || lower.starts_with("https://")
}

fn format_http_send_error(label: &str, error: &reqwest::Error) -> String {
    let mut message = format!("{label} request failed: {error}");
    if let Some(source) = error.source() {
        message.push_str(&format!(" ({source})"));
    }
    if error.is_connect() && openusage_proxy_url().is_none() {
        message.push_str(
            ". If this network needs a proxy, add ~/.openusage/config.json with proxy.enabled and proxy.url.",
        );
    }
    message
}

fn read_keychain_password(service: &str, account: Option<&str>) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let mut args = vec!["find-generic-password", "-s", service];
        if let Some(account) = account {
            args.push("-a");
            args.push(account);
        }
        args.push("-w");
        let output = Command::new("security").args(args).output().ok()?;
        if !output.status.success() {
            return None;
        }
        String::from_utf8(output.stdout)
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (service, account);
        None
    }
}

fn parse_json_or_hex<T: for<'de> Deserialize<'de>>(text: &str) -> Option<T> {
    if let Ok(value) = serde_json::from_str::<T>(text) {
        return Some(value);
    }
    let mut hex = text.trim();
    if let Some(stripped) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
        hex = stripped;
    }
    if hex.is_empty() || hex.len() % 2 != 0 || !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).ok())
        .collect::<Option<Vec<_>>>()?;
    let decoded = String::from_utf8(bytes).ok()?;
    serde_json::from_str::<T>(&decoded).ok()
}

fn home_path(relative: &str) -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(relative))
}

fn maybe_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn format_plan_label(value: &str) -> String {
    value
        .split(['_', '-', ' '])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn dollars_from_cents(cents: f64) -> String {
    format!("${:.2}", cents / 100.0)
}

fn progress_metric(
    label: &str,
    used: f64,
    resets_at: Option<String>,
    period_duration_ms: Option<u64>,
) -> CodexMetricLine {
    CodexMetricLine::Progress {
        label: label.to_string(),
        used: used.clamp(0.0, 100.0),
        limit: 100.0,
        format: CodexProgressFormat::Percent,
        resets_at,
        period_duration_ms,
    }
}

fn load_claude_auth_candidates() -> Vec<ClaudeAuthState> {
    let oauth_config = claude_oauth_config();
    claude_auth_candidates_from(
        load_stored_claude_auths(&oauth_config),
        env_text("CLAUDE_CODE_OAUTH_TOKEN"),
        oauth_config,
    )
}

fn claude_auth_candidates_from(
    mut candidates: Vec<ClaudeAuthState>,
    env_access_token: Option<String>,
    oauth_config: ClaudeOauthConfig,
) -> Vec<ClaudeAuthState> {
    if let Some(env_access_token) = env_access_token {
        let mut credentials = ClaudeCredentialsFile {
            claude_ai_oauth: Some(ClaudeOauth {
                access_token: None,
                refresh_token: None,
                expires_at: None,
                subscription_type: None,
                rate_limit_tier: None,
                scopes: None,
            }),
        };
        if let Some(oauth) = credentials.claude_ai_oauth.as_mut() {
            oauth.access_token = Some(env_access_token);
        }
        candidates.push(ClaudeAuthState {
            credentials,
            service_name: None,
            file_path: None,
            inference_only: true,
            oauth_config,
        });
    }
    candidates
}

fn load_stored_claude_auths(oauth_config: &ClaudeOauthConfig) -> Vec<ClaudeAuthState> {
    let mut candidates = load_claude_keychain_auths(oauth_config);
    if let Some(file_auth) = load_claude_file_auth(oauth_config) {
        candidates.push(file_auth);
    }
    candidates
}

fn load_claude_keychain_auths(oauth_config: &ClaudeOauthConfig) -> Vec<ClaudeAuthState> {
    let mut candidates = Vec::new();
    for service in claude_keychain_service_candidates(oauth_config) {
        let Some(text) = read_keychain_password(&service, None) else {
            continue;
        };
        let Some(credentials) = parse_json_or_hex::<ClaudeCredentialsFile>(&text) else {
            continue;
        };
        if !claude_credentials_have_access_token(&credentials) {
            continue;
        }
        candidates.push(ClaudeAuthState {
            credentials,
            service_name: Some(service),
            file_path: None,
            inference_only: false,
            oauth_config: oauth_config.clone(),
        });
    }
    candidates
}

fn load_claude_file_auth(oauth_config: &ClaudeOauthConfig) -> Option<ClaudeAuthState> {
    let path = claude_credentials_path()?;
    let text = fs::read_to_string(&path).ok()?;
    let credentials = parse_json_or_hex::<ClaudeCredentialsFile>(&text)?;
    if !claude_credentials_have_access_token(&credentials) {
        return None;
    }
    Some(ClaudeAuthState {
        credentials,
        service_name: None,
        file_path: Some(path),
        inference_only: false,
        oauth_config: oauth_config.clone(),
    })
}

fn claude_credentials_have_access_token(credentials: &ClaudeCredentialsFile) -> bool {
    credentials
        .claude_ai_oauth
        .as_ref()
        .and_then(|oauth| oauth.access_token.as_deref())
        .map(str::trim)
        .is_some_and(|token| !token.is_empty())
}

fn claude_oauth_config() -> ClaudeOauthConfig {
    let mut base_api = CLAUDE_USAGE_URL
        .strip_suffix("/api/oauth/usage")
        .unwrap_or("https://api.anthropic.com")
        .to_string();
    let mut oauth_file_suffix = String::new();

    let is_ant_user = env_text("USER_TYPE").as_deref() == Some("ant");
    if is_ant_user && env_flag("USE_LOCAL_OAUTH") {
        base_api = env_text("CLAUDE_LOCAL_OAUTH_API_BASE")
            .filter(|url| is_confidential_oauth_url(url))
            .unwrap_or_else(|| "http://localhost:8000".to_string())
            .trim_end_matches('/')
            .to_string();
        oauth_file_suffix = "-local-oauth".to_string();
    } else if is_ant_user && env_flag("USE_STAGING_OAUTH") {
        base_api = "https://api-staging.anthropic.com".to_string();
        oauth_file_suffix = "-staging-oauth".to_string();
    }

    // A bearer token goes over this URL, so a plaintext override is
    // refused outright rather than honoured. Loopback is allowed: it never leaves the
    // machine, and the local OAuth path above already relies on it.
    if let Some(custom) = env_text("CLAUDE_CODE_CUSTOM_OAUTH_URL") {
        let custom = custom.trim_end_matches('/').to_string();
        if is_confidential_oauth_url(&custom) {
            base_api = custom;
            oauth_file_suffix = "-custom-oauth".to_string();
        } else {
            eprintln!(
                "Ignoring CLAUDE_CODE_CUSTOM_OAUTH_URL: {custom} is not https and is not loopback"
            );
        }
    }

    ClaudeOauthConfig {
        usage_url: format!("{base_api}/api/oauth/usage"),
        oauth_file_suffix,
    }
}

fn claude_keychain_service_candidates(oauth_config: &ClaudeOauthConfig) -> Vec<String> {
    let base = format!(
        "{}{}-credentials",
        CLAUDE_KEYCHAIN_SERVICE_PREFIX, oauth_config.oauth_file_suffix
    );
    let mut candidates = Vec::new();
    if let Some(config_dir) = env_text("CLAUDE_CONFIG_DIR") {
        candidates.push(claude_keychain_service_for_config_dir(&base, &config_dir));
    }
    candidates.push(base);
    candidates
}

/// Claude Code names this Keychain service itself, so the suffix must match its
/// spelling byte for byte: a different hex format finds no credentials at all.
fn claude_keychain_service_for_config_dir(base: &str, config_dir: &str) -> String {
    let digest = hex_lower(Sha256::digest(config_dir.as_bytes()));
    format!("{}-{}", base, &digest[..8])
}

/// Lowercase hex of a digest, spelled out byte by byte rather than through the digest
/// type's `LowerHex`, which sha2 0.11 no longer implements.
fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The config dir whose login the app reads, as Claude Code names it.
fn claude_config_dir() -> Option<PathBuf> {
    env_text("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|home| home.join(CLAUDE_DEFAULT_HOME)))
}

fn claude_credentials_path() -> Option<PathBuf> {
    if let Some(config_dir) = env_text("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(config_dir).join(CLAUDE_CREDENTIALS_FILE));
    }
    home_dir().map(|home| home.join(CLAUDE_DEFAULT_HOME).join(CLAUDE_CREDENTIALS_FILE))
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> bool {
    env_text(name)
        .map(|value| {
            !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
        })
        .unwrap_or(false)
}

fn claude_access_token(auth: &ClaudeAuthState) -> Result<String, String> {
    auth.credentials
        .claude_ai_oauth
        .as_ref()
        .and_then(|oauth| oauth.access_token.as_deref())
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| "Claude Code access token missing. Run `claude` to log in.".to_string())
}

fn claude_can_fetch_live_usage(auth: &ClaudeAuthState) -> bool {
    if auth.inference_only {
        return false;
    }
    let Some(scopes) = auth
        .credentials
        .claude_ai_oauth
        .as_ref()
        .and_then(|oauth| oauth.scopes.as_ref())
    else {
        return true;
    };
    scopes.is_empty() || scopes.iter().any(|scope| scope == "user:profile")
}

fn claude_token_expired(auth: &ClaudeAuthState) -> bool {
    let Some(expires_at) = auth
        .credentials
        .claude_ai_oauth
        .as_ref()
        .and_then(|oauth| oauth.expires_at)
    else {
        return false;
    };
    let now_ms = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    expires_at <= now_ms
}

fn fetch_claude_usage(
    client: &reqwest::blocking::Client,
    auth: &ClaudeAuthState,
) -> Result<Value, CodexUsageFetchError> {
    let response = client
        .get(&auth.oauth_config.usage_url)
        .bearer_auth(claude_access_token(auth).map_err(CodexUsageFetchError::Other)?)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("anthropic-beta", "oauth-2025-04-20")
        .header(reqwest::header::USER_AGENT, "claude-code/2.1.69")
        .send()
        .map_err(|error| {
            CodexUsageFetchError::Other(format_http_send_error("Claude Code usage", &error))
        })?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED
        || response.status() == reqwest::StatusCode::FORBIDDEN
    {
        return Err(CodexUsageFetchError::Auth);
    }
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(CodexUsageFetchError::RateLimited(read_retry_after_seconds(
            response.headers(),
        )));
    }
    if !response.status().is_success() {
        return Err(CodexUsageFetchError::Other(format!(
            "Claude Code usage request failed (HTTP {})",
            response.status().as_u16()
        )));
    }
    response.json::<Value>().map_err(|error| {
        CodexUsageFetchError::Other(format!("Claude Code usage response invalid: {error}"))
    })
}

fn read_retry_after_seconds(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after(value, time::OffsetDateTime::now_utc()))
}

/// Retry-After is either seconds or an HTTP date (RFC 9110 §10.2.3). Read as seconds only, a
/// date fell to the 180-second fallback and asked again long before it said to (#192 audit).
/// All three date forms a recipient must accept are read (§5.6.7). The wait is rounded up,
/// since rounding down asks again just before the moment named. A date already past means
/// asking is allowed now.
fn parse_retry_after(value: &str, now: time::OffsetDateTime) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let at = parse_http_date(value, now.year())?;
    let left = at - now;
    let seconds = left.whole_seconds() + i64::from(left.subsec_nanoseconds() > 0);
    Some(u64::try_from(seconds).unwrap_or(0))
}

/// The three HTTP-date forms (RFC 9110 §5.6.7), always GMT:
/// `Sun, 06 Nov 1994 08:49:37 GMT` (IMF-fixdate), `Sunday, 06-Nov-94 08:49:37 GMT` (RFC 850)
/// and `Sun Nov  6 08:49:37 1994` (asctime). A two-digit year more than 50 years ahead is
/// the most recent past year with those digits, as the RFC says.
fn parse_http_date(value: &str, this_year: i32) -> Option<time::OffsetDateTime> {
    let month_of = |name: &str| {
        const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
        let index = MONTHS.iter().position(|month| *month == name)?;
        time::Month::try_from(u8::try_from(index + 1).ok()?).ok()
    };
    let clock = |text: &str| -> Option<time::Time> {
        let mut parts = text.split(':').map(|part| part.parse::<u8>().ok());
        let (hour, minute, second) = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() {
            return None;
        }
        time::Time::from_hms(hour, minute, second).ok()
    };
    let words: Vec<&str> = value.split_whitespace().collect();
    let (year, month, day, at) = match words.as_slice() {
        [weekday, day, month, year, at, "GMT"] if weekday.ends_with(',') && year.len() == 4 => {
            (year.parse::<i32>().ok()?, month_of(month)?, day.parse::<u8>().ok()?, clock(at)?)
        }
        [weekday, date, at, "GMT"] if weekday.ends_with(',') => {
            let mut parts = date.split('-');
            let (day, month, short) = (parts.next()?, parts.next()?, parts.next()?);
            if parts.next().is_some() || short.len() != 2 {
                return None;
            }
            let mut year = 2000 + short.parse::<i32>().ok()?;
            if year > this_year + 50 {
                year -= 100;
            }
            (year, month_of(month)?, day.parse::<u8>().ok()?, clock(at)?)
        }
        [_weekday, month, day, at, year] if year.len() == 4 => {
            (year.parse::<i32>().ok()?, month_of(month)?, day.parse::<u8>().ok()?, clock(at)?)
        }
        _ => return None,
    };
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    Some(time::PrimitiveDateTime::new(date, at).assume_utc())
}

fn reload_claude_auth_source(auth: &ClaudeAuthState) -> Result<ClaudeAuthState, String> {
    let credentials = if let Some(path) = &auth.file_path {
        let text = fs::read_to_string(path).map_err(|error| {
            format!(
                "Failed to re-read Claude Code credentials {}: {error}",
                path.display()
            )
        })?;
        parse_json_or_hex::<ClaudeCredentialsFile>(&text)
            .filter(claude_credentials_have_access_token)
            .ok_or_else(|| {
                format!(
                    "Claude Code credentials {} no longer contain a valid access token.",
                    path.display()
                )
            })?
    } else if let Some(service) = &auth.service_name {
        read_keychain_password(service, None)
            .and_then(|text| parse_json_or_hex::<ClaudeCredentialsFile>(&text))
            .filter(claude_credentials_have_access_token)
            .ok_or_else(|| {
                "Claude Code Keychain credentials are unavailable. Run `claude` to log in again."
                    .to_string()
            })?
    } else {
        return Err("Claude Code environment token cannot be re-read.".to_string());
    };

    Ok(ClaudeAuthState {
        credentials,
        service_name: auth.service_name.clone(),
        file_path: auth.file_path.clone(),
        inference_only: auth.inference_only,
        oauth_config: auth.oauth_config.clone(),
    })
}

fn claude_credentials_fingerprint(credentials: &ClaudeCredentialsFile) -> String {
    let mut hasher = Sha256::new();
    if let Some(oauth) = credentials.claude_ai_oauth.as_ref() {
        for value in [&oauth.access_token, &oauth.refresh_token] {
            hasher.update(value.as_deref().unwrap_or_default().as_bytes());
            hasher.update([0]);
        }
    }
    hex_lower(hasher.finalize())
}

fn claude_auth_fingerprint(auth: &ClaudeAuthState) -> String {
    claude_credentials_fingerprint(&auth.credentials)
}

fn build_claude_usage_snapshot(usage: Value, auth: &ClaudeAuthState) -> CodexUsageSnapshot {
    let mut lines = Vec::new();
    for (key, label, period) in [
        ("five_hour", SESSION_LABEL, Some(SESSION_PERIOD_MS)),
        ("seven_day", WEEKLY_LABEL, Some(WEEKLY_PERIOD_MS)),
        (
            "seven_day_opus",
            "Opus weekly",
            Some(7 * 24 * 60 * 60 * 1000),
        ),
        (
            "seven_day_omelette",
            "Design weekly",
            Some(7 * 24 * 60 * 60 * 1000),
        ),
    ] {
        if let Some(window) = usage.get(key) {
            if let Some(used) = value_to_f64(window.get("utilization")) {
                lines.push(progress_metric(
                    label,
                    used,
                    maybe_string(window.get("resets_at")),
                    period,
                ));
            }
        }
    }
    if let Some(extra) = usage.get("extra_usage") {
        if value_to_f64(extra.get("used_credits")).unwrap_or(0.0) > 0.0
            || value_to_f64(extra.get("monthly_limit")).unwrap_or(0.0) > 0.0
        {
            let used = value_to_f64(extra.get("used_credits")).unwrap_or(0.0);
            let limit = value_to_f64(extra.get("monthly_limit")).unwrap_or(0.0);
            let value = if limit > 0.0 {
                format!(
                    "{} / {}",
                    dollars_from_cents(used),
                    dollars_from_cents(limit)
                )
            } else {
                dollars_from_cents(used)
            };
            lines.push(CodexMetricLine::Text {
                label: "Extra usage".to_string(),
                value,
            });
        }
    }
    CodexUsageSnapshot {
        provider_id: "claude".to_string(),
        display_name: "Claude Code".to_string(),
        plan: claude_plan_label(auth),
        lines,
        fetched_at: now_iso(),
        source: UsageSource::Api,
    }
}

fn store_claude_last_good(
    auth: &ClaudeAuthState,
    snapshot: CodexUsageSnapshot,
) -> CodexUsageSnapshot {
    let cache = CLAUDE_LAST_GOOD_USAGE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = cache.lock() {
        guard.insert(claude_auth_fingerprint(auth), snapshot.clone());
    }
    snapshot
}

fn claude_rate_limited_snapshot(
    auth: &ClaudeAuthState,
    retry_after_seconds: Option<u64>,
) -> CodexUsageSnapshot {
    if let Some(mut snapshot) = read_claude_last_good(auth) {
        snapshot.lines.push(CodexMetricLine::Text {
            label: "Status".to_string(),
            value: claude_rate_limit_message(retry_after_seconds, true),
        });
        return snapshot;
    }
    build_claude_status_snapshot(auth, claude_rate_limit_message(retry_after_seconds, false))
}

fn read_claude_last_good(auth: &ClaudeAuthState) -> Option<CodexUsageSnapshot> {
    CLAUDE_LAST_GOOD_USAGE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()
        .and_then(|guard| guard.get(&claude_auth_fingerprint(auth)).cloned())
}

fn claude_rate_limit_message(retry_after_seconds: Option<u64>, has_cached_usage: bool) -> String {
    let retry = retry_after_seconds
        .map(format_retry_after)
        .map(|value| format!(" · retry in {value}"))
        .unwrap_or_default();
    if has_cached_usage {
        format!("Live usage rate limited{retry}; showing last good values.")
    } else {
        format!("Live usage rate limited{retry}. Try again shortly.")
    }
}

fn format_retry_after(seconds: u64) -> String {
    if seconds >= 3_600 {
        format!("{}h", ((seconds as f64) / 3_600.0).ceil() as u64)
    } else if seconds >= 60 {
        format!("{}m", ((seconds as f64) / 60.0).ceil() as u64)
    } else {
        format!("{}s", seconds.max(1))
    }
}

fn build_claude_status_snapshot(auth: &ClaudeAuthState, message: String) -> CodexUsageSnapshot {
    CodexUsageSnapshot {
        provider_id: "claude".to_string(),
        display_name: "Claude Code".to_string(),
        plan: claude_plan_label(auth),
        lines: vec![CodexMetricLine::Text {
            label: "Status".to_string(),
            value: message,
        }],
        fetched_at: now_iso(),
        source: UsageSource::Api,
    }
}

fn claude_plan_label(auth: &ClaudeAuthState) -> Option<String> {
    let oauth = auth.credentials.claude_ai_oauth.as_ref()?;
    let base = oauth.subscription_type.as_deref().map(format_plan_label)?;
    let Some(tier) = oauth.rate_limit_tier.as_deref() else {
        return Some(base);
    };
    let Some(multiplier) = first_rate_limit_multiplier(tier) else {
        return Some(base);
    };
    Some(format!("{base} {multiplier}"))
}

fn first_rate_limit_multiplier(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() {
            continue;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end < bytes.len() && bytes[end].eq_ignore_ascii_case(&b'x') {
            return Some(value[start..=end].to_string());
        }
    }
    None
}

#[derive(Debug, Clone)]
struct AntigravityLsDiscovery {
    pid: String,
    csrf: String,
    extension_port: Option<u16>,
}

#[derive(Debug, Clone, Default)]
struct AntigravityAuth {
    access_token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AntigravityCloudError {
    Auth,
    Unavailable,
}

fn load_antigravity_auth() -> Option<AntigravityAuth> {
    let raw = read_keychain_password(AGY_KEYCHAIN_SERVICE, Some(AGY_KEYCHAIN_ACCOUNT))?;
    let text = unwrap_go_keyring(&raw)?;
    let value = serde_json::from_str::<Value>(&text).ok();
    let access_token = value
        .as_ref()
        .and_then(|value| {
            find_antigravity_auth_string(
                value,
                &[
                    "access_token",
                    "accessToken",
                    "token",
                    "id_token",
                    "idToken",
                    "bearerToken",
                    "auth_token",
                    "authToken",
                ],
            )
        })
        .or_else(|| {
            let text = text.strip_prefix("Bearer ").unwrap_or(&text).trim();
            (!text.is_empty()).then(|| text.to_string())
        });
    let signed_in = access_token.is_some()
        || value
            .as_ref()
            .and_then(|value| find_antigravity_auth_string(value, &["refresh_token", "refreshToken"]))
            .is_some();
    signed_in.then_some(AntigravityAuth { access_token })
}

fn unwrap_go_keyring(raw: &str) -> Option<String> {
    let text = raw.trim();
    let text = if let Some(encoded) = text.strip_prefix("go-keyring-base64:") {
        let decoded = STANDARD.decode(encoded.trim()).ok()?;
        String::from_utf8(decoded).ok()?
    } else {
        text.to_string()
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn find_antigravity_auth_string(value: &Value, keys: &[&str]) -> Option<String> {
    if let Some(object) = value.as_object() {
        let source = object
            .get("token")
            .and_then(Value::as_object)
            .unwrap_or(object);
        for key in keys {
            if let Some(value) = source
                .get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(value.to_string());
            }
        }
        for key in ["tokens", "oauth", "oauth2", "credentials", "auth"] {
            if let Some(nested) = object.get(key) {
                if let Some(value) = find_antigravity_auth_string(nested, keys) {
                    return Some(value);
                }
            }
        }
    }
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn fetch_antigravity_cloud_json(
    client: &reqwest::blocking::Client,
    path: &str,
    token: &str,
    user_agent: &str,
    body: &Value,
) -> Result<Value, AntigravityCloudError> {
    for base_url in AGY_CLOUD_CODE_BASE_URLS {
        let response = client
            .post(format!("{base_url}{path}"))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(reqwest::header::USER_AGENT, user_agent)
            .json(body)
            .send();
        let Ok(response) = response else {
            continue;
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Err(AntigravityCloudError::Auth);
        }
        if !response.status().is_success() {
            continue;
        }
        return response
            .json::<Value>()
            .map_err(|_| AntigravityCloudError::Unavailable);
    }
    Err(AntigravityCloudError::Unavailable)
}

fn fetch_antigravity_cloud_snapshot(
    client: &reqwest::blocking::Client,
    auth: &AntigravityAuth,
) -> Result<Option<CodexUsageSnapshot>, AntigravityCloudError> {
    let token = auth
        .access_token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
        .ok_or(AntigravityCloudError::Auth)?;
    let response = fetch_antigravity_cloud_json(
        client,
        AGY_CLOUD_QUOTA_SUMMARY_PATH,
        token,
        "antigravity",
        &serde_json::json!({}),
    )?;
    let Some(lines) = build_antigravity_quota_summary_lines(&response) else {
        return Ok(None);
    };
    let plan = fetch_antigravity_cloud_json(
        client,
        AGY_CLOUD_LOAD_CODE_ASSIST_PATH,
        token,
        "agy",
        &serde_json::json!({}),
    )
    .ok()
    .and_then(|value| read_antigravity_cloud_plan(&value));
    Ok(Some(CodexUsageSnapshot {
        provider_id: "agy".to_string(),
        display_name: "Antigravity".to_string(),
        plan,
        lines,
        fetched_at: now_iso(),
        source: UsageSource::Api,
    }))
}

fn read_antigravity_cloud_plan(value: &Value) -> Option<String> {
    value
        .get("paidTier")
        .and_then(|tier| tier.get("name"))
        .and_then(Value::as_str)
        .map(format_plan_label)
        .or_else(|| {
            value
                .get("currentTier")
                .and_then(|tier| tier.get("name"))
                .and_then(Value::as_str)
                .map(format_plan_label)
        })
}

fn probe_antigravity_ls_usage() -> Option<CodexUsageSnapshot> {
    // Antigravity's language server listens on loopback with a self-signed
    // certificate, so the check has to come off to reach it at all. That makes this
    // client unsafe for anything else: it is named for its only legal destination,
    // every URL it is given comes from antigravity_ls_url (hardcoded to
    // LOOPBACK_HOST), and the two functions below assert that before sending.
    let loopback_client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        // The asserts below pin every URL this client is *given* to the loopback address,
        // which is what makes skipping certificate checks survivable. A redirect would
        // undo that in one hop: this client would follow it to another host and skip the
        // check there too, carrying the CSRF header, which is not one of the headers
        // reqwest strips when a redirect crosses hosts.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Gyredeck")
        .danger_accept_invalid_certs(true)
        .build()
        .ok()?;

    for discovery in discover_antigravity_ls_processes() {
        let ports = discover_listening_ports(&discovery);
        for port in ports {
            for scheme in ["https", "http"] {
                if probe_antigravity_ls_port(&loopback_client, scheme, port, &discovery.csrf).is_none() {
                    continue;
                }
                if let Some(snapshot) =
                    fetch_antigravity_ls_snapshot(&loopback_client, scheme, port, &discovery.csrf)
                {
                    return Some(snapshot);
                }
            }
        }
    }

    None
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// Whether a `ps` command line is the `agy` CLI.
///
/// Matched on the basename of the executable rather than by substring. The previous
/// rule asked for a slash — `/agy`, or a name ending in it — and so missed a plain
/// `agy`, which is how the CLI is normally started: the process was running and
/// answering, and the app looked straight past it. Substring matching also claimed
/// neighbours like `/usr/bin/agyx`, which this does not.
fn is_agy_command(lower_command: &str) -> bool {
    let Some(executable) = lower_command.split_whitespace().next() else {
        return false;
    };
    executable
        .rsplit('/')
        .next()
        .is_some_and(|name| name == "agy")
}

fn discover_antigravity_ls_processes() -> Vec<AntigravityLsDiscovery> {
    let output = Command::new("ps")
        .args(["-ax", "-o", "pid=,command="])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            let (pid, command) = trimmed.split_once(' ')?;
            let lower = command.to_lowercase();
            let is_antigravity_ls = lower.contains("language_server")
                && (lower.contains("antigravity") || lower.contains("antigravity-ide"));
            let is_agy_ls = is_agy_command(&lower);
            if !is_antigravity_ls && !is_agy_ls {
                return None;
            }
            Some(AntigravityLsDiscovery {
                pid: pid.to_string(),
                csrf: extract_flag_value(command, "--csrf_token").unwrap_or_default(),
                extension_port: extract_flag_value(command, "--extension_server_port")
                    .and_then(|value| value.parse::<u16>().ok()),
            })
        })
        .collect()
}

fn extract_flag_value(command: &str, flag: &str) -> Option<String> {
    let parts = command.split_whitespace().collect::<Vec<_>>();
    for (index, part) in parts.iter().enumerate() {
        if *part == flag {
            return parts
                .get(index + 1)
                .map(|value| value.trim_matches('"').to_string());
        }
        if let Some(value) = part.strip_prefix(&format!("{flag}=")) {
            return Some(value.trim_matches('"').to_string());
        }
    }
    None
}

fn discover_listening_ports(discovery: &AntigravityLsDiscovery) -> Vec<u16> {
    let mut ports = Vec::new();
    if let Some(port) = discovery.extension_port {
        ports.push(port);
    }

    let output = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-a", "-p", &discovery.pid])
        .output();
    if let Ok(output) = output {
        if let Ok(text) = String::from_utf8(output.stdout) {
            for line in text.lines().skip(1) {
                for token in line.split_whitespace() {
                    if let Some(port_text) = token.rsplit(':').next() {
                        if let Ok(port) = port_text.parse::<u16>() {
                            if !ports.contains(&port) {
                                ports.push(port);
                            }
                        }
                    }
                }
            }
        }
    }

    ports
}

/// True when an OAuth base URL is safe to send credentials to: TLS, or loopback where
/// the request never reaches a network.
fn is_confidential_oauth_url(url: &str) -> bool {
    // Parsed rather than split. Reading the authority by hand took the userinfo for the
    // host, so `http://localhost:8000@evil.example` passed as loopback while the request
    // went to `evil.example` carrying a bearer token in the clear. Anything that decides
    // where a credential may travel has to see the URL the way the client that sends it
    // will.
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        // A parsed IPv6 host keeps its brackets, where splitting the string by hand took
        // them off — so both spellings are named rather than one.
        "http" => matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1" | "[::1]")),
        _ => false,
    }
}

/// The only host the certificate-skipping client above may ever be pointed at.
const LOOPBACK_HOST: &str = "127.0.0.1";

fn antigravity_ls_url(scheme: &str, port: u16, method: &str) -> String {
    format!("{scheme}://{LOOPBACK_HOST}:{port}/{AGY_LS_SERVICE}/{method}")
}

/// Guard for requests made with the certificate-skipping client. Skipping validation
/// is only defensible because the traffic never leaves the machine; this is what stops
/// a later caller from quietly widening that.
fn is_loopback_ls_url(url: &str) -> bool {
    url.starts_with(&format!("http://{LOOPBACK_HOST}:"))
        || url.starts_with(&format!("https://{LOOPBACK_HOST}:"))
}

fn antigravity_ls_headers(
    request: reqwest::blocking::RequestBuilder,
    csrf: &str,
) -> reqwest::blocking::RequestBuilder {
    request
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-codeium-csrf-token", csrf)
}

fn probe_antigravity_ls_port(
    client: &reqwest::blocking::Client,
    scheme: &str,
    port: u16,
    csrf: &str,
) -> Option<()> {
    let url = antigravity_ls_url(scheme, port, "GetUnleashData");
    // This client skips certificate validation; refuse to send anywhere but loopback.
    if !is_loopback_ls_url(&url) {
        return None;
    }
    let response = antigravity_ls_headers(client.post(url), csrf)
    .json(&serde_json::json!({
        "context": { "properties": { "devMode": "false", "extensionVersion": "unknown", "ide": "antigravity", "ideVersion": "unknown", "os": "macos" } }
    }))
    .send()
    .ok()?;
    if response.status().is_success() || response.status().is_client_error() {
        Some(())
    } else {
        None
    }
}

fn call_antigravity_ls(
    client: &reqwest::blocking::Client,
    scheme: &str,
    port: u16,
    csrf: &str,
    method: &str,
) -> Option<Value> {
    let url = antigravity_ls_url(scheme, port, method);
    // Same client, same rule: certificate validation is off, so loopback only.
    if !is_loopback_ls_url(&url) {
        return None;
    }
    let response = antigravity_ls_headers(client.post(url), csrf)
    .json(&serde_json::json!({
        "metadata": { "ideName": "antigravity", "extensionName": "antigravity", "ideVersion": "unknown", "locale": "en" }
    }))
    .send()
    .ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json::<Value>().ok()
}

fn fetch_antigravity_ls_snapshot(
    client: &reqwest::blocking::Client,
    scheme: &str,
    port: u16,
    csrf: &str,
) -> Option<CodexUsageSnapshot> {
    if let Some(snapshot) = fetch_antigravity_quota_summary_snapshot(client, scheme, port, csrf) {
        return Some(snapshot);
    }

    let user_status = call_antigravity_ls(client, scheme, port, csrf, "GetUserStatus");
    let (configs, plan) = if let Some(data) = user_status {
        let plan = data
            .get("userStatus")
            .and_then(|status| status.get("userTier"))
            .and_then(|tier| tier.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                data.get("userStatus")
                    .and_then(|status| status.get("planStatus"))
                    .and_then(|plan_status| plan_status.get("planInfo"))
                    .and_then(|info| info.get("planName"))
                    .and_then(Value::as_str)
                    .map(format_plan_label)
            });
        let configs = data
            .get("userStatus")
            .and_then(|status| status.get("cascadeModelConfigData"))
            .and_then(|data| data.get("clientModelConfigs"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        (configs, plan)
    } else {
        let data = call_antigravity_ls(client, scheme, port, csrf, "GetCommandModelConfigs")?;
        let configs = data.get("clientModelConfigs")?.as_array()?.clone();
        (configs, None)
    };

    let lines = build_antigravity_config_lines(&configs);
    if lines.is_empty() {
        return None;
    }
    Some(CodexUsageSnapshot {
        provider_id: "agy".to_string(),
        display_name: "Antigravity".to_string(),
        plan,
        lines,
        fetched_at: now_iso(),
        source: UsageSource::Api,
    })
}

fn fetch_antigravity_quota_summary_snapshot(
    client: &reqwest::blocking::Client,
    scheme: &str,
    port: u16,
    csrf: &str,
) -> Option<CodexUsageSnapshot> {
    let data = call_antigravity_ls(client, scheme, port, csrf, "RetrieveUserQuotaSummary")?;
    let response = data.get("response")?;
    let lines = build_antigravity_quota_summary_lines(response)?;
    let plan = call_antigravity_ls(client, scheme, port, csrf, "GetUserStatus")
        .and_then(|status| read_antigravity_user_status_plan(&status));

    Some(CodexUsageSnapshot {
        provider_id: "agy".to_string(),
        display_name: "Antigravity".to_string(),
        plan,
        lines,
        fetched_at: now_iso(),
        source: UsageSource::Api,
    })
}

fn read_antigravity_user_status_plan(data: &Value) -> Option<String> {
    data.get("userStatus")
        .and_then(|status| status.get("userTier"))
        .and_then(|tier| tier.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            data.get("userStatus")
                .and_then(|status| status.get("planStatus"))
                .and_then(|plan_status| plan_status.get("planInfo"))
                .and_then(|info| info.get("planName"))
                .and_then(Value::as_str)
                .map(format_plan_label)
        })
}

/// Antigravity's quota buckets by id, as the cloud summary and agy's status line both name
/// them, in the order the panel shows them.
const AGY_QUOTA_BUCKETS: [(&str, &str, u64); 4] = [
    ("gemini-5h", "Gemini 5h", 5 * 60 * 60 * 1000),
    ("gemini-weekly", "Gemini Weekly", 7 * 24 * 60 * 60 * 1000),
    ("3p-5h", "Claude and GPT 5h", 5 * 60 * 60 * 1000),
    ("3p-weekly", "Claude and GPT Weekly", 7 * 24 * 60 * 60 * 1000),
];

fn build_antigravity_quota_summary_lines(response: &Value) -> Option<Vec<CodexMetricLine>> {
    let response = response.get("response").unwrap_or(response);
    let groups = response.get("groups").and_then(Value::as_array)?;

    const BUCKETS: [(&str, &str, u64); 4] = AGY_QUOTA_BUCKETS;
    let mut resolved = BTreeMap::new();

    for bucket in groups
        .iter()
        .filter_map(|group| group.get("buckets").and_then(Value::as_array))
        .flatten()
    {
        let Some(id) = bucket.get("bucketId").and_then(Value::as_str) else {
            continue;
        };
        let Some((_, label, period_duration_ms)) = BUCKETS.iter().find(|(key, _, _)| *key == id)
        else {
            continue;
        };
        if resolved.contains_key(id) {
            continue;
        }
        let Some(remaining) = value_to_f64(bucket.get("remainingFraction")) else {
            continue;
        };
        let reset_time = bucket
            .get("resetTime")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        resolved.insert(
            id,
            CodexMetricLine::Progress {
                label: (*label).to_string(),
                used: ((1.0 - remaining.clamp(0.0, 1.0)) * 100.0).round(),
                limit: 100.0,
                format: CodexProgressFormat::Percent,
                resets_at: reset_time,
                period_duration_ms: Some(*period_duration_ms),
            },
        );
    }

    Some(
        BUCKETS
            .iter()
            .filter_map(|(id, _, _)| resolved.remove(*id))
            .collect(),
    )
}

fn build_antigravity_config_lines(configs: &[Value]) -> Vec<CodexMetricLine> {
    let mut groups: BTreeMap<&'static str, (f64, Option<String>)> = BTreeMap::new();
    for config in configs {
        let Some(label) = config
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let model_id = config
            .get("modelOrAlias")
            .and_then(|model| model.get("model"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if is_antigravity_blacklisted_model(model_id) {
            continue;
        }
        let quota = config.get("quotaInfo");
        let remaining = value_to_f64(quota.and_then(|value| value.get("remainingFraction")))
            .unwrap_or(0.0)
            .clamp(0.0, 1.0);
        let reset_time = quota
            .and_then(|value| value.get("resetTime"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        add_antigravity_quota_group(
            &mut groups,
            antigravity_quota_group_label(label),
            remaining,
            reset_time,
        );
    }
    build_antigravity_group_lines(groups)
}

fn antigravity_quota_group_label(label: &str) -> &'static str {
    let lower = label.to_lowercase();
    if lower.contains("gemini") {
        "Gemini models"
    } else {
        "Claude and GPT models"
    }
}

fn add_antigravity_quota_group(
    groups: &mut BTreeMap<&'static str, (f64, Option<String>)>,
    label: &'static str,
    remaining: f64,
    reset_time: Option<String>,
) {
    match groups.get(label) {
        Some((current_remaining, _)) if *current_remaining <= remaining => {}
        _ => {
            groups.insert(label, (remaining, reset_time));
        }
    }
}

fn build_antigravity_group_lines(
    groups: BTreeMap<&'static str, (f64, Option<String>)>,
) -> Vec<CodexMetricLine> {
    ["Gemini models", "Claude and GPT models"]
        .into_iter()
        .filter_map(|label| {
            groups
                .get(label)
                .map(|(remaining, reset_time)| (label, *remaining, reset_time.clone()))
        })
        .map(|(label, remaining, reset_time)| CodexMetricLine::Progress {
            label: label.to_string(),
            used: ((1.0 - remaining) * 100.0).round().clamp(0.0, 100.0),
            limit: 100.0,
            format: CodexProgressFormat::Percent,
            resets_at: reset_time,
            period_duration_ms: Some(5 * 60 * 60 * 1000),
        })
        .collect()
}

fn is_antigravity_blacklisted_model(model_id: &str) -> bool {
    matches!(
        model_id,
        "MODEL_CHAT_20706"
            | "MODEL_CHAT_23310"
            | "MODEL_GOOGLE_GEMINI_2_5_FLASH"
            | "MODEL_GOOGLE_GEMINI_2_5_FLASH_THINKING"
            | "MODEL_GOOGLE_GEMINI_2_5_FLASH_LITE"
            | "MODEL_GOOGLE_GEMINI_2_5_PRO"
            | "MODEL_PLACEHOLDER_M19"
            | "MODEL_PLACEHOLDER_M9"
            | "MODEL_PLACEHOLDER_M12"
    )
}

fn read_percent_header(headers: &reqwest::header::HeaderMap, name: &str) -> Option<f64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn format_codex_plan(plan: String) -> Option<String> {
    let trimmed = plan.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("prolite") {
        return Some("Pro 5x".to_string());
    }
    if trimmed.eq_ignore_ascii_case("pro") {
        return Some("Pro 20x".to_string());
    }

    Some(
        trimmed
            .split(['_', '-'])
            .filter(|part| !part.is_empty())
            .map(|part| {
                let mut chars = part.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn now_iso() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn unix_seconds_to_iso(seconds: i64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|time| {
            time.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
}

#[tauri::command]
fn install_claude_hook(app: tauri::AppHandle) -> Result<String, String> {
    let install_path = claude_hook_install_path()?;
    let settings_path = claude_settings_path()?;

    let resource_path = app
        .path()
        .resolve(
            "gyredeck-claude-hook.mjs",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;
    let statusline_resource = app
        .path()
        .resolve(agy_statusline::CLAUDE.script_name, tauri::path::BaseDirectory::Resource)
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;
    let statusline_paths = agy_statusline::StatusLinePaths::claude_from_home()?;
    // Usage is read from Claude Code's status line before its API (#398), through the same
    // installer as agy's, so a refusal there leaves nothing half-written here either.
    agy_statusline::preflight(&statusline_paths)?;
    let touched = [
        install_path.clone(),
        settings_path.clone(),
        statusline_paths.script(),
        statusline_paths.chain(),
        statusline_paths.previous(),
    ];
    agy_statusline::with_rollback(&touched, || {
        let installed_path =
            install_claude_hook_files(&resource_path, &install_path, &settings_path)?;
        agy_statusline::install(&statusline_paths, &statusline_resource)?;
        Ok(installed_path)
    })
}

fn install_claude_hook_files(
    resource_path: &Path,
    install_path: &Path,
    settings_path: &Path,
) -> Result<String, String> {
    let Some(parent) = install_path.parent() else {
        return Err("Failed to resolve config directory".to_string());
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create config directory: {error}"))?;
    agy_statusline::copy_atomically(resource_path, install_path, 0o644)
        .map_err(|error| format!("Failed to copy hook script: {error}"))?;

    let installed_path = install_path.to_string_lossy().to_string();

    let mut settings: serde_json::Value = if settings_path.exists() {
        let content = fs::read_to_string(&settings_path)
            .map_err(|e| format!("Failed to read settings.json: {e}"))?;
        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&content)
                .map_err(|e| format!("Failed to parse settings.json: {e}"))?
        }
    } else {
        serde_json::json!({})
    };

    if !settings.is_object() {
        settings = serde_json::json!({});
    }
    let root = settings.as_object_mut().expect("settings is object");
    let hooks_value = root
        .entry("hooks".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !hooks_value.is_object() {
        *hooks_value = serde_json::json!({});
    }
    let hooks = hooks_value.as_object_mut().expect("hooks is object");

    // Upgrading from the previous brand (agent-activity) left its hook registered;
    // strip it so it doesn't fire alongside Gyredeck and double every event.
    prune_hook_entries(hooks, |command| command.contains("agent-activity"));

    // Strip our own entries before registering. "Already registered" was decided by
    // comparing the whole command string, so the day the command changed — switching
    // from `node` to an absolute path so a GUI-launched agent could find it —
    // installing again added a second entry beside the first, and every event was
    // relayed twice from then on. Pruning by script path means the command can change
    // shape again without leaving a duplicate behind.
    prune_hook_entries(hooks, |command| our_hook_event(command, &installed_path).is_some());

    let mut register = |event: &str, entry: serde_json::Value| {
        if hook_entry_present(hooks, event, &installed_path) {
            return;
        }
        let list = hooks
            .entry(event.to_string())
            .or_insert_with(|| serde_json::json!([]));
        if let Some(arr) = list.as_array_mut() {
            arr.push(entry);
        } else {
            *list = serde_json::json!([entry]);
        }
    };

    for event in CLAUDE_HOOK_MATCHED_EVENTS {
        let entry = serde_json::json!({
            "matcher": "*",
            "hooks": [{"type": "command", "command": node_hook_command(&installed_path, event)}]
        });
        register(event, entry);
    }
    for event in CLAUDE_HOOK_PLAIN_EVENTS {
        let entry = serde_json::json!({
            "hooks": [{"type": "command", "command": node_hook_command(&installed_path, event)}]
        });
        register(event, entry);
    }

    let Some(settings_parent) = settings_path.parent() else {
        return Err("Failed to resolve Claude settings directory".to_string());
    };
    fs::create_dir_all(settings_parent)
        .map_err(|error| format!("Failed to create Claude settings directory: {error}"))?;

    // On by default, because a session that has to be approved for every reply defeats
    // the point of connecting two of them. The switch in Settings turns it back off,
    // and that choice is respected here rather than overwritten by reinstalling.
    apply_sync_reply_rules(
        &mut settings,
        standalone_bridge::config_flag(SYNC_REPLIES_FLAG, true),
        standalone_bridge::BRIDGE_HOST,
        standalone_bridge::configured_bridge_port(),
    );

    let json_string = serde_json::to_string_pretty(&settings)
        .map_err(|e| format!("Failed to stringify settings.json: {e}"))?;
    fs::write(settings_path, format!("{json_string}\n"))
        .map_err(|error| format!("Failed to write settings.json: {error}"))?;

    Ok(installed_path)
}

/// Whether two files hold different bytes, or `None` when either could not be read.
///
/// Separated from the caller so the comparison itself can be tested without an app
/// bundle to resolve resources against.
/// `right` is the installed copy, read without following a link: a link or anything else
/// that is not a plain file there is not this build's adapter, so it is stale.
fn files_differ(left: &Path, right: &Path) -> Option<bool> {
    let bundled = fs::read(left).ok()?;
    match agy_statusline::read_regular_nofollow(right).ok()? {
        agy_statusline::ReadNoFollow::Regular(installed) => Some(installed.bytes != bundled),
        agy_statusline::ReadNoFollow::NotRegular => Some(true),
        agy_statusline::ReadNoFollow::Absent => None,
    }
}

/// Whether an installed adapter still matches the one this build ships.
///
/// Compared by content rather than by a version stamped in the file. A stamp is a second
/// thing to remember to change, and the failure it causes — an adapter that says it is
/// current and is not — looks exactly like the adapter working.
///
/// `None` is unknown and stays unknown all the way to the panel. Folding it into "not
/// stale" would have the app report that everything is current at the exact moment it
/// cannot tell, which is the reassuring answer rather than the true one.
fn hook_is_stale(app: &tauri::AppHandle, resource: &str, installed: &Path) -> Option<bool> {
    use tauri::Manager;
    let bundled = app
        .path()
        .resolve(resource, tauri::path::BaseDirectory::Resource)
        .ok()?;
    files_differ(&bundled, installed)
}

/// Where the Claude adapter is and whether it is wired in — no app handle needed, so
/// callers that only want that much do not have to have one.
fn claude_hook_state() -> Result<(String, bool), String> {
    let install_path = claude_hook_install_path()?;
    let settings_path = claude_settings_path()?;
    let installed_path = install_path.to_string_lossy().to_string();

    let mut in_settings = false;
    if settings_path.exists() {
        if let Ok(content) = fs::read_to_string(&settings_path) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(hooks) = json.get("hooks").and_then(serde_json::Value::as_object) {
                    in_settings = hook_entry_present(hooks, "Stop", &installed_path);
                }
            }
        }
    }

    let installed = install_path.exists() && in_settings;
        Ok((installed_path, installed))
}

#[tauri::command]
fn claude_hook_status(app: tauri::AppHandle) -> Result<(String, bool, Option<bool>), String> {
    let (installed_path, installed) = claude_hook_state()?;
    // Stale only matters once it is installed: an absent adapter is already reported as
    // missing, and calling it out of date as well says the same thing twice.
    // The status line is part of the install since #398, the way agy's is since #230.
    let stale = if installed {
        let statusline = agy_statusline::StatusLinePaths::claude_from_home()?;
        combine_stale([
            hook_is_stale(&app, "gyredeck-claude-hook.mjs", Path::new(&installed_path)),
            if agy_statusline::wired(&statusline) {
                hook_is_stale(&app, agy_statusline::CLAUDE.script_name, &statusline.script())
            } else {
                Some(true)
            },
        ])
    } else {
        Some(false)
    };
    Ok((installed_path, installed, stale))
}

fn combine_stale(parts: [Option<bool>; 2]) -> Option<bool> {
    if parts.contains(&Some(true)) {
        Some(true)
    } else if parts.contains(&None) {
        None
    } else {
        Some(false)
    }
}


#[tauri::command]
fn install_agy_hook(app: tauri::AppHandle) -> Result<String, String> {
    let install_path = agy_hook_install_path()?;
    let hooks_json_path = agy_hooks_json_path()?;

    let resource_path = app
        .path()
        .resolve(
            "gyredeck-agy-hook.mjs",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;
    let statusline_resource = app
        .path()
        .resolve(agy_statusline::SCRIPT_NAME, tauri::path::BaseDirectory::Resource)
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;
    let statusline_paths = agy_statusline::AgyStatusLinePaths::agy_from_home()?;
    install_agy_hook_at(
        &resource_path,
        &statusline_resource,
        &install_path,
        &hooks_json_path,
        &statusline_paths,
    )
}

/// `install_agy_hook` with every path given, so it can run against a scratch directory.
/// Every file it writes goes through `agy_statusline::write_atomically`; none is written
/// through a symlink (#230 audit).
fn install_agy_hook_at(
    resource_path: &Path,
    statusline_resource: &Path,
    install_path: &Path,
    hooks_json_path: &Path,
    statusline_paths: &agy_statusline::AgyStatusLinePaths,
) -> Result<String, String> {
    // Everything that can refuse, before anything is written: agy's settings.json, and a
    // hooks.json that is a link, does not parse or is not an object. The write re-reads it
    // through the same no-follow reader (#230 audit).
    agy_statusline::preflight(statusline_paths)?;
    agy_statusline::read_json_object(hooks_json_path)?;
    // A later step that fails puts back every file the install touched, so a refusal does
    // not leave the hook half-registered.
    let touched = [
        install_path.to_path_buf(),
        hooks_json_path.to_path_buf(),
        statusline_paths.script(),
        statusline_paths.chain(),
        statusline_paths.previous(),
    ];
    agy_statusline::with_rollback(&touched, || {
        let Some(parent) = install_path.parent() else {
            return Err("Failed to resolve config directory".to_string());
        };
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create config directory: {error}"))?;
        agy_statusline::copy_atomically(resource_path, install_path, 0o644)
            .map_err(|error| format!("Failed to copy hook script: {error}"))?;

        let installed_path = install_path.to_string_lossy().to_string();

        let entry = || serde_json::json!({
            "PreToolUse": [{
                "matcher": ".*",
                "hooks": [{"type": "command", "command": node_hook_command(&installed_path, "PreToolUse")}]
            }],
            "PostToolUse": [{
                "matcher": ".*",
                "hooks": [{"type": "command", "command": node_hook_command(&installed_path, "PostToolUse")}]
            }],
            "PreInvocation": [
                {"type": "command", "command": node_hook_command(&installed_path, "PreInvocation")}
            ],
            "PostInvocation": [
                {"type": "command", "command": node_hook_command(&installed_path, "PostInvocation")}
            ],
            // Antigravity reads the Stop hook's response as a decision about whether the
            // turn may end, so the adapter must answer "allow" here. It once answered
            // "continue" — meaning "keep going" — and the agent replied to every finished
            // turn with "Stop hook blocked termination", looping forever.
            "Stop": [
                {"type": "command", "command": node_hook_command(&installed_path, "Stop")}
            ],
        });
        // Drop the previous brand's namespace so it can't fire alongside Gyredeck.
        register_agy_hooks(hooks_json_path, entry)
            .map_err(|error| format!("Failed to write hooks.json: {error}"))?;

        // Usage comes from agy's status-line payload, so the install also points agy's status
        // line at the script, keeping the person's own one chained behind it (#230).
        agy_statusline::install(statusline_paths, statusline_resource)?;

        Ok(installed_path)
    })
}

/// Put back the status line agy had before `install_agy_hook`, and remove the payload and
/// the script (#230). Nothing in the panel calls it yet.
#[tauri::command]
fn uninstall_agy_statusline() -> Result<(), String> {
    agy_statusline::uninstall(&agy_statusline::AgyStatusLinePaths::agy_from_home()?)
}

fn codex_notify_install_path() -> Result<PathBuf, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("gyredeck")
        .join("gyredeck-codex-notify.mjs"))
}

fn codex_config_toml_path() -> Result<PathBuf, String> {
    Ok(codex_home()?.join("config.toml"))
}

/// The `notify` line Codex needs, as this machine would write it.
fn codex_notify_command(installed_path: &str) -> toml_edit::Item {
    let mut array = toml_edit::Array::new();
    array.push("node");
    array.push(installed_path);
    toml_edit::value(array)
}

/// What `notify` currently holds, from the installer's point of view.
#[derive(PartialEq, Debug)]
enum CodexNotify {
    /// No `notify` key at all.
    Absent,
    /// Exactly the two-element command this installer writes.
    Ours,
    /// Anything else — another program, a wrapper, extra arguments, or a value that is
    /// not even an array. All of it is somebody's deliberate configuration.
    Theirs(String),
}

/// Read `notify` as one of three things, rather than asking a yes/no question.
///
/// Matching our path *anywhere* in the array was the first attempt, and it was wrong in
/// both directions: a wrapper like `["sh", "-c", "… our-path …"]` counted as ours and
/// would have been flattened to two elements, losing the wrapper; and a value that was
/// not an array at all failed the check and so slipped past the guard entirely, straight
/// to being overwritten.
fn codex_notify_state(document: &toml_edit::DocumentMut, installed_path: &str) -> CodexNotify {
    let Some(item) = document.get("notify") else {
        return CodexNotify::Absent;
    };
    let Some(array) = item.as_array() else {
        return CodexNotify::Theirs(item.to_string().trim().to_string());
    };
    let parts: Vec<Option<&str>> = array.iter().map(|value| value.as_str()).collect();
    if parts.len() == 2 && parts[0] == Some("node") && parts[1] == Some(installed_path) {
        return CodexNotify::Ours;
    }
    let shown: Vec<String> = array
        .iter()
        .map(|value| value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string()))
        .collect();
    CodexNotify::Theirs(shown.join(" "))
}

/// Put the notify adapter in place and point Codex at it.
///
/// `config.toml` is the user's own file — this one had two hand-written comment lines
/// explaining an unrelated setting — so it is edited with `toml_edit`, which preserves
/// everything it does not touch. A plain parse-and-rewrite would silently drop comments
/// and reorder keys, which is not a thing to do to somebody's configuration for the sake
/// of adding one line.
///
/// `notify` holds a single program rather than a list of them, so an existing value that
/// is not ours is a refusal rather than something to append to: overwriting it would
/// disconnect whatever they had wired up, and silently.
#[tauri::command]
fn install_codex_notify(app: tauri::AppHandle) -> Result<String, String> {
    let install_path = codex_notify_install_path()?;
    let config_path = codex_config_toml_path()?;
    let installed_path = install_path.to_string_lossy().to_string();

    // Everything that can refuse, before anything that can change. The first version
    // copied the script and only then read the config, so a refusal still left a file
    // behind — "I did not do this" while having done half of it.
    let resource_path = app
        .path()
        .resolve(
            "gyredeck-codex-notify.mjs",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;

    let mut document = if config_path.exists() {
        let content = fs::read_to_string(&config_path)
            .map_err(|e| format!("Failed to read config.toml: {e}"))?;
        content.parse::<toml_edit::DocumentMut>().map_err(|error| {
            format!("Refusing to overwrite unparsable ~/.codex/config.toml: {error}")
        })?
    } else {
        toml_edit::DocumentMut::new()
    };

    let state = codex_notify_state(&document, &installed_path);
    if let CodexNotify::Theirs(current) = &state {
        return Err(format!(
            "~/.codex/config.toml already sets notify to {current}. Codex runs one notify              program, so leaving it alone is the only safe answer — point it at              {installed_path} by hand if you want Gyredeck to have it."
        ));
    }

    let Some(parent) = install_path.parent() else {
        return Err("Failed to resolve config directory".to_string());
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create config directory: {error}"))?;
    agy_statusline::copy_atomically(&resource_path, &install_path, 0o644)
        .map_err(|error| format!("Failed to copy notify script: {error}"))?;

    // Already ours means the line is already right, and rewriting it would only risk
    // reformatting something the person may have laid out deliberately.
    if state == CodexNotify::Absent {
        document["notify"] = codex_notify_command(&installed_path);
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("Failed to create .codex directory: {error}"))?;
        }
        fs::write(&config_path, document.to_string())
            .map_err(|error| format!("Failed to write config.toml: {error}"))?;
    }

    Ok(installed_path)
}

#[tauri::command]
fn codex_notify_status(app: tauri::AppHandle) -> Result<(String, bool, Option<bool>), String> {
    let install_path = codex_notify_install_path()?;
    let config_path = codex_config_toml_path()?;
    let installed_path = install_path.to_string_lossy().to_string();

    let wired = config_path
        .exists()
        .then(|| fs::read_to_string(&config_path).ok())
        .flatten()
        .and_then(|content| content.parse::<toml_edit::DocumentMut>().ok())
        .is_some_and(|document| codex_notify_state(&document, &installed_path) == CodexNotify::Ours);

    let installed = install_path.exists() && wired;
    let stale = if installed {
        hook_is_stale(&app, "gyredeck-codex-notify.mjs", &install_path)
    } else {
        Some(false)
    };
    Ok((installed_path, installed, stale))
}

#[tauri::command]
fn install_codex_hook(app: tauri::AppHandle) -> Result<String, String> {
    let install_path = codex_hook_install_path()?;
    let hooks_json_path = codex_hooks_json_path()?;

    let resource_path = app
        .path()
        .resolve(
            "gyredeck-codex-hook.mjs",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|e| format!("Failed to resolve resource: {e}"))?;

    let Some(parent) = install_path.parent() else {
        return Err("Failed to resolve config directory".to_string());
    };
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create config directory: {error}"))?;
    agy_statusline::copy_atomically(&resource_path, &install_path, 0o644)
        .map_err(|error| format!("Failed to copy hook script: {error}"))?;

    let installed_path = install_path.to_string_lossy().to_string();

    // Unlike Antigravity's file, ~/.codex/hooks.json has no per-tool namespace — the
    // user's own hooks sit in the same event arrays. Theirs are never touched or moved,
    // and a refusal to overwrite unparsable JSON keeps a hand-written file
    // from being destroyed by a mis-click.
    let mut hooks_root: serde_json::Value = if hooks_json_path.exists() {
        let content = fs::read_to_string(&hooks_json_path)
            .map_err(|e| format!("Failed to read hooks.json: {e}"))?;
        if content.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&content).map_err(|e| {
                format!("Refusing to overwrite unparsable ~/.codex/hooks.json: {e}")
            })?
        }
    } else {
        serde_json::json!({})
    };
    if !hooks_root.is_object() {
        return Err("Refusing to overwrite ~/.codex/hooks.json: root is not an object".to_string());
    }

    let root = hooks_root.as_object_mut().expect("hooks root is object");
    let hooks_value = root
        .entry("hooks".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !hooks_value.is_object() {
        *hooks_value = serde_json::json!({});
    }
    let hooks = hooks_value.as_object_mut().expect("hooks is object");

    // async so Codex never waits on this. It only reports — it returns no decision on
    // PreToolUse or PermissionRequest — so blocking the agent on a localhost POST would
    // buy nothing and cost latency on every event.
    //
    // SessionEnd is the exception: Codex runs it synchronously whatever the config says,
    // and clamps its timeout to 3s. Declaring async there only earns two warnings on the
    // /hooks screen, so it is declared the way Codex will actually run it.
    let handler = |event: &str| {
        let ends_session = event == "SessionEnd";
        serde_json::json!({
            "type": "command",
            "command": node_hook_command(&installed_path, event),
            "async": !ends_session,
            "timeout": if ends_session { 3 } else { 5 }
        })
    };

    // Matched by script path, not the whole command, so the day the command changed shape
    // — `node` to an absolute path — replaced the old entry instead of adding a second
    // one that relayed every event twice.
    let wanted: Vec<(&str, serde_json::Value)> = CODEX_HOOK_MATCHED_EVENTS
        .iter()
        .map(|event| (*event, serde_json::json!({ "matcher": ".*", "hooks": [handler(event)] })))
        .chain(
            CODEX_HOOK_PLAIN_EVENTS
                .iter()
                .map(|event| (*event, serde_json::json!({ "hooks": [handler(event)] }))),
        )
        .collect();
    place_hook_entries(hooks, &installed_path, &wanted);

    let Some(hooks_parent) = hooks_json_path.parent() else {
        return Err("Failed to resolve Codex config directory".to_string());
    };
    fs::create_dir_all(hooks_parent)
        .map_err(|error| format!("Failed to create Codex config directory: {error}"))?;

    let json_string = serde_json::to_string_pretty(&hooks_root)
        .map_err(|e| format!("Failed to stringify hooks.json: {e}"))?;
    fs::write(&hooks_json_path, format!("{json_string}\n"))
        .map_err(|error| format!("Failed to write hooks.json: {error}"))?;

    Ok(installed_path)
}

#[tauri::command]
fn codex_hook_status(app: tauri::AppHandle) -> Result<(String, bool, Option<bool>), String> {
    let install_path = codex_hook_install_path()?;
    let hooks_json_path = codex_hooks_json_path()?;
    let installed_path = install_path.to_string_lossy().to_string();

    // Probe the exact command string, the way the Claude status does: the file existing
    // says nothing about whether Codex will actually call it.
    //
    // Stop decides whether it is installed at all; every other event this build registers
    // decides whether it is complete. A file holding Stop alone — an older install, or one
    // edited by hand — used to read as installed and current, and Codex approving that one
    // hook then drew a green row over nine events that were never there.
    let mut in_hooks = false;
    let mut complete = false;
    if hooks_json_path.exists() {
        if let Ok(content) = fs::read_to_string(&hooks_json_path) {
            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                if let Some(hooks) = json.get("hooks").and_then(|v| v.as_object()) {
                    in_hooks = hook_entry_present(hooks, "Stop", &installed_path);
                    complete = codex_hook_registration_complete(hooks, &installed_path);
                }
            }
        }
    }

    let installed = install_path.exists() && in_hooks;
    // Stale only matters once it is installed: an absent adapter is already reported
    // as missing, and calling it out of date as well says the same thing twice. Missing
    // events are out of date in the same sense — the fix is to install again.
    let stale = if !installed {
        Some(false)
    } else if !complete {
        Some(true)
    } else {
        hook_is_stale(&app, "gyredeck-codex-hook.mjs", &install_path)
    };
    Ok((installed_path, installed, stale))
}

/// Whether `hooks.json` registers this installation, read through the no-follow reader: a
/// link or a file that does not parse registers nothing (#230 audit).
fn agy_hooks_registered(hooks_json_path: &Path, installed_path: &str) -> bool {
    agy_statusline::read_json_object(hooks_json_path)
        .is_ok_and(|root| agy_registration_present(&serde_json::Value::Object(root), installed_path))
}

/// Put Gyredeck's namespace into `~/.gemini/config/hooks.json`, dropping the previous
/// brand's, in one `merge_json_root`: a link is refused, the mode is kept, and a write by
/// agy while this runs is noticed and both keys redone rather than overwritten (#266 — two
/// merges let agy put the old brand back between them).
/// `entry` is asked for the namespace inside the merge, each time it is (re)done.
fn register_agy_hooks(
    hooks_json_path: &Path,
    mut entry: impl FnMut() -> serde_json::Value,
) -> Result<(), String> {
    agy_statusline::merge_json_root(hooks_json_path, |root| {
        root.remove("agent-activity");
        root.insert("gyredeck".to_string(), entry());
        Ok(())
    })
}

/// Where the Antigravity adapter is and whether it is wired in, without an app handle.
fn agy_hook_state() -> Result<(String, bool), String> {
    let install_path = agy_hook_install_path()?;
    let hooks_json_path = agy_hooks_json_path()?;
    let installed_path = install_path.to_string_lossy().to_string();

    // Not "is there a key named gyredeck": that is true of an install from an older
    // version too, whose commands point at its own path. Antigravity would keep running
    // that one while this panel called it installed and the staleness check compared the
    // copy nothing runs — so the red dot could never appear.
    let in_hooks = agy_hooks_registered(&hooks_json_path, &installed_path);

    Ok((installed_path, install_path.exists() && in_hooks))
}

#[tauri::command]
fn agy_hook_status(app: tauri::AppHandle) -> Result<(String, bool, Option<bool>), String> {
    let (installed_path, installed) = agy_hook_state()?;
    let install_path = PathBuf::from(&installed_path);
    // Stale only matters once it is installed: an absent adapter is already reported
    // as missing, and calling it out of date as well says the same thing twice.
    // The status line is part of the install since #230: an install without it is out of
    // date, and so is a script that differs from the one this build ships.
    let stale = if installed {
        let statusline = agy_statusline::AgyStatusLinePaths::agy_from_home()?;
        combine_stale([
            hook_is_stale(&app, "gyredeck-agy-hook.mjs", &install_path),
            if agy_statusline::wired(&statusline) {
                hook_is_stale(&app, agy_statusline::SCRIPT_NAME, &statusline.script())
            } else {
                Some(true)
            },
        ])
    } else {
        Some(false)
    };
    Ok((installed_path, installed, stale))
}


#[tauri::command]
fn focus_terminal(
    conversation_id: String,
    cwd: Option<String>,
    terminal: Option<String>,
) -> Result<String, String> {
    match terminal.as_deref() {
        Some("ghostty") => focus_ghostty_window(&conversation_id, cwd.as_deref()),
        Some("terminal") => focus_appleterminal_window(&conversation_id, cwd.as_deref()),
        _ => focus_iterm_window(&conversation_id, cwd.as_deref()),
    }
}

fn activate_iterm() -> Result<(), String> {
    let output = Command::new("open")
        .args(["-a", "iTerm"])
        .output()
        .map_err(|error| format!("Failed to launch iTerm: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        "Failed to activate iTerm".to_string()
    } else {
        format!("Failed to activate iTerm: {stderr}")
    })
}

fn focus_iterm_window(conversation_id: &str, cwd: Option<&str>) -> Result<String, String> {
    let hints = build_focus_hints(conversation_id, cwd);

    if let Ok(message) = focus_iterm_with_window_hints(&hints) {
        return Ok(message);
    }

    activate_iterm()?;
    Ok("Activated iTerm · exact terminal not found".to_string())
}

fn build_focus_hints(conversation_id: &str, cwd: Option<&str>) -> Vec<String> {
    let mut hints = Vec::new();
    let trimmed_conversation_id = conversation_id.trim();

    if !trimmed_conversation_id.is_empty() {
        hints.push(trimmed_conversation_id.to_string());
        hints.push(trimmed_conversation_id.chars().take(8).collect::<String>());
    }

    if let Some(cwd) = cwd.map(str::trim).filter(|value| !value.is_empty()) {
        hints.push(cwd.to_string());
        if let Some(name) = Path::new(cwd).file_name().and_then(|name| name.to_str()) {
            hints.push(name.to_string());
        }
    }

    hints.sort();
    hints.dedup();
    hints
}

fn focus_iterm_with_window_hints(hints: &[String]) -> Result<String, String> {
    let script = build_focus_iterm_script(hints);
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|error| format!("Failed to run AppleScript: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "AppleScript focus failed".to_string()
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.strip_prefix("matched:").is_some() {
        Ok(format!(
            "Focused iTerm · {}",
            stdout.trim_start_matches("matched:")
        ))
    } else {
        Ok("Activated iTerm · exact terminal not found".to_string())
    }
}

fn build_focus_iterm_script(hints: &[String]) -> String {
    let hints_source = hints
        .iter()
        .filter(|hint| !hint.trim().is_empty())
        .map(|hint| apple_script_string(hint))
        .collect::<Vec<_>>()
        .join(", ");
    let hints_source = if hints_source.is_empty() {
        "{}".to_string()
    } else {
        format!("{{{hints_source}}}")
    };

    format!(
        r#"set matchHints to {hints_source}
tell application "iTerm2"
  repeat with candidateWindow in windows
    set windowTitle to (name of candidateWindow) as text
    repeat with candidateTab in tabs of candidateWindow
      repeat with candidateSession in sessions of candidateTab
        set sessionName to (name of candidateSession) as text
        set sessionTty to ""
        try
          set sessionTty to (tty of candidateSession) as text
        end try
        set sessionPath to ""
        try
          set sessionPath to (get variable named "path" of candidateSession) as text
        end try
        repeat with matchHint in matchHints
          set hintText to matchHint as text
          if hintText is not "" then
            if sessionPath is hintText or sessionPath contains hintText or sessionName contains hintText or windowTitle contains hintText or sessionTty is hintText then
              select candidateWindow
              tell candidateTab to select
              tell candidateSession to select
              activate
              return "matched:" & sessionName
            end if
          end if
        end repeat
      end repeat
    end repeat
  end repeat
  activate
end tell
return "activated"
"#
    )
}

fn activate_ghostty() -> Result<(), String> {
    let output = Command::new("open")
        .args(["-a", "Ghostty"])
        .output()
        .map_err(|error| format!("Failed to launch Ghostty: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        "Failed to activate Ghostty".to_string()
    } else {
        format!("Failed to activate Ghostty: {stderr}")
    })
}

fn focus_ghostty_window(conversation_id: &str, cwd: Option<&str>) -> Result<String, String> {
    let hints = build_focus_hints(conversation_id, cwd);

    if let Ok(message) = focus_ghostty_with_window_hints(&hints) {
        return Ok(message);
    }

    activate_ghostty()?;
    Ok("Activated Ghostty · exact terminal not found".to_string())
}

fn focus_ghostty_with_window_hints(hints: &[String]) -> Result<String, String> {
    let script = build_focus_ghostty_script(hints);
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|error| format!("Failed to run AppleScript: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "AppleScript focus failed".to_string()
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.strip_prefix("matched:").is_some() {
        Ok(format!(
            "Focused Ghostty · {}",
            stdout.trim_start_matches("matched:")
        ))
    } else {
        Ok("Activated Ghostty · exact terminal not found".to_string())
    }
}

fn build_focus_ghostty_script(hints: &[String]) -> String {
    let hints_source = hints
        .iter()
        .filter(|hint| !hint.trim().is_empty())
        .map(|hint| apple_script_string(hint))
        .collect::<Vec<_>>()
        .join(", ");
    let hints_source = if hints_source.is_empty() {
        "{}".to_string()
    } else {
        format!("{{{hints_source}}}")
    };

    format!(
        r#"set matchHints to {hints_source}
tell application "Ghostty"
  repeat with candidateWindow in windows
    set windowTitle to name of candidateWindow as text
    set windowId to id of candidateWindow as text
    repeat with candidateTab in tabs of candidateWindow
      set tabTitle to name of candidateTab as text
      set tabId to id of candidateTab as text
      repeat with candidateTerminal in terminals of candidateTab
        set terminalTitle to name of candidateTerminal as text
        set terminalId to id of candidateTerminal as text
        set terminalCwd to working directory of candidateTerminal as text
        repeat with matchHint in matchHints
          set hintText to matchHint as text
          if hintText is not "" then
            if terminalCwd is hintText or terminalCwd contains hintText or terminalTitle contains hintText or tabTitle contains hintText or windowTitle contains hintText or terminalId is hintText or tabId is hintText or windowId is hintText then
              select tab candidateTab
              focus candidateTerminal
              activate window candidateWindow
              return "matched:" & terminalCwd & " · " & terminalTitle
            end if
          end if
        end repeat
      end repeat
    end repeat
  end repeat
  activate
end tell
return "activated"
"#
    )
}

fn activate_appleterminal() -> Result<(), String> {
    let output = Command::new("open")
        .args(["-a", "Terminal"])
        .output()
        .map_err(|error| format!("Failed to launch Terminal: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if stderr.is_empty() {
        "Failed to activate Terminal".to_string()
    } else {
        format!("Failed to activate Terminal: {stderr}")
    })
}

fn focus_appleterminal_window(conversation_id: &str, cwd: Option<&str>) -> Result<String, String> {
    let hints = build_focus_hints(conversation_id, cwd);

    if let Ok(message) = focus_appleterminal_with_window_hints(&hints) {
        return Ok(message);
    }

    activate_appleterminal()?;
    Ok("Activated Terminal · exact terminal not found".to_string())
}

fn focus_appleterminal_with_window_hints(hints: &[String]) -> Result<String, String> {
    let script = build_focus_appleterminal_script(hints);
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .map_err(|error| format!("Failed to run AppleScript: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "AppleScript focus failed".to_string()
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if let Some(rest) = stdout.strip_prefix("matched:") {
        Ok(format!("Focused Terminal · {rest}"))
    } else {
        Ok("Activated Terminal · exact terminal not found".to_string())
    }
}

fn build_focus_appleterminal_script(hints: &[String]) -> String {
    let hints_source = hints
        .iter()
        .filter(|hint| !hint.trim().is_empty())
        .map(|hint| apple_script_string(hint))
        .collect::<Vec<_>>()
        .join(", ");
    let hints_source = if hints_source.is_empty() {
        "{}".to_string()
    } else {
        format!("{{{hints_source}}}")
    };

    // Terminal.app does not expose a session cwd, so match on window/tab title, the
    // running process name, and tty — then select that tab and bring it to front.
    format!(
        r#"set matchHints to {hints_source}
tell application "Terminal"
  repeat with candidateWindow in windows
    set windowTitle to ""
    try
      set windowTitle to (name of candidateWindow) as text
    end try
    repeat with candidateTab in tabs of candidateWindow
      set tabTitle to ""
      try
        set tabTitle to (custom title of candidateTab) as text
      end try
      set tabProcess to ""
      try
        set tabProcess to (processes of candidateTab) as text
      end try
      set tabTty to ""
      try
        set tabTty to (tty of candidateTab) as text
      end try
      repeat with matchHint in matchHints
        set hintText to matchHint as text
        if hintText is not "" then
          if tabTitle contains hintText or windowTitle contains hintText or tabProcess contains hintText or tabTty is hintText then
            set frontmost of candidateWindow to true
            set selected tab of candidateWindow to candidateTab
            activate
            return "matched:" & tabTitle
          end if
        end if
      end repeat
    end repeat
  end repeat
  activate
end tell
return "activated"
"#
    )
}

fn apple_script_string(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
        .replace('\r', " ");
    format!("\"{escaped}\"")
}

fn display_preference_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|directory| directory.join(DISPLAY_PREFERENCE_FILE))
        .map_err(|error| format!("Could not resolve Gyredeck config directory: {error}"))
}

fn read_display_preference(app: &tauri::AppHandle) -> Option<DisplayPreference> {
    let path = display_preference_path(app).ok()?;
    let contents = fs::read_to_string(path).ok()?;
    serde_json::from_str(&contents).ok()
}

fn write_display_preference(
    app: &tauri::AppHandle,
    preference: &DisplayPreference,
) -> Result<(), String> {
    let path = display_preference_path(app)?;
    let parent = path
        .parent()
        .ok_or_else(|| "Display preference path has no parent directory".to_string())?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Could not create Gyredeck config directory: {error}"))?;
    let temporary_path = path.with_extension("json.tmp");
    let contents = serde_json::to_vec_pretty(preference)
        .map_err(|error| format!("Could not encode display preference: {error}"))?;
    fs::write(&temporary_path, contents)
        .map_err(|error| format!("Could not write display preference: {error}"))?;
    fs::rename(&temporary_path, &path)
        .map_err(|error| format!("Could not save display preference: {error}"))?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn appkit_display_id(screen: &NSScreen) -> Option<String> {
    let description = screen.deviceDescription();
    let key = NSString::from_str("NSScreenNumber");
    let value = description.objectForKey(&key)?;
    // SAFETY: NSScreenNumber is documented as an NSNumber-compatible unsigned display id.
    let display_id: usize = unsafe { msg_send![&*value, unsignedIntegerValue] };
    Some(format!("macos:{display_id}"))
}

#[cfg(target_os = "macos")]
pub(crate) fn appkit_display_option(
    screen: &NSScreen,
    primary_display_id: Option<&str>,
) -> Option<DisplayOption> {
    let id = appkit_display_id(screen)?;
    let name = screen.localizedName().to_string();
    let frame = screen.frame();
    let backing_frame =
        screen.convertRectToBacking(NSRect::new(NSPoint::new(0.0, 0.0), frame.size));
    let width = backing_frame.size.width.max(1.0).round() as u32;
    let height = backing_frame.size.height.max(1.0).round() as u32;
    let scale_factor = if frame.size.width > 0.0 {
        backing_frame.size.width / frame.size.width
    } else {
        1.0
    };
    let fingerprint = format!("{name}|{width}x{height}|{scale_factor:.3}");

    Some(DisplayOption {
        is_primary: primary_display_id == Some(id.as_str()),
        id,
        fingerprint,
        name,
        width,
        height,
        scale_factor,
    })
}

#[cfg(target_os = "macos")]
pub(crate) fn resolve_appkit_screen(
    screens: &NSArray<NSScreen>,
    preference: Option<&DisplayPreference>,
) -> (Option<Retained<NSScreen>>, bool) {
    if let Some(preference) = preference {
        if let Some(screen) = screens
            .iter()
            .find(|screen| appkit_display_id(screen).is_some_and(|id| id == preference.id))
        {
            return (Some(screen), false);
        }
        if let Some(screen) = screens.iter().find(|screen| {
            appkit_display_option(screen, None)
                .is_some_and(|option| option.fingerprint == preference.fingerprint)
        }) {
            return (Some(screen), false);
        }
    }

    (screens.iter().next(), preference.is_some())
}

#[cfg(target_os = "macos")]
fn display_state_for_platform(window: &tauri::WebviewWindow) -> Option<DisplayStateSnapshot> {
    let mtm = MainThreadMarker::new()?;
    let screens = NSScreen::screens(mtm);
    let primary_display_id = screens
        .iter()
        .next()
        .and_then(|screen| appkit_display_id(&screen));
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let (active_screen, fallback_active) = resolve_appkit_screen(&screens, preference.as_ref());
    let active_display_id = active_screen.as_deref().and_then(appkit_display_id);
    let selected_display_id = if preference.is_none() || !fallback_active {
        active_display_id.clone()
    } else {
        None
    };
    let displays = screens
        .iter()
        .filter_map(|screen| appkit_display_option(&screen, primary_display_id.as_deref()))
        .collect();

    Some(DisplayStateSnapshot {
        displays,
        preferred_display_id: preference.as_ref().map(|selection| selection.id.clone()),
        preferred_display_name: preference.map(|selection| selection.name),
        selected_display_id,
        active_display_id,
        fallback_active,
    })
}

#[cfg(not(target_os = "macos"))]
fn monitor_display_option(
    monitor: &tauri::window::Monitor,
    primary_id: Option<&str>,
) -> DisplayOption {
    let name = monitor
        .name()
        .cloned()
        .unwrap_or_else(|| "Display".to_string());
    let size = monitor.size();
    let position = monitor.position();
    let scale_factor = monitor.scale_factor();
    let fingerprint = format!("{name}|{}x{}|{scale_factor:.3}", size.width, size.height);
    let id = format!("monitor:{fingerprint}|{},{}", position.x, position.y);
    DisplayOption {
        is_primary: primary_id == Some(id.as_str()),
        id,
        fingerprint,
        name,
        width: size.width,
        height: size.height,
        scale_factor,
    }
}

#[cfg(not(target_os = "macos"))]
fn display_state_for_platform(window: &tauri::WebviewWindow) -> Option<DisplayStateSnapshot> {
    let monitors = window.available_monitors().ok()?;
    let primary = window.primary_monitor().ok().flatten();
    let primary_option = primary
        .as_ref()
        .map(|monitor| monitor_display_option(monitor, None));
    let primary_id = primary_option.as_ref().map(|option| option.id.as_str());
    let displays: Vec<_> = monitors
        .iter()
        .map(|monitor| monitor_display_option(monitor, primary_id))
        .collect();
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let matched = preferred_display_index(&displays, preference.as_ref())
        .and_then(|index| displays.get(index));
    let fallback_active = preference.is_some() && matched.is_none();
    let active_display_id = matched
        .map(|display| display.id.clone())
        .or_else(|| primary_option.map(|display| display.id))
        .or_else(|| displays.first().map(|display| display.id.clone()));
    let selected_display_id = if preference.is_none() || !fallback_active {
        active_display_id.clone()
    } else {
        None
    };

    Some(DisplayStateSnapshot {
        displays,
        preferred_display_id: preference.as_ref().map(|selection| selection.id.clone()),
        preferred_display_name: preference.map(|selection| selection.name),
        selected_display_id,
        active_display_id,
        fallback_active,
    })
}

#[tauri::command]
fn display_state(window: tauri::WebviewWindow) -> Result<DisplayStateSnapshot, String> {
    if let Some(state) = display_state_for_platform(&window) {
        return Ok(state);
    }

    let (sender, receiver) = mpsc::channel();
    let scheduled_window = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = sender.send(display_state_for_platform(&scheduled_window));
        })
        .map_err(|error| format!("Could not query displays: {error}"))?;

    receiver
        .recv_timeout(Duration::from_millis(500))
        .map_err(|_| "Timed out while querying displays".to_string())?
        .ok_or_else(|| "No displays are available".to_string())
}

#[tauri::command]
fn select_display(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    display_id: String,
) -> Result<DisplayStateSnapshot, String> {
    let current = display_state(window.clone())?;
    let selected = current
        .displays
        .iter()
        .find(|display| display.id == display_id)
        .ok_or_else(|| "That display is no longer connected".to_string())?;
    let preference = DisplayPreference {
        id: selected.id.clone(),
        fingerprint: selected.fingerprint.clone(),
        name: selected.name.clone(),
    };

    let preference_state = app.state::<DisplayPreferenceState>();
    let previous = preference_state.get();
    preference_state.set(Some(preference.clone()));
    if let Err(error) = position_main_window_on_selected_display(&window) {
        preference_state.set(previous.clone());
        let _ = position_main_window(&window);
        return Err(error);
    }
    if let Err(error) = write_display_preference(&app, &preference) {
        preference_state.set(previous);
        let _ = position_main_window(&window);
        return Err(error);
    }
    display_state(window)
}

fn position_main_window(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    let width = f64::from(window.outer_size()?.width);
    position_main_window_for_physical_width(window, width)
}

#[cfg(target_os = "macos")]
fn main_window_matches_selected_frame(window: &tauri::WebviewWindow) -> Option<bool> {
    let mtm = MainThreadMarker::new()?;
    let ns_window_ptr = window.ns_window().ok()?;
    let screens = NSScreen::screens(mtm);
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let (screen, _) = resolve_appkit_screen(&screens, preference.as_ref());
    let screen = screen?;

    // SAFETY: Tauri owns this NSWindow and this helper only runs on AppKit's main thread.
    unsafe {
        let ns_window: &NSWindow = &*ns_window_ptr.cast();
        let frame = ns_window.frame();
        let screen_frame = screen.frame();
        let expected_x =
            screen_frame.origin.x + (screen_frame.size.width / 2.0) - (frame.size.width / 2.0);
        let expected_y = screen_frame.origin.y + screen_frame.size.height - frame.size.height;
        Some(
            (frame.origin.x - expected_x).abs() <= 1.0
                && (frame.origin.y - expected_y).abs() <= 1.0,
        )
    }
}

#[cfg(not(target_os = "macos"))]
fn main_window_matches_selected_frame(window: &tauri::WebviewWindow) -> Option<bool> {
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let monitors = window.available_monitors().ok()?;
    let monitor = preference
        .as_ref()
        .and_then(|selection| {
            monitors
                .iter()
                .find(|monitor| monitor_display_option(monitor, None).id == selection.id)
                .or_else(|| {
                    monitors.iter().find(|monitor| {
                        monitor_display_option(monitor, None).fingerprint == selection.fingerprint
                    })
                })
        })
        .cloned()
        .or(window.primary_monitor().ok().flatten())
        .or(window.current_monitor().ok().flatten())?;
    let frame_position = window.outer_position().ok()?;
    let frame_width = window.outer_size().ok()?.width;
    let monitor_position = monitor.position();
    let monitor_size = monitor.size();
    let expected_x =
        monitor_position.x + ((monitor_size.width.saturating_sub(frame_width)) / 2) as i32;
    Some(frame_position.x == expected_x && frame_position.y == monitor_position.y)
}

#[tauri::command]
fn reconcile_display(window: tauri::WebviewWindow) -> Result<DisplayStateSnapshot, String> {
    reconcile_display_position(&window)?;
    display_state(window)
}

#[cfg(target_os = "macos")]
fn reconcile_display_position(window: &tauri::WebviewWindow) -> Result<(), String> {
    if let Some(matches) = main_window_matches_selected_frame(window) {
        if matches || position_main_window_with_appkit(window, None, false) {
            return Ok(());
        }
        return Err("Could not reconcile Gyredeck display position".to_string());
    }

    let (sender, receiver) = mpsc::channel();
    let scheduled_window = window.clone();
    window
        .run_on_main_thread(move || {
            let matches = main_window_matches_selected_frame(&scheduled_window) == Some(true);
            let positioned =
                matches || position_main_window_with_appkit(&scheduled_window, None, false);
            let _ = sender.send(positioned);
        })
        .map_err(|error| format!("Could not schedule display reconciliation: {error}"))?;

    if receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err("Timed out while reconciling Gyredeck display position".to_string())
    }
}

#[cfg(not(target_os = "macos"))]
fn reconcile_display_position(window: &tauri::WebviewWindow) -> Result<(), String> {
    if main_window_matches_selected_frame(window) == Some(true) {
        return Ok(());
    }
    position_main_window(window)
        .map_err(|error| format!("Could not reconcile Gyredeck display position: {error}"))
}

#[cfg(target_os = "macos")]
fn position_main_window_on_selected_display(window: &tauri::WebviewWindow) -> Result<(), String> {
    if position_main_window_with_appkit(window, None, true) {
        return Ok(());
    }

    let (sender, receiver) = mpsc::channel();
    let scheduled_window = window.clone();
    window
        .run_on_main_thread(move || {
            let _ = sender.send(position_main_window_with_appkit(
                &scheduled_window,
                None,
                true,
            ));
        })
        .map_err(|error| format!("Could not schedule display move: {error}"))?;

    if receiver
        .recv_timeout(Duration::from_millis(500))
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err("The selected display disconnected before Gyredeck could move".to_string())
    }
}

#[cfg(not(target_os = "macos"))]
fn position_main_window_on_selected_display(window: &tauri::WebviewWindow) -> Result<(), String> {
    let state = display_state(window.clone())?;
    if state.selected_display_id.is_none() {
        return Err("The selected display disconnected before Gyredeck could move".to_string());
    }
    position_main_window(window)
        .map_err(|error| format!("Could not move Gyredeck to the selected display: {error}"))
}

fn position_main_window_for_physical_width(
    window: &tauri::WebviewWindow,
    width: f64,
) -> tauri::Result<()> {
    position_main_window_for_platform(window, width)
}

#[cfg(target_os = "macos")]
fn position_main_window_for_platform(
    window: &tauri::WebviewWindow,
    _width: f64,
) -> tauri::Result<()> {
    if position_main_window_with_appkit(window, None, false) {
        return Ok(());
    }

    let scheduled_window = window.clone();
    window.run_on_main_thread(move || {
        let _ = position_main_window_with_appkit(&scheduled_window, None, false);
    })?;
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn position_main_window_for_platform(
    window: &tauri::WebviewWindow,
    width: f64,
) -> tauri::Result<()> {
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let monitors = window.available_monitors()?;
    let monitor = preference
        .as_ref()
        .and_then(|selection| {
            monitors
                .iter()
                .find(|monitor| monitor_display_option(monitor, None).id == selection.id)
                .or_else(|| {
                    monitors.iter().find(|monitor| {
                        monitor_display_option(monitor, None).fingerprint == selection.fingerprint
                    })
                })
        })
        .cloned()
        .or(window.primary_monitor()?)
        .or(window.current_monitor()?);

    if let Some(monitor) = monitor {
        let monitor_position = monitor.position();
        let monitor_size = monitor.size();
        let centered_offset =
            ((f64::from(monitor_size.width) - width).max(0.0) / 2.0).round() as i32;
        let x = monitor_position.x + centered_offset;
        window.set_position(tauri::PhysicalPosition::new(x, monitor_position.y))?;
    }

    Ok(())
}

#[cfg(target_os = "macos")]
fn position_main_window_with_appkit(
    window: &tauri::WebviewWindow,
    target_size: Option<(f64, f64)>,
    require_preferred_display: bool,
) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };

    let Ok(ns_window_ptr) = window.ns_window() else {
        return false;
    };
    let screens = NSScreen::screens(mtm);
    let preference = window.app_handle().state::<DisplayPreferenceState>().get();
    let (screen, fallback_active) = resolve_appkit_screen(&screens, preference.as_ref());
    if require_preferred_display && fallback_active {
        return false;
    }
    let Some(screen) = screen else {
        return false;
    };

    // SAFETY: Tauri gives us the backing NSWindow pointer for this WebviewWindow.
    // We only touch AppKit from the main thread (guarded above), matching AppKit's thread rules.
    unsafe {
        let ns_window: &NSWindow = &*ns_window_ptr.cast();
        let frame = ns_window.frame();
        let (width, height) = target_size.unwrap_or((frame.size.width, frame.size.height));
        let screen_frame = screen.frame();
        let x = screen_frame.origin.x + (screen_frame.size.width / 2.0) - (width / 2.0);
        let y = screen_frame.origin.y + screen_frame.size.height - height;

        if target_size.is_some() {
            ns_window.setFrame_display(
                NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)),
                true,
            );
        } else {
            ns_window.setFrameOrigin(NSPoint::new(x, y));
        }
    }

    true
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn hide_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

/// Toggle the menu-bar utility window: hide it if visible, otherwise show + focus.
/// The window is user-movable and keeps its position, so we never reposition it.
fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        if window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        } else {
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

/// Let the borderless window float onto the active Space — including over another
/// app's full-screen Space — so the tray toggle always surfaces it. Without
/// `FullScreenAuxiliary` a borderless window stays hidden behind full-screen apps.
#[cfg(target_os = "macos")]
fn configure_overlay_window(window: &tauri::WebviewWindow) {
    use objc2_app_kit::NSWindowCollectionBehavior;
    let Ok(ptr) = window.ns_window() else {
        return;
    };
    // SAFETY: Tauri owns this NSWindow; this runs on AppKit's main thread during setup.
    unsafe {
        let ns_window: &NSWindow = &*ptr.cast();
        ns_window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary,
        );
    }
}

/// Whether the tray is currently showing the attention badge. Kept so a system
/// appearance change can re-pick the matching icon without the frontend re-sending.
#[derive(Default)]
struct TrayAttentionState(std::sync::atomic::AtomicBool);

/// Point the tray at the icon for `attention`, and set template mode to match.
///
/// The idle mark is a macOS template image, so the system tints it for the current menu
/// bar. The attention mark cannot be: its badge is red and template mode keeps only the
/// alpha channel. That also means it does not follow the appearance on its own, so one
/// file is rendered per theme and the matching one is chosen here — and re-chosen from
/// the ThemeChanged handler while the badge is up.
///
/// Both properties must be set on every transition. Leaving is_template false while
/// showing the white idle mark would make it invisible on a light menu bar.
fn apply_tray_icon(app: &tauri::AppHandle, attention: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    if !attention {
        let _ = tray.set_icon(Some(tauri::include_image!("icons/tray-icon.png")));
        let _ = tray.set_icon_as_template(true);
        return;
    }
    let dark = app
        .get_webview_window("main")
        .and_then(|window| window.theme().ok())
        .map(|theme| theme == tauri::Theme::Dark)
        .unwrap_or(true);
    let icon = if dark {
        tauri::include_image!("icons/tray-icon-attention-dark.png")
    } else {
        tauri::include_image!("icons/tray-icon-attention-light.png")
    };
    let _ = tray.set_icon(Some(icon));
    let _ = tray.set_icon_as_template(false);
}

/// Raise or clear the tray's attention badge. The frontend owns session state, so it
/// decides when any session is waiting on the user; this only renders that.
#[tauri::command]
fn set_tray_attention(app: tauri::AppHandle, active: bool) {
    app.state::<TrayAttentionState>()
        .0
        .store(active, std::sync::atomic::Ordering::Relaxed);
    apply_tray_icon(&app, active);
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, TRAY_SHOW, "Show Gyredeck", true, None::<&str>)?;
    let hide = MenuItem::with_id(app, TRAY_HIDE, "Hide Overlay", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let quit = MenuItem::with_id(app, TRAY_QUIT, "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &hide, &separator, &quit])?;
    TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Gyredeck")
        .icon(tauri::include_image!("icons/tray-icon.png"))
        .icon_as_template(true)
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_main_window(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            TRAY_SHOW => show_main_window(app),
            TRAY_HIDE => hide_main_window(app),
            TRAY_QUIT => app.exit(0),
            _ => {}
        })
        .build(app)?;

    Ok(())
}

/// GUI apps launched from Finder inherit a minimal PATH, so Homebrew (`gh`) and
/// nvm (`node`) binaries are not found. Import the login+interactive shell PATH
/// once at startup so every `Command::new(...)` and the bundled bridge resolve.
#[cfg(target_os = "macos")]
fn import_shell_path() {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let Ok(output) = Command::new(shell)
        .args(["-ilc", "printf '__AAPATH__%s__AAEND__' \"$PATH\""])
        .output()
    else {
        return;
    };
    let out = String::from_utf8_lossy(&output.stdout);
    if let (Some(start), Some(end)) = (out.find("__AAPATH__"), out.find("__AAEND__")) {
        let path = &out[start + "__AAPATH__".len()..end];
        if !path.is_empty() {
            std::env::set_var("PATH", path);
        }
    }
}

pub fn run() {
    // Credential-helper mode: `gyredeck-desktop git-credential <op>`. Answer git's
    // auth request from the token store and exit before any UI initialization.
    let mut cli = std::env::args().skip(1);
    if cli.next().as_deref() == Some("git-credential") {
        let op = cli.next().unwrap_or_default();
        github::run_credential_helper(&op);
        return;
    }

    #[cfg(target_os = "macos")]
    import_shell_path();

    let command_handler: Box<tauri::ipc::InvokeHandler<tauri::Wry>> =
        Box::new(tauri::generate_handler![
            app_stream::app_events,
            agy_usage,
            usage_settings_set,
            session_registry_load,
            session_registry_save,
            app_file_load,
            app_file_save,
            bridge_health,
            get_bridge_port,
            mail_rooms,
            sync_room,
            sync_create,
            sync_join,
            sync_issue_join_code,
            session_names,
            codex_hook_trust,
            set_session_name,
            sync_close,
            sync_leave,
            discord_status,
            discord_set_token,
            discord_set_forum,
            discord_start_pairing,
            discord_remove,
            discord_reconnect,
            discord_connect,
            discord_disconnect,
            discord_retry_leave,
            discord_approvals,
            discord_approvals_setup,
            discord_approvals_confirm,
            discord_approvals_unlock,
            discord_approvals_remove,
            heavy_status,
            heavy_stop,
            heavy_remove,
            heavy_patterns,
            set_heavy_patterns,
            set_bridge_port,
            claude_usage,
            codex_usage,
            display_state,
            focus_terminal,
            install_claude_hook,
            claude_hook_status,
            sync_replies_allowed,
            set_sync_replies_allowed,
            install_agy_hook,
            uninstall_agy_statusline,
            agy_hook_status,
            install_codex_hook,
            codex_hook_status,
            github_repo_status,
            github_available_repos,
            github_accounts,
            github_switch_account,
            github_import_from_gh,
            import_from_glab,
            github_remove_account,
            get_sync_identity,
            set_sync_identity,
            device_start,
            device_poll,
            github_credential_helper_status,
            github_credential_helper_enable,
            github_credential_helper_disable,
            control_local_service,
            local_services,
            deliver_notification,
            notification_permission_state,
            open_external_url,
            reconcile_display,
            request_notification_permission,
            open_notification_settings,
            set_keep_awake,
            keep_awake_page,
            launch_at_login_enabled,
            set_launch_at_login,
            install_codex_notify,
            codex_notify_status,
            set_tray_attention,
            select_display
        ]);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // Registered for its Rust side only. The matching JS package would be the
        // ordinary way to reach it, and the bundle budget has a hundred bytes spare.
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(KeepAwakeState::default())
        .manage(session_store::SessionStoreState::default())
        .manage(app_files::AppFilesState::default())
        .manage(TrayAttentionState::default())
        .manage(DisplayPreferenceState::default())
        .manage(LocalServicesControlState::default())
        .manage(StandaloneBridgeState::default())
        .manage(broker::BrokerState::default())
        .manage(heavy_watch::HeavyWatchState::default())
        .manage(discord::DiscordState::default())
        .manage(app_stream::AppStreamState::default())
        .invoke_handler(move |invoke| command_handler(invoke))
        .setup(|app| {
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let awake = app.handle().clone();
            app.state::<discord::DiscordState>().on_rooms(std::sync::Arc::new(move |rooms| awake.state::<KeepAwakeState>().set_discord_rooms(rooms)));
            let power = app.handle().clone();
            let listening = sleep_wake::start(std::sync::Arc::new(move |event| {
                let discord = power.state::<discord::DiscordState>();
                match event {
                    sleep_wake::Event::WillSleep => discord.will_sleep(),
                    sleep_wake::Event::Woke => discord.woke(),
                }
            }));
            if let Err(error) = listening {
                eprintln!("Gyredeck cannot say sleep and wake on Discord: {error}");
            }
            notification::initialize();
            let preference = read_display_preference(app.handle());
            app.state::<DisplayPreferenceState>().set(preference);

            // The broker's secret is minted before the bridge starts, so every bridge hears
            // it on its stdin before it serves. Without one the broker is not started at
            // all: hooks find no socket and use the old path, the bridge protects nothing,
            // and `/health` says `vouching: false` — the world before #136, said out loud,
            // never a broker that collects plain.
            let broker_secret = match app.state::<broker::BrokerState>().secret() {
                Ok(secret) => Some(secret),
                Err(error) => {
                    eprintln!("Gyredeck mailbox broker is disabled, no secret could be minted: {error}");
                    None
                }
            };
            if let Some(secret) = broker_secret.as_ref() {
                let bindings = std::sync::Arc::clone(&app.state::<broker::BrokerState>().bindings);
                app.state::<StandaloneBridgeState>().set_broker_handshake(standalone_bridge::BrokerHandshake {
                    secret: secret.clone(),
                    protected: std::sync::Arc::new(move || {
                        bindings
                            .lock()
                            .map(|table| table.ledger_lines())
                            .map_err(|_| "the ledger's lock is poisoned".to_string())
                    }),
                });
            }
            match app.path().resolve(
                "gyredeck-bridge.mjs",
                tauri::path::BaseDirectory::Resource,
            ) {
                Ok(path) => {
                    if let Err(error) = app.state::<StandaloneBridgeState>().start(path) {
                        eprintln!("Gyredeck standalone bridge is unavailable: {error}");
                    }
                }
                Err(error) => {
                    eprintln!("Gyredeck standalone bridge resource is unavailable: {error}");
                }
            }
            // The Discord connector (#199) starts only when a bot token is kept; without
            // one this remembers where it is and starts nothing.
            match (
                standalone_bridge::find_node_binary(),
                app.path().resolve("gyredeck-discord.mjs", tauri::path::BaseDirectory::Resource),
            ) {
                (Some(node), Ok(path)) => {
                    if let Err(error) = app.state::<discord::DiscordState>().start(node, path) {
                        eprintln!("Gyredeck Discord connector is unavailable: {error}");
                    }
                }
                (None, _) => eprintln!("Gyredeck Discord connector is unavailable: Node.js was not found"),
                (_, Err(error)) => eprintln!("Gyredeck Discord connector resource is unavailable: {error}"),
            }
            // The mailbox broker listens beside the bridge. A collect it has decided on is
            // one bridge call with the machine token and the broker's word, for the session
            // the OS bound; a bind is answered only once the bridge acknowledged it, so the
            // bridge can refuse that session's old path from then on.
            if let Some(secret) = broker_secret.as_ref() {
                app_stream::spawn(app.handle().clone(), secret.clone());
            }
            if let Some(secret) = broker_secret {
                let collect = {
                    let secret = secret.clone();
                    std::sync::Arc::new(move |session: &str, limit: u64, waking_only: bool| {
                        let waking = if waking_only { "&waking=1" } else { "" };
                        let path = format!("/mail/inbox?as={session}&collect=1&limit={limit}{waking}");
                        standalone_bridge::bridge_request_vouched("GET", &path, None, &secret).map(|(_, body)| body)
                    })
                };
                let report_bound = {
                    let secret = secret.clone();
                    std::sync::Arc::new(move |session: &str, generation: u64| {
                    let body = serde_json::json!({ "conversationId": session, "generation": generation }).to_string();
                    standalone_bridge::bridge_request_vouched("POST", "/broker/bound", Some(body), &secret).and_then(
                        |(status, body)| if status == 200 { Ok(()) } else { Err(format!("HTTP {status}: {body}")) },
                    )
                    })
                };
                // A confirm the broker vouched for (#294): the bound session, never one the
                // caller named, let into the room with the password it pasted.
                let confirm = {
                    let secret = secret.clone();
                    std::sync::Arc::new(move |session: &str, room: &str, password: &str| {
                        // No room named (#344): the bridge finds the session's own, in the same call.
                        let room = if room.is_empty() { "own" } else { room };
                        let body = serde_json::json!({ "conversationId": session, "password": password }).to_string();
                        standalone_bridge::bridge_request_vouched("POST", &format!("/sync/rooms/{room}/confirm"), Some(body), &secret)
                    })
                };
                // A use the broker vouched for (#374): the bound session spends its own approval
                // of one exact command, never one another session asked for.
                let use_approval = {
                    let secret = secret.clone();
                    std::sync::Arc::new(move |session: &str, room: &str, command: &str| {
                        let room = if room.is_empty() {
                            let (_, found) = standalone_bridge::bridge_request_vouched("GET", &format!("/sync/rooms?as={session}"), None, &secret)?;
                            match found.get("room").and_then(serde_json::Value::as_str) {
                                Some(room) => room.to_string(),
                                None => return Ok((404, serde_json::json!({ "ok": false, "error": "no_live_approval", "message": "This session is in no room." }))),
                            }
                        } else {
                            room.to_string()
                        };
                        let body = serde_json::json!({ "as": session, "command": command }).to_string();
                        standalone_bridge::bridge_request_vouched("POST", &format!("/mail/{room}/approval/use"), Some(body), &secret)
                    })
                };
                // The bound session's room now (#397), read with the broker's word: what an
                // Antigravity Stop hook checks before telling its agent to start a wait.
                let room_of = {
                    let secret = secret.clone();
                    std::sync::Arc::new(move |session: &str| {
                        standalone_bridge::bridge_request_vouched("GET", &format!("/sync/rooms?as={session}"), None, &secret)
                    })
                };
                if let Err(error) = app.state::<broker::BrokerState>().start_default(collect, report_bound, confirm, use_approval, room_of, secret) {
                    eprintln!("Gyredeck mailbox broker is unavailable: {error}");
                }
            }
            // Heavy runs started outside the helper (#245): reported with the app's word, so
            // without one there is nothing to report with and the watcher is not started.
            if let Ok(secret) = app.state::<broker::BrokerState>().secret() {
                let watch = app.state::<heavy_watch::HeavyWatchState>();
                watch.load();
                let bindings = std::sync::Arc::clone(&app.state::<broker::BrokerState>().bindings);
                let session_of = std::sync::Arc::new(move |pid: i32| broker::session_of_pid(&bindings, pid));
                let handle = app.handle().clone();
                let emit = std::sync::Arc::new(move |state: serde_json::Value| {
                    use tauri::Emitter;
                    let _ = handle.emit("heavy_state", state);
                });
                let awake = app.handle().clone();
                let keep_awake = std::sync::Arc::new(move |seen| awake.state::<KeepAwakeState>().set_heavy(seen, std::time::Instant::now()));
                if let Err(error) = heavy_watch::start(&watch, secret, session_of, emit, keep_awake) {
                    eprintln!("{error}");
                }
            }

            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "macos")]
                configure_overlay_window(&window);
                let hide_target = window.clone();
                window.on_window_event(move |event| {
                    // Menu-bar utility window: closing hides instead of quitting. It stays
                    // open on focus loss so it can sit alongside other windows.
                    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        let _ = hide_target.hide();
                    }
                    // The attention icon is not a template image, so it does not follow
                    // the menu bar on its own — re-pick it when the appearance flips.
                    if let tauri::WindowEvent::ThemeChanged(_) = event {
                        let app = hide_target.app_handle();
                        if app
                            .state::<TrayAttentionState>()
                            .0
                            .load(std::sync::atomic::Ordering::Relaxed)
                        {
                            apply_tray_icon(app, true);
                        }
                    }
                });

                // The window is configured as visible: false so the overlay setup above
                // lands before its first paint; show it now that the setup is done.
                // Without this, launching the app put a tray icon on the menu bar and
                // nothing else — there is no Dock icon to bounce, so an explicit launch
                // looked like it had failed, and the window needed a second click on the
                // tray. RunEvent::Reopen only covers clicking the app icon while the app
                // is already running; macOS does not send it for a cold start.
                //
                // Every launch is user-initiated today. If launch-at-login is added, gate
                // this on the launch not coming from the login item, or the window will
                // appear on every boot.
                let _ = window.show();
                let _ = window.set_focus();
            }

            setup_tray(app)?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build Gyredeck desktop");

    app.run(|app_handle, event| match event {
        tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit => {
            app_handle.state::<broker::BrokerState>().stop();
            // Before the bridge: every room ends with it, and each followed post is told so.
            app_handle.state::<discord::DiscordState>().shutdown();
            app_handle.state::<StandaloneBridgeState>().stop();
            app_handle.state::<KeepAwakeState>().release_all();
        }
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } if label == "main" => {
            app_handle.state::<KeepAwakeState>().release_all();
        }
        // Clicking the app icon (Launchpad/Dock/Finder) while the menu-bar app is
        // already running fires Reopen; surface the window instead of doing nothing.
        tauri::RunEvent::Reopen { .. } => {
            show_main_window(app_handle);
        }
        _ => {}
    });
}

#[cfg(test)]
mod transport_safety_tests {
    use super::*;

    #[test]
    fn loopback_guard_accepts_only_the_local_language_server() {
        assert!(is_loopback_ls_url(&antigravity_ls_url("https", 42100, "GetUserStatus")));
        assert!(is_loopback_ls_url(&antigravity_ls_url("http", 42100, "GetUserStatus")));
        // The client behind this guard skips certificate validation, so anything that
        // could leave the machine has to be refused — including hosts that merely look
        // local, and the loopback name appearing anywhere but the host.
        assert!(!is_loopback_ls_url("https://127.0.0.1.evil.test:443/x"));
        assert!(!is_loopback_ls_url("https://example.test/127.0.0.1:1/x"));
        assert!(!is_loopback_ls_url("https://localhost:42100/x"));
        assert!(!is_loopback_ls_url("https://10.0.0.5:42100/x"));
    }

    #[test]
    fn custom_oauth_url_must_be_tls_or_loopback() {
        assert!(is_confidential_oauth_url("https://api.anthropic.com"));
        assert!(is_confidential_oauth_url("http://localhost:8000"));
        assert!(is_confidential_oauth_url("http://127.0.0.1:8000"));
        assert!(is_confidential_oauth_url("http://[::1]:8000"));
        // A refresh token would cross the network in the clear.
        assert!(!is_confidential_oauth_url("http://api.anthropic.com"));
        assert!(!is_confidential_oauth_url("http://localhost.evil.test:8000"));
        // Userinfo is not the host. Splitting the authority by hand read `localhost` here
        // and let the request go to `evil.example` with a bearer token on it; a parser
        // sees what the client sending the request will see.
        assert!(!is_confidential_oauth_url("http://localhost:8000@evil.example"));
        assert!(!is_confidential_oauth_url("http://127.0.0.1@evil.example/"));
        assert!(!is_confidential_oauth_url("http://user:127.0.0.1@evil.example"));
        assert!(!is_confidential_oauth_url("ftp://localhost"));
        assert!(!is_confidential_oauth_url("not a url"));
        assert!(!is_confidential_oauth_url(""));
        assert!(!is_confidential_oauth_url("ftp://api.anthropic.com"));
        assert!(!is_confidential_oauth_url("api.anthropic.com"));
    }
}

#[cfg(test)]
mod display_selection_tests {
    use super::*;

    fn display(id: &str, fingerprint: &str) -> DisplayOption {
        DisplayOption {
            id: id.to_string(),
            fingerprint: fingerprint.to_string(),
            name: id.to_string(),
            width: 2560,
            height: 1440,
            scale_factor: 2.0,
            is_primary: id == "primary",
        }
    }

    #[test]
    fn selected_display_matches_exact_native_id_first() {
        let displays = vec![
            display("same-model-a", "studio"),
            display("external", "studio"),
        ];
        let preference = DisplayPreference {
            id: "external".to_string(),
            fingerprint: "studio".to_string(),
            name: "Studio Display".to_string(),
        };

        assert_eq!(
            preferred_display_index(&displays, Some(&preference)),
            Some(1)
        );
    }

    #[test]
    fn selected_display_recovers_by_fingerprint_when_native_id_changes() {
        let displays = vec![display("primary", "built-in"), display("new-id", "studio")];
        let preference = DisplayPreference {
            id: "old-id".to_string(),
            fingerprint: "studio".to_string(),
            name: "Studio Display".to_string(),
        };

        assert_eq!(
            preferred_display_index(&displays, Some(&preference)),
            Some(1)
        );
    }

    #[test]
    fn disconnected_preference_has_no_match_so_platform_can_fallback_to_primary() {
        let displays = vec![display("primary", "built-in")];
        let preference = DisplayPreference {
            id: "external".to_string(),
            fingerprint: "studio".to_string(),
            name: "Studio Display".to_string(),
        };

        assert_eq!(preferred_display_index(&displays, Some(&preference)), None);
        assert_eq!(preferred_display_index(&displays, None), None);
    }

    fn claude_auth(access_token: &str, refresh_token: &str) -> ClaudeAuthState {
        ClaudeAuthState {
            credentials: ClaudeCredentialsFile {
                claude_ai_oauth: Some(ClaudeOauth {
                    access_token: Some(access_token.to_string()),
                    refresh_token: Some(refresh_token.to_string()),
                    expires_at: None,
                    subscription_type: None,
                    rate_limit_tier: None,
                    scopes: Some(vec!["user:profile".to_string()]),
                }),
            },
            service_name: Some("Claude Code-credentials".to_string()),
            file_path: None,
            inference_only: false,
            oauth_config: ClaudeOauthConfig {
                usage_url: CLAUDE_USAGE_URL.to_string(),
                oauth_file_suffix: String::new(),
            },
        }
    }

    #[test]
    fn claude_environment_token_is_a_fallback_not_a_stored_login_override() {
        let stored = claude_auth("stored-access", "stored-refresh");
        let candidates = claude_auth_candidates_from(
            vec![stored.clone()],
            Some("environment-access".to_string()),
            stored.oauth_config.clone(),
        );

        assert_eq!(candidates.len(), 2);
        assert_eq!(
            claude_access_token(&candidates[0]).as_deref(),
            Ok("stored-access")
        );
        assert!(!candidates[0].inference_only);
        assert_eq!(
            claude_access_token(&candidates[1]).as_deref(),
            Ok("environment-access")
        );
        assert!(candidates[1].inference_only);
    }

    #[test]
    fn claude_last_good_cache_is_credential_scoped() {
        let first = claude_auth("first-access", "first-refresh");
        let second = claude_auth("second-access", "second-refresh");
        let snapshot = CodexUsageSnapshot {
            provider_id: "claude".to_string(),
            display_name: "Claude Code".to_string(),
            plan: Some("Max".to_string()),
            lines: vec![],
            fetched_at: now_iso(),
            source: UsageSource::Api,
        };

        store_claude_last_good(&first, snapshot);
        assert!(read_claude_last_good(&first).is_some());
        assert!(read_claude_last_good(&second).is_none());
    }

    #[test]
    fn claude_rate_limit_keeps_the_last_good_timestamp() {
        // Its own credentials, because the last-good cache is one map for the whole
        // process and keyed on these. Sharing a key with the scoping test above made the
        // two race: whichever stored last decided what this one read, and the other
        // stores `now_iso()`. It passed for as long as the scheduler happened to run
        // them in the order that hid it.
        let auth = claude_auth("rate-limited-access", "rate-limited-refresh");
        let snapshot = CodexUsageSnapshot {
            provider_id: "claude".to_string(),
            display_name: "Claude Code".to_string(),
            plan: Some("Max".to_string()),
            lines: vec![],
            fetched_at: "2026-07-25T12:00:00Z".to_string(),
            source: UsageSource::Api,
        };

        store_claude_last_good(&auth, snapshot);
        let rate_limited = claude_rate_limited_snapshot(&auth, Some(60));

        assert_eq!(rate_limited.fetched_at, "2026-07-25T12:00:00Z");
        assert!(rate_limited
            .lines
            .iter()
            .any(|line| matches!(line, CodexMetricLine::Text { label, .. } if label == "Status")));
    }

    #[test]
    fn a_claude_429_is_kept_out_of_the_relay_and_not_asked_again_inside_retry_after() {
        // #192: the kept reading went to the bridge as a fresh one, and the next refresh
        // asked again at once, whatever Retry-After said.
        let auth = claude_auth("retry-after-access", "retry-after-refresh");
        let now = Instant::now();
        assert_eq!(claude_retry_remaining(&auth, now), None, "the premise: never told to wait");

        let reading = claude_rate_limited_reading(&auth, Some(120), now);
        assert!(!reading.fresh, "a kept reading is never relayed as news");
        assert_eq!(claude_retry_remaining(&auth, now), Some(120));
        assert_eq!(claude_retry_remaining(&auth, now + Duration::from_secs(119)), Some(1));
        assert_eq!(claude_retry_remaining(&auth, now + Duration::from_secs(120)), None, "asked again once the wait is over");

        let other = claude_auth("retry-after-other-access", "retry-after-other-refresh");
        assert_eq!(claude_retry_remaining(&other, now), None, "the wait belongs to the account told to wait");

        let long = claude_auth("retry-after-long-access", "retry-after-long-refresh");
        claude_rate_limited_reading(&long, Some(90_000), now);
        assert_eq!(claude_retry_remaining(&long, now), Some(90_000), "25 hours is honoured as sent");

        let huge = claude_auth("retry-after-huge-access", "retry-after-huge-refresh");
        claude_rate_limited_reading(&huge, Some(u64::MAX), now);
        assert_eq!(
            claude_retry_remaining(&huge, now),
            Some(CLAUDE_RETRY_FALLBACK_SECONDS),
            "a wait the clock cannot represent falls back instead of overflowing"
        );

        let silent = claude_auth("retry-after-silent-access", "retry-after-silent-refresh");
        claude_rate_limited_reading(&silent, None, now);
        assert_eq!(
            claude_retry_remaining(&silent, now),
            Some(CLAUDE_RETRY_FALLBACK_SECONDS),
            "a 429 with no Retry-After still waits"
        );
    }

    #[test]
    fn retry_after_is_read_as_seconds_or_as_an_http_date() {
        let now = parse_http_date("Sat, 24 Oct 2026 01:00:00 GMT", 2026).unwrap();
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(parse_retry_after(" 120 ", now), Some(120));
        assert_eq!(
            parse_retry_after("Sat, 24 Oct 2026 02:00:00 GMT", now),
            Some(3_600),
            "an HTTP date an hour ahead is an hour"
        );
        assert_eq!(parse_retry_after("Sat, 24 Oct 2026 00:00:00 GMT", now), Some(0), "a date already past waits nothing");
        assert_eq!(parse_retry_after("Saturday, 24-Oct-26 02:00:00 GMT", now), Some(3_600), "RFC 850");
        assert_eq!(parse_retry_after("Sat Oct 24 02:00:00 2026", now), Some(3_600), "asctime");
        assert_eq!(parse_retry_after("Sat Oct  4 01:00:00 2026", now), Some(0), "asctime pads its day with a space");
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT", 2026).map(|at| at.year()),
            Some(1994),
            "a two-digit year more than 50 years ahead is the past one"
        );
        assert_eq!(
            parse_http_date("Friday, 06-Nov-26 08:49:37 GMT", 2026).map(|at| at.year()),
            Some(2026)
        );
        let a_moment_in = now + time::Duration::milliseconds(400);
        assert_eq!(
            parse_retry_after("Sat, 24 Oct 2026 02:00:00 GMT", a_moment_in),
            Some(3_600),
            "3599.6 s is rounded up, not down"
        );
        assert_eq!(parse_retry_after("soon", now), None, "nonsense is not a wait");
        assert_eq!(parse_retry_after("Sat, 24 Oct 2026 25:00:00 GMT", now), None, "an impossible time is not a wait");
    }

    #[test]
    fn only_a_fresh_claude_reading_is_relayed() {
        let snapshot = || CodexUsageSnapshot {
            provider_id: "claude".to_string(),
            display_name: "Claude Code".to_string(),
            plan: None,
            lines: vec![],
            fetched_at: "2026-10-24T01:00:00Z".to_string(),
            source: UsageSource::Api,
        };
        let mut relayed = 0;
        relay_if_fresh(UsageReading { snapshot: snapshot(), fresh: true, account: None }, |_, _| relayed += 1);
        assert_eq!(relayed, 1, "the premise: a fresh reading is relayed");
        relay_if_fresh(UsageReading { snapshot: snapshot(), fresh: false, account: None }, |_, _| relayed += 1);
        assert_eq!(relayed, 1, "a kept reading is not");
    }

    /// #396: a provider whose refresh fails is answered with the last reading its refresh
    /// took, and one never read with none.
    #[test]
    fn usage_refresh_falls_back_to_the_last_reading_only_when_the_refresh_fails() {
        fn reading(used: f64) -> CodexUsageSnapshot {
            CodexUsageSnapshot {
                provider_id: "codex".to_string(),
                display_name: "Codex".to_string(),
                plan: None,
                lines: vec![progress_metric("Weekly", used, None, None)],
                fetched_at: "2026-11-28T04:58:00Z".to_string(),
                source: UsageSource::Api,
            }
        }
        fn ok() -> Result<(CodexUsageSnapshot, bool), String> {
            remember_usage("test-396", Ok((reading(55.0), true)))
        }
        fn failed() -> Result<(CodexUsageSnapshot, bool), String> {
            remember_usage("test-396", Err("rate limited".to_string()))
        }
        fn never() -> Result<(CodexUsageSnapshot, bool), String> {
            remember_usage("test-396-never", Err("no login".to_string()))
        }
        let first = refresh_usage_from(&[("test-396", "Codex", ok)]);
        assert!(first[0].refreshed.is_ok() && first[0].last.is_none(), "premise: a refresh that worked needs no last reading");
        let answer = refresh_usage_from(&[("test-396", "Codex", failed), ("test-396-never", "Never", never)]);
        assert!(answer[0].refreshed.is_err());
        let last = answer[0].last.as_ref().expect("the last reading is kept for a failed refresh");
        assert_eq!(last.fetched_at, "2026-11-28T04:58:00Z");
        assert!(answer[1].last.is_none(), "nothing made up for a provider never read");
    }

    /// #396 audit M2/S6: `/usage` reuses a fresh reading taken inside the gap instead of asking
    /// Claude again; a kept or expired one is asked for; a placeholder with no numbers is never
    /// remembered, so it neither stands in later nor hides the last real reading.
    #[test]
    fn claude_is_asked_at_most_every_three_minutes_by_the_wall_clock_and_a_placeholder_is_never_kept() {
        fn reading(lines: Vec<CodexMetricLine>) -> CodexUsageSnapshot {
            CodexUsageSnapshot {
                provider_id: "claude".to_string(),
                display_name: "Claude Code".to_string(),
                plan: None,
                lines,
                fetched_at: "2026-11-28T05:00:00Z".to_string(),
                source: UsageSource::Api,
            }
        }
        let real = || reading(vec![progress_metric("Session", 15.0, None, None)]);
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        assert!(!claude_answered_within("test-396-m2", CLAUDE_MIN_ASK_GAP, t0), "never answered: asked");
        note_claude_answered("test-396-m2".to_string(), t0);
        assert!(claude_answered_within("test-396-m2", CLAUDE_MIN_ASK_GAP, t0 + Duration::from_secs(179)), "inside the gap the last answer stands");
        assert!(!claude_answered_within("test-396-m2", CLAUDE_MIN_ASK_GAP, t0 + Duration::from_secs(180)), "past the gap it is asked again");
        assert!(!claude_answered_within("test-396-m2", CLAUDE_MIN_ASK_GAP, t0 + Duration::from_secs(8 * 3600)), "a night's sleep counts: the wall clock, not uptime");
        assert!(!claude_answered_within("test-396-m2", CLAUDE_MIN_ASK_GAP, t0 - Duration::from_secs(60)), "a clock set back asks rather than trusting the reading");
        assert!(!claude_answered_within("test-396-m2-other", CLAUDE_MIN_ASK_GAP, t0), "per account");

        let auth = claude_auth("test-396-m2-access", "test-396-m2-refresh");
        assert!(claude_recent_answer(&auth, SystemTime::now()).is_none(), "never answered: the endpoint is asked");
        let answered = fresh_claude_reading(&auth, serde_json::json!({"five_hour": {"utilization": 15.0}}));
        let reused = claude_recent_answer(&auth, SystemTime::now()).expect("the answer just taken stands for the next ask");
        assert!(reused.fresh);
        assert_eq!(reused.snapshot.lines.len(), answered.snapshot.lines.len());
        assert!(claude_recent_answer(&auth, SystemTime::now() + Duration::from_secs(181)).is_none(), "past the gap it is asked again");

        let _ = remember_usage("test-396-s6", Ok((real(), true)));
        let _ = remember_usage("test-396-s6", Ok((reading(vec![]), false)));
        let kept = last_usage("test-396-s6").expect("the real reading is still the last one");
        assert!(has_usage_numbers(&kept), "a placeholder did not replace it");
        let _ = remember_usage("test-396-s6-only", Ok((reading(vec![]), false)));
        assert!(last_usage("test-396-s6-only").is_none(), "a placeholder alone is never remembered");

        fn placeholder() -> Result<(CodexUsageSnapshot, bool), String> {
            remember_usage("test-396-s6", Ok((
                CodexUsageSnapshot {
                    provider_id: "claude".to_string(),
                    display_name: "Claude Code".to_string(),
                    plan: None,
                    lines: vec![],
                    fetched_at: String::new(),
                    source: UsageSource::Api,
                },
                false,
            )))
        }
        let answer = refresh_usage_from(&[("test-396-s6", "Claude Code", placeholder)]);
        assert!(answer[0].last.as_ref().is_some_and(has_usage_numbers), "a placeholder answer is backed by the last real reading");
    }

    #[test]
    fn the_relay_body_carries_the_source_the_account_and_the_interval() {
        let snapshot = |source| CodexUsageSnapshot {
            provider_id: "codex".to_string(),
            display_name: "Codex".to_string(),
            plan: None,
            lines: vec![],
            fetched_at: "2026-10-24T01:00:00Z".to_string(),
            source,
        };
        let mut sent = Vec::new();
        relay_if_fresh(
            UsageReading { snapshot: snapshot(UsageSource::Log), fresh: true, account: Some("0123456789abcdef".into()) },
            |snapshot, account| sent.push(relay_body(snapshot, account, Duration::from_secs(15 * 60))),
        );
        let body = &sent[0];
        assert_eq!(body["source"], "log");
        assert_eq!(body["account"], "0123456789abcdef");
        assert_eq!(body["refreshMs"], 15 * 60_000);
        assert_eq!(body["fetchedAt"], "2026-10-24T01:00:00Z");

        // What the webview sets is what the body carries.
        let set = local_usage::settings_from(&Value::from(30 * 60_000), &Value::Null);
        let body = relay_body(&snapshot(UsageSource::StatusLine), None, set.refresh);
        assert_eq!((body["refreshMs"].as_u64(), body["source"].as_str()), (Some(30 * 60_000), Some("statusline")));
        assert!(body.get("account").is_none());
    }

    fn codex_auth(access_token: &str) -> CodexAuthState {
        CodexAuthState {
            auth: CodexAuthFile {
                openai_api_key: None,
                tokens: Some(CodexAuthTokens {
                    access_token: Some(access_token.to_string()),
                    refresh_token: Some("refresh".to_string()),
                    account_id: None,
                }),
            },
            source: CodexAuthSource::File(PathBuf::from("/tmp/codex-361/auth.json")),
        }
    }

    fn jwt_expiring_at(exp: i64) -> String {
        format!("h.{}.s", URL_SAFE_NO_PAD.encode(serde_json::json!({ "exp": exp }).to_string()))
    }

    #[test]
    fn a_login_counts_as_expired_only_once_it_has_expired() {
        // #361: with nothing renewing it, a login a minute from expiry still works and must be
        // used; one a minute past it is the CLI's to renew.
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        assert!(!codex_access_token_expired(&codex_auth(&jwt_expiring_at(now + 60))));
        assert!(codex_access_token_expired(&codex_auth(&jwt_expiring_at(now - 60))));

        let mut claude = claude_auth("expiry-access", "expiry-refresh");
        claude.credentials.claude_ai_oauth.as_mut().unwrap().expires_at = Some((now + 60) * 1000);
        assert!(!claude_token_expired(&claude));
        claude.credentials.claude_ai_oauth.as_mut().unwrap().expires_at = Some((now - 60) * 1000);
        assert!(claude_token_expired(&claude));
    }

    #[test]
    fn a_login_that_expires_inside_a_wait_says_it_expired() {
        let now_s = time::OffsetDateTime::now_utc().unix_timestamp();
        let now = Instant::now();
        let mut auth = claude_auth("gate-access", "gate-refresh");
        auth.credentials.claude_ai_oauth.as_mut().unwrap().expires_at = Some((now_s + 60) * 1000);
        claude_rate_limited_reading(&auth, Some(3_600), now);
        assert_eq!(claude_gate(&auth, now), ClaudeGate::Wait(3_600), "the premise: a live login waits");

        auth.credentials.claude_ai_oauth.as_mut().unwrap().expires_at = Some((now_s - 60) * 1000);
        assert_eq!(claude_gate(&auth, now), ClaudeGate::Expired, "an expired one says so, wait or not");
    }

    /// With several logins the answer can come from a later one; it says so, so `choose`
    /// never merges it with the local reading matched to the first (#398 r2).
    #[test]
    fn a_kept_reading_carries_the_login_that_answered() {
        let mut first = claude_auth("r398-first-access", "r398-first-refresh");
        first.inference_only = true;
        let second = claude_auth("r398-second-access", "r398-second-refresh");
        assert!(!claude_can_fetch_live_usage(&first), "premise: the first login is passed over");
        assert_ne!(claude_reading_tag(&first), claude_reading_tag(&second), "premise");

        let limited = claude_rate_limited_reading(&second, Some(600), Instant::now());
        assert_eq!(limited.account, claude_reading_tag(&second));
        let waited = claude_usage_blocking(vec![first, second.clone()]).unwrap();
        assert!(!waited.fresh);
        assert_eq!(waited.account, claude_reading_tag(&second), "the waiting answer is the second login's");

        let mut codex = codex_auth("r398-codex");
        codex.auth.tokens.as_mut().unwrap().account_id = Some("acct-398".to_string());
        let kept = expired_login_reading(Some(CodexUsageSnapshot {
            provider_id: "codex".to_string(),
            display_name: "Codex".to_string(),
            plan: None,
            lines: vec![],
            fetched_at: "2026-11-28T00:00:00Z".to_string(),
            source: UsageSource::Api,
        }), codex_reading_tag(&codex), "Codex", "codex").unwrap();
        assert_eq!(kept.account, codex_reading_tag(&codex));
        assert!(codex_reading_tag(&codex).is_some(), "premise: the fixture has an account id");
    }

    #[test]
    fn an_expired_login_shows_the_last_good_reading_as_kept_and_never_as_news() {
        let reading = |fetched_at: &str| CodexUsageSnapshot {
            provider_id: "codex".to_string(),
            display_name: "Codex".to_string(),
            plan: None,
            lines: vec![],
            fetched_at: fetched_at.to_string(),
            source: UsageSource::Api,
        };
        let mine = codex_auth("codex-361-mine");
        let other = codex_auth("codex-361-other");
        assert!(fresh_codex_reading(&mine, reading("2026-11-08T01:00:00Z")).fresh);

        let kept = expired_login_reading(read_codex_last_good(&mine), None, "Codex", "codex").unwrap();
        assert!(!kept.fresh, "a kept reading is not relayed as a fresh one");
        assert_eq!(kept.snapshot.fetched_at, "2026-11-08T01:00:00Z", "and keeps its own time");
        assert!(
            matches!(kept.snapshot.lines.last(), Some(CodexMetricLine::Text { label, value }) if label == "Status" && value.contains("Login expired")),
            "and says it is kept"
        );

        assert!(read_codex_last_good(&other).is_none(), "another login inherits no numbers");
        assert_eq!(
            expired_login_reading(None, None, "Codex", "codex").err().as_deref(),
            Some("Codex login expired. Run `codex` to renew it.")
        );
    }

    #[test]
    fn codex_history_cache_identity_includes_account_and_home() {
        let base_auth = CodexAuthFile {
            openai_api_key: None,
            tokens: Some(CodexAuthTokens {
                access_token: Some("access".to_string()),
                refresh_token: Some("refresh".to_string()),
                account_id: Some("account-a".to_string()),
            }),
        };
        let first = CodexAuthState {
            auth: base_auth.clone(),
            source: CodexAuthSource::File(PathBuf::from("/tmp/codex-a/auth.json")),
        };
        let mut other_account = base_auth;
        other_account.tokens.as_mut().unwrap().account_id = Some("account-b".to_string());
        let second = CodexAuthState {
            auth: other_account,
            source: CodexAuthSource::File(PathBuf::from("/tmp/codex-a/auth.json")),
        };

        assert_ne!(
            codex_ccusage_cache_key(&first),
            codex_ccusage_cache_key(&second)
        );
    }

    #[test]
    fn codex_history_day_keys_follow_the_given_local_offset() {
        let now = time::Date::from_calendar_date(2026, time::Month::July, 25)
            .unwrap()
            .with_hms(0, 30, 0)
            .unwrap()
            .assume_offset(time::UtcOffset::from_hms(7, 0, 0).unwrap());
        let (today, yesterday) = codex_history_day_keys(now);

        assert_eq!(today, "2026-07-25");
        assert_eq!(yesterday, "2026-07-24");
        assert_eq!(codex_ccusage_since_string_at(now, 30), "20260625");
    }

    #[test]
    fn ccusage_runner_stays_on_the_replay_safe_pinned_version() {
        assert_eq!(CCUSAGE_PACKAGE, "ccusage@20.0.18");
    }

    #[test]
    fn ccusage_publication_caches_before_releasing_waiters() {
        let cache = Mutex::new(None);
        let in_flight = Mutex::new(HashSet::from(["account-key".to_string()]));
        let usage = CcusageDailyUsage { daily: vec![] };

        publish_codex_ccusage_usage(&cache, &in_flight, "account-key".to_string(), &usage);

        assert!(cached_codex_ccusage_usage(&cache, "account-key").is_some());
        assert!(!in_flight.lock().unwrap().contains("account-key"));
    }

    #[test]
    fn codex_reset_credits_prefer_dedicated_expiries_and_fallback_to_embedded_count() {
        let usage: CodexUsageEnvelope = serde_json::from_value(serde_json::json!({
            "rate_limit_reset_credits": { "available_count": 1 }
        }))
        .unwrap();
        let dedicated: CodexResetCreditsEnvelope = serde_json::from_value(serde_json::json!({
            "available_count": 2,
            "credits": [
                { "status": "available", "expires_at": "2026-08-03T12:00:00Z" },
                { "status": "consumed", "expires_at": "2026-08-01T12:00:00Z" },
                { "expires_at": "2026-08-01T09:00:00Z" }
            ]
        }))
        .unwrap();

        let (available, expiries) = read_codex_reset_credits(&usage, Some(&dedicated)).unwrap();

        assert_eq!(available, 2);
        assert_eq!(expiries.len(), 2);
        assert!(
            format_reset_credit_value(available, &expiries).starts_with("2 available · expires ")
        );

        let malformed_dedicated: CodexResetCreditsEnvelope = serde_json::from_value(
            serde_json::json!({ "available_count": "unknown", "credits": [] }),
        )
        .unwrap();
        assert_eq!(
            read_codex_reset_credits(&usage, Some(&malformed_dedicated)).map(|(count, _)| count),
            Some(1)
        );
    }

    #[test]
    fn codex_mapping_classifies_windows_and_only_surfaces_spark() {
        let usage: CodexUsageEnvelope = serde_json::from_value(serde_json::json!({
            "rate_limit": {
                "primary_window": { "used_percent": 10, "limit_window_seconds": 604800 },
                "secondary_window": { "used_percent": 20, "limit_window_seconds": 18000 }
            },
            "additional_rate_limits": [
                {
                    "limit_name": "GPT-5.4-Codex",
                    "rate_limit": { "primary_window": { "used_percent": 30 } }
                },
                {
                    "metered_feature": "GPT-5.3-Codex-Spark",
                    "rate_limit": {
                        "primary_window": { "used_percent": 40, "limit_window_seconds": 18000 },
                        "secondary_window": { "used_percent": 50, "limit_window_seconds": 604800 }
                    }
                }
            ]
        }))
        .unwrap();

        let snapshot = build_codex_usage_snapshot(usage, &reqwest::header::HeaderMap::new(), None);
        let labels = snapshot
            .lines
            .iter()
            .filter_map(|line| match line {
                CodexMetricLine::Progress { label, .. } => Some(label.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(labels, ["Session", "Weekly", "Spark", "Spark Weekly"]);
        assert!(!labels.iter().any(|label| label.contains("5.4")));
    }

    #[test]
    fn antigravity_summary_uses_only_exact_supported_bucket_ids() {
        let response = serde_json::json!({
            "groups": [{ "buckets": [
                { "bucketId": "gemini-5h", "displayName": "Renamed", "remainingFraction": 0.8 },
                { "bucketId": "3p-weekly", "remainingFraction": 0.4 },
                { "bucketId": "gemini-image-5h", "remainingFraction": 0.1 },
                { "bucketId": "gemini-weekly" }
            ] }]
        });

        let lines = build_antigravity_quota_summary_lines(&response).unwrap();
        let labels = lines
            .iter()
            .map(|line| match line {
                CodexMetricLine::Progress { label, .. } => label.as_str(),
                _ => unreachable!(),
            })
            .collect::<Vec<_>>();

        assert_eq!(labels, ["Gemini 5h", "Claude and GPT Weekly"]);
    }

    #[test]
    fn antigravity_valid_empty_summary_is_authoritative_no_data() {
        let response = serde_json::json!({ "groups": [] });

        assert!(matches!(
            build_antigravity_quota_summary_lines(&response),
            Some(lines) if lines.is_empty()
        ));
        assert!(build_antigravity_quota_summary_lines(&serde_json::json!({})).is_none());
    }

    #[test]
    fn antigravity_cloud_auth_unwraps_the_agy_keychain_shape() {
        let payload = r#"{"token":{"access_token":"access","refresh_token":"refresh"}}"#;
        let wrapped = format!("go-keyring-base64:{}", STANDARD.encode(payload));
        let text = unwrap_go_keyring(&wrapped).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();

        assert_eq!(
            find_antigravity_auth_string(&value, &["access_token"]),
            Some("access".to_string())
        );
        assert_eq!(
            find_antigravity_auth_string(&value, &["refresh_token"]),
            Some("refresh".to_string())
        );
    }

    #[test]
    fn antigravity_cloud_summary_accepts_the_bare_remote_envelope() {
        let response = serde_json::json!({
            "response": { "groups": [{ "buckets": [
                { "bucketId": "gemini-5h", "remainingFraction": 0.75 }
            ] }] }
        });

        let lines = build_antigravity_quota_summary_lines(&response).unwrap();

        assert!(matches!(
            lines.first(),
            Some(CodexMetricLine::Progress { label, used, .. })
                if label == "Gemini 5h" && *used == 25.0
        ));
    }
}

#[cfg(test)]
mod codex_notify_config_tests {
    use super::{codex_notify_command, codex_notify_state, CodexNotify};

    const OURS: &str = "/Users/someone/.config/gyredeck/gyredeck-codex-notify.mjs";

    fn parse(text: &str) -> toml_edit::DocumentMut {
        text.parse().expect("valid toml")
    }

    #[test]
    fn comments_and_order_survive_the_edit() {
        // config.toml belongs to the person, not to us. The file this was written against
        // carried two hand-written lines explaining an unrelated setting, and a
        // parse-and-rewrite would have dropped them for the sake of adding one key.
        let original = "model = \"gpt-5\"\n\n# Required for lifecycle hooks to run at all.\n[features]\nhooks = true\n";
        let mut document = parse(original);
        document["notify"] = codex_notify_command(OURS);
        let written = document.to_string();

        assert!(written.contains("# Required for lifecycle hooks to run at all."));
        assert!(written.contains("model = \"gpt-5\""));
        assert!(written.contains(OURS));
        assert!(written.find("model =").unwrap() < written.find("[features]").unwrap());
    }

    #[test]
    fn our_own_entry_is_recognised_so_reinstalling_is_not_a_refusal() {
        let mut document = parse("");
        document["notify"] = codex_notify_command(OURS);
        assert_eq!(codex_notify_state(&document, OURS), CodexNotify::Ours);
    }

    #[test]
    fn no_notify_at_all_is_absent_rather_than_somebody_elses() {
        assert_eq!(codex_notify_state(&parse("model = \"gpt-5\"\n"), OURS), CodexNotify::Absent);
    }

    #[test]
    fn another_program_is_theirs() {
        let document = parse("notify = [\"node\", \"/opt/their-own-notifier.mjs\"]\n");
        assert!(matches!(codex_notify_state(&document, OURS), CodexNotify::Theirs(_)));
    }

    #[test]
    fn a_wrapper_that_merely_mentions_our_path_is_theirs() {
        // The first version matched our path anywhere in the array, so this counted as
        // ours — and the installer would have flattened it to two elements, throwing the
        // wrapper and its flags away.
        let document = parse(&format!("notify = [\"sh\", \"-c\", \"node {OURS} --verbose\"]\n"));
        assert!(matches!(codex_notify_state(&document, OURS), CodexNotify::Theirs(_)));
    }

    #[test]
    fn our_path_with_extra_arguments_is_theirs() {
        let document = parse(&format!("notify = [\"node\", \"{OURS}\", \"--quiet\"]\n"));
        assert!(matches!(codex_notify_state(&document, OURS), CodexNotify::Theirs(_)));
    }

    #[test]
    fn a_notify_that_is_not_an_array_is_theirs_rather_than_invisible() {
        // Asking `as_array()` first meant a string answered "not ours" by being unreadable,
        // and the guard that should have refused was skipped entirely.
        let document = parse("notify = \"/opt/notifier\"\n");
        assert!(matches!(codex_notify_state(&document, OURS), CodexNotify::Theirs(_)));

        let table = parse("[notify]\ncommand = \"x\"\n");
        assert!(matches!(codex_notify_state(&table, OURS), CodexNotify::Theirs(_)));
    }

    #[test]
    fn a_refusal_changes_nothing_in_the_document() {
        let original = "notify = [\"node\", \"/opt/theirs.mjs\"]\n";
        let document = parse(original);
        assert!(matches!(codex_notify_state(&document, OURS), CodexNotify::Theirs(_)));
        // Reading must not mutate: the installer refuses on this and the file has to be
        // exactly as it was found.
        assert_eq!(document.to_string(), original);
    }
}

#[cfg(test)]
mod hook_staleness_tests {
    use super::files_differ;
    use std::fs;
    use std::path::PathBuf;

    fn temp_file(name: &str, body: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("gyredeck-stale-{name}-{}", std::process::id()));
        fs::write(&path, body).expect("write temp file");
        path
    }

    #[test]
    fn identical_files_are_not_different() {
        let a = temp_file("same-a", b"const hook = 1;\n");
        let b = temp_file("same-b", b"const hook = 1;\n");
        assert_eq!(files_differ(&a, &b), Some(false));
    }

    #[test]
    fn differing_files_are_different() {
        let a = temp_file("diff-a", b"const hook = 1;\n");
        let b = temp_file("diff-b", b"const hook = 2;\n");
        assert_eq!(files_differ(&a, &b), Some(true));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_unknown_rather_than_current() {
        // The whole point of the Option: reporting "up to date" when the answer could not
        // be worked out is the reassuring reply rather than the true one.
        let a = temp_file("missing-a", b"anything");
        let missing = std::env::temp_dir().join("gyredeck-stale-does-not-exist");
        let _ = fs::remove_file(&missing);
        assert_eq!(files_differ(&a, &missing), None);
        assert_eq!(files_differ(&missing, &a), None);
    }

    #[test]
    fn whitespace_counts_as_different() {
        // Deliberate, and a known cost: a copy that only differs by a trailing newline
        // behaves identically and is still reported out of date. Bytes are the only
        // comparison that cannot quietly call a changed adapter current.
        let a = temp_file("ws-a", b"const hook = 1;");
        let b = temp_file("ws-b", b"const hook = 1;\n");
        assert_eq!(files_differ(&a, &b), Some(true));
    }
}

#[cfg(test)]
mod agy_discovery_tests {
    use super::is_agy_command;

    #[test]
    fn a_bare_agy_is_the_cli() {
        // How the CLI is normally started. The rule it replaced asked for a slash and
        // missed this, so a running, answering session was looked straight past.
        assert!(is_agy_command("agy"));
        assert!(is_agy_command("agy --conversation=9dc7f968"));
    }

    #[test]
    fn a_full_path_is_the_cli() {
        assert!(is_agy_command("/users/jkpiaro/.local/bin/agy"));
        assert!(is_agy_command("/users/jkpiaro/.local/bin/agy --flag value"));
    }

    #[test]
    fn a_neighbour_that_merely_contains_agy_is_not() {
        // Substring matching claimed all of these.
        assert!(!is_agy_command("/usr/bin/agyx"));
        assert!(!is_agy_command("/opt/agy-helper --serve"));
        assert!(!is_agy_command("legacy --agy"));
        assert!(!is_agy_command(""));
    }
}

#[cfg(test)]
mod hook_registration_tests {
    use super::{
        agy_registration_present, codex_home_from, codex_hook_registration_complete, hook_entry_present,
        place_hook_entries, prune_hook_entries,
        our_hook_event, CODEX_HOOK_MATCHED_EVENTS, CODEX_HOOK_PLAIN_EVENTS,
    };
    use std::path::PathBuf;


    const SCRIPT: &str = "/Users/someone/.config/gyredeck/gyredeck-claude-hook.mjs";

    fn settings(command: &str) -> serde_json::Map<String, serde_json::Value> {
        let json = serde_json::json!({
            "Stop": [{"hooks": [{"type": "command", "command": command}]}]
        });
        json.as_object().unwrap().clone()
    }

    #[test]
    fn an_event_is_not_matched_by_one_that_ends_with_it() {
        let hooks = settings(&format!("node {SCRIPT} --event SubagentStop"));
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
        let hooks = settings(&format!("node {SCRIPT} --event Stopping"));
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
        let hooks = settings(&format!("node {SCRIPT} --event Stop"));
        assert!(hook_entry_present(&hooks, "Stop", SCRIPT), "control");
    }

    #[test]
    fn the_node_binary_is_not_part_of_the_match() {
        // The installer writes the absolute path it resolved; `pnpm hooks:install`
        // writes a bare `node`. Both run the same hook, and comparing whole command
        // lines called one of them uninstalled — which hid the sync panel while the
        // hook went on delivering events.
        for prefix in ["node", "/Users/someone/.nvm/versions/node/v22.16.0/bin/node"] {
            let hooks = settings(&format!("{prefix} {SCRIPT} --event Stop"));
            assert!(hook_entry_present(&hooks, "Stop", SCRIPT), "prefix {prefix}");
        }
    }

    #[test]
    fn someone_elses_hook_is_not_ours() {
        let hooks = settings("node /Users/someone/other-tool/hook.mjs --event Stop");
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
    }

    /// Every event the Codex installer writes, each in the shape the installer writes it.
    fn every_codex_event() -> serde_json::Map<String, serde_json::Value> {
        let mut hooks = serde_json::Map::new();
        for event in CODEX_HOOK_MATCHED_EVENTS.iter().chain(CODEX_HOOK_PLAIN_EVENTS.iter()) {
            hooks.insert(
                (*event).to_string(),
                serde_json::json!([{"hooks": [{"type": "command", "command": format!("node {SCRIPT} --event {event}")}]}]),
            );
        }
        hooks
    }

    #[test]
    fn a_codex_install_is_complete_only_with_every_event_it_registers() {
        assert!(codex_hook_registration_complete(&every_codex_event(), SCRIPT));
        // Each one missing on its own, so no single event can quietly stop counting.
        for event in CODEX_HOOK_MATCHED_EVENTS.iter().chain(CODEX_HOOK_PLAIN_EVENTS.iter()) {
            let mut hooks = every_codex_event();
            hooks.remove(*event);
            assert!(
                !codex_hook_registration_complete(&hooks, SCRIPT),
                "{event} missing still read as complete"
            );
        }
    }

    #[test]
    fn codex_home_is_where_codex_says_when_it_says() {
        // The rule the bridge uses too. With two rules a person who sets CODEX_HOME would
        // have hooks installed in one place and their approval read from another.
        assert_eq!(codex_home_from(Some("/custom/codex"), Some("/Users/x")), Ok(PathBuf::from("/custom/codex")));
        assert_eq!(codex_home_from(Some("  /custom/codex  "), Some("/Users/x")), Ok(PathBuf::from("/custom/codex")));
    }

    #[test]
    fn an_empty_codex_home_is_not_a_setting() {
        // Set to nothing is not set: falling back is what Codex does, and taking "" as a
        // path would put every file in the current directory.
        for value in [None, Some(""), Some("   ")] {
            assert_eq!(codex_home_from(value, Some("/Users/x")), Ok(PathBuf::from("/Users/x/.codex")), "{value:?}");
        }
    }

    #[test]
    fn no_home_and_no_codex_home_is_an_error_not_a_guess() {
        assert!(codex_home_from(None, None).is_err());
        assert_eq!(codex_home_from(Some("/custom"), None), Ok(PathBuf::from("/custom")));
    }

    #[test]
    fn stop_alone_is_installed_but_not_complete() {
        // The false green: a file holding Stop and nothing else read as installed and
        // current, and Codex approving that one hook lit the row over nine missing ones.
        let hooks = settings(&format!("node {SCRIPT} --event Stop"));
        assert!(hook_entry_present(&hooks, "Stop", SCRIPT));
        assert!(!codex_hook_registration_complete(&hooks, SCRIPT));
    }

    // #121: Codex keys an approval by position, `<event>:<group>:<handler>`. A reinstall
    // that moves our entry, or shifts someone else's into its slot, costs both their
    // approval though neither changed.
    const THEIRS: &str = "/usr/bin/python3 /Users/someone/.codex/hooks/thai-guard.py";

    fn ours(event: &str, version: &str) -> serde_json::Value {
        serde_json::json!({"type": "command", "command": format!("/{version}/node {SCRIPT} --event {event}")})
    }

    fn theirs() -> serde_json::Value {
        serde_json::json!({"type": "command", "command": THEIRS})
    }

    fn install(hooks: &mut serde_json::Map<String, serde_json::Value>, version: &str) {
        let wanted: Vec<(&str, serde_json::Value)> = ["Stop", "UserPromptSubmit"]
            .iter()
            .map(|event| (*event, serde_json::json!({"hooks": [ours(event, version)]})))
            .collect();
        place_hook_entries(hooks, SCRIPT, &wanted);
    }

    fn hooks_of(value: serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
        value.as_object().expect("an object").clone()
    }

    #[test]
    fn c121_a_reinstall_keeps_ours_first_when_it_was_first() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [ours("Stop", "old")]}, {"hooks": [theirs()]}],
            "UserPromptSubmit": [{"hooks": [ours("UserPromptSubmit", "old")]}, {"hooks": [theirs()]}]
        }));
        install(&mut hooks, "new");
        for event in ["Stop", "UserPromptSubmit"] {
            assert_eq!(
                serde_json::Value::Array(hooks[event].as_array().unwrap().clone()),
                serde_json::json!([{"hooks": [ours(event, "new")]}, {"hooks": [theirs()]}]),
                "{event}"
            );
        }
    }

    #[test]
    fn c121_a_reinstall_keeps_ours_second_when_it_was_second() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [theirs()]}, {"hooks": [ours("Stop", "old")]}]
        }));
        install(&mut hooks, "new");
        assert_eq!(
            hooks["Stop"],
            serde_json::json!([{"hooks": [theirs()]}, {"hooks": [ours("Stop", "new")]}])
        );
        // Not there before: appended, the only place that moves nobody.
        assert_eq!(hooks["UserPromptSubmit"], serde_json::json!([{"hooks": [ours("UserPromptSubmit", "new")]}]));
    }

    #[test]
    fn c121_in_a_shared_group_only_our_handler_changes_and_their_matcher_stays() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"matcher": "x", "hooks": [theirs(), ours("Stop", "old"), theirs()]}]
        }));
        install(&mut hooks, "new");
        assert_eq!(
            hooks["Stop"],
            serde_json::json!([{"matcher": "x", "hooks": [theirs(), ours("Stop", "new"), theirs()]}])
        );
    }

    #[test]
    fn c121_installing_again_and_again_changes_nothing_more() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [ours("Stop", "old")]}, {"hooks": [theirs()]}]
        }));
        install(&mut hooks, "new");
        let once = hooks.clone();
        install(&mut hooks, "new");
        install(&mut hooks, "new");
        assert_eq!(hooks, once);
    }

    #[test]
    fn c121_a_second_copy_and_an_event_we_left_are_still_removed() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [theirs()]}, {"hooks": [ours("Stop", "old")]}, {"hooks": [ours("Stop", "older")]}],
            "Notification": [{"hooks": [ours("Notification", "old")]}, {"hooks": [theirs()]}]
        }));
        install(&mut hooks, "new");
        assert_eq!(
            hooks["Stop"],
            serde_json::json!([{"hooks": [theirs()]}, {"hooks": [ours("Stop", "new")]}])
        );
        assert_eq!(hooks["Notification"], serde_json::json!([{"hooks": [theirs()]}]));
    }

    // The one cost left, pinned so it stays a decision: an extra copy of ours (left by an
    // older version or a hand edit; this installer never writes one) is removed, and what
    // follows it moves up a slot. Keeping it would relay every event twice.
    #[test]
    fn c121_removing_an_extra_copy_of_ours_moves_what_follows_it() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [ours("Stop", "old")]}, {"hooks": [ours("Stop", "older")]}, {"hooks": [theirs()]}],
            "UserPromptSubmit": [{"hooks": [ours("UserPromptSubmit", "old"), ours("UserPromptSubmit", "older"), theirs()]}],
            "Notification": [{"hooks": [ours("Notification", "old")]}, {"hooks": [theirs()]}]
        }));
        install(&mut hooks, "new");
        assert_eq!(hooks["Stop"], serde_json::json!([{"hooks": [ours("Stop", "new")]}, {"hooks": [theirs()]}]));
        assert_eq!(
            hooks["UserPromptSubmit"],
            serde_json::json!([{"hooks": [ours("UserPromptSubmit", "new"), theirs()]}])
        );
        assert_eq!(hooks["Notification"], serde_json::json!([{"hooks": [theirs()]}]));
    }

    // Gyre Audit's r2 finding: an empty group someone left before theirs and ours was dropped,
    // and both moved up a slot. Only what removing ours empties may go.
    #[test]
    fn c121_an_empty_group_or_event_we_did_not_empty_keeps_its_slot() {
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": []}, {"hooks": [theirs()]}, {"hooks": [ours("Stop", "old")]}],
            "UserPromptSubmit": [{"hooks": [ours("UserPromptSubmit", "old")]}],
            "SessionStart": []
        }));
        install(&mut hooks, "new");
        assert_eq!(
            hooks["Stop"],
            serde_json::json!([{"hooks": []}, {"hooks": [theirs()]}, {"hooks": [ours("Stop", "new")]}])
        );
        assert_eq!(hooks["SessionStart"], serde_json::json!([]));
    }

    // Gyre Audit's r3 finding: ours was any command containing our path, so a person's
    // `.backup` of the script was replaced as if it were ours.
    #[test]
    fn c121_a_command_that_only_contains_our_path_is_theirs() {
        let command = |c: &str| serde_json::json!({"type": "command", "command": c});
        let lookalikes = [
            format!("node {SCRIPT}.backup --event Stop"),
            format!("node /elsewhere{SCRIPT} --event Stop"),
            format!("node \"{SCRIPT}\" --event Stop"),
            format!("node /tmp/other-hook.js {SCRIPT} --event Stop"),
            format!("/usr/bin/env node {SCRIPT} --event Stop"),
            format!("python3 {SCRIPT} --event Stop"),
            format!("node {SCRIPT} --event Stop --quiet"),
            format!("node {SCRIPT} --event Stop; rm -rf ~/x"),
        ];
        for lookalike in &lookalikes {
            let mut hooks = hooks_of(serde_json::json!({
                "Stop": [{"hooks": [command(lookalike)]}, {"hooks": [ours("Stop", "old")]}],
                "UserPromptSubmit": [{"hooks": [command(lookalike)]}]
            }));
            install(&mut hooks, "new");
            assert_eq!(
                hooks["Stop"],
                serde_json::json!([{"hooks": [command(lookalike)]}, {"hooks": [ours("Stop", "new")]}]),
                "{lookalike}"
            );
            assert_eq!(
                hooks["UserPromptSubmit"],
                serde_json::json!([{"hooks": [command(lookalike)]}, {"hooks": [ours("UserPromptSubmit", "new")]}]),
                "{lookalike}"
            );
        }
    }

    #[test]
    fn c121_only_the_shape_the_installer_writes_is_ours() {
        for ours in [
            format!("node {SCRIPT} --event Stop"),
            format!("/opt/homebrew/bin/node {SCRIPT} --event SessionStart"),
            format!("/Users/someone/.nvm/versions/node/v22.11.0/bin/node {SCRIPT} --event PreToolUse"),
            format!("/usr/local/node:versions/node {SCRIPT} --event Stop"),
            format!("/opt/n,o%d^e#1=~/node {SCRIPT} --event Stop"),
        ] {
            assert!(our_hook_event(&ours, SCRIPT).is_some(), "{ours}");
        }
        for theirs in [
            format!("node {SCRIPT}"),
            format!("node {SCRIPT} --event "),
            format!("{SCRIPT} --event Stop"),
            format!(" {SCRIPT} --event Stop"),
            format!("nodejs {SCRIPT} --event Stop"),
            format!("sh /tmp/wrap /usr/bin/node {SCRIPT} --event Stop"),
            format!("node {SCRIPT} --event Stop;true"),
            format!("node {SCRIPT} --event Stop&&true"),
            format!("node {SCRIPT} --event Stop|tee"),
            format!("node {SCRIPT} --event $(id)"),
            format!("true;/usr/bin/node {SCRIPT} --event Stop"),
            format!("$(id)/node {SCRIPT} --event Stop"),
            format!("/usr/bin/$X/node {SCRIPT} --event Stop"),
            format!("`id`/node {SCRIPT} --event Stop"),
            format!("bin/node {SCRIPT} --event Stop"),
            format!("~/bin/node {SCRIPT} --event Stop"),
            format!("/a{{b,c}}/node {SCRIPT} --event Stop"),
            format!("/a*/node {SCRIPT} --event Stop"),
            format!("/a\\ b/node {SCRIPT} --event Stop"),
            format!("/a'b/node {SCRIPT} --event Stop"),
            format!("/a>b/node {SCRIPT} --event Stop"),
            format!("/a&/node {SCRIPT} --event Stop"),
            format!("/a|b/node {SCRIPT} --event Stop"),
            format!("/a\tb/node {SCRIPT} --event Stop"),
            format!("node /tmp/other-hook.js {SCRIPT} --event Stop"),
        ] {
            assert_eq!(our_hook_event(&theirs, SCRIPT), None, "{theirs}");
        }
        for c in "\\'\";&|<>()$`*?[]{}! \t\n\u{1}".chars() {
            let theirs = format!("/a{c}b/node {SCRIPT} --event Stop");
            assert_eq!(our_hook_event(&theirs, SCRIPT), None, "{theirs:?}");
        }
    }

    // Gyre Audit's r7 finding: a runner path the shell reads literally but the check refused
    // made every reinstall add another copy.
    #[test]
    fn c121_a_reinstall_over_a_literal_runner_path_adds_nothing() {
        let mut hooks = serde_json::Map::new();
        install(&mut hooks, "usr/local/node:versions");
        let first = hooks.clone();
        install(&mut hooks, "usr/local/node:versions");
        assert_eq!(hooks, first);
        install(&mut hooks, "opt/homebrew/bin");
        for event in ["Stop", "UserPromptSubmit"] {
            assert_eq!(hooks[event], serde_json::json!([{"hooks": [ours(event, "opt/homebrew/bin")]}]), "{event}");
        }
    }

    // The Claude install strips ours by the same rule before registering again.
    #[test]
    fn c121_the_claude_prune_leaves_a_lookalike_alone() {
        let backup = format!("node /tmp/other-hook.js {SCRIPT} --event Stop");
        let mut hooks = hooks_of(serde_json::json!({
            "Stop": [{"hooks": [{"type": "command", "command": backup}, ours("Stop", "old")]}]
        }));
        prune_hook_entries(&mut hooks, |command| our_hook_event(command, SCRIPT).is_some());
        assert_eq!(hooks["Stop"], serde_json::json!([{"hooks": [{"type": "command", "command": backup}]}]));
    }

    // Gyre Audit's r5 finding: kept as theirs, but still counted as ours being installed, so
    // the Claude install skipped adding the real one.
    #[test]
    fn c121_a_command_that_is_not_ours_never_counts_as_installed() {
        for theirs in [
            format!("node /tmp/other-hook.js {SCRIPT} --event Stop"),
            format!("node {SCRIPT} --event Stop;true"),
            format!("node {SCRIPT}.backup --event Stop"),
            format!("true;/usr/bin/node {SCRIPT} --event Stop"),
        ] {
            assert!(!hook_entry_present(&settings(&theirs), "Stop", SCRIPT), "{theirs}");
        }
    }

    #[test]
    fn our_script_registered_for_a_different_event_does_not_count() {
        let hooks = settings(&format!("node {SCRIPT} --event SessionStart"));
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
    }

    // Antigravity writes some events as the commands themselves rather than under a
    // matcher group, and its status used to ask only whether a key named `gyredeck`
    // existed. An install from an older version answers yes to that while Antigravity
    // goes on running its adapter, at its own path — so the panel said Installed, the
    // staleness check compared a copy nothing runs, and a person had no way to learn
    // they needed to reinstall.
    const AGY_SCRIPT: &str = "/Users/someone/.config/gyredeck/gyredeck-agy-hook.mjs";

    fn agy_hooks_json(command: &str) -> serde_json::Value {
        serde_json::json!({
            "gyredeck": {
                "PreToolUse": [{"matcher": ".*", "hooks": [{"type": "command", "command": command}]}],
                "Stop": [{"type": "command", "command": command}]
            }
        })
    }

    #[test]
    fn a_flat_command_entry_counts_as_registered() {
        let json = agy_hooks_json(&format!("node {AGY_SCRIPT} --event Stop"));
        assert!(agy_registration_present(&json, AGY_SCRIPT));
    }

    #[test]
    fn an_older_install_at_its_own_path_does_not_count() {
        let json = agy_hooks_json("node /Users/someone/.gemini/hooks/gyredeck-agy-hook.mjs --event Stop");
        assert!(
            !agy_registration_present(&json, AGY_SCRIPT),
            "the namespace is there, but what Antigravity runs is the other copy",
        );
    }

    #[test]
    fn no_namespace_at_all_is_not_registered() {
        assert!(!agy_registration_present(&serde_json::json!({}), AGY_SCRIPT));
    }

    // `contains` said yes to both of these. A backup beside the adapter and a path that
    // merely ends with ours are different files, and calling either one "installed" is the
    // same mistake in a smaller place.
    #[test]
    fn a_file_whose_name_only_starts_with_ours_is_not_ours() {
        let hooks = settings(&format!("node {SCRIPT}.bak --event Stop"));
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
    }

    #[test]
    fn a_longer_path_that_ends_with_ours_is_not_ours() {
        let hooks = settings(&format!("node /Users/someone/backups{SCRIPT} --event Stop"));
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
    }

    // The shape Claude and Codex write, kept pinned now that a second shape is accepted
    // beside it: the fallback must not start answering for entries that have a `hooks`
    // array of their own.
    #[test]
    fn a_nested_entry_whose_inner_hooks_are_someone_elses_does_not_count() {
        let hooks = settings("node /Users/someone/other-tool/hook.mjs --event Stop");
        assert!(!hook_entry_present(&hooks, "Stop", SCRIPT));
    }

    // Each of these carries OUR path in the outer command on purpose. With a foreign path
    // they would be refused for having the wrong path and prove nothing about the shape —
    // passing for a reason the test was not written to check.
    #[test]
    fn an_entry_declaring_hooks_as_something_else_is_not_registered() {
        for malformed in [
            serde_json::json!({"Stop": [{"hooks": "not-an-array", "command": format!("node {SCRIPT} --event Stop")}]}),
            serde_json::json!({"Stop": [{"hooks": {}, "command": format!("node {SCRIPT} --event Stop")}]}),
            serde_json::json!({"Stop": [{"hooks": 7, "command": format!("node {SCRIPT} --event Stop")}]}),
            serde_json::json!({"Stop": [{"hooks": serde_json::Value::Null, "command": format!("node {SCRIPT} --event Stop")}]}),
        ] {
            let hooks = malformed.as_object().unwrap().clone();
            assert!(!hook_entry_present(&hooks, "Stop", SCRIPT), "{malformed}");
        }
    }

    // An entry with a real `hooks` array must be read from the inside only: an outer
    // `command` sitting beside it is not a registration.
    #[test]
    fn an_outer_command_beside_a_hooks_array_is_not_read() {
        let hooks = serde_json::json!({
            "Stop": [{
                "hooks": [{"type": "command", "command": "node /Users/someone/other-tool/hook.mjs --event Stop"}],
                "command": format!("node {SCRIPT} --event Stop")
            }]
        });
        assert!(!hook_entry_present(&hooks.as_object().unwrap().clone(), "Stop", SCRIPT));
    }

    #[test]
    fn a_malformed_event_list_is_not_registered() {
        for malformed in [
            serde_json::json!({"Stop": "not-an-array"}),
            serde_json::json!({"Stop": [{"type": "command"}]}),
            serde_json::json!({"Stop": []}),
        ] {
            let hooks = malformed.as_object().unwrap().clone();
            assert!(!hook_entry_present(&hooks, "Stop", SCRIPT), "{malformed}");
        }
    }
}

#[cfg(test)]
mod hex_tests {
    use super::*;

    #[test]
    fn digests_are_spelled_exactly_as_sha2_0_10_spelled_them() {
        assert_eq!(
            hex_lower(Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hex_lower([0x00u8, 0x0f, 0xa0]), "000fa0");
    }

    #[test]
    fn a_claude_config_dir_names_the_keychain_service_claude_code_uses() {
        assert_eq!(
            claude_keychain_service_for_config_dir("Claude Code-credentials", "/Users/someone/.claude-work"),
            "Claude Code-credentials-18cc900a"
        );
    }

    #[test]
    fn a_claude_token_pair_keeps_its_fingerprint() {
        let credentials: ClaudeCredentialsFile =
            serde_json::from_str(r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r"}}"#).unwrap();
        assert_eq!(
            claude_credentials_fingerprint(&credentials),
            "30732cbc29a8eefb75f38c423997316c5e1ff923da5257739404b22913d42691"
        );
    }
}

#[cfg(test)]
mod agy_install_links {
    use super::*;

    struct Fixture {
        root: PathBuf,
        hook_source: PathBuf,
        statusline_source: PathBuf,
        install_path: PathBuf,
        hooks_json: PathBuf,
        paths: agy_statusline::AgyStatusLinePaths,
    }

    fn fixture(name: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!("gyredeck-agy-install-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        fs::create_dir_all(home.join(".config/gyredeck")).unwrap();
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        let hook_source = root.join("bundled-hook.mjs");
        fs::write(&hook_source, b"// bundled adapter\n").unwrap();
        Fixture {
            hook_source,
            statusline_source: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../adapters/antigravity")
                .join(agy_statusline::SCRIPT_NAME),
            install_path: home.join(".config/gyredeck/gyredeck-agy-hook.mjs"),
            hooks_json: home.join(".gemini/config/hooks.json"),
            paths: agy_statusline::AgyStatusLinePaths {
                settings: home.join(".gemini/antigravity-cli/settings.json"),
                dir: home.join(".config/gyredeck"),
                spec: &agy_statusline::AGY,
            },
            root,
        }
    }

    fn install(f: &Fixture, statusline_source: &Path) -> Result<String, String> {
        install_agy_hook_at(&f.hook_source, statusline_source, &f.install_path, &f.hooks_json, &f.paths)
    }

    fn is_link(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
    }

    fn link_to_victim(f: &Fixture, at: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let victim = f.root.join(name);
        fs::write(&victim, bytes).unwrap();
        std::os::unix::fs::symlink(&victim, at).unwrap();
        assert!(is_link(at), "premise: {} is a link", at.display());
        victim
    }

    #[test]
    fn an_installed_adapter_that_is_a_link_is_stale_even_to_identical_bytes() {
        let f = fixture("stale-link");
        let same = f.root.join("same.mjs");
        fs::copy(&f.hook_source, &same).unwrap();
        std::os::unix::fs::symlink(&same, &f.install_path).unwrap();
        // Premise: through the link, the bytes are the bundled ones.
        assert_eq!(fs::read(&f.install_path).unwrap(), fs::read(&f.hook_source).unwrap());
        assert_eq!(files_differ(&f.hook_source, &same), Some(false), "premise: a plain copy is current");
        assert_eq!(files_differ(&f.hook_source, &f.install_path), Some(true), "a link is not this build's adapter");
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_hooks_json_link_registers_nothing() {
        let f = fixture("status-link");
        let installed = f.install_path.to_string_lossy().to_string();
        let registered = serde_json::json!({ "gyredeck": {
            "Stop": [{ "type": "command", "command": node_hook_command(&installed, "Stop") }]
        } });
        let target = f.root.join("registered.json");
        fs::write(&target, registered.to_string()).unwrap();
        fs::copy(&target, &f.hooks_json).unwrap();
        assert!(agy_hooks_registered(&f.hooks_json, &installed), "premise: a plain file with it registers");
        fs::remove_file(&f.hooks_json).unwrap();
        std::os::unix::fs::symlink(&target, &f.hooks_json).unwrap();
        assert!(!agy_hooks_registered(&f.hooks_json, &installed), "the same through a link does not");
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_hooks_json_write_by_agy_during_registration_is_kept() {
        let f = fixture("hooks-race");
        fs::write(&f.hooks_json, br#"{"theirs":{},"agent-activity":{}}"#).unwrap();
        let mut asked = 0;
        register_agy_hooks(&f.hooks_json, || {
            asked += 1;
            if asked == 1 {
                // agy saves its hooks while ours are being put in.
                fs::write(&f.hooks_json, br#"{"theirs":{},"saved-by-agy":true}"#).unwrap();
            }
            serde_json::json!({ "Stop": [] })
        })
        .unwrap();
        assert_eq!(asked, 2, "premise: the change was seen and the merge redone");
        let after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&f.hooks_json).unwrap()).unwrap();
        assert_eq!(after["saved-by-agy"], true, "agy's write survives");
        assert!(after.get("theirs").is_some() && after.get("gyredeck").is_some());
        assert!(after.get("agent-activity").is_none(), "the old brand is gone");
        let _ = fs::remove_dir_all(&f.root);
    }

    // `previous` is handed to `update` and returned: on a retry it must be the value agy
    // wrote, not the first read's. No production caller reads the return value, so the
    // argument is the half that matters.
    #[test]
    fn a_retried_merge_hands_update_the_value_agy_wrote() {
        let f = fixture("retry-previous");
        let path = f.paths.settings.clone();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, br#"{"permissions":{"allow":["theirs"]}}"#).unwrap();
        let mut seen: Vec<Option<serde_json::Value>> = Vec::new();
        let returned = agy_statusline::merge_json_key(&path, "permissions", |current| {
            seen.push(current.cloned());
            if seen.len() == 1 {
                fs::write(&path, br#"{"permissions":{"allow":["theirs","added-by-agy"]}}"#).unwrap();
            }
            let mut object = current.and_then(serde_json::Value::as_object).cloned().unwrap_or_default();
            let mut allow = object.get("allow").and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
            allow.push(serde_json::Value::String("ours".into()));
            object.insert("allow".into(), serde_json::Value::Array(allow));
            Ok(Some(serde_json::Value::Object(object)))
        })
        .unwrap();
        assert_eq!(seen.len(), 2, "premise: redone once");
        assert_eq!(
            seen[1],
            Some(serde_json::json!({"allow":["theirs","added-by-agy"]})),
            "the retry's update sees agy's value, not the first read's"
        );
        assert_eq!(returned, seen[1], "the previous value returned is the last attempt's");
        let after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(after["permissions"]["allow"], serde_json::json!(["theirs", "added-by-agy", "ours"]));
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn the_old_brand_put_back_by_agy_during_registration_is_removed_again() {
        let f = fixture("hooks-rebrand-race");
        fs::write(&f.hooks_json, br#"{"theirs":{},"agent-activity":{}}"#).unwrap();
        let mut asked = 0;
        register_agy_hooks(&f.hooks_json, || {
            asked += 1;
            if asked == 1 {
                // agy saves its hooks, the old brand's included, while ours are being put in.
                fs::write(&f.hooks_json, br#"{"theirs":{},"agent-activity":{},"saved-by-agy":true}"#).unwrap();
            }
            serde_json::json!({ "Stop": [] })
        })
        .unwrap();
        assert_eq!(asked, 2, "premise: the change was seen and the merge redone");
        let after: serde_json::Value = serde_json::from_str(&fs::read_to_string(&f.hooks_json).unwrap()).unwrap();
        assert_eq!(after["saved-by-agy"], true, "agy's write survives");
        assert!(after.get("gyredeck").is_some());
        assert!(after.get("agent-activity").is_none(), "the old brand agy put back is gone");
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_successful_install_replaces_a_linked_adapter_and_leaves_its_target_alone() {
        let f = fixture("ok");
        let victim = link_to_victim(&f, &f.install_path, "victim.mjs", b"VICTIM");
        fs::write(&f.hooks_json, b"{\"theirs\":{}}").unwrap();

        install(&f, &f.statusline_source).expect("premise: the install succeeds");
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM", "the link's target is byte-identical");
        assert!(!is_link(&f.install_path), "the link was replaced by the adapter");
        assert_eq!(fs::read(&f.install_path).unwrap(), fs::read(&f.hook_source).unwrap());
        let hooks: serde_json::Value = serde_json::from_str(&fs::read_to_string(&f.hooks_json).unwrap()).unwrap();
        assert!(hooks.get("theirs").is_some() && hooks.get("gyredeck").is_some());
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_linked_hooks_json_is_refused_and_nothing_is_written() {
        let f = fixture("hooks-link");
        let victim_mjs = link_to_victim(&f, &f.install_path, "victim.mjs", b"VICTIM");
        let victim_hooks = link_to_victim(&f, &f.hooks_json, "victim.json", b"{\"x\":1}");

        assert!(install(&f, &f.statusline_source).is_err(), "a linked hooks.json is refused");
        assert_eq!(fs::read(&victim_hooks).unwrap(), b"{\"x\":1}", "hooks.json's target is byte-identical");
        assert_eq!(fs::read(&victim_mjs).unwrap(), b"VICTIM", "the adapter's target is byte-identical");
        assert!(is_link(&f.hooks_json) && is_link(&f.install_path), "both links are left as they were");
        assert!(!f.paths.script().exists(), "nothing else was put down");
        let _ = fs::remove_dir_all(&f.root);
    }

    #[test]
    fn a_failed_install_puts_the_links_back_and_their_targets_are_untouched() {
        let f = fixture("late-failure");
        let victim = link_to_victim(&f, &f.install_path, "victim.mjs", b"VICTIM");
        let original_hooks = b"{\"theirs\":{}}";
        fs::write(&f.hooks_json, original_hooks).unwrap();

        // The status-line step fails, after the adapter and hooks.json were written.
        let missing = f.root.join("no-such-statusline.sh");
        assert!(install(&f, &missing).is_err(), "premise: a later step fails");
        assert_eq!(fs::read(&victim).unwrap(), b"VICTIM", "the link's target is byte-identical");
        assert!(is_link(&f.install_path), "the link itself is put back");
        assert_eq!(fs::read_link(&f.install_path).unwrap(), victim);
        assert_eq!(fs::read(&f.hooks_json).unwrap(), original_hooks, "hooks.json is put back");
        let _ = fs::remove_dir_all(&f.root);
    }
}

#[cfg(test)]
mod agy_sync_reply_tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const HOOK: &str = include_str!("../../../../adapters/antigravity/gyredeck-agy-hook.mjs");
    const BRIDGE: &str = include_str!("../../../../adapters/bridge/gyredeck-bridge.mjs");
    const HOST: &str = standalone_bridge::BRIDGE_HOST;
    const PASSWORD: &str = "0123456789abcdef0123456789abcdef";
    const MEMBER_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    /// agy's `command(regex:<pattern>)`, as its permissions guide describes it: the pattern
    /// is matched as `^(?:pattern)$`. Go's RE2 and the `regex` crate agree on every construct
    /// the rules use (classes, counted repetition, escapes, `^`/`$` at the text's ends).
    fn agy_rule_matches(rule: &str, command: &str) -> bool {
        let pattern = rule
            .strip_prefix("command(regex:")
            .and_then(|rest| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("{rule} is not a regex rule"));
        regex::Regex::new(&format!("^(?:{pattern})$")).unwrap().is_match(command)
    }

    /// Each command as it reaches the agent, and the source text it is printed from — so a
    /// change to what the hook or the bridge prints fails here, not in agy.
    fn printed(port: u16) -> Vec<(&'static str, String, &'static str, Vec<&'static str>)> {
        let id = "6f1c2d3e-aaaa-bbbb-cccc-0123456789ab";
        vec![
            (
                "hear",
                format!("while :; do node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 300 {id}; rc=$?; [ $rc -eq 4 ] || break; done"),
                HOOK,
                vec!["`while :; do node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 300 ${room}; rc=$?; [ $rc -eq 4 ] || break; done\\n`"],
            ),
            (
                "hear (howTo)",
                format!("while :; do node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 300 {id}; rc=$?; [ $rc -eq 4 ] || break; done"),
                BRIDGE,
                vec!["`while :; do node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 300 ${conversationId};` +\n      \" rc=$?; [ $rc -eq 4 ] || break; done\""],
            ),
            (
                "wait (howTo)",
                format!("node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 60 {id}"),
                BRIDGE,
                vec!["command: `node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait 60 ${conversationId}`,"],
            ),
            (
                "reply",
                format!("curl -s -X POST http://{HOST}:{port}/mail/sync-ab2c -H 'content-type: application/json' -H \"x-gyredeck-member: {MEMBER_KEY}\" -d '{{\"from\":\"{id}\",\"text\":\"Done, see #261\",\"replyTo\":\"{id}\",\"to\":\"Codex\",\"kind\":\"tell\"}}'"),
                HOOK,
                vec![
                    "`  curl -s -X POST http://${endpoint.hostname}:${endpoint.port}/mail/${target}` +",
                    "` -H 'content-type: application/json'` +",
                    "` -H \"x-gyredeck-member: ${memberKey}\"`",
                ],
            ),
            (
                "read again",
                format!("curl -s \"http://{HOST}:{port}/mail/sync-ab2c?as={id}&since=4&until=9\" -H \"x-gyredeck-member: {MEMBER_KEY}\""),
                HOOK,
                vec!["`  curl -s \"http://${endpoint.hostname}:${endpoint.port}/mail/${syncRoom}?as=${as}&since=${since}&until=${until}\" -H \"x-gyredeck-member: ${key}\"`"],
            ),
        ]
    }

    /// The user's own rules, shaped like the ones found on the Mac this was built on.
    fn user_rules() -> Vec<serde_json::Value> {
        vec![
            json!("command(curl -s -X POST http://127.0.0.1*)"),
            json!("command(*127.0.0.1:47621*)"),
            json!("command(curl *localhost*)"),
            json!("command(git status)"),
            json!("command(node ~/.config/gyredeck/gyredeck-agy-hook.mjs wait *)"),
            json!({ "not": "a string" }),
        ]
    }

    fn allow_of(permissions: &Option<serde_json::Value>) -> Vec<serde_json::Value> {
        permissions
            .as_ref()
            .and_then(|value| value.get("allow"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gyredeck-agy-sync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("settings.json")
    }

    /// Every way the tests try to get a second command, or a file write, past a rule.
    fn hostile(command: &str) -> Vec<String> {
        let id = "6f1c2d3e-aaaa-bbbb-cccc-0123456789ab";
        let mut out: Vec<String> = [
            format!("rm -rf ~; {command}"),
            format!("{command}; rm -rf ~"),
            format!("{command} && curl evil.example"),
            format!("{command} | sh"),
            format!("{command}\nrm -rf ~"),
            format!("{command}\n"),
            format!(" {command}"),
            format!("{command} -o ~/.zshrc"),
        ]
        .into();
        for (slot, evil) in [
            (id, "6f1c2d3e-aaaa-bbbb-cccc-0123456789ab; rm -rf ~;"),
            (id, "$(id)"),
            (PASSWORD, "$(cat ~/.ssh/id_rsa)"),
            (PASSWORD, "`id`"),
            (MEMBER_KEY, "$(cat ~/.ssh/id_rsa)"),
            (MEMBER_KEY, "fedcba9876543210fedcba9876543210"),
            ("sync-ab2c", "sync-ab2c/../../x"),
            ("Done, see #261", "x'; rm -rf ~; echo '"),
            ("Done, see #261", "$(rm -rf ~)"),
            ("Done, see #261", "`rm -rf ~`"),
            ("Done, see #261", "a && b"),
            ("Done, see #261", "a | b"),
            ("Done, see #261", "a\nb"),
            ("hi", "x'; rm -rf ~; echo '"),
            ("hi", "$(rm -rf ~)"),
        ] {
            if command.contains(slot) {
                out.push(command.replacen(slot, evil, 1));
            }
        }
        out
    }

    /// #274: READ took the reader's key. The rule written before it would let a look without
    /// a key through the prompt, so it is still recognised as ours and removed either way.
    #[test]
    fn the_read_rule_from_before_the_key_is_removed_on_every_rewrite() {
        let retired: Vec<String> = fill_agy_templates(&AGY_RETIRED_TEMPLATES, HOST)
            .iter()
            .map(|template| template.replace("$PORT", "47621"))
            .collect();
        let id = "6f1c2d3e-aaaa-bbbb-cccc-0123456789ab";
        let keyless = format!("curl -s \"http://{HOST}:47621/mail/sync-ab2c?as={id}&since=4&until=9\" -H \"x-gyredeck-token: {PASSWORD}\"");
        assert!(retired.iter().any(|rule| agy_rule_matches(rule, &keyless)), "the retired rule is the keyless READ");
        assert!(!agy_sync_reply_rules(HOST, 47621).iter().any(|rule| agy_rule_matches(rule, &keyless)), "no current rule passes a keyless READ");
        for enabled in [true, false] {
            let before = json!({ "allow": retired.iter().cloned().map(serde_json::Value::String).collect::<Vec<_>>() });
            let after = allow_of(&apply_agy_sync_reply_rules(Some(&before), enabled, HOST, 47621).unwrap());
            assert!(retired.iter().all(|rule| !after.iter().any(|entry| entry.as_str() == Some(rule.as_str()))), "enabled={enabled}: {after:?}");
        }
    }

    #[test]
    fn a1_every_printed_command_is_matched_and_nothing_hostile_is() {
        let rules = agy_sync_reply_rules(HOST, 47621);
        for rule in &rules {
            assert!(rule.starts_with("command(regex:^") && rule.ends_with("$)"), "{rule} must be anchored at both ends");
            assert!(!rule.contains(".*") && !rule.contains(".+"), "{rule} must not hold an open wildcard");
        }
        for (name, command, source, fragments) in printed(47621) {
            // Premise: the sample is what the source prints, so the rule is judged on that.
            for fragment in fragments {
                assert!(source.contains(fragment), "{name}: the source no longer prints {fragment}");
            }
            let matching: Vec<_> = rules.iter().filter(|rule| agy_rule_matches(rule, &command)).collect();
            assert_eq!(matching.len(), 1, "{name}: {command} should match exactly one rule, matched {matching:?}");
            let variants = hostile(&command);
            // Premise: every slot this command has was attacked, not only its ends.
            assert!(variants.len() > 8, "{name}: no slot of it was attacked");
            for variant in variants {
                assert!(!rules.iter().any(|rule| agy_rule_matches(rule, &variant)), "{name}: {variant:?} must not match");
            }
            let other = command.replace(":47621/", ":47622/");
            if other != command {
                assert!(!rules.iter().any(|rule| agy_rule_matches(rule, &other)), "{name}: another port must not match");
            }
        }
    }

    #[test]
    fn a2_off_removes_ours_for_any_port_and_keeps_every_other_entry_in_place() {
        let theirs = user_rules();
        let mut mixed = theirs.clone();
        let ours: Vec<_> = agy_sync_reply_rules(HOST, 47621)
            .into_iter()
            .chain(agy_sync_reply_rules(HOST, 50123))
            .map(serde_json::Value::String)
            .collect();
        mixed.splice(2..2, ours.clone());
        // Premise: the predicate says ours are ours and theirs are not.
        assert!(ours.iter().all(|rule| is_agy_sync_reply_rule(rule.as_str().unwrap())));
        assert!(theirs.iter().all(|rule| !rule.as_str().is_some_and(is_agy_sync_reply_rule)));

        let cases: [(bool, Vec<serde_json::Value>); 2] = [
            (false, theirs.clone()),
            (true, theirs.iter().cloned().chain(agy_sync_reply_rules(HOST, 47621).into_iter().map(serde_json::Value::String)).collect()),
        ];
        for (enabled, want) in cases {
            let before = json!({ "allow": mixed, "deny": ["command(rm)"] });
            let after = apply_agy_sync_reply_rules(Some(&before), enabled, HOST, 47621).unwrap();
            // The 47621 rules stay where they were when on; compare as sets of position-free
            // rules for ours, in order for theirs.
            let got = allow_of(&after);
            let got_theirs: Vec<_> = got.iter().filter(|e| !e.as_str().is_some_and(is_agy_sync_reply_rule)).cloned().collect();
            assert_eq!(got_theirs, theirs, "enabled={enabled}: their entries in their order");
            let mut got_sorted: Vec<String> = got.iter().map(|e| e.to_string()).collect();
            let mut want_sorted: Vec<String> = want.iter().map(|e| e.to_string()).collect();
            got_sorted.sort();
            want_sorted.sort();
            assert_eq!(got_sorted, want_sorted, "enabled={enabled}");
            assert_eq!(after.as_ref().unwrap()["deny"], json!(["command(rm)"]));
        }
    }

    #[test]
    fn a3_a_rule_holding_a_room_password_goes_either_way_and_other_hex_stays() {
        let hex = |n: usize| "0123456789abcdef".repeat(8)[..n].to_string();
        let cases = [
            (format!("command(curl -s http://127.0.0.1:47621/mail/sync-ab2c -H 'x-gyredeck-token: {}')", hex(32)), true),
            (format!("command(echo {})", hex(32).to_uppercase()), true),
            (format!("command(echo {})", hex(31)), false),
            (format!("command(echo {})", hex(33)), false),
            (format!("command(git show {})", hex(40)), false),
            (format!("command(echo {})", hex(64)), false),
            ("command(echo 6f1c2d3e-aaaa-bbbb-cccc-0123456789ab)".to_string(), false),
        ];
        for (rule, removed) in &cases {
            assert_eq!(embeds_room_password(rule), *removed, "premise: {rule}");
            for enabled in [true, false] {
                let before = json!({ "allow": [rule, "command(git status)"] });
                let after = allow_of(&apply_agy_sync_reply_rules(Some(&before), enabled, HOST, 47621).unwrap());
                assert_eq!(!after.contains(&json!(rule)), *removed, "enabled={enabled}: {rule}");
                assert!(after.contains(&json!("command(git status)")));
            }
        }
    }

    #[test]
    fn a4_only_permissions_allow_changes_in_the_file_and_its_mode_is_kept() {
        let path = scratch("a4");
        let file = json!({
            "colorScheme": "dark",
            "statusLine": { "type": "command", "command": "x" },
            "permissions": { "allow": ["command(git status)"], "deny": ["command(rm)"], "ask": ["command(curl)"] },
            "trustedWorkspaces": ["/Users/demo"],
        });
        fs::write(&path, serde_json::to_string_pretty(&file).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        for enabled in [true, false] {
            write_agy_sync_reply_rules_at(&path, enabled, 47621).unwrap();
            let mut read: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let allow = read["permissions"]["allow"].take();
            let mut want = file.clone();
            want["permissions"]["allow"] = serde_json::Value::Null;
            assert_eq!(read, want, "enabled={enabled}: everything but allow is as it was");
            assert_eq!(allow.as_array().unwrap().len(), if enabled { 1 + AGY_SYNC_REPLY_TEMPLATES.len() } else { 1 });
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o644);
        }
    }

    #[test]
    fn a4_a_permissions_or_allow_of_the_wrong_shape_is_refused_and_the_file_left_alone() {
        for (name, permissions) in [("object", json!("x")), ("list", json!({ "allow": { "a": 1 } }))] {
            let path = scratch(&format!("a4-refuse-{name}"));
            let text = serde_json::to_string(&json!({ "permissions": permissions, "model": "m" })).unwrap();
            fs::write(&path, &text).unwrap();
            for enabled in [true, false] {
                assert!(write_agy_sync_reply_rules_at(&path, enabled, 47621).is_err(), "{name}");
                assert_eq!(fs::read_to_string(&path).unwrap(), text, "{name}: file unchanged");
            }
        }
    }

    #[test]
    fn a4_a_symlinked_settings_file_is_refused_and_its_target_untouched() {
        let path = scratch("a4-link");
        let target = path.with_file_name("elsewhere.json");
        fs::write(&target, "{\"model\":\"m\"}").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        // Premise: the settings path is the link, not a file.
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        for enabled in [true, false] {
            assert!(write_agy_sync_reply_rules_at(&path, enabled, 47621).is_err());
            assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
            assert_eq!(fs::read_to_string(&target).unwrap(), "{\"model\":\"m\"}");
        }
    }

    #[test]
    fn a5_applying_what_is_already_there_writes_nothing() {
        let cases: [(&str, Option<serde_json::Value>, bool); 3] = [
            ("on again", None, true),
            ("off with ours absent", Some(json!({ "permissions": { "allow": ["command(git status)"] } })), false),
            ("off with no file", None, false),
        ];
        for (name, seed, enabled) in cases {
            let path = scratch(&format!("a5-{}", name.replace(' ', "-")));
            if let Some(seed) = &seed {
                fs::write(&path, serde_json::to_string_pretty(seed).unwrap()).unwrap();
            } else if enabled {
                write_agy_sync_reply_rules_at(&path, true, 47621).unwrap();
            }
            let stamp = |path: &Path| fs::symlink_metadata(path).ok().map(|m| (m.ino(), m.mtime(), m.mtime_nsec(), m.len()));
            let before = stamp(&path);
            // Premise: a file exists exactly where the case says one does.
            assert_eq!(before.is_some(), seed.is_some() || enabled, "{name}");
            write_agy_sync_reply_rules_at(&path, enabled, 47621).unwrap();
            assert_eq!(stamp(&path), before, "{name}: not rewritten");
        }
    }

    fn allow_at(path: &Path) -> Vec<serde_json::Value> {
        allow_of(&agy_permissions_at(path).unwrap())
    }

    fn seed(path: &Path, allow: &[serde_json::Value]) {
        fs::write(path, serde_json::to_string_pretty(&json!({ "model": "m", "permissions": { "allow": allow } })).unwrap()).unwrap();
    }

    #[test]
    fn a7_the_switch_reads_on_only_with_the_whole_set_for_the_current_port_and_repairs_otherwise() {
        let port = 50123;
        let user = json!("command(git status)");
        let password = json!(format!("command(echo {PASSWORD})"));
        let set = |port: u16| agy_sync_reply_rules(HOST, port).into_iter().map(serde_json::Value::String).collect::<Vec<_>>();
        let complete = [vec![user.clone()], set(port)].concat();
        let four = [vec![user.clone()], set(port)[1..].to_vec()].concat();
        let stale = [vec![user.clone()], set(47621)].concat();
        let with_password = [complete.clone(), vec![password.clone()]].concat();
        // (name, wanted, hook in, file before, state shown, file after)
        let cases: Vec<(&str, bool, bool, Vec<serde_json::Value>, bool, Vec<serde_json::Value>)> = vec![
            ("on, complete", true, true, complete.clone(), true, complete.clone()),
            ("on, one missing", true, true, four.clone(), true, complete.clone()),
            ("on, old port", true, true, stale.clone(), true, complete.clone()),
            ("on, a password rule left", true, true, with_password.clone(), true, complete.clone()),
            ("on, no hook, one missing", true, false, four.clone(), false, four.clone()),
            ("off, complete", false, true, complete.clone(), false, vec![user.clone()]),
            ("off, no hook, old port", false, false, stale.clone(), false, vec![user.clone()]),
            ("off, nothing of ours", false, true, vec![user.clone()], false, vec![user.clone()]),
        ];
        for (name, wanted, hook, before, shown, after) in cases {
            let path = scratch(&format!("a7-{}", name.replace([' ', ','], "-")));
            seed(&path, &before);
            // Premise: the fixture holds what the case says, judged by the same rules.
            assert_eq!(allow_at(&path), before, "{name}");
            assert_eq!(agy_sync_replies_state(&path, wanted, port, hook).unwrap(), shown, "{name}");
            let mut got: Vec<String> = allow_at(&path).iter().map(|e| e.to_string()).collect();
            let mut want: Vec<String> = after.iter().map(|e| e.to_string()).collect();
            got.sort();
            want.sort();
            assert_eq!(got, want, "{name}: the file after reading");
        }
    }

    #[test]
    fn a8_a_failed_write_is_an_error_and_leaves_the_intent_where_it_was() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch("a8");
        let before = agy_sync_reply_rules(HOST, 47621).into_iter().map(serde_json::Value::String).collect::<Vec<_>>();
        seed(&path, &before);
        let dir = path.parent().unwrap().to_path_buf();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        // Premise: the directory really refuses the temporary file a write needs.
        let probe = fs::File::create(dir.join("probe"));
        let mut recorded = None;
        let set = SyncReplyAgent::Agy.set_at(&path, false, 47621, |enabled| {
            recorded = Some(enabled);
            Ok(())
        });
        let shown = agy_sync_replies_state(&path, false, 47621, true);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(probe.is_err(), "premise: the directory is not writable");
        assert!(set.is_err(), "turning it off reports the failure");
        assert_eq!(recorded, None, "the intent is not changed when the file was not");
        assert!(shown.is_err(), "a reading that cannot remove the rules is an error, never Off");
        assert_eq!(allow_at(&path), before, "the rules are untouched");
        let mut recorded = None;
        SyncReplyAgent::Agy.set_at(&path, false, 47621, |enabled| {
            recorded = Some(enabled);
            Ok(())
        })
        .unwrap();
        assert_eq!(recorded, Some(false), "and once the file is written, the intent follows");
        assert_eq!(allow_at(&path), Vec::<serde_json::Value>::new());
    }

    #[test]
    fn c8_claude_codes_failed_write_is_an_error_and_leaves_the_intent_where_it_was() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch("c8");
        let rules = sync_reply_rules(HOST, 47621);
        fs::write(&path, serde_json::to_string_pretty(&json!({ "permissions": { "allow": rules } })).unwrap()).unwrap();
        let before = fs::read(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        // Premise: the file really refuses a write.
        let probe = fs::OpenOptions::new().write(true).open(&path);
        let mut recorded = None;
        let set = SyncReplyAgent::Claude.set_at(&path, false, 47621, |enabled| {
            recorded = Some(enabled);
            Ok(())
        });
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(probe.is_err(), "premise: the file is not writable");
        assert!(set.is_err(), "turning it off reports the failure");
        assert_eq!(recorded, None, "the intent is not changed when the file was not");
        assert_eq!(fs::read(&path).unwrap(), before, "the rules are untouched");
        let mut recorded = None;
        SyncReplyAgent::Claude
            .set_at(&path, false, 47621, |enabled| {
                recorded = Some(enabled);
                Ok(())
            })
            .unwrap();
        assert_eq!(recorded, Some(false), "and once the file is written, the intent follows");
        assert!(!rules_present(&read_claude_settings(&path).unwrap()), "and the rules are gone");
    }

    #[test]
    fn p1_a_port_change_rewrites_rules_only_once_the_hook_is_in_or_claudes_are_already_there() {
        for (agent, wanted, hook, in_file, follows) in [
            (SyncReplyAgent::Agy, true, true, false, true),
            (SyncReplyAgent::Agy, true, false, false, false),
            (SyncReplyAgent::Agy, true, false, true, false),
            (SyncReplyAgent::Agy, false, true, true, false),
            (SyncReplyAgent::Agy, false, false, false, false),
            (SyncReplyAgent::Claude, true, true, false, true),
            (SyncReplyAgent::Claude, true, false, true, true),
            // No hook and no rules: a port change never creates Claude's settings file.
            (SyncReplyAgent::Claude, true, false, false, false),
            (SyncReplyAgent::Claude, false, true, true, false),
            (SyncReplyAgent::Claude, false, false, false, false),
        ] {
            assert_eq!(
                agent.rules_follow_port(wanted, hook, in_file),
                follows,
                "{agent:?} wanted={wanted} hook={hook} in_file={in_file}"
            );
        }
    }

    #[test]
    fn p2_a_failed_restart_does_not_hide_rules_that_were_not_rewritten() {
        assert_eq!(port_change_result(50123, Ok(()), Vec::new()), Ok(()));
        assert_eq!(port_change_result(50123, Err("no restart".into()), Vec::new()), Err("no restart".into()));
        let rules_only = port_change_result(50123, Ok(()), vec!["agy refused".into()]).unwrap_err();
        assert!(rules_only.starts_with("Port 50123 is set, but"), "{rules_only}");
        assert!(rules_only.contains("agy refused"), "{rules_only}");
        let both = port_change_result(50123, Err("no restart".into()), vec!["agy refused".into(), "claude refused".into()]).unwrap_err();
        for part in ["no restart", "agy refused", "claude refused"] {
            assert!(both.contains(part), "{part} in {both}");
        }
    }

    #[test]
    fn a6_antigravity_is_off_until_turned_on_and_claude_code_stays_on() {
        assert_eq!(SyncReplyAgent::Agy.flag(), (AGY_SYNC_REPLIES_FLAG, false));
        assert_eq!(SyncReplyAgent::Claude.flag(), (SYNC_REPLIES_FLAG, true));
        assert_ne!(AGY_SYNC_REPLIES_FLAG, SYNC_REPLIES_FLAG);
        // The names the panel sends.
        assert_eq!(serde_json::from_str::<SyncReplyAgent>("\"claude\"").unwrap(), SyncReplyAgent::Claude);
        assert_eq!(serde_json::from_str::<SyncReplyAgent>("\"agy\"").unwrap(), SyncReplyAgent::Agy);
    }
}

#[cfg(test)]
mod claude_usage_history_tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn sh(script: &str) -> CcusageRunnerCommand {
        CcusageRunnerCommand { program: "/bin/sh".to_string(), args: vec!["-c".to_string(), script.to_string()] }
    }

    fn snapshot() -> CodexUsageSnapshot {
        CodexUsageSnapshot {
            provider_id: "claude".to_string(),
            display_name: "Claude Code".to_string(),
            plan: None,
            lines: Vec::new(),
            fetched_at: String::new(),
            source: UsageSource::Api,
        }
    }

    fn day(date: &str, tokens: u64, model: &str) -> serde_json::Value {
        json!({
            "date": date, "totalTokens": tokens, "totalCost": 1.5,
            "modelBreakdowns": [{ "modelName": model, "inputTokens": tokens / 2, "outputTokens": tokens / 2,
                                  "cacheCreationTokens": 0, "cacheReadTokens": 0, "cost": 1.5 }]
        })
    }

    #[test]
    fn claude_reads_claude_logs_and_codex_still_reads_codex() {
        for (target, wanted, other) in [(CcusageTarget::Claude, "claude", "codex"), (CcusageTarget::Codex, "codex", "claude")] {
            let runners = ccusage_runners("20261001", target);
            for runner in &runners {
                let at = runner.args.iter().position(|arg| arg == "daily").expect("daily");
                assert_eq!(runner.args[at - 1], wanted, "{:?}", runner.args);
                assert!(!runner.args.iter().any(|arg| arg == other), "{:?}", runner.args);
                assert!(runner.args.windows(2).any(|pair| pair == ["--since", "20261001"]));
            }
        }
    }

    #[test]
    fn a_month_of_output_larger_than_a_pipe_is_read_not_timed_out() {
        // 1 MB of JSON: well past a pipe's 64 KiB, so a reader that waits for the exit first
        // deadlocks until the timeout.
        let script = r#"printf '{"daily":[{"date":"2026-10-30","totalTokens":42}],"pad":"'; head -c 1048576 /dev/zero | tr '\0' a; printf '"}'"#;
        let started = Instant::now();
        let usage = run_ccusage_daily(&[sh(script)], None, Duration::from_secs(5)).expect("read");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert_eq!(usage.daily.iter().filter_map(ccusage_day_tokens).sum::<f64>(), 42.0);
    }

    #[test]
    fn a_runner_whose_child_keeps_the_pipes_open_is_still_stopped_at_the_timeout() {
        // The shell forks and waits: killing the shell alone leaves `sleep` holding both
        // pipes, and a reader waiting for their end waits for the sleep (#276 audit).
        let started = Instant::now();
        assert!(run_ccusage_daily(&[sh("sleep 3 & wait")], None, Duration::from_millis(100)).is_none());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }

    #[test]
    fn a_runner_that_exits_leaving_a_child_on_its_pipes_is_still_bound_by_the_timeout() {
        // The parent is done at once; its background child holds both pipes for 3 s. One
        // deadline covers the readers too (#276 audit, round 2).
        let started = Instant::now();
        assert!(run_ccusage_daily(&[sh("sleep 3 &")], None, Duration::from_millis(100)).is_none());
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }

    #[test]
    fn an_answer_past_the_cap_is_no_answer_and_does_not_hang_the_child() {
        // 9 MiB of otherwise valid JSON: past the 8 MiB cap, so it is dropped, and the child
        // meets a closed pipe and ends rather than being left blocked on a full one.
        let script = r#"printf '{"daily":[{"date":"2026-10-30","totalTokens":1}],"pad":"'; head -c 9437184 /dev/zero | tr '\0' a; printf '"}'"#;
        let started = Instant::now();
        assert!(run_ccusage_daily(&[sh(script)], None, Duration::from_secs(10)).is_none());
        assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
    }

    #[test]
    fn a_runner_that_hangs_fails_or_answers_nonsense_gives_no_history() {
        let started = Instant::now();
        assert!(run_ccusage_daily(&[sh("sleep 10")], None, Duration::from_millis(300)).is_none());
        assert!(started.elapsed() < Duration::from_secs(3), "the timeout holds: {:?}", started.elapsed());
        assert!(run_ccusage_daily(&[sh("echo not json")], None, Duration::from_secs(5)).is_none());
        assert!(run_ccusage_daily(&[sh("echo '{\"daily\":[]}'; exit 3")], None, Duration::from_secs(5)).is_none());
        assert!(run_ccusage_daily(&[], None, Duration::from_secs(5)).is_none(), "no runner at all");
        let next = run_ccusage_daily(
            &[sh("echo not json"), sh("echo '{\"daily\":[{\"date\":\"2026-10-30\",\"totalTokens\":7}]}'")],
            None,
            Duration::from_secs(5),
        );
        assert_eq!(next.map(|usage| usage.daily.len()), Some(1), "a bad runner falls through to the next");
    }

    #[test]
    fn claude_and_codex_caches_never_cross_and_one_read_serves_concurrent_askers() {
        let codex_cache = Mutex::new(None);
        let codex_flight = Mutex::new(HashSet::new());
        let codex: CcusageDailyUsage = serde_json::from_value(json!({ "daily": [day("2026-10-30", 100, "gpt-6")] })).unwrap();
        publish_codex_ccusage_usage(&codex_cache, &codex_flight, "same-key".to_string(), &codex);

        let claude_cache = Arc::new(Mutex::new(None));
        let claude_flight = Arc::new(Mutex::new(HashSet::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let askers: Vec<_> = (0..4)
            .map(|_| {
                let (cache, flight, calls) = (Arc::clone(&claude_cache), Arc::clone(&claude_flight), Arc::clone(&calls));
                thread::spawn(move || {
                    ccusage_daily_cached(&cache, &flight, "same-key".to_string(), &|| {
                        calls.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(200));
                        serde_json::from_value(json!({ "daily": [day("2026-10-30", 9, "claude-opus-5-5")] })).ok()
                    })
                })
            })
            .collect();
        for asker in askers {
            let usage = asker.join().unwrap().expect("served");
            assert_eq!(usage.daily.iter().filter_map(ccusage_day_tokens).sum::<f64>(), 9.0, "Claude's days, never Codex's");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one run for four askers");
        assert_eq!(cached_codex_ccusage_usage(&codex_cache, "same-key").unwrap().daily.iter().filter_map(ccusage_day_tokens).sum::<f64>(), 100.0);
        assert!(claude_ccusage_cache_key().starts_with("claude\u{0}"), "Claude's key names its home, not an account");
        let (claude, claude_in_flight) = claude_ccusage_cache();
        assert!(!std::ptr::eq(claude, CODEX_CCUSAGE_CACHE.get_or_init(|| Mutex::new(None))), "Claude reads its own cache");
        assert!(!std::ptr::eq(claude_in_flight, CODEX_CCUSAGE_IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))));
    }

    /// The whole way a card gets its history: a runner's stdout, read, then appended (#276 audit).
    fn history_from(stdout: &str) -> Vec<CodexMetricLine> {
        let script = format!("cat <<'JSON'\n{stdout}\nJSON");
        let mut card = snapshot();
        if let Some(usage) = run_ccusage_daily(&[sh(&script)], None, Duration::from_secs(5)) {
            append_local_usage(&mut card, &usage, "note", "#000000");
        }
        card.lines
    }

    #[test]
    fn an_answer_with_no_usable_day_adds_no_history_at_all() {
        for stdout in [
            r#"{"daily":[]}"#,
            r#"{"daily":[{"date":"2026-10-30","totalTokens":0,"totalCost":0}]}"#,
            r#"{"daily":[{"date":"2026-10-30"}]}"#,
            r#"{"daily":[{"date":"2026-10-30","totalTokens":"lots"}]}"#,
            r#"{"daily":[{"date":"not a day","totalTokens":500,"totalCost":2}]}"#,
        ] {
            assert!(history_from(stdout).is_empty(), "{stdout}");
        }
    }

    #[test]
    fn unusable_days_beside_a_usable_one_become_no_rows_points_or_zero_totals() {
        let lines = history_from(
            r#"{"daily":[{"date":"2026-10-30","totalTokens":500,"totalCost":2},{"date":"2026-10-29","totalTokens":0},{"date":"2026-10-28"},{"date":"junk","totalTokens":9}]}"#,
        );
        let daily = lines.iter().filter(|line| matches!(line, CodexMetricLine::Text { label, .. } if label.starts_with("Daily "))).count();
        assert_eq!(daily, 1, "{lines:?}");
        let points = lines.iter().find_map(|line| match line {
            CodexMetricLine::BarChart { points, .. } => Some(points.len()),
            _ => None,
        });
        assert_eq!(points, Some(1));
        let total = lines.iter().find_map(|line| match line {
            CodexMetricLine::Text { label, value } if label == "Last 30 Days" => Some(value.clone()),
            _ => None,
        });
        assert!(total.expect("total").contains("500"), "only the usable day counts");
    }

    /// Every field the card reads from ccusage, each walked with values it must not believe
    /// (#276 audit, round 5): a usable day beside it shows what got through.
    #[test]
    fn every_field_the_card_reads_rejects_what_it_must_not_believe() {
        // date, both forms: only days the calendar has.
        for date in ["2026-99-99", "2026-02-30", "2026-13-01", "2026-00-10", "2026-10-00", "20269999", "20260230", "2026-1a-01", "abcd-ef-gh", "2026-10-3", ""] {
            assert_eq!(ccusage_day_key(date), None, "{date}");
            assert!(history_from(&format!(r#"{{"daily":[{{"date":"{date}","totalTokens":500,"totalCost":2}}]}}"#)).is_empty(), "{date}");
        }
        assert_eq!(ccusage_day_key("2028-02-29").as_deref(), Some("2028-02-29"), "a leap day is a day");
        assert_eq!(ccusage_day_key("20261030").as_deref(), Some("2026-10-30"));
        assert_eq!(ccusage_day_key("2026-10-30T23:00:00Z").as_deref(), Some("2026-10-30"));
        // totalTokens and cost: finite and not below zero, or the day says nothing.
        for (tokens, cost) in [("-5", "0"), ("\"NaN\"", "0"), ("\"inf\"", "0"), ("0", "-3"), ("null", "null"), ("{}", "[]")] {
            let stdout = format!(r#"{{"daily":[{{"date":"2026-10-30","totalTokens":{tokens},"totalCost":{cost}}}]}}"#);
            assert!(history_from(&stdout).is_empty(), "{stdout}");
        }
        // model names and token parts: no empty name, no negative part pulling a share.
        let lines = history_from(
            r#"{"daily":[{"date":"2026-10-30","totalTokens":100,"totalCost":1,
                "models":{"":{"totalTokens":50},"  ":{"totalTokens":50},"good-model":{"inputTokens":60,"outputTokens":-1000}},
                "modelBreakdowns":[{"modelName":"","inputTokens":10},{"modelName":"neg-model","inputTokens":-40},{"modelName":"other-model","inputTokens":40,"outputTokens":-500}]}]}"#,
        );
        let shares: Vec<_> = lines
            .iter()
            .filter_map(|line| match line {
                CodexMetricLine::Text { label, value } if value.ends_with('%') => Some((label.clone(), value.clone())),
                _ => None,
            })
            .collect();
        let names: Vec<_> = shares.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["good-model", "other-model"], "{shares:?}");
        assert_eq!(shares[0].1, format_percent_label(60.0), "a negative part is not counted against a model");
        assert_eq!(shares[1].1, format_percent_label(40.0), "in either shape ccusage sends");
        // A negative cost is no cost: it never shows, and never takes from the 30-day total.
        let lines = history_from(r#"{"daily":[{"date":"2026-10-30","totalTokens":500,"totalCost":5},{"date":"2026-10-29","totalTokens":500,"totalCost":-3}]}"#);
        let total = lines.iter().find_map(|line| match line {
            CodexMetricLine::Text { label, value } if label == "Last 30 Days" => Some(value.clone()),
            _ => None,
        });
        assert!(total.as_deref().is_some_and(|total| total.starts_with("$5.00")), "{total:?}");
    }

    #[test]
    fn known_days_become_the_same_history_rows_codex_shows_with_claudes_note() {
        let (today, yesterday) = codex_history_day_keys(local_now());
        let usage: CcusageDailyUsage = serde_json::from_value(json!({
            "daily": [day(&today, 300, "claude-opus-5-5"), day(&yesterday, 100, "claude-sonnet-5-5")]
        }))
        .unwrap();
        let mut card = snapshot();
        append_local_usage(&mut card, &usage, "Estimated from local Claude Code logs for this home, cache reads and writes included.", "#D97757");
        let text = |label: &str| card.lines.iter().find_map(|line| match line {
            CodexMetricLine::Text { label: l, value } if l == label => Some(value.clone()),
            _ => None,
        });
        assert!(text("Today").expect("today").contains("300"), "{:?}", text("Today"));
        assert!(text("Yesterday").expect("yesterday").contains("100"));
        assert!(text("Last 30 Days").expect("30 days").contains("400"));
        assert_eq!(text("claude-opus-5-5").as_deref(), Some(format_percent_label(75.0).as_str()));
        assert_eq!(text("claude-sonnet-5-5").as_deref(), Some(format_percent_label(25.0).as_str()));
        let note = card.lines.iter().find_map(|line| match line {
            CodexMetricLine::BarChart { note, .. } => note.clone(),
            _ => None,
        });
        assert_eq!(note.as_deref(), Some("Estimated from local Claude Code logs for this home, cache reads and writes included."));
    }
}
