use std::{
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Deserializer};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

use crate::subscription::{QuotaWindow, SubscriptionUsage, valid_percent};

const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
const USAGE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REPORT_AGE_MS: i64 = 15 * 60 * 1000;
const MAX_CLOCK_SKEW_MS: i64 = 60 * 1000;

pub struct Reports {
    pub chatgpt: Option<SubscriptionUsage>,
    pub claude: Option<SubscriptionUsage>,
}

// Only deserialize quota-bearing fields. In particular, OMP's account, scope and
// metadata fields must never reach the display model (or error messages).
#[derive(Deserialize)]
struct UsageResponse {
    reports: Vec<UsageReport>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageReport {
    provider: String,
    #[serde(default, deserialize_with = "optional_i64")]
    fetched_at: Option<i64>,
    #[serde(default)]
    limits: Vec<UsageLimit>,
    #[serde(default)]
    metadata: Option<UsageMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageMetadata {
    plan_type: Option<String>,
    endpoint: Option<String>,
}

#[derive(Deserialize)]
struct UsageLimit {
    window: Option<UsageWindow>,
    amount: Option<UsageAmount>,
    scope: Option<UsageScope>,
}

#[derive(Deserialize)]
struct UsageScope {
    tier: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageWindow {
    label: Option<String>,
    #[serde(default, deserialize_with = "optional_i64")]
    duration_ms: Option<i64>,
    #[serde(default, deserialize_with = "optional_i64")]
    resets_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageAmount {
    #[serde(default, deserialize_with = "optional_f64")]
    used: Option<f64>,
    #[serde(default, deserialize_with = "optional_f64")]
    used_fraction: Option<f64>,
    unit: Option<String>,
}

fn optional_i64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<i64>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.and_then(|value| value.as_i64()))
}

fn optional_f64<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<f64>, D::Error> {
    Ok(Option::<serde_json::Value>::deserialize(deserializer)?.and_then(|value| value.as_f64()))
}

/// Read the already-authenticated OMP CLI; never inspect its credential files.
pub async fn read() -> Result<Reports> {
    let mut child = Command::new("omp")
        .args(["usage", "--json", "--redact"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting omp usage (is omp installed?)")?;
    let result = timeout(USAGE_TIMEOUT, async {
        let stdout = child
            .stdout
            .take()
            .context("omp usage stdout unavailable")?;
        let mut bytes = Vec::new();
        stdout
            .take(MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            bytes.len() as u64 <= MAX_OUTPUT_BYTES,
            "omp usage output too large"
        );
        let status = child.wait().await?;
        ensure!(status.success(), "omp usage failed");
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
        let now_ms = i64::try_from(now_ms).context("system clock exceeds Unix milliseconds")?;
        parse(&bytes, now_ms)
    })
    .await;
    // A timeout or oversized output can leave the producer blocked on stdout.
    // On every exit path, kill and reap it; kill_on_drop covers cancellation.
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
    match result {
        Ok(result) => result,
        Err(_) => bail!("omp usage did not respond within 15 seconds"),
    }
}

fn safe_label(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || value.contains('@')
        || value.chars().any(|c| {
            !(c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '+' | '/' | '(' | ')'))
        })
        || value
            .split(|c: char| !c.is_ascii_digit())
            .any(|part| part.len() >= 6)
        || [
            "token",
            "secret",
            "bearer",
            "account",
            "password",
            "credential",
        ]
        .iter()
        .any(|word| {
            value
                .as_bytes()
                .windows(word.len())
                .any(|part| part.eq_ignore_ascii_case(word.as_bytes()))
        })
        || (value.len() > 20 && !value.contains(' '))
    {
        return None;
    }
    Some(value.to_owned())
}

fn window(limit: &UsageLimit, now_ms: i64, ordinal: usize) -> Option<QuotaWindow> {
    let info = limit.window.as_ref()?;
    let amount = limit.amount.as_ref()?;
    let used_percent = match amount.used_fraction {
        Some(fraction) if fraction.is_finite() && (0.0..=1.0).contains(&fraction) => {
            fraction * 100.0
        }
        Some(_) => return None,
        None if amount.unit.as_deref() == Some("percent") => amount.used?,
        None => return None,
    };
    if !valid_percent(used_percent) {
        return None;
    }
    // The observed OMP schema uses Unix milliseconds, unlike our display model.
    let resets_at = match info.resets_at {
        Some(reset) if reset <= now_ms || reset < 0 => return None,
        Some(reset) => Some(reset / 1000),
        None => None,
    };
    let window_minutes = info.duration_ms.and_then(|duration| {
        u64::try_from(duration)
            .ok()
            .filter(|ms| *ms > 0)
            .map(|ms| ms / 60_000)
            .filter(|minutes| *minutes > 0)
    });
    let mut name = info
        .label
        .as_deref()
        .and_then(safe_label)
        .unwrap_or_else(|| format!("Window {ordinal}"));
    if let Some(tier) = limit.scope.as_ref().and_then(|scope| scope.tier.as_deref()) {
        let tier = safe_label(tier).unwrap_or_else(|| "tier".to_owned());
        name = format!("{name} ({tier})");
    }
    Some(QuotaWindow {
        name,
        used_percent,
        resets_at,
        window_minutes,
    })
}

fn provider_usage(
    reports: &[UsageReport],
    provider: &str,
    now_ms: i64,
) -> Option<SubscriptionUsage> {
    let accounts: Vec<_> = reports
        .iter()
        .filter(|report| {
            report.provider == provider
                && (provider != "anthropic"
                    || report
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.endpoint.as_deref())
                        .is_some_and(|endpoint| endpoint.contains("/api/oauth/usage")))
        })
        .collect();
    if accounts.is_empty() {
        return None;
    }
    let multiple = accounts.len() > 1;
    let mut windows = Vec::new();
    let mut plans = Vec::new();
    let mut stale = false;
    for (index, report) in accounts.iter().enumerate() {
        let fresh = report.fetched_at.is_some_and(|at| {
            at <= now_ms.saturating_add(MAX_CLOCK_SKEW_MS)
                && now_ms.saturating_sub(at) <= MAX_REPORT_AGE_MS
        });
        if !fresh {
            stale = true;
            continue;
        }
        let plan = report
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.plan_type.as_deref())
            .and_then(safe_label);
        plans.push(plan.clone());
        for (window_index, limit) in report.limits.iter().enumerate() {
            if let Some(mut quota) = window(limit, now_ms, window_index + 1) {
                if multiple {
                    quota.name = match &plan {
                        Some(plan) => format!("Account {} ({plan}): {}", index + 1, quota.name),
                        None => format!("Account {}: {}", index + 1, quota.name),
                    };
                }
                windows.push(quota);
            }
        }
    }
    let plan = plans
        .first()
        .cloned()
        .flatten()
        .filter(|first| plans.iter().all(|plan| plan.as_ref() == Some(first)));
    let note = if windows.is_empty() {
        Some(
            if stale {
                "OMP usage unavailable: report is stale or undated"
            } else {
                "OMP usage unavailable: no valid quota windows reported"
            }
            .to_owned(),
        )
    } else if stale {
        Some("Some OMP usage accounts have stale or undated reports".to_owned())
    } else {
        None
    };
    Some(SubscriptionUsage {
        plan,
        windows,
        source: "omp usage".to_owned(),
        note,
    })
}

fn parse(bytes: &[u8], now_ms: i64) -> Result<Reports> {
    let usage: UsageResponse = serde_json::from_slice(bytes).context("invalid omp usage JSON")?;
    Ok(Reports {
        chatgpt: provider_usage(&usage.reports, "openai-codex", now_ms),
        claude: provider_usage(&usage.reports, "anthropic", now_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_780_000_000_000;

    #[test]
    fn separate_accounts_preserve_all_windows_without_identifiers() {
        let data = serde_json::json!({"reports": [
            {"provider":"openai-codex", "fetchedAt":NOW-1000,
             "email":"alice@example.com", "metadata":{"planType":"Plus", "email":"alice@example.com", "token":"secret"},
             "limits":[
                {"window":{"id":"account-secret", "label":"5h", "durationMs":18000000, "resetsAt":NOW+3600000}, "amount":{"usedFraction":0.25,"unit":"requests"}, "scope":{"accountId":"private"}},
                {"window":{"label":"7d", "durationMs":604800000}, "amount":{"usedFraction":0.5}}]},
            {"provider":"anthropic", "fetchedAt":NOW-1000, "metadata":{"email":"bob@example.com","endpoint":"https://api.anthropic.com/api/oauth/usage"},
             "limits":[
                {"window":{"label":"5 Hour", "resetsAt":NOW+60000}, "amount":{"used":75,"unit":"percent"}},
                {"window":{"label":"7 Day"}, "amount":{"usedFraction":0.2}},
                {"window":{"label":"7 Day"}, "amount":{"usedFraction":0.3}, "scope":{"tier":"Sonnet", "accountId":"private"}}]},
            {"provider":"openai-codex", "fetchedAt":NOW-1000, "metadata":{"planType":"Pro","accountId":"private"},
             "limits":[{"window":{"label":"5h", "resetsAt":NOW+1800000}, "amount":{"usedFraction":0.4,"unit":"tokens"}}]}
        ]});
        let reports = parse(data.to_string().as_bytes(), NOW).unwrap();
        let codex = reports.chatgpt.unwrap();
        assert_eq!(codex.plan, None); // Plans differ; each is attached to its own window.
        assert_eq!(
            codex
                .windows
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            [
                "Account 1 (Plus): 5h",
                "Account 1 (Plus): 7d",
                "Account 2 (Pro): 5h"
            ]
        );
        assert_eq!(
            codex
                .windows
                .iter()
                .map(|w| w.used_percent)
                .collect::<Vec<_>>(),
            [25.0, 50.0, 40.0]
        );
        assert_eq!(codex.windows[0].resets_at, Some((NOW + 3600000) / 1000));
        assert_eq!(codex.windows[0].window_minutes, Some(300));
        assert_eq!(codex.windows[1].window_minutes, Some(10080));
        let claude = reports.claude.unwrap();
        assert_eq!(claude.plan, None);
        assert_eq!(
            claude
                .windows
                .iter()
                .map(|w| w.name.as_str())
                .collect::<Vec<_>>(),
            ["5 Hour", "7 Day", "7 Day (Sonnet)"]
        );
        assert_eq!(
            claude
                .windows
                .iter()
                .map(|w| w.used_percent)
                .collect::<Vec<_>>(),
            [75.0, 20.0, 30.0]
        );
        assert_eq!(claude.windows[0].resets_at, Some((NOW + 60000) / 1000));
        let rendered = format!("{codex:?}{claude:?}");
        assert!(
            !rendered.contains("alice")
                && !rendered.contains("bob")
                && !rendered.contains("private")
                && !rendered.contains("secret")
        );
    }

    #[test]
    fn missing_expired_or_invalid_values_do_not_become_zero_percent() {
        let data = serde_json::json!({"reports":[{"provider":"openai-codex","fetchedAt":NOW,
        "limits":[
            {"window":{"label":"expired","resetsAt":NOW},"amount":{"usedFraction":0.1}},
            {"window":{"label":"bad_fraction"},"amount":{"usedFraction":1.1,"used":55,"unit":"percent"}},
            {"window":{"label":"wrong_unit"},"amount":{"used":30,"unit":"tokens"}},
            {"window":{"label":"missing"},"amount":{"unit":"percent"}},
            {"window":{"label":"bad_percent"},"amount":{"used":-1,"unit":"percent"}},
            {"window":{"label":"alice@example.com"},"amount":{"usedFraction":0.2},"scope":{"tier":"secret@example.com"}},
            {"window":{"label":"valid","durationMs":-1,"resetsAt":"bad"},"amount":{"used":"42","unit":"percent","usedFraction":0.125}}
        ]}]});
        let reports = parse(data.to_string().as_bytes(), NOW).unwrap();
        let codex = reports.chatgpt.unwrap();
        assert_eq!(codex.windows.len(), 2);
        assert_eq!(codex.windows[0].name, "Window 6 (tier)");
        assert_eq!(codex.windows[0].used_percent, 20.0);
        assert_eq!(codex.windows[1].name, "valid");
        assert_eq!(codex.windows[1].used_percent, 12.5);
        assert_eq!(codex.windows[1].resets_at, None);
        assert_eq!(codex.windows[1].window_minutes, None);
        assert!(reports.claude.is_none());
    }

    #[test]
    fn stale_and_missing_quotas_are_explicitly_unavailable() {
        let data = serde_json::json!({"reports":[
            {"provider":"openai-codex","fetchedAt":NOW-MAX_REPORT_AGE_MS-1,"metadata":{"planType":"Plus"},
             "limits":[{"window":{"label":"5h"},"amount":{"usedFraction":0.7}}]},
            {"provider":"anthropic","fetchedAt":NOW,"metadata":{"endpoint":"https://api.anthropic.com/api/oauth/usage"},"limits":[]}
        ]});
        let reports = parse(data.to_string().as_bytes(), NOW).unwrap();
        let codex = reports.chatgpt.unwrap();
        assert!(codex.windows.is_empty());
        assert_eq!(codex.plan, None);
        assert!(codex.note.unwrap().contains("stale"));
        let claude = reports.claude.unwrap();
        assert!(claude.windows.is_empty());
        assert!(claude.note.unwrap().contains("no valid quota"));
    }

    #[test]
    fn anthropic_admin_api_usage_is_not_a_subscription() {
        let data = serde_json::json!({"reports":[{
            "provider":"anthropic","fetchedAt":NOW,
            "metadata":{"endpoint":"https://api.anthropic.com/v1/organizations/usage_report/messages"},
            "limits":[{"window":{"label":"7 Day"},"amount":{"usedFraction":0.5}}]
        }]});
        assert!(
            parse(data.to_string().as_bytes(), NOW)
                .unwrap()
                .claude
                .is_none()
        );
    }
}
