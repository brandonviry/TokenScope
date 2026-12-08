//! NanoGPT: read-only usage of one API key and subscription quotas.
//!
//! Only the two documented usage endpoints are called; no model is run.
//! Key spending (`/api/v1/usage`) and subscription quotas
//! (`/api/subscription/v1/usage`) are kept apart: the first becomes history,
//! the second becomes quota gauges.
use crate::model::{ProviderConfig, ProviderSnapshot, Quota, UsageEvent};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

pub const USAGE_URL: &str = "https://api.nano-gpt.com/api/v1/usage";
pub const SUBSCRIPTION_URL: &str = "https://api.nano-gpt.com/api/subscription/v1/usage";

fn number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}
fn day(v: &Value) -> Option<DateTime<Utc>> {
    NaiveDate::parse_from_str(v.as_str()?, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|t| t.and_utc())
}

/// Start of the period covered by a usage response (UTC day).
pub fn usage_from(value: &Value) -> Option<DateTime<Utc>> {
    day(&value["from"])
}

/// Daily, per-model spending of the key. Values are those of NanoGPT: tokens
/// stay unknown when absent and requests are never turned into tokens.
pub fn usage_events(value: &Value, p: &ProviderConfig) -> Vec<UsageEvent> {
    let mut events = vec![];
    for bucket in value["byDayModel"].as_array().into_iter().flatten() {
        let Some(timestamp) = day(&bucket["date"]) else {
            continue;
        };
        let model = bucket["model"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or("modèle non précisé");
        let input = bucket["inputTokens"].as_u64();
        let output = bucket["outputTokens"].as_u64();
        let requests = bucket["requests"].as_u64();
        // Refunds are subtracted when NanoGPT reports them.
        let cost = number(&bucket["netCostUsd"]).or_else(|| number(&bucket["costUsd"]));
        if requests.unwrap_or(0) == 0
            && input.unwrap_or(0) == 0
            && output.unwrap_or(0) == 0
            && cost.unwrap_or(0.0) == 0.0
        {
            continue;
        }
        events.push(UsageEvent {
            id: format!("nanogpt:{}:{}:{model}", p.id, timestamp.date_naive()),
            provider: p.id.clone(),
            timestamp,
            model: model.into(),
            input_tokens: input.unwrap_or(0),
            output_tokens: output.unwrap_or(0),
            cached_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: cost,
            credits: None,
            source: "NanoGPT API · clé · agrégat journalier UTC".into(),
            tokens_reported: input.is_some() && output.is_some(),
            request_count: requests.unwrap_or(0),
            requests_reported: requests.is_some(),
        });
    }
    events
}

/// Short summary of the key's consumption over the returned period.
pub fn usage_note(value: &Value) -> Option<String> {
    let totals = &value["totals"];
    let requests = totals["requests"].as_u64()?;
    let cost = number(&totals["netCostUsd"]).or_else(|| number(&totals["costUsd"]));
    let days = match (day(&value["from"]), day(&value["to"])) {
        (Some(a), Some(b)) if b >= a => (b - a).num_days() + 1,
        _ => 30,
    };
    Some(match cost {
        Some(cost) => format!("Clé API · {requests} requêtes · {cost:.2} $ / {days} j"),
        None => format!("Clé API · {requests} requêtes / {days} j"),
    })
}

/// Subscription quotas. Unavailable counters are reported, never zeroed.
pub fn subscription(value: &Value, p: &ProviderConfig, time: DateTime<Utc>) -> ProviderSnapshot {
    let mut report = ProviderSnapshot {
        id: p.id.clone(),
        observed_at: Some(time),
        source: "NanoGPT API · lecture seule".into(),
        live: true,
        plan: match value["state"].as_str() {
            Some("active") => Some("Abonnement actif".into()),
            Some("grace") => Some("Abonnement · période de grâce".into()),
            Some("inactive") => Some("Sans abonnement actif · paiement à l’usage".into()),
            _ => None,
        },
        ..Default::default()
    };
    let mut unavailable = vec![];
    for (key, name, unit, seconds) in [
        ("dailyInputTokens", "Abonnement · tokens d’entrée · jour", "tokens", Some(86_400)),
        ("weeklyInputTokens", "Abonnement · tokens d’entrée · semaine", "tokens", Some(604_800)),
        ("dailyImages", "Abonnement · images · jour", "images", Some(86_400)),
        ("tokens", "Tokens d’essai", "tokens", None),
    ] {
        let quota = &value[key];
        if !quota.is_object() {
            continue; // Not configured for this account.
        }
        let used = number(&quota["used"]);
        let limit = if key == "tokens" {
            number(&value["tokenLimits"]["total"])
        } else {
            number(&value["limits"][key])
        }
        .or_else(|| used.zip(number(&quota["remaining"])).map(|(u, r)| u + r));
        // percentUsed is a fraction and may exceed 1.
        let percent = number(&quota["percentUsed"])
            .map(|f| f * 100.0)
            .or_else(|| used.zip(limit.filter(|l| *l > 0.0)).map(|(u, l)| u / l * 100.0));
        let Some(percent) = percent.filter(|_| quota["degraded"].as_bool() != Some(true)) else {
            unavailable.push(name.trim_start_matches("Abonnement · "));
            continue;
        };
        report.quotas.push(Quota {
            name: name.into(),
            used_percent: percent,
            resets_at: quota["resetAt"]
                .as_i64()
                .and_then(DateTime::from_timestamp_millis),
            window_seconds: seconds,
            used,
            limit,
            unit: unit.into(),
        });
    }
    if !unavailable.is_empty() {
        report.status = format!(
            "Compteur(s) momentanément indisponible(s) : {}",
            unavailable.join(", ")
        );
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn usage_is_split_by_day_and_model_with_net_cost() {
        let p = ProviderConfig {
            id: "n".into(),
            ..Default::default()
        };
        let v = json!({"object":"usage","from":"2026-11-08","to":"2026-12-07","timezone":"UTC",
            "totals":{"requests":7,"costUsd":0.5,"refundedUsd":0.1,"netCostUsd":0.4,"inputTokens":1200,"outputTokens":300,"reasoningTokens":40,"totalTokens":1500},
            "byDayModel":[
                {"date":"2026-12-06","model":"gpt-x","requests":5,"costUsd":0.3,"refundedUsd":0.1,"netCostUsd":0.2,"inputTokens":1000,"outputTokens":200,"reasoningTokens":40,"totalTokens":1200},
                {"date":"2026-12-07","model":"glm","requests":2,"costUsd":0.2,"netCostUsd":0.2,"inputTokens":200,"outputTokens":100,"totalTokens":300},
                {"date":"2026-12-05","model":"idle","requests":0,"costUsd":0,"inputTokens":0,"outputTokens":0}
            ]});
        let events = usage_events(&v, &p);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].total(), 1200);
        assert_eq!(events[0].cost_usd, Some(0.2));
        assert_eq!(events[0].request_count, 5);
        assert_eq!(events[0].timestamp.to_rfc3339(), "2026-12-06T00:00:00+00:00");
        assert_ne!(events[0].id, events[1].id);
        assert!(events.iter().all(UsageEvent::valid));
        assert_eq!(usage_from(&v).unwrap().to_rfc3339(), "2026-11-08T00:00:00+00:00");
        assert_eq!(
            usage_note(&v).unwrap(),
            "Clé API · 7 requêtes · 0.40 $ / 30 j"
        );
    }
    #[test]
    fn missing_token_counts_stay_unknown() {
        let v = json!({"byDayModel":[{"date":"2026-12-06","model":"m","requests":3}]});
        let e = &usage_events(&v, &ProviderConfig::default())[0];
        assert!(!e.tokens_reported);
        assert_eq!(e.request_count, 3);
        assert!(e.cost_usd.is_none());
    }
    #[test]
    fn subscription_quotas_use_fraction_and_millisecond_resets() {
        let v = json!({"active":true,"state":"active",
            "limits":{"dailyInputTokens":1000000,"weeklyInputTokens":6000000,"dailyImages":10},
            "dailyInputTokens":{"used":250000,"remaining":750000,"percentUsed":0.25,"resetAt":1788652800000_i64},
            "weeklyInputTokens":{"used":7000000,"remaining":0,"percentUsed":1.1666,"resetAt":1789000000000_i64},
            "dailyImages":{"used":3,"remaining":7,"percentUsed":0.3,"resetAt":1788652800000_i64},
            "period":{"currentPeriodEnd":"2026-10-05T00:00:00.000Z"}});
        let r = subscription(&v, &ProviderConfig::default(), Utc::now());
        assert_eq!(r.quotas.len(), 3);
        assert_eq!(r.quotas[0].used_percent, 25.0);
        assert_eq!(r.quotas[0].limit, Some(1_000_000.0));
        assert_eq!(
            r.quotas[0].resets_at.unwrap().to_rfc3339(),
            "2026-09-06T00:00:00+00:00"
        );
        assert!(r.quotas[1].used_percent > 100.0);
        assert_eq!(r.quotas[2].unit, "images");
        assert_eq!(r.plan.as_deref(), Some("Abonnement actif"));
    }
    #[test]
    fn degraded_or_absent_counters_are_not_zeroed() {
        let v = json!({"state":"active","limits":{"dailyInputTokens":1000,"weeklyInputTokens":null,"dailyImages":null},
            "dailyInputTokens":{"used":null,"remaining":null,"percentUsed":null,"resetAt":null,"degraded":true},
            "weeklyInputTokens":null,"dailyImages":null});
        let r = subscription(&v, &ProviderConfig::default(), Utc::now());
        assert!(r.quotas.is_empty());
        assert!(r.status.contains("indisponible"));
    }
}
