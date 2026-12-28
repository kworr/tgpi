//! The pi status line, computed from a session file.
//!
//! Mirrors pi's interactive footer: token totals over the whole session, the cache hit
//! rate of the latest response, session cost, and context use with the model's window.
//! Unlike the footer, the counters are always printed, so a brand-new session reads
//! `↑0 ↓0 $0.000` instead of starting out blank.
//!
//! Totals and the cache hit rate come straight from the session JSONL, exactly as pi
//! sums them. Context use is an approximation: pi projects the whole branch and
//! estimates its tokens, while this module takes `input + cacheRead + cacheWrite +
//! output` of the latest assistant response. That is the same quantity before pi's
//! estimator corrections, so the percentage is rendered with a leading `~`.

use std::path::{Path, PathBuf};

use log::warn;
use serde_json::Value;

use crate::paths;

/// Session totals and the numbers the status line shows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatusSnapshot {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cost: f64,
    /// `cache_read / (input + cache_read + cache_write)` of the latest assistant response.
    pub cache_hit_rate: Option<f64>,
    /// Approximate tokens in the current context.
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub auto_compact: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Display name the user gave the session; an empty name clears it.
    pub session_name: Option<String>,
}

/// Usage of one accounting unit: an assistant response, a tool result, a compaction.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Usage {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
}

impl Usage {
    fn prompt(self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
}

/// Build the full snapshot for `session_path` inside `workspace`.
///
/// Blocking: reads the session file and pi's model store. Call it from `smol::unblock`.
pub fn snapshot(session_path: &Path, workspace: &Path) -> StatusSnapshot {
    let mut snapshot = read_session_status(session_path);
    // A session that has not started yet will run pi's default model; showing it keeps
    // the status line complete from the first post, with the right context window.
    if snapshot.model.is_none() {
        let (provider, model) = default_model();
        snapshot.provider = provider;
        snapshot.model = model;
    }
    snapshot.auto_compact = auto_compact_enabled(workspace);
    snapshot.context_window =
        context_window(snapshot.provider.as_deref(), snapshot.model.as_deref());
    snapshot
}

/// Totals, cache hit rate and model of a session file.
///
/// The model comes from recorded Pi events, not tgpi's desired-model cache.
pub fn read_session_status(session_path: &Path) -> StatusSnapshot {
    let mut snapshot = StatusSnapshot::default();
    let text = match std::fs::read_to_string(session_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return snapshot,
        Err(error) => {
            warn!(
                "cannot read session for status: path={} error={error}",
                session_path.display()
            );
            return snapshot;
        }
    };

    for line in text.lines() {
        let value = match serde_json::from_str::<Value>(line) {
            Ok(value) => value,
            Err(error) => {
                warn!("ignoring malformed session line while reading status: error={error}");
                continue;
            }
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        match object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "session_info" => {
                snapshot.session_name = string_field(&value, "name")
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty());
            }
            "model_change" => {
                if let Some(provider) = string_field(&value, "provider") {
                    snapshot.provider = Some(provider);
                }
                if let Some(model) = string_field(&value, "modelId") {
                    snapshot.model = Some(model);
                }
            }
            // A compaction summarizes older history and replaces the context, so the
            // estimate from the last assistant response is stale. Pi reports no fresh usage
            // until the next response; the renderer shows an unknown percentage meanwhile.
            "compaction" => {
                if let Some(usage) = object.get("usage").and_then(parse_usage) {
                    add_usage(&mut snapshot, usage);
                }
                snapshot.context_tokens = None;
            }
            // Every other entry that carries usage at the top level: tool results recorded as
            // usage entries and branch summaries.
            "usage" | "branch_summary" => {
                if let Some(usage) = object.get("usage").and_then(parse_usage) {
                    add_usage(&mut snapshot, usage);
                }
            }
            "message" => {
                let Some(message) = object.get("message") else {
                    continue;
                };
                let role = message
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some(usage) = message.get("usage").and_then(parse_usage) else {
                    continue;
                };
                add_usage(&mut snapshot, usage);
                if role != "assistant" {
                    continue;
                }
                // The latest response decides the cache hit rate and the context estimate.
                let prompt = usage.prompt();
                snapshot.cache_hit_rate =
                    (prompt > 0).then_some(usage.cache_read as f64 / prompt as f64 * 100.0);
                snapshot.context_tokens = Some(prompt + usage.output);
                if let Some(model) = string_field(message, "model") {
                    snapshot.model = Some(model);
                }
            }
            _ => {}
        }
    }

    snapshot
}

fn add_usage(snapshot: &mut StatusSnapshot, usage: Usage) {
    snapshot.input += usage.input;
    snapshot.output += usage.output;
    snapshot.cache_read += usage.cache_read;
    snapshot.cache_write += usage.cache_write;
    snapshot.cost += usage.cost;
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let object = value.as_object()?;
    Some(Usage {
        input: number(object.get("input")),
        output: number(object.get("output")),
        cache_read: number(object.get("cacheRead")),
        cache_write: number(object.get("cacheWrite")),
        cost: object
            .get("cost")
            .and_then(|cost| cost.get("total"))
            .and_then(Value::as_f64)
            .or_else(|| object.get("cost").and_then(Value::as_f64))
            .unwrap_or(0.0),
    })
}

fn number(value: Option<&Value>) -> u64 {
    value
        .and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_f64().map(|f| f.max(0.0) as u64))
        })
        .unwrap_or(0)
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(String::from)
}

/// One status line, in pi's footer order.
///
/// Unlike the footer, the counters are always printed, so a fresh session reads
/// `↑0 ↓0 $0.000` instead of a line that starts empty.
pub fn render(snapshot: &StatusSnapshot) -> String {
    render_with(snapshot, str::to_string)
}

/// The same line for a Telegram message, with every number in a `<code>` span.
pub fn render_html(snapshot: &StatusSnapshot) -> String {
    render_with(snapshot, |value| format!("<code>{value}</code>"))
}

/// The status line, with `wrap` applied to every numeric value.
fn render_with(snapshot: &StatusSnapshot, wrap: impl Fn(&str) -> String) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(format!("↑{}", wrap(&format_tokens(snapshot.input))));
    parts.push(format!("↓{}", wrap(&format_tokens(snapshot.output))));
    if snapshot.cache_read > 0 {
        parts.push(format!("R{}", wrap(&format_tokens(snapshot.cache_read))));
    }
    if snapshot.cache_write > 0 {
        parts.push(format!("W{}", wrap(&format_tokens(snapshot.cache_write))));
    }
    if (snapshot.cache_read > 0 || snapshot.cache_write > 0)
        && let Some(rate) = snapshot.cache_hit_rate
    {
        parts.push(format!("CH{}", wrap(&format!("{rate:.1}%"))));
    }
    parts.push(format!("${}", wrap(&format!("{:.3}", snapshot.cost))));

    let window = match snapshot.context_window.unwrap_or(0) {
        0 => "?".to_string(),
        window => format_tokens(window),
    };
    parts.push(match snapshot.context_tokens {
        Some(tokens) if snapshot.context_window.unwrap_or(0) > 0 => {
            let percent = tokens as f64 / snapshot.context_window.unwrap_or(1) as f64 * 100.0;
            format!("~{}", wrap(&format!("{percent:.1}%/{window}")))
        }
        _ if snapshot.context_window.unwrap_or(0) > 0 => format!("?/{}", wrap(&window)),
        _ => "?/?".to_string(),
    });

    let mut line = parts.join(" ");
    if snapshot.auto_compact {
        line.push_str(" (auto)");
    }
    line
}

/// Token counts the way pi formats them: `850`, `8.5k`, `34k`, `1.1M`, `12M`.
pub fn format_tokens(count: u64) -> String {
    let count_f = count as f64;
    match count {
        0..1_000 => count.to_string(),
        1_000..10_000 => format!("{:.1}k", count_f / 1000.0),
        10_000..1_000_000 => format!("{}k", (count_f / 1000.0).round() as u64),
        1_000_000..10_000_000 => format!("{:.1}M", count_f / 1_000_000.0),
        _ => format!("{}M", (count_f / 1_000_000.0).round() as u64),
    }
}

/// Pi's agent directory: `$PI_CODING_AGENT_DIR` or `~/.pi/agent`.
pub fn agent_dir() -> PathBuf {
    match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(dir) if !dir.trim().is_empty() => paths::expand_home(dir.trim()),
        _ => paths::home_dir().join(".pi").join("agent"),
    }
}

/// Pi's default provider and model from its settings, when it names one.
pub fn default_model() -> (Option<String>, Option<String>) {
    let Some(value) = read_json_object(&agent_dir().join("settings.json")) else {
        return (None, None);
    };
    let field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    (field("defaultProvider"), field("defaultModel"))
}

/// Context window of `provider/model` from pi's model store and `models.json` overlay.
pub fn context_window(provider: Option<&str>, model: Option<&str>) -> Option<u64> {
    let (provider, model) = (provider?, model?);
    context_window_in(&agent_dir(), provider, model)
}

fn context_window_in(agent_dir: &Path, provider: &str, model: &str) -> Option<u64> {
    let stored = read_json_object(&agent_dir.join("models-store.json"))
        .and_then(|store| stored_context_window(&store, provider, model));
    let Some(models_file) = read_json_object(&agent_dir.join("models.json")) else {
        return stored;
    };
    let Some(config) = models_file
        .get("providers")
        .and_then(|providers| providers.get(provider))
    else {
        return stored;
    };
    // A custom model replaces a catalog entry with the same id. Pi defaults an omitted
    // window to 128K, then applies `modelOverrides` on top.
    let custom = config
        .get("models")
        .and_then(Value::as_array)
        .and_then(|models| {
            models
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(model))
        })
        .map(|entry| {
            entry
                .get("contextWindow")
                .and_then(Value::as_u64)
                .filter(|window| *window > 0)
                .unwrap_or(128_000)
        });
    let base = custom.or(stored);
    let overridden = config
        .get("modelOverrides")
        .and_then(|overrides| overrides.get(model))
        .and_then(|patch| patch.get("contextWindow"))
        .and_then(Value::as_u64)
        .filter(|window| *window > 0);
    overridden.or(base)
}

fn stored_context_window(store: &Value, provider: &str, model: &str) -> Option<u64> {
    let models = store.get(provider)?.get("models")?.as_array()?;
    let entry = models
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(model))?;
    entry
        .get("contextWindow")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0)
}

/// Whether pi auto-compacts, from its global settings and the project override.
///
/// Pi's default is on, and a project `.pi/settings.json` wins over the agent directory.
pub fn auto_compact_enabled(workspace: &Path) -> bool {
    let mut enabled = true;
    for path in [
        agent_dir().join("settings.json"),
        workspace.join(".pi").join("settings.json"),
    ] {
        let Some(value) = read_json_object(&path) else {
            continue;
        };
        if let Some(value) = value
            .get("compaction")
            .and_then(|compaction| compaction.get("enabled"))
            .and_then(Value::as_bool)
        {
            enabled = value;
        }
    }
    enabled
}

fn read_json_object(path: &Path) -> Option<Value> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!(
                "cannot read settings file for auto-compaction: path={} error={error}",
                path.display()
            );
            return None;
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            warn!(
                "cannot parse settings file for auto-compaction: path={} error={error}",
                path.display()
            );
            return None;
        }
    };
    value.is_object().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_session(lines: &[&str]) -> tempfile::NamedTempFile {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().expect("temp file");
        for line in lines {
            writeln!(file, "{line}").expect("write line");
        }
        file
    }

    #[test]
    fn test_empty_session_has_no_totals() {
        let file = write_session(&[]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot, StatusSnapshot::default());
        assert_eq!(render(&snapshot), "↑0 ↓0 $0.000 ?/?");
    }

    #[test]
    fn test_session_name_comes_from_the_latest_session_info() {
        let file = write_session(&[
            r#"{"type":"session","id":"s1"}"#,
            r#"{"type":"session_info","name":" first "}"#,
            r#"{"type":"session_info","name":"second"}"#,
        ]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot.session_name.as_deref(), Some("second"));
    }

    #[test]
    fn test_empty_session_name_clears_it() {
        let file = write_session(&[
            r#"{"type":"session_info","name":"first"}"#,
            r#"{"type":"session_info","name":""}"#,
        ]);
        assert_eq!(read_session_status(file.path()).session_name, None);
    }

    #[test]
    fn test_totals_sum_every_accounted_entry() {
        let file = write_session(&[
            r#"{"type":"session","id":"s1"}"#,
            r#"{"type":"model_change","provider":"mistral","modelId":"m1"}"#,
            r#"{"type":"message","message":{"role":"user","content":"hi"}}"#,
            r#"{"type":"message","message":{"role":"assistant","model":"m1","usage":{"input":1000,"output":200,"cacheRead":2000,"cacheWrite":0,"cost":{"total":0.001}}}}"#,
            r#"{"type":"message","message":{"role":"toolResult","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.0001}}}}"#,
            r#"{"type":"compaction","usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.0002}}}"#,
        ]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot.input, 1110);
        assert_eq!(snapshot.output, 255);
        assert_eq!(snapshot.cache_read, 2000);
        assert!((snapshot.cost - 0.0013).abs() < 1e-9);
        assert_eq!(snapshot.model.as_deref(), Some("m1"));
        assert_eq!(snapshot.provider.as_deref(), Some("mistral"));
    }

    #[test]
    fn test_compaction_clears_the_context_estimate() {
        let file = write_session(&[
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":1000,"output":200,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.001}}}}"#,
            r#"{"type":"compaction","usage":{"input":100,"output":50,"cacheRead":0,"cacheWrite":0,"cost":{"total":0.0002}}}"#,
        ]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot.context_tokens, None);
        assert_eq!(snapshot.input, 1100);
        assert_eq!(snapshot.output, 250);
    }

    #[test]
    fn test_latest_response_drives_cache_hit_and_context() {
        let file = write_session(&[
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":100,"output":50,"cacheRead":900,"cacheWrite":0,"cost":{"total":0.1}}}}"#,
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":50,"output":10,"cacheRead":950,"cacheWrite":0,"cost":{"total":0.2}}}}"#,
        ]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot.cache_hit_rate, Some(95.0));
        assert_eq!(snapshot.context_tokens, Some(1010));
        assert_eq!(snapshot.cost, 0.30000000000000004);
    }

    #[test]
    fn test_malformed_lines_are_skipped() {
        let file = write_session(&[
            "not json",
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":7}}}"#,
        ]);
        let snapshot = read_session_status(file.path());
        assert_eq!(snapshot.input, 7);
    }

    #[test]
    fn test_render_matches_pi_layout() {
        let snapshot = StatusSnapshot {
            input: 34_000,
            output: 20_000,
            cache_read: 1_100_000,
            cache_write: 0,
            cost: 0.042,
            cache_hit_rate: Some(98.0),
            context_tokens: Some(51_000),
            context_window: Some(1_000_000),
            auto_compact: true,
            ..StatusSnapshot::default()
        };
        assert_eq!(
            render(&snapshot),
            "↑34k ↓20k R1.1M CH98.0% $0.042 ~5.1%/1.0M (auto)"
        );
    }

    #[test]
    fn test_render_html_wraps_every_number_in_code() {
        let snapshot = StatusSnapshot {
            input: 34_000,
            output: 20_000,
            cache_read: 1_100_000,
            cache_write: 500,
            cost: 0.042,
            cache_hit_rate: Some(98.0),
            context_tokens: Some(51_000),
            context_window: Some(1_000_000),
            auto_compact: true,
            ..StatusSnapshot::default()
        };
        assert_eq!(
            render_html(&snapshot),
            "↑<code>34k</code> ↓<code>20k</code> R<code>1.1M</code> W<code>500</code> \
             CH<code>98.0%</code> $<code>0.042</code> ~<code>5.1%/1.0M</code> (auto)"
        );
    }

    #[test]
    fn test_render_html_keeps_unknown_values_plain() {
        let snapshot = StatusSnapshot {
            context_tokens: Some(1_000),
            context_window: Some(200_000),
            ..StatusSnapshot::default()
        };
        assert_eq!(
            render_html(&snapshot),
            "↑<code>0</code> ↓<code>0</code> $<code>0.000</code> ~<code>0.5%/200k</code>"
        );
        let unknown = StatusSnapshot::default();
        assert_eq!(
            render_html(&unknown),
            "↑<code>0</code> ↓<code>0</code> $<code>0.000</code> ?/?"
        );
    }

    #[test]
    fn test_context_window_reads_custom_models_and_overrides() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("models-store.json"),
            r#"{"openrouter":{"models":[
                {"id":"catalog-model","contextWindow":200000},
                {"id":"overridden-model","contextWindow":100000}
            ]}}"#,
        )
        .expect("write store");
        std::fs::write(
            dir.path().join("models.json"),
            r#"{"providers":{"openrouter":{
                "models":[
                    {"id":"deepseek/deepseek-v4.1-flash-1214:floor","api":"openai-completions","baseUrl":"https://openrouter.ai/api/v1","contextWindow":1048576},
                    {"id":"default-window","api":"openai-completions","baseUrl":"https://openrouter.ai/api/v1"}
                ],
                "modelOverrides":{"overridden-model":{"contextWindow":1000000}}
            }}}"#,
        )
        .expect("write models");
        let dir = dir.path();
        assert_eq!(
            context_window_in(dir, "openrouter", "deepseek/deepseek-v4.1-flash-1214:floor"),
            Some(1_048_576)
        );
        assert_eq!(context_window_in(dir, "openrouter", "default-window"), Some(128_000));
        assert_eq!(context_window_in(dir, "openrouter", "overridden-model"), Some(1_000_000));
        assert_eq!(context_window_in(dir, "openrouter", "catalog-model"), Some(200_000));
        assert_eq!(context_window_in(dir, "openrouter", "missing"), None);
    }

    #[test]
    fn test_format_tokens_matches_pi() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(850), "850");
        assert_eq!(format_tokens(8_500), "8.5k");
        assert_eq!(format_tokens(34_000), "34k");
        assert_eq!(format_tokens(1_100_000), "1.1M");
        assert_eq!(format_tokens(12_000_000), "12M");
    }
}
