//! Mistral Vibe: read-only reading of what Vibe already writes on disk.
//!
//! Automatic source: the session folder (`$VIBE_HOME/logs/session`, by default
//! `~/.vibe/logs/session`). Each session keeps its own cumulative token counter
//! (`listing-summary.json`, or `stats` in older `session_*/meta.json`). The
//! journals are compacted, so per-call records are not complete and are not used.
//!
//! Optional source: an `export.json` written by `vibe --output-dir`, which
//! describes one run only. `null` means "absent", never zero.
use crate::model::{ProviderConfig, UsageEvent};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use std::path::{Path, PathBuf};

const MAX_EXPORT_BYTES: u64 = 16 * 1024 * 1024;

pub struct VibeRun {
    pub event: UsageEvent,
    pub ended_at: Option<DateTime<Utc>>,
    pub outcome: Option<String>,
    /// Subagents have their own usage, not counted in the run's figures.
    pub subagents: usize,
}

fn time(v: &Value) -> Option<DateTime<Utc>> {
    let text = v.as_str()?;
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        // A timestamp without offset is read as UTC rather than local time.
        .or_else(|| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|t| t.and_utc())
        })
}

pub fn parse_export(value: &Value, p: &ProviderConfig) -> Result<VibeRun, String> {
    if !value.is_object() {
        return Err("Fichier export.json invalide.".into());
    }
    if let Some(version) = value.get("schema_version").filter(|v| !v.is_null())
        && version.as_u64() != Some(1)
    {
        return Err("Version d’export Mistral Vibe non prise en charge.".into());
    }
    let started = time(&value["started_at"]);
    let ended = time(&value["ended_at"]);
    let timestamp = started
        .or(ended)
        .ok_or("Export Mistral Vibe sans date d’exécution.")?;
    let usage = &value["usage"];
    let input = usage["input_tokens"].as_u64();
    let output = usage["output_tokens"].as_u64();
    let tokens_reported = input.is_some() && output.is_some();
    let input = input.unwrap_or(0);
    let cost = match &value["cost_usd"] {
        Value::Null => None,
        v => Some(
            v.as_f64()
                .filter(|c| c.is_finite() && *c >= 0.0)
                .ok_or("Coût invalide dans l’export Mistral Vibe.")?,
        ),
    };
    let steps = value["steps"].as_u64();
    let session = value["session_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("sans-session");
    let model = value
        .pointer("/config/active_model")
        .and_then(Value::as_str)
        .filter(|m| !m.trim().is_empty())
        .unwrap_or("Mistral Vibe · modèle non précisé");
    Ok(VibeRun {
        event: UsageEvent {
            id: format!("vibe:{session}:{}", timestamp.to_rfc3339()),
            provider: p.id.clone(),
            timestamp,
            model: model.into(),
            input_tokens: input,
            output_tokens: if tokens_reported {
                output.unwrap_or(0)
            } else {
                0
            },
            cached_tokens: usage["cached_input_tokens"]
                .as_u64()
                .unwrap_or(0)
                .min(input),
            cache_write_tokens: 0,
            cost_usd: cost,
            credits: None,
            source: "Export Mistral Vibe · une exécution · coût indicatif".into(),
            tokens_reported,
            request_count: steps.unwrap_or(0),
            requests_reported: steps.is_some(),
        },
        ended_at: ended,
        outcome: value["outcome"].as_str().map(str::to_owned),
        subagents: value["subagents"].as_array().map_or(0, Vec::len),
    })
}

pub fn read_export(path: &Path, p: &ProviderConfig) -> Result<VibeRun, String> {
    let metadata = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if metadata.len() > MAX_EXPORT_BYTES {
        return Err("Export trop volumineux.".into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| "JSON illisible.".to_string())?;
    parse_export(&value, p)
}

/// Session folder used by Vibe: `$VIBE_HOME/logs/session`, else `~/.vibe/logs/session`.
pub fn default_sessions_root() -> Option<PathBuf> {
    let home = std::env::var_os("VIBE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| directories::UserDirs::new().map(|d| d.home_dir().join(".vibe")))?;
    Some(home.join("logs").join("session"))
}

/// Cumulative usage of one Vibe session, as counted by Vibe itself.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTotals {
    pub id: String,
    pub updated: DateTime<Utc>,
    pub model: String,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub cost: Option<f64>,
    /// Session folder, to read its requests.
    pub dir: PathBuf,
    /// False for a subagent: its prompts come from the parent agent, not the user.
    pub root: bool,
    pub legacy: bool,
}

fn read_json(path: &Path) -> Option<Value> {
    let metadata = std::fs::metadata(path).ok()?;
    if metadata.len() > MAX_EXPORT_BYTES {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Current format: `unified/<session>/listing-summary.json`.
pub fn unified_totals(value: &Value) -> Option<SessionTotals> {
    let entry = &value["entry"];
    let session = &entry["session"];
    let usage = &session["tokenUsage"];
    let input = usage["inputTokens"].as_u64()?;
    let output = usage["outputTokens"].as_u64()?;
    let updated = session["updatedAt"]
        .as_i64()
        .or_else(|| session["createdAt"].as_i64())
        .and_then(DateTime::from_timestamp_millis)?;
    Some(SessionTotals {
        id: session["id"].as_str().or_else(|| entry["session_id"].as_str())?.into(),
        updated,
        model: entry
            .pointer("/metadata/active_model")
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or("Mistral Vibe · modèle non précisé")
            .into(),
        input,
        output,
        cached: usage["cachedInputTokens"].as_u64().unwrap_or(0).min(input),
        cost: None,
        dir: PathBuf::new(),
        root: session["parentSessionId"].is_null() && entry.pointer("/identity/depth").and_then(Value::as_u64).unwrap_or(0) == 0,
        legacy: false,
    })
}

/// Older format: `session_<date>_<id>/meta.json` with a `stats` object.
pub fn legacy_totals(value: &Value) -> Option<SessionTotals> {
    let stats = &value["stats"];
    let input = stats["session_prompt_tokens"].as_u64()?;
    let output = stats["session_completion_tokens"].as_u64()?;
    let updated = time(&value["end_time"]).or_else(|| time(&value["start_time"]))?;
    // A zero cost with no configured price means "unknown", not free.
    let priced = ["input_price_per_million", "output_price_per_million"]
        .iter()
        .any(|k| stats[*k].as_f64().is_some_and(|v| v > 0.0));
    Some(SessionTotals {
        id: value["session_id"].as_str()?.into(),
        updated,
        model: value
            .pointer("/config/active_model")
            .or_else(|| value.pointer("/agent_profile/overrides/active_model"))
            .and_then(Value::as_str)
            .filter(|m| !m.trim().is_empty())
            .unwrap_or("Mistral Vibe · modèle non précisé")
            .into(),
        input,
        output,
        cached: 0,
        cost: stats["session_cost"]
            .as_f64()
            .filter(|c| priced && c.is_finite() && *c >= 0.0),
        dir: PathBuf::new(),
        root: true,
        legacy: true,
    })
}

/// Reads every session under a Vibe session folder, without opening journals.
pub fn read_sessions(root: &Path) -> Vec<SessionTotals> {
    let mut sessions = vec![];
    let Ok(entries) = std::fs::read_dir(root) else {
        return sessions;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "unified" {
            for child in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                if let Some(mut s) = read_json(&child.path().join("listing-summary.json"))
                    .as_ref()
                    .and_then(unified_totals)
                {
                    s.dir = child.path();
                    sessions.push(s);
                }
            }
        } else if name.starts_with("session_")
            && let Some(mut s) = read_json(&path.join("meta.json")).as_ref().and_then(legacy_totals)
        {
            s.dir = path;
            sessions.push(s);
        }
    }
    sessions
}

pub fn session_prefix(p: &ProviderConfig, session: &str) -> String {
    format!("vibe-session:{}:{session}:", p.id)
}

/// Turns a session's cumulative counter into daily events. Growth since the
/// previous days goes to the day of the latest activity (UTC); a session seen
/// for the first time is dated by its latest activity.
pub fn apply_session(events: &mut Vec<UsageEvent>, s: &SessionTotals, p: &ProviderConfig) {
    let prefix = session_prefix(p, &s.id);
    let day = s.updated.date_naive().to_string();
    let id = format!("{prefix}{day}");
    let earlier: Vec<&UsageEvent> = events
        .iter()
        .filter(|e| e.id.starts_with(&prefix) && e.id != id)
        .collect();
    let sum = |f: fn(&UsageEvent) -> u64| earlier.iter().map(|e| f(e)).sum::<u64>();
    let input = s.input.saturating_sub(sum(|e| e.input_tokens));
    let output = s.output.saturating_sub(sum(|e| e.output_tokens));
    let cached = s.cached.saturating_sub(sum(|e| e.cached_tokens)).min(input);
    let cost = s.cost.map(|c| {
        (c - earlier.iter().filter_map(|e| e.cost_usd).sum::<f64>()).max(0.0)
    });
    events.retain(|e| e.id != id);
    if input == 0 && output == 0 {
        return;
    }
    events.push(UsageEvent {
        id,
        provider: p.id.clone(),
        timestamp: s.updated,
        model: s.model.clone(),
        input_tokens: input,
        output_tokens: output,
        cached_tokens: cached,
        cache_write_tokens: 0,
        cost_usd: cost,
        credits: None,
        source: "Sessions Mistral Vibe · compteur de session".into(),
        tokens_reported: true,
        // Requests are separate, timestamped events (see `apply_requests`).
        request_count: 0,
        requests_reported: false,
    });
}

/// Requests sent to Vibe in a session: each user message (turn start or
/// steer), with its exact time. Subagent prompts are not user requests.
pub fn read_requests(s: &SessionTotals) -> Vec<(String, DateTime<Utc>)> {
    let mut requests = std::collections::BTreeMap::new();
    if !s.root {
        return vec![];
    }
    if s.legacy {
        // Older sessions keep no time per message: their requests are dated
        // by the session's latest activity.
        if let Ok(text) = std::fs::read_to_string(s.dir.join("messages.jsonl")) {
            for (index, line) in text.lines().enumerate() {
                if serde_json::from_str::<Value>(line).is_ok_and(|m| m["role"] == "user") {
                    requests.insert(format!("legacy-{index}"), s.updated);
                }
            }
        }
        return requests.into_iter().collect();
    }
    for chunk in std::fs::read_dir(s.dir.join("chunks")).into_iter().flatten().flatten() {
        let Some(value) = read_json(&chunk.path()) else {
            continue;
        };
        let items: Vec<&Value> = match &value {
            Value::Array(items) => items.iter().collect(),
            Value::Object(map) => map.values().filter_map(Value::as_array).flatten().collect(),
            _ => vec![],
        };
        for item in items {
            if item["type"] == "message"
                && item["role"] == "user"
                && matches!(item["source"].as_str(), Some("turn_start" | "turn_steer"))
                && let (Some(id), Some(time)) = (
                    item["id"].as_str(),
                    item["createdAt"].as_i64().and_then(DateTime::from_timestamp_millis),
                )
            {
                requests.insert(id.to_string(), time);
            }
        }
    }
    requests.into_iter().collect()
}

/// Replaces the request events of one session.
pub fn apply_requests(
    events: &mut Vec<UsageEvent>,
    s: &SessionTotals,
    requests: &[(String, DateTime<Utc>)],
    p: &ProviderConfig,
) {
    let prefix = format!("vibe-req:{}:{}:", p.id, s.id);
    events.retain(|e| !e.id.starts_with(&prefix));
    for (id, time) in requests {
        events.push(UsageEvent {
            id: format!("{prefix}{id}"),
            provider: p.id.clone(),
            timestamp: *time,
            model: s.model.clone(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: None,
            credits: None,
            source: "Sessions Mistral Vibe · requête envoyée".into(),
            tokens_reported: false,
            request_count: 1,
            requests_reported: true,
        });
    }
}

/// Vibe session an event belongs to, whatever its source.
pub fn event_session(e: &UsageEvent) -> Option<&str> {
    let rest = e
        .id
        .strip_prefix("vibe-session:")
        .or_else(|| e.id.strip_prefix("vibe-req:"))
        .map(|r| r.split_once(':').map_or(r, |(_, after)| after));
    match rest {
        Some(rest) => rest.split(':').next(),
        None => export_session(e),
    }
}

/// Session id carried by an `export.json` event, to avoid counting a run
/// already present in the session folder twice.
pub fn export_session(event: &UsageEvent) -> Option<&str> {
    event.id.strip_prefix("vibe:")?.split(':').next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> ProviderConfig {
        ProviderConfig {
            id: "vibe".into(),
            ..Default::default()
        }
    }
    #[test]
    fn export_gives_tokens_cost_and_steps_of_one_run() {
        let v = json!({"schema_version":1,"vibe_version":"3.2.1","outcome":"finished","session_id":"s1",
            "usage":{"input_tokens":1200,"output_tokens":80,"cached_input_tokens":900,"total_tokens":1280},
            "cost_usd":0.0042,"steps":2,"config":{"active_model":"mistral-medium-3.5"},
            "started_at":"2026-12-08T10:00:00.123456Z","ended_at":"2026-12-08T10:00:05Z",
            "limits":{"max_turns":1},"subagents":[{"session_id":"c","usage":{"input_tokens":5}}]});
        let run = parse_export(&v, &provider()).unwrap();
        let e = &run.event;
        assert!(e.valid());
        assert_eq!(e.total(), 1280);
        assert_eq!(e.cached_tokens, 900);
        assert_eq!(e.cost_usd, Some(0.0042));
        assert_eq!(e.request_count, 2);
        assert!(e.requests_reported && e.tokens_reported);
        assert_eq!(e.model, "mistral-medium-3.5");
        assert_eq!(run.subagents, 1);
        assert_eq!(run.outcome.as_deref(), Some("finished"));
    }
    #[test]
    fn null_values_stay_unknown_not_zero() {
        let v = json!({"schema_version":1,"outcome":"config_error","session_id":null,
            "usage":null,"cost_usd":null,"steps":null,
            "started_at":"2026-12-08T10:00:00+00:00","ended_at":"2026-12-08T10:00:00+00:00"});
        let e = parse_export(&v, &provider()).unwrap().event;
        assert!(!e.tokens_reported);
        assert!(!e.requests_reported);
        assert!(e.cost_usd.is_none());
        assert!(e.id.starts_with("vibe:sans-session:"));
    }
    #[test]
    fn rejects_unknown_schema_or_missing_dates() {
        for v in [
            json!({"schema_version":2,"started_at":"2026-12-08T10:00:00Z"}),
            json!({"schema_version":1,"usage":null}),
            json!({"schema_version":1,"started_at":"2026-12-08T10:00:00Z","cost_usd":-1}),
            json!([]),
        ] {
            assert!(parse_export(&v, &provider()).is_err());
        }
    }
    #[test]
    fn reads_both_session_formats_from_vibe_counters() {
        let u = unified_totals(&json!({"entry":{"session_id":"a","session":{"id":"a","createdAt":1796724793358_i64,"updatedAt":1796724847018_i64,
            "tokenUsage":{"inputTokens":104726,"outputTokens":2418,"totalTokens":107144,"cachedInputTokens":91072}},
            "metadata":{"active_model":"zai-glm-5-3"}}})).unwrap();
        assert_eq!((u.input, u.output, u.cached), (104726, 2418, 91072));
        assert_eq!(u.model, "zai-glm-5-3");
        assert!(u.cost.is_none() && u.root);
        let l = legacy_totals(&json!({"session_id":"b","start_time":"2026-03-22T13:11:36.100183+00:00","end_time":"2026-03-22T13:11:39.614086+00:00",
            "stats":{"steps":2,"session_prompt_tokens":8187,"session_completion_tokens":40,"session_cost":0.0033,"input_price_per_million":0.4,"output_price_per_million":2.0},
            "config":{"active_model":"devstral"}})).unwrap();
        assert_eq!((l.input, l.output, l.cost), (8187, 40, Some(0.0033)));
        let free = legacy_totals(&json!({"session_id":"c","end_time":"2026-03-22T09:14:10+00:00",
            "stats":{"steps":9,"session_prompt_tokens":10,"session_completion_tokens":1,"session_cost":0.0,"input_price_per_million":0.0,"output_price_per_million":0.0}})).unwrap();
        assert!(free.cost.is_none(), "un coût à 0 sans tarif configuré reste inconnu");
    }
    #[test]
    fn cumulative_session_counter_becomes_daily_deltas() {
        let p = provider();
        let mut events = vec![];
        let mut s = SessionTotals { id: "s".into(), updated: "2026-12-07T20:00:00Z".parse().unwrap(), model: "m".into(),
            input: 1000, output: 100, cached: 600, cost: None, dir: PathBuf::new(), root: true, legacy: false };
        apply_session(&mut events, &s, &p);
        apply_session(&mut events, &s, &p); // Rereading changes nothing.
        assert_eq!(events.len(), 1);
        s.updated = "2026-12-08T09:00:00Z".parse().unwrap();
        s.input = 1500;
        s.output = 130;
        s.cached = 900;
        apply_session(&mut events, &s, &p);
        assert_eq!(events.len(), 2);
        assert_eq!(events.iter().map(UsageEvent::total).sum::<u64>(), 1630);
        let today = events.iter().find(|e| e.id.ends_with("2026-12-08")).unwrap();
        assert_eq!((today.input_tokens, today.output_tokens, today.cached_tokens), (500, 30, 300));
        assert!(!today.requests_reported && today.cost_usd.is_none());
    }
    #[test]
    fn reads_session_folder_without_opening_journals() {
        let root = std::env::temp_dir().join(format!("tokenscope-vibe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("unified/a/journal")).unwrap();
        std::fs::write(root.join("unified/a/listing-summary.json"), r#"{"entry":{"session":{"id":"a","updatedAt":1796724847018,"tokenUsage":{"inputTokens":5,"outputTokens":1}}}}"#).unwrap();
        std::fs::write(root.join("unified/a/journal/1.jsonl"), "not read").unwrap();
        std::fs::create_dir_all(root.join("unified/a/chunks")).unwrap();
        std::fs::write(root.join("unified/a/chunks/c1.json"), r#"[{"id":"m1","type":"message","role":"user","source":"turn_start","createdAt":1796724795209},
            {"id":"m2","type":"message","role":"assistant","source":"harness","createdAt":1796724796000},
            {"id":"m3","type":"message","role":"user","source":"turn_steer","createdAt":1796724799000}]"#).unwrap();
        std::fs::write(root.join("unified/a/chunks/c2.json"), r#"{"entries":[{"id":"m1","type":"message","role":"user","source":"turn_start","createdAt":1796724795209}]}"#).unwrap();
        std::fs::create_dir_all(root.join("session_x")).unwrap();
        std::fs::write(root.join("session_x/meta.json"), r#"{"session_id":"x","end_time":"2026-03-22T09:14:10+00:00","stats":{"session_prompt_tokens":3,"session_completion_tokens":2}}"#).unwrap();
        let sessions = read_sessions(&root);
        let mut ids: Vec<_> = sessions.iter().map(|s| s.id.clone()).collect();
        ids.sort();
        assert_eq!(ids, ["a", "x"]);
        let a = sessions.iter().find(|s| s.id == "a").unwrap();
        let requests = read_requests(a);
        assert_eq!(requests.len(), 2, "messages utilisateur uniques, réponses exclues");
        let p = provider();
        let mut events = vec![];
        apply_requests(&mut events, a, &requests, &p);
        apply_requests(&mut events, a, &requests, &p);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|e| !e.tokens_reported && e.requests_reported));
        assert_eq!(event_session(&events[0]), Some("a"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
