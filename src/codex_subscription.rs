use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::time::{Duration, timeout};

use crate::subscription::{QuotaWindow, SubscriptionUsage, valid_percent};

const MAX_LINE_BYTES: usize = 256 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Read the consumer subscription through Codex's documented local app-server RPC.
/// This does not access credential files or start a login or inference session.
pub async fn read() -> Result<SubscriptionUsage> {
    let mut child = Command::new("codex")
        .args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("starting Codex app-server (is codex installed?)")?;
    let stdin = child
        .stdin
        .take()
        .context("Codex app-server stdin unavailable")?;
    let stdout = child
        .stdout
        .take()
        .context("Codex app-server stdout unavailable")?;
    let result = timeout(RPC_TIMEOUT, query(stdin, stdout)).await;
    // Always reap the server, including on invalid replies, unauthenticated accounts and timeout.
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
    match result {
        Ok(result) => result,
        Err(_) => bail!("Codex app-server did not respond within 10 seconds"),
    }
}

async fn query(mut stdin: ChildStdin, stdout: ChildStdout) -> Result<SubscriptionUsage> {
    let mut stdout = BufReader::new(stdout);
    request(
        &mut stdin,
        json!({"method":"initialize", "id":0, "params":{"clientInfo":{
            "name":"meshtop", "title":"meshtop", "version":env!("CARGO_PKG_VERSION")
        }}}),
    )
    .await?;
    response(&mut stdout, 0, "initialize").await?;
    request(&mut stdin, json!({"method":"initialized", "params":{}})).await?;
    request(
        &mut stdin,
        json!({"method":"account/read", "id":1, "params":{"refreshToken":false}}),
    )
    .await?;
    let account = response(&mut stdout, 1, "account/read").await?;
    let plan = account_plan(&account)?;
    request(
        &mut stdin,
        json!({"method":"account/rateLimits/read", "id":2}),
    )
    .await?;
    let limits = response(&mut stdout, 2, "account/rateLimits/read").await?;
    Ok(parse_limits(&limits, plan))
}

fn account_plan(account_result: &Value) -> Result<Option<String>> {
    let account = account_result
        .get("account")
        .filter(|v| !v.is_null())
        .ok_or_else(|| anyhow!("Codex is not signed in; sign in to ChatGPT with the Codex CLI"))?;
    match account.get("type").and_then(Value::as_str) {
        Some("chatgpt") => Ok(account
            .get("planType")
            .and_then(Value::as_str)
            .map(str::to_owned)),
        Some("apiKey") => {
            bail!("Codex uses an API key, not a ChatGPT subscription; sign in with ChatGPT")
        }
        _ => bail!("Codex account is not a supported ChatGPT subscription"),
    }
}

async fn request(stdin: &mut ChildStdin, value: Value) -> Result<()> {
    let mut message = serde_json::to_vec(&value)?;
    message.push(b'\n');
    stdin
        .write_all(&message)
        .await
        .context("sending Codex app-server request")?;
    Ok(())
}

async fn response(stdout: &mut BufReader<ChildStdout>, id: u64, method: &str) -> Result<Value> {
    loop {
        let mut line = Vec::new();
        loop {
            let available = stdout
                .fill_buf()
                .await
                .context("reading Codex app-server response")?;
            if available.is_empty() {
                bail!("Codex app-server closed before responding to {method}");
            }
            let segment_len = available.iter().position(|&b| b == b'\n').map(|n| n + 1);
            let count = segment_len.unwrap_or(available.len());
            let payload_len = count - usize::from(segment_len.is_some());
            if line.len() + payload_len > MAX_LINE_BYTES {
                bail!("Codex app-server response exceeds 256 KiB");
            }
            line.extend_from_slice(&available[..count]);
            stdout.consume(count);
            if segment_len.is_some() {
                break;
            }
        }
        let msg: Value =
            serde_json::from_slice(&line).context("invalid Codex app-server JSON response")?;
        // Notifications have no id and can interleave with responses.
        if msg.get("id").is_none() {
            continue;
        }
        if msg.get("id").and_then(Value::as_u64) != Some(id) {
            bail!("unexpected Codex app-server response id");
        }
        if msg.get("error").filter(|e| !e.is_null()).is_some() {
            bail!("Codex app-server {method} failed; check that Codex is signed in to ChatGPT");
        }
        return msg
            .get("result")
            .cloned()
            .ok_or_else(|| anyhow!("Codex app-server {method} returned no result"));
    }
}

fn parse_limits(result: &Value, mut plan: Option<String>) -> SubscriptionUsage {
    let multi = result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .filter(|by_id| !by_id.is_empty());
    let buckets = multi
        .into_iter()
        .flat_map(|by_id| by_id.iter().map(|(id, bucket)| (id.as_str(), bucket)))
        .chain(
            result
                .get("rateLimits")
                .filter(|v| multi.is_none() && v.is_object())
                .map(|v| ("", v)),
        );
    let mut windows = Vec::new();
    for (key, bucket) in buckets {
        if plan.is_none() {
            plan = bucket
                .get("planType")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        let id = bucket
            .get("limitId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(key);
        let label = bucket
            .get("limitName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let name = match label {
            Some(label) if !id.is_empty() && label != id => format!("{label} ({id})"),
            Some(label) => label.to_owned(),
            None if !id.is_empty() => id.to_owned(),
            None => "Codex".to_owned(),
        };
        for kind in ["primary", "secondary"] {
            let Some(window) = bucket.get(kind) else {
                continue;
            };
            let Some(percent) = window
                .get("usedPercent")
                .and_then(Value::as_f64)
                .filter(|n| valid_percent(*n))
            else {
                continue;
            };
            windows.push(QuotaWindow {
                name: format!("{name} {kind}"),
                used_percent: percent,
                resets_at: window.get("resetsAt").and_then(Value::as_i64),
                window_minutes: window.get("windowDurationMins").and_then(Value::as_u64),
            });
        }
    }
    let note = windows
        .is_empty()
        .then(|| "Codex did not report a subscription quota percentage".to_owned());
    SubscriptionUsage {
        plan,
        windows,
        source: "Codex app-server".to_owned(),
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_chatgpt_account_without_exposing_identity() {
        assert!(
            account_plan(&json!({"account":null}))
                .unwrap_err()
                .to_string()
                .contains("not signed in")
        );
        assert!(
            account_plan(&json!({"account":{"type":"apiKey"}}))
                .unwrap_err()
                .to_string()
                .contains("API key")
        );
        let account =
            json!({"account":{"type":"chatgpt","email":"private@example.com","planType":"plus"}});
        assert_eq!(account_plan(&account).unwrap().as_deref(), Some("plus"));
        assert!(!format!("{:?}", account_plan(&account).unwrap()).contains("private@example.com"));
    }

    #[test]
    fn parses_multi_bucket_windows_and_plan() {
        let result = json!({
            "rateLimits":{"limitId":"codex", "primary":{"usedPercent":99}},
            "rateLimitsByLimitId":{
                "codex":{"limitId":"codex", "planType":"pro", "primary":{"usedPercent":25.5,"windowDurationMins":300,"resetsAt":1730947200},
                    "secondary":{"usedPercent":55,"windowDurationMins":10080,"resetsAt":1731552000}},
                "codex_other":{"limitName":"Other models","limitId":"codex_other", "primary":{"usedPercent":42,"windowDurationMins":60}}
            }
        });
        let usage = parse_limits(&result, None);
        assert_eq!(usage.plan.as_deref(), Some("pro"));
        assert_eq!(usage.windows.len(), 3);
        assert_eq!(usage.windows[0].name, "codex primary");
        assert_eq!(usage.windows[0].used_percent, 25.5);
        assert_eq!(usage.windows[0].resets_at, Some(1730947200));
        assert_eq!(usage.windows[0].window_minutes, Some(300));
        assert_eq!(usage.windows[1].name, "codex secondary");
        assert_eq!(usage.windows[1].resets_at, Some(1731552000));
        assert_eq!(usage.windows[2].name, "Other models (codex_other) primary");
        assert_eq!(usage.windows[2].resets_at, None);
    }

    #[test]
    fn missing_and_invalid_percentages_are_not_zeroes() {
        let result = json!({"rateLimits":{"limitId":"codex","primary":{"resetsAt":1730947200},
            "secondary":{"usedPercent":101,"resetsAt":1730950800}}});
        let usage = parse_limits(&result, Some("plus".to_owned()));
        assert!(usage.windows.is_empty());
        assert!(usage.note.is_some());
        assert_eq!(usage.plan.as_deref(), Some("plus"));
        let fallback =
            json!({"rateLimits":{"limitId":"codex","primary":{"usedPercent":0,"resetsAt":null}}});
        let usage = parse_limits(&fallback, None);
        assert_eq!(usage.windows[0].used_percent, 0.0);
        assert_eq!(usage.windows[0].resets_at, None);
    }
}
