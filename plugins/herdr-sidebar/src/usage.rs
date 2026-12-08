//! Subscription usage behind the Explorer's Usage view (`1`): how much of
//! each coding-agent plan's rate-limit windows is used, and when each resets.
//! UI-free; `explorer_app.rs` draws it.
//!
//! Default source: the running loopback Magpie gateway (`crate::magpie`).
//! Native credentials are read ONLY with explicit `usage_source: "native"`.
//! Invalid settings return a Magpie error, never a native fallback.
//!
//! Legacy native sources, each with the credentials its own CLI already keeps
//! (a provider without credentials is simply left out):
//! - Claude: `~/.claude/.credentials.json` (on macOS the same JSON lives in the
//!   login Keychain as "Claude Code-credentials") →
//!   `api.anthropic.com/api/oauth/usage`
//!   (the endpoint Claude Code's `/usage` reads). The answer is cached in
//!   `~/.cache/claude-usage/usage.json`, the same file `claude-usage.sh`
//!   keeps for the prompt, so whichever runs first saves the other a request.
//! - Codex: `~/.codex/auth.json`, pi's and PiG's `agent/auth.json` →
//!   `chatgpt.com/backend-api/wham/usage`.
//! - OpenCode Go: `$OPENCODE_API_KEY`, opencode's or pi's `auth.json` →
//!   `opencode.ai/zen/go/v1/usage`.
//!
//! Tokens go to curl on stdin (`--config -`), never on its command line,
//! where any user on the machine could read them in /proc.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;

/// One rate-limit window of a plan.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub label: String,
    /// 0–100.
    pub used: f64,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    /// Length of the window, when known — lets the view mark an even pace.
    pub length_secs: Option<i64>,
    /// The provider says this window is exhausted.
    pub limited: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Provider {
    pub name: &'static str,
    pub plan: Option<String>,
    /// The signed-in account (an email), when the provider tells us.
    pub account: Option<String>,
    pub windows: Vec<Window>,
    /// Shown instead of (or under) the windows when fetching failed.
    pub error: Option<String>,
    /// A calm, dim remark: e.g. the numbers are a few minutes old.
    pub note: Option<String>,
    /// The account requests are being served from now (Magpie: the newest
    /// `lastServedAt` among this service's accounts).
    pub active: bool,
}

/// Every configured provider, fetched now. Slow (network): run it off the
/// UI thread.
pub fn fetch_all() -> Vec<Provider> {
    match crate::magpie::load_config() {
        Ok(config) if config.usage_source == crate::magpie::Source::Native => {}
        Ok(config) => return crate::magpie::fetch(&config),
        Err(error) => return vec![crate::magpie::unavailable(&error)],
    }
    let mut all: Vec<Provider> = claude().into_iter().collect();
    all.extend(codex());
    all.extend(opencode_go());
    all
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn read_json(path: PathBuf) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// GET `url` with `headers`, through curl with the headers on stdin.
fn get(url: &str, headers: &[String]) -> Result<Value, String> {
    let mut config = format!("url = \"{url}\"\nsilent\nshow-error\nfail\nmax-time = 10\n");
    for header in headers {
        config.push_str(&format!("header = \"{}\"\n", header.replace('"', "\\\"")));
    }
    let mut child = Command::new("curl")
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("curl: no stdin")?
        .write_all(config.as_bytes())
        .map_err(|e| format!("curl: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim().trim_start_matches("curl: ");
        return Err(if err.contains("401") || err.contains("403") {
            "not signed in (token expired?)".into()
        } else if err.contains("429") {
            "rate limited by the API: showing the last numbers".into()
        } else if err.contains("(28)") || err.contains("(6)") || err.contains("(7)") {
            "offline: showing the last numbers".into()
        } else if err.is_empty() {
            "request failed".into()
        } else {
            err.chars().take(80).collect()
        });
    }
    serde_json::from_slice(&out.stdout).map_err(|_| "unexpected answer".into())
}

/// Strict RFC3339 → Unix seconds, including fractional seconds and UTC offsets.
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() || s.len() < 20 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let number = |a, z| {
        let field = s.get(a..z)?;
        field.bytes().all(|b| b.is_ascii_digit()).then_some(())?;
        field.parse::<i64>().ok()
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut pos = 19;
    if b.get(pos) == Some(&b'.') {
        pos += 1;
        let start = pos;
        while b.get(pos).is_some_and(u8::is_ascii_digit) {
            pos += 1;
        }
        if pos == start {
            return None;
        }
    }
    let offset = match s.get(pos..)? {
        "Z" => 0,
        zone if zone.len() == 6
            && matches!(zone.as_bytes()[0], b'+' | b'-')
            && zone.as_bytes()[3] == b':' =>
        {
            let h = number(pos + 1, pos + 3)?;
            let m = number(pos + 4, pos + 6)?;
            if h > 23 || m > 59 {
                return None;
            }
            (h * 3600 + m * 60) * if zone.starts_with('-') { -1 } else { 1 }
        }
        _ => return None,
    };
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn window_name(secs: i64) -> String {
    match secs {
        18_000 => "5-hour".into(),
        604_800 => "Weekly".into(),
        86_400 => "Daily".into(),
        s if s % 86_400 == 0 => format!("{}-day", s / 86_400),
        s if s % 3600 == 0 => format!("{}-hour", s / 3600),
        s => format!("{}m", s / 60),
    }
}

// ---- Claude ------------------------------------------------------------

const CLAUDE_TTL: i64 = 60;

/// Seconds since `path` was last modified, if it exists.
fn age_secs(path: &std::path::Path) -> Option<i64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(modified.elapsed().map(|d| d.as_secs() as i64).unwrap_or(0))
}

/// `claude-usage.sh`'s shared backoff after a 429: `<until-epoch> <strikes>`.
fn read_backoff(path: &std::path::Path) -> (i64, u32) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut parts = text.split_whitespace();
    let until = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let strikes = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    (until, strikes)
}

/// Back off 2m, 4m, 8m … up to 15m after the `strikes`-th 429 in a row.
fn backoff_secs(strikes: u32) -> i64 {
    (120_i64 << strikes.saturating_sub(1).min(4)).min(900)
}

/// Claude Code's OAuth blob: the credentials file on Linux, the login
/// Keychain on macOS (Claude Code writes no file there).
fn claude_credentials() -> Option<Value> {
    if let Some(creds) = read_json(home().join(".claude/.credentials.json")) {
        return Some(creds);
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let out = Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn claude() -> Option<Provider> {
    let creds = claude_credentials()?;
    let oauth = &creds["claudeAiOauth"];
    let token = oauth["accessToken"].as_str()?.to_string();
    let plan = oauth["subscriptionType"].as_str().map(capitalize);
    // One API budget shared with claude-usage.sh (the prompt and the Claude
    // statusline): its cache, its last-attempt stamp and its 429 backoff, so
    // the two never both ask within a minute or keep a rate limit going.
    let dir = home().join(".cache/claude-usage");
    let cache = dir.join("usage.json");
    let stamp = dir.join("last-attempt");
    let backoff = dir.join("backoff");
    let (until, strikes) = read_backoff(&backoff);
    let cache_age = age_secs(&cache);
    let asked_recently = age_secs(&stamp).is_some_and(|age| age < CLAUDE_TTL);
    let fresh = cache_age.is_some_and(|age| age < CLAUDE_TTL);
    let mut note = None;
    let mut error = None;
    if !fresh && !asked_recently && now() >= until {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&stamp, b"");
        match get(
            "https://api.anthropic.com/api/oauth/usage",
            &[
                format!("Authorization: Bearer {token}"),
                "anthropic-beta: oauth-2025-04-20".into(),
            ],
        ) {
            Ok(body) => {
                let tmp = dir.join("usage.json.sidebar.tmp");
                if std::fs::write(&tmp, body.to_string()).is_ok() {
                    let _ = std::fs::rename(&tmp, &cache);
                }
                let _ = std::fs::remove_file(&backoff);
            }
            Err(err) if err.starts_with("rate limited") => {
                let strikes = strikes + 1;
                let _ = std::fs::write(
                    &backoff,
                    format!("{} {strikes}\n", now() + backoff_secs(strikes)),
                );
            }
            Err(err) => error = Some(err),
        }
    }
    let body = read_json(cache.clone());
    // Say how old the numbers are once they are not from this minute.
    let (until, _) = read_backoff(&backoff);
    if let Some(age) = age_secs(&cache).filter(|age| *age >= CLAUDE_TTL * 2) {
        let mut text = format!("numbers from {} ago", short_age(age));
        if until > now() {
            text = format!("API busy · {text} · retry in {}", short_age(until - now()));
        }
        note = Some(text);
    }
    let windows = body.as_ref().map(claude_windows).unwrap_or_default();
    // Claude Code keeps the signed-in account in ~/.claude.json.
    let account = read_json(home().join(".claude.json")).and_then(|c| {
        c["oauthAccount"]["emailAddress"]
            .as_str()
            .map(str::to_string)
    });
    Some(Provider {
        active: false,
        name: "Claude",
        plan,
        account,
        error: error.or_else(|| body.is_none().then(|| "no usage data yet".into())),
        note,
        windows,
    })
}

/// `90` → `1m`, `7500` → `2h`, for "numbers from … ago".
fn short_age(secs: i64) -> String {
    match secs.max(0) {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn claude_windows(body: &Value) -> Vec<Window> {
    let window = |v: &Value, label: &str, length: i64| -> Option<Window> {
        let used = v["utilization"].as_f64()?;
        let resets_at = v["resets_at"].as_str().and_then(parse_time);
        // A window whose reset has passed holds old numbers.
        if resets_at.is_some_and(|t| t <= now()) {
            return None;
        }
        Some(Window {
            label: label.into(),
            used,
            resets_at,
            length_secs: Some(length),
            limited: used >= 100.0,
        })
    };
    let mut out: Vec<Window> = [
        window(&body["five_hour"], "5-hour", 18_000),
        window(&body["seven_day"], "Weekly", 604_800),
    ]
    .into_iter()
    .flatten()
    .collect();
    for limit in body["limits"].as_array().into_iter().flatten() {
        if limit["kind"] != "weekly_scoped" {
            continue;
        }
        let Some(used) = limit["percent"].as_f64() else {
            continue;
        };
        let model = limit["scope"]["model"]["display_name"]
            .as_str()
            .unwrap_or("model");
        out.push(Window {
            label: format!("Weekly · {model}"),
            used,
            resets_at: limit["resets_at"].as_str().and_then(parse_time),
            length_secs: Some(604_800),
            limited: used >= 100.0,
        });
    }
    out
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

// ---- Shared cache --------------------------------------------------------

/// How long a cached answer counts as current, for every consumer.
const SHARED_TTL: i64 = 60;

/// `~/.cache/agent-usage/<name>.json`: the provider's raw API answer, shared
/// with the pi statusline (`claude-style-status.ts`), which reads and writes
/// the same files — whichever asked last saves the other a request.
fn shared_cache(name: &str) -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".cache"))
        .join("agent-usage")
        .join(format!("{name}.json"))
}

/// The cached answer while it is current; else ask, store, and return it.
/// A failed request falls back to the stale cache, with a note of its age.
fn cached_get(
    name: &str,
    url: &str,
    headers: &[String],
) -> (Option<Value>, Option<String>, Option<String>) {
    let cache = shared_cache(name);
    if age_secs(&cache).is_some_and(|age| age < SHARED_TTL)
        && let Some(body) = read_json(cache.clone())
    {
        return (Some(body), None, None);
    }
    match get(url, headers) {
        Ok(body) => {
            if let Some(dir) = cache.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = cache.with_extension("json.sidebar.tmp");
            if std::fs::write(&tmp, body.to_string()).is_ok() {
                let _ = std::fs::rename(&tmp, &cache);
            }
            (Some(body), None, None)
        }
        Err(err) => match (read_json(cache.clone()), age_secs(&cache)) {
            (Some(body), Some(age)) => (
                Some(body),
                None,
                Some(format!("{err} · numbers from {} ago", short_age(age))),
            ),
            _ => (None, Some(err), None),
        },
    }
}

// ---- Codex -------------------------------------------------------------

/// One Codex login: its token, ChatGPT account id, where it came from, and
/// (pi/PiG only) when its token expires, in unix ms.
struct CodexLogin {
    token: String,
    account: String,
    source: &'static str,
    expires_ms: Option<i64>,
}

/// One entry per Codex account, signed in through the Codex CLI, pi or PiG
/// (each keeps its own login, which may be a different account).
fn codex() -> Vec<Provider> {
    let logins = codex_logins();
    let several = logins.len() > 1;
    logins
        .into_iter()
        .map(|login| {
            let source = several.then_some(login.source);
            // The sidebar never refreshes another tool's login, so an expired
            // one just says where to renew it.
            if login.expires_ms.is_some_and(|ms| ms / 1000 <= now()) {
                return codex_card(
                    None,
                    Some(format!("token expired: open {} to renew it", login.source)),
                    None,
                    source,
                );
            }
            let (body, error, note) = cached_get(
                &format!("codex-{}", login.account),
                "https://chatgpt.com/backend-api/wham/usage",
                &[
                    format!("Authorization: Bearer {}", login.token),
                    format!("ChatGPT-Account-Id: {}", login.account),
                    "User-Agent: herdr-sidebar".into(),
                ],
            );
            codex_card(body, error, note, source)
        })
        .collect()
}

fn codex_card(
    body: Option<Value>,
    error: Option<String>,
    note: Option<String>,
    source: Option<&'static str>,
) -> Provider {
    let email = body
        .as_ref()
        .and_then(|b| b["email"].as_str())
        .map(str::to_string);
    Provider {
        active: false,
        name: "Codex",
        plan: body
            .as_ref()
            .and_then(|b| b["plan_type"].as_str())
            .map(capitalize),
        account: match (email, source) {
            (Some(email), Some(source)) => Some(format!("{source} · {email}")),
            (Some(email), None) => Some(email),
            (None, Some(source)) => Some(format!("via {source}")),
            (None, None) => None,
        },
        windows: body.as_ref().map(codex_windows).unwrap_or_default(),
        error,
        note,
    }
}

/// The Codex CLI's login, pi's and PiG's, one per distinct account.
fn codex_logins() -> Vec<CodexLogin> {
    let mut logins = Vec::new();
    if let Some(auth) = read_json(home().join(".codex/auth.json")) {
        let tokens = &auth["tokens"];
        if let (Some(t), Some(a)) = (
            tokens["access_token"].as_str(),
            tokens["account_id"].as_str(),
        ) {
            logins.push(CodexLogin {
                token: t.into(),
                account: a.into(),
                source: "codex cli",
                expires_ms: None,
            });
        }
    }
    for (path, source) in [
        (".pi/agent/auth.json", "pi"),
        (".pig/agent/auth.json", "pig"),
    ] {
        if let Some(auth) = read_json(home().join(path)) {
            add_codex_login(&mut logins, &auth["openai-codex"], source);
        }
    }
    logins
}

fn add_codex_login(logins: &mut Vec<CodexLogin>, entry: &Value, source: &'static str) {
    let Some(token) = entry["access"].as_str().filter(|t| !t.is_empty()) else {
        return;
    };
    // PiG omits accountId. Read the claim only for routing the usage request;
    // the API, not this unverified JWT payload, authenticates the token.
    let account = entry["accountId"]
        .as_str()
        .filter(|a| !a.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let payload = token.split('.').nth(1)?;
            let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
            let claims: Value = serde_json::from_slice(&bytes).ok()?;
            claims["https://api.openai.com/auth"]["chatgpt_account_id"]
                .as_str()
                .filter(|a| !a.is_empty())
                .map(str::to_string)
        });
    let Some(account) = account else { return };
    if !logins.iter().any(|l| l.account == account) {
        logins.push(CodexLogin {
            token: token.into(),
            account,
            source,
            expires_ms: entry["expires"].as_i64(),
        });
    }
}

fn codex_windows(body: &Value) -> Vec<Window> {
    let limit = &body["rate_limit"];
    let reached = limit["limit_reached"].as_bool().unwrap_or(false);
    ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|key| {
            let w = &limit[*key];
            let used = w["used_percent"].as_f64()?;
            let length = w["limit_window_seconds"].as_i64();
            Some(Window {
                label: length.map(window_name).unwrap_or_else(|| "Limit".into()),
                used,
                resets_at: w["reset_at"].as_i64(),
                length_secs: length,
                limited: used >= 100.0 || (reached && used >= 99.0),
            })
        })
        .collect()
}

// ---- OpenCode Go -------------------------------------------------------

fn opencode_go() -> Option<Provider> {
    let key = opencode_go_key()?;
    let (body, error, note) = cached_get(
        "opencode-go",
        "https://opencode.ai/zen/go/v1/usage",
        &[
            format!("Authorization: Bearer {key}"),
            "User-Agent: herdr-sidebar".into(),
        ],
    );
    Some(Provider {
        active: false,
        name: "OpenCode Go",
        plan: None,
        // Neither the API nor the key file says whose key it is.
        account: None,
        windows: body.as_ref().map(opencode_windows).unwrap_or_default(),
        error,
        note,
    })
}

fn opencode_go_key() -> Option<String> {
    if let Ok(key) = std::env::var("OPENCODE_API_KEY")
        && !key.trim().is_empty()
    {
        return Some(key.trim().into());
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"));
    [
        data.join("opencode/auth.json"),
        home().join(".pi/agent/auth.json"),
    ]
    .into_iter()
    .filter_map(read_json)
    .find_map(|auth| {
        auth["opencode-go"]["key"]
            .as_str()
            .map(|k| k.trim().to_string())
    })
    .filter(|k| !k.is_empty())
}

fn opencode_windows(body: &Value) -> Vec<Window> {
    [
        ("rolling", "Rolling", Some(18_000)),
        ("weekly", "Weekly", Some(604_800)),
        ("monthly", "Monthly", None),
    ]
    .iter()
    .filter_map(|(key, label, length)| {
        let w = &body["usage"][*key];
        let used = w["percent"].as_f64()?;
        Some(Window {
            label: (*label).into(),
            used: used.clamp(0.0, 100.0),
            resets_at: w["resetsAt"].as_str().and_then(parse_time),
            length_secs: *length,
            limited: w["status"].as_str().is_some_and(|s| s != "ok") || used >= 100.0,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_two_minutes_and_caps_at_fifteen() {
        assert_eq!(backoff_secs(1), 120);
        assert_eq!(backoff_secs(2), 240);
        assert_eq!(backoff_secs(3), 480);
        assert_eq!(backoff_secs(4), 900);
        assert_eq!(backoff_secs(40), 900);
    }

    #[test]
    fn iso_times_parse_to_unix_seconds() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2026-11-04T12:56:31.000Z"), Some(1_793_796_991));
        assert_eq!(
            parse_time("2026-10-21T16:59:59.914397+00:00"),
            Some(1_792_601_999)
        );
        assert_eq!(parse_time("garbage"), None);
        assert_eq!(parse_time("1970-01-01T08:00:00.123456+08:00"), Some(0));
        assert_eq!(parse_time("1969-12-31T19:00:00.9-05:00"), Some(0));
        assert_eq!(parse_time("1970-01-01T00:00:00+00:30"), Some(-1800));
        for invalid in [
            "2026-02-29T00:00:00Z",
            "2024-02-30T00:00:00Z",
            "1970-00-01T00:00:00Z",
            "1970-01-01T24:00:00Z",
            "1970-01-01T00:00:00+00:-1",
            "1970-01-01T-1:00:00Z",
            "1970-01-01T00:00:00.Z",
            "1970-01-01T00:00:00Zjunk",
            "1970-01-01T00:00:00",
        ] {
            assert_eq!(parse_time(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn pi_and_pig_logins_keep_distinct_accounts_and_deduplicate_shared_ones() {
        let mut logins = vec![CodexLogin {
            token: "cli-token".into(),
            account: "cli-account".into(),
            source: "codex cli",
            expires_ms: None,
        }];
        let pi = serde_json::json!({
            "access": "pi-token", "accountId": "pi-account", "expires": 2_000_000_000_000_i64,
        });
        add_codex_login(&mut logins, &pi, "pi");
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "https://api.openai.com/auth": {"chatgpt_account_id": "pig-account"}
            })
            .to_string(),
        );
        let pig = serde_json::json!({
            "access": format!("header.{payload}.signature"), "expires": 2_000_000_000_001_i64,
        });
        add_codex_login(&mut logins, &pig, "pig");
        assert_eq!(logins.len(), 3);
        assert_eq!(logins[2].account, "pig-account");
        assert_eq!(logins[2].source, "pig");
        assert_eq!(logins[2].expires_ms, Some(2_000_000_000_001));
        add_codex_login(&mut logins, &pi, "pig");
        add_codex_login(&mut logins, &pig, "pig");
        add_codex_login(
            &mut logins,
            &serde_json::json!({
                "access": "duplicate", "accountId": "cli-account"
            }),
            "pig",
        );
        assert_eq!(logins.len(), 3);
        assert_eq!(logins[0].token, "cli-token");
    }

    #[test]
    fn invalid_pig_credentials_are_skipped() {
        let mut logins = Vec::new();
        for token in ["", "not-a-jwt", "h.%%%.s", "h.bm90LWpzb24.s", "h.e30.s"] {
            add_codex_login(&mut logins, &serde_json::json!({"access": token}), "pig");
        }
        add_codex_login(&mut logins, &serde_json::json!({}), "pig");
        assert!(logins.is_empty());
    }

    #[test]
    fn codex_answers_become_windows() {
        let body = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "limit_reached": false,
                "primary_window": {"used_percent": 37, "limit_window_seconds": 18000, "reset_at": 2_000_000_000},
                "secondary_window": {"used_percent": 12, "limit_window_seconds": 604800, "reset_at": 2_000_500_000},
            }
        });
        let w = codex_windows(&body);
        assert_eq!(w.len(), 2);
        assert_eq!((w[0].label.as_str(), w[0].used), ("5-hour", 37.0));
        assert_eq!(
            (w[1].label.as_str(), w[1].length_secs),
            ("Weekly", Some(604_800))
        );
        assert!(
            codex_windows(&serde_json::json!({"rate_limit": {"secondary_window": null}}))
                .is_empty()
        );
    }

    #[test]
    fn opencode_rate_limited_windows_are_flagged() {
        let body = serde_json::json!({"usage": {
            "rolling": {"status": "ok", "percent": 0, "resetsAt": "2099-01-01T00:00:00Z"},
            "weekly": {"status": "rate-limited", "percent": 100, "resetsAt": "2099-01-02T00:00:00Z"},
            "monthly": {"status": "ok", "percent": 80, "resetsAt": "2099-01-30T00:00:00Z"},
        }});
        let w = opencode_windows(&body);
        assert_eq!(
            w.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(),
            ["Rolling", "Weekly", "Monthly"]
        );
        assert!(!w[0].limited && w[1].limited && !w[2].limited);
    }

    #[test]
    fn claude_answers_include_model_scoped_limits_and_drop_expired_windows() {
        let body = serde_json::json!({
            "five_hour": {"utilization": 27.0, "resets_at": "2099-01-01T05:00:00+00:00"},
            "seven_day": {"utilization": 54.0, "resets_at": "2000-01-01T00:00:00+00:00"},
            "limits": [
                {"kind": "session", "percent": 27},
                {"kind": "weekly_scoped", "percent": 64, "resets_at": "2099-01-07T00:00:00+00:00",
                 "scope": {"model": {"display_name": "Fable"}}}
            ]
        });
        let w = claude_windows(&body);
        assert_eq!(
            w.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(),
            ["5-hour", "Weekly · Fable"]
        );
    }
}
