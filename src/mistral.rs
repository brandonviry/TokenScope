//! Mistral: read-only budgets of the organization (`GET /v1/billing/budget`).
//!
//! No model is run. The Vibe budget and the API budget are kept apart and
//! never added up. `usage_percentage` is already on 100. A window without a
//! readable percentage is reported as unavailable, never turned into 0 or 100 %.
//! Prepaid credits are not part of these budgets.
use crate::model::{ProviderSnapshot, Quota};
use chrono::{DateTime, Utc};
use serde_json::Value;

pub const BUDGET_URL: &str = "https://api.mistral.ai/v1/billing/budget";
pub const SOURCE: &str = "Mistral API · budgets · lecture seule";
/// Minimum delay between two reads of one account.
pub const MIN_INTERVAL_SECONDS: u64 = 300;
/// Delay after a 429 when the server gives none.
pub const BACKOFF_SECONDS: u64 = 900;

fn number(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite() && *n >= 0.0)
}
fn time(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// Label, length and display order of a window. Unknown names are kept.
fn period(name: &str) -> (String, Option<i64>, u8) {
    match name {
        "5h" => ("5 h".into(), Some(5 * 3600), 0),
        "week" => ("semaine".into(), Some(7 * 86_400), 1),
        "month" => ("mois".into(), None, 2),
        "seat_month" => ("mois du siège".into(), None, 3),
        other => (other.into(), None, 4),
    }
}
fn scope(counts_for: &str) -> &str {
    match counts_for {
        "customer" => "organisation",
        "seat" => "siège",
        "user" => "utilisateur",
        other => other,
    }
}

/// Bars of one budget: its windows when present, else its monthly figure.
fn bars(detail: &Value, product: &str, quotas: &mut Vec<(u8, Quota)>, unavailable: &mut Vec<String>) {
    let unit = detail["currency"].as_str().unwrap_or_default().to_string();
    let windows: Vec<&Value> = detail["windows"].as_array().into_iter().flatten().collect();
    if windows.is_empty() {
        let name = format!("{product} · mois");
        match number(&detail["usage_percentage"]) {
            Some(used_percent) => quotas.push((
                2,
                Quota {
                    name,
                    used_percent,
                    resets_at: time(&detail["reset_at"]),
                    window_seconds: None,
                    used: None,
                    limit: None,
                    unit,
                },
            )),
            None => unavailable.push(name),
        }
        return;
    }
    for window in windows {
        let raw = window["name"].as_str().filter(|n| !n.trim().is_empty()).unwrap_or("période inconnue");
        let (label, seconds, order) = period(raw);
        let mut name = format!("{product} · {label}");
        if let Some(who) = window["counts_for"].as_str().filter(|c| !c.trim().is_empty()) {
            name = format!("{name} · {}", scope(who));
        }
        let Some(used_percent) = number(&window["usage_percentage"]) else {
            unavailable.push(name);
            continue;
        };
        quotas.push((
            order,
            Quota {
                name,
                used_percent,
                // Null: the window starts with the next request; not exhausted.
                resets_at: time(&window["resets_at"]),
                window_seconds: seconds,
                used: number(&window["used"]),
                limit: number(&window["amount"]),
                unit: unit.clone(),
            },
        ));
    }
}

/// Turns a budget response into gauges: Vibe first, then API, shortest window first.
pub fn budget(value: &Value, id: &str, now: DateTime<Utc>) -> Result<ProviderSnapshot, String> {
    let mut quotas = vec![];
    let mut unavailable = vec![];
    let mut found = false;
    for (key, product) in [("vibe_budget", "Vibe"), ("api_budget", "API")] {
        let detail = &value[key];
        if !detail.is_object() {
            continue;
        }
        found = true;
        let mut own = vec![];
        bars(detail, product, &mut own, &mut unavailable);
        own.sort_by_key(|(order, _)| *order);
        quotas.extend(own.into_iter().map(|(_, q)| q));
    }
    if !found {
        return Err("Réponse de budget Mistral non reconnue.".into());
    }
    if quotas.is_empty() {
        return Err(if unavailable.is_empty() {
            "Mistral n’a communiqué aucun budget.".into()
        } else {
            format!("Budget(s) Mistral indisponible(s) : {}", unavailable.join(", "))
        });
    }
    let payg = value.pointer("/vibe_budget/payg_enabled").and_then(Value::as_bool) == Some(true);
    Ok(ProviderSnapshot {
        id: id.into(),
        quotas,
        observed_at: Some(now),
        source: SOURCE.into(),
        status: if unavailable.is_empty() {
            String::new()
        } else {
            format!("Compteur(s) indisponible(s) : {}", unavailable.join(", "))
        },
        plan: payg.then(|| "Vibe · paiement à l’usage actif".into()),
        live: true,
        ..Default::default()
    })
}

/// Message for a refused read. The key is never part of it.
pub fn http_error(code: u16) -> String {
    match code {
        401 => "Clé Mistral refusée (401). Vérifiez la clé dans Connexions.".into(),
        403 => "Accès refusé (403) : la clé doit appartenir à l’organisation de Vibe avec le droit see_org_inference_usage, ou l’utilisateur doit détenir un siège.".into(),
        429 => "Trop de lectures (429). Nouvelle tentative dans 15 minutes au moins.".into(),
        code => format!("Service Mistral indisponible (HTTP {code}). Dernier relevé conservé."),
    }
}

/// Card of the Vibe account: budgets read online when there are some, sessions
/// read on disk in any case. `budget` is the last online reading, if enabled.
pub fn merge(budget: Option<ProviderSnapshot>, sessions: ProviderSnapshot) -> ProviderSnapshot {
    let note = Some(sessions.status.clone()).filter(|s| !s.is_empty());
    match budget {
        Some(b) if !b.quotas.is_empty() => ProviderSnapshot {
            id: sessions.id,
            usage_note: note,
            ..b
        },
        Some(b) => ProviderSnapshot {
            status: b.status,
            live: false,
            usage_note: note,
            ..sessions
        },
        None => ProviderSnapshot {
            status: String::new(),
            usage_note: note,
            ..sessions
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn now() -> DateTime<Utc> {
        "2026-12-24T10:00:00Z".parse().unwrap()
    }
    #[test]
    fn windows_become_separate_bars_vibe_first_without_rescaling() {
        let v = json!({
            "vibe_budget":{"usage_percentage":40.0,"initial_budget":300.0,"currency":"EUR","reset_at":"2027-01-01T00:00:00Z","payg_enabled":true,
                "windows":[
                    {"name":"month","counts_for":"customer","amount":300.0,"used":120.0,"usage_percentage":40.0,"resets_at":"2027-01-01T00:00:00Z"},
                    {"name":"week","counts_for":"user","amount":75.0,"used":75.0,"usage_percentage":100.0,"resets_at":"2026-12-28T00:00:00Z"},
                    {"name":"5h","counts_for":"user","amount":10.0,"used":null,"usage_percentage":0.5,"resets_at":null}]},
            "api_budget":{"usage_percentage":12.5,"initial_budget":50.0,"currency":"EUR","reset_at":"2027-01-01T00:00:00Z"}});
        let r = budget(&v, "vibe", now()).unwrap();
        let names: Vec<_> = r.quotas.iter().map(|q| q.name.as_str()).collect();
        assert_eq!(names, ["Vibe · 5 h · utilisateur", "Vibe · semaine · utilisateur", "Vibe · mois · organisation", "API · mois"]);
        assert_eq!(r.quotas[0].used_percent, 0.5, "déjà sur 100, jamais multiplié");
        assert!(r.quotas[0].resets_at.is_none(), "date nulle conservée, fenêtre non épuisée");
        assert_eq!(r.quotas[0].used, None);
        assert_eq!(r.quotas[0].window_seconds, Some(18_000));
        assert_eq!((r.quotas[1].used_percent, r.quotas[1].limit), (100.0, Some(75.0)));
        assert_eq!(r.quotas[2].unit, "EUR");
        assert_eq!(r.quotas[3].resets_at.unwrap().to_rfc3339(), "2027-01-01T00:00:00+00:00");
        assert_eq!(r.plan.as_deref(), Some("Vibe · paiement à l’usage actif"));
        assert!(r.live && r.status.is_empty());
    }
    #[test]
    fn unknown_window_names_are_kept_and_missing_percentages_never_zeroed() {
        let v = json!({
            "vibe_budget":{"usage_percentage":10.0,"initial_budget":0.0,"reset_at":"2027-01-01T00:00:00Z",
                "windows":[{"name":"2h","counts_for":"seat","amount":null,"used":null,"usage_percentage":20.0,"resets_at":null},
                           {"name":"week","counts_for":"user","amount":null,"used":null,"usage_percentage":null,"resets_at":null}]},
            "api_budget":{"initial_budget":0.0,"reset_at":"2027-01-01T00:00:00Z"}});
        let r = budget(&v, "vibe", now()).unwrap();
        assert_eq!(r.quotas.len(), 1);
        assert_eq!(r.quotas[0].name, "Vibe · 2h · siège");
        assert!(r.status.contains("Vibe · semaine · utilisateur") && r.status.contains("API · mois"));
        assert!(r.plan.is_none());
    }
    #[test]
    fn nothing_readable_is_an_error_not_a_gauge() {
        assert!(budget(&json!({"detail":"x"}), "vibe", now()).is_err());
        assert!(budget(&json!({"vibe_budget":{"windows":[]},"api_budget":{}}), "vibe", now()).is_err());
        assert!(budget(&json!({"vibe_budget":{"usage_percentage":-3}}), "vibe", now()).is_err());
    }
    #[test]
    fn http_errors_explain_rights_and_never_echo_secrets() {
        assert!(http_error(403).contains("see_org_inference_usage"));
        assert!(http_error(429).contains("15 minutes"));
        assert!(http_error(500).contains("500"));
    }
    #[test]
    fn merge_keeps_online_budgets_and_session_summary() {
        let sessions = ProviderSnapshot {
            id: "vibe".into(),
            status: "2 session(s) lue(s)".into(),
            source: "Sessions Mistral Vibe · lecture seule".into(),
            ..Default::default()
        };
        let online = budget(&json!({"vibe_budget":{"usage_percentage":30.0,"reset_at":"2027-01-01T00:00:00Z"}}), "x", now()).unwrap();
        let m = merge(Some(online.clone()), sessions.clone());
        assert_eq!((m.id.as_str(), m.quotas.len()), ("vibe", 1));
        assert_eq!(m.usage_note.as_deref(), Some("2 session(s) lue(s)"));
        assert!(m.live);
        // A stale reading stays visible, marked by its status.
        let stale = ProviderSnapshot { live: false, status: http_error(429), ..online };
        let m = merge(Some(stale), sessions.clone());
        assert!(!m.live && m.quotas.len() == 1 && m.status.contains("429"));
        // An error without any earlier reading: sessions, plus the reason.
        let failed = ProviderSnapshot { status: http_error(403), ..Default::default() };
        let m = merge(Some(failed), sessions.clone());
        assert!(m.quotas.is_empty() && m.status.contains("403") && !m.live);
        let m = merge(None, sessions);
        assert!(m.status.is_empty() && m.source.starts_with("Sessions"));
    }
}
