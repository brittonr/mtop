//! Organization API usage (not consumer subscription usage) for the local viewer.

use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_PAGES: usize = 8;
const MAX_CURSOR_BYTES: usize = 2048;
const OPENAI_USAGE: &str = "/v1/organization/usage/completions";
const OPENAI_COST: &str = "/v1/organization/costs";
const ANTHROPIC_USAGE: &str = "/v1/organizations/usage_report/messages";
const ANTHROPIC_COST: &str = "/v1/organizations/cost_report";

#[derive(Clone, Debug, serde::Serialize)]
pub struct AccountUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub requests: Option<u64>,
    pub cost_usd: Option<f64>,
    pub cost_error: Option<String>,
}

impl AccountUsage {
    fn empty(requests: Option<u64>) -> Self {
        Self {
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            requests,
            cost_usd: None,
            cost_error: None,
        }
    }

    fn set_cost(&mut self, result: Result<f64>) {
        match result {
            Ok(value) => self.cost_usd = Some(value),
            Err(error) => self.cost_error = Some(error.to_string()),
        }
    }
}

#[derive(Deserialize)]
struct Page<T> {
    data: Vec<Bucket<T>>,
    has_more: bool,
    next_page: Option<String>,
}

#[derive(Deserialize)]
struct Bucket<T> {
    results: Vec<T>,
}

#[derive(Deserialize)]
struct OpenAiTokens {
    input_tokens: u64,
    output_tokens: u64,
    num_model_requests: u64,
    #[serde(default)]
    input_cached_tokens: u64,
}

#[derive(Deserialize)]
struct OpenAiCost {
    amount: OpenAiAmount,
}

#[derive(Deserialize)]
struct OpenAiAmount {
    value: f64,
    currency: String,
}

#[derive(Deserialize)]
struct AnthropicTokens {
    uncached_input_tokens: u64,
    cache_creation: CacheCreation,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

#[derive(Deserialize)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_5m_input_tokens: u64,
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Deserialize)]
struct AnthropicCost {
    amount: String,
    currency: String,
}

fn add(total: &mut u64, value: u64) -> Result<()> {
    *total = total.checked_add(value).context("usage counter overflow")?;
    Ok(())
}

fn add_cost(total: &mut f64, value: f64) -> Result<()> {
    if !value.is_finite() || !(*total + value).is_finite() {
        bail!("invalid cost amount");
    }
    *total += value;
    Ok(())
}

fn utc_day(now: SystemTime) -> DateTime<Utc> {
    DateTime::<Utc>::from(now)
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .expect("midnight is valid")
        .and_utc()
}

// Never use reqwest's error display: it can include the request URL and credentials.
// Never include raw response bodies or cursor values in an error either.
async fn page<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    base: &str,
    endpoint: &'static str,
    key: &str,
    anthropic: bool,
    query: &[(&str, String)],
    cursor: Option<&str>,
) -> Result<Page<T>> {
    let mut url = reqwest::Url::parse(&format!("{}{}", base.trim_end_matches('/'), endpoint))
        .map_err(|_| anyhow::anyhow!("invalid API base for {endpoint}"))?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs.extend_pairs(query.iter().map(|(name, value)| (*name, value.as_str())));
        if let Some(cursor) = cursor {
            pairs.append_pair("page", cursor);
        }
    }
    let request = client.get(url);
    let request = if anthropic {
        request
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
    } else {
        request.bearer_auth(key)
    };
    let mut response = request
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("request failed for {endpoint}"))?;
    let status = response.status();
    if !status.is_success() {
        bail!("{endpoint} returned HTTP {status}");
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
    {
        bail!("{endpoint} response exceeds size limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("reading response failed for {endpoint}"))?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            bail!("{endpoint} response exceeds size limit");
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("invalid response schema from {endpoint}"))
}

async fn for_results<T, F>(
    client: &reqwest::Client,
    base: &str,
    endpoint: &'static str,
    key: &str,
    anthropic: bool,
    query: &[(&str, String)],
    mut process: F,
) -> Result<()>
where
    T: serde::de::DeserializeOwned,
    F: FnMut(T) -> Result<()>,
{
    let mut seen = Vec::new();
    for _ in 0..MAX_PAGES {
        let report: Page<T> = page(
            client,
            base,
            endpoint,
            key,
            anthropic,
            query,
            seen.last().map(String::as_str),
        )
        .await?;
        for bucket in report.data {
            for result in bucket.results {
                process(result)?;
            }
        }
        if !report.has_more {
            return Ok(());
        }
        let next = report
            .next_page
            .filter(|value| !value.is_empty() && value.len() <= MAX_CURSOR_BYTES)
            .context("missing or oversized next-page cursor")?;
        if seen.contains(&next) {
            bail!("repeated next-page cursor for {endpoint}");
        }
        seen.push(next);
    }
    bail!("{endpoint} exceeds page limit")
}

pub async fn fetch_openai(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    now: SystemTime,
) -> Result<AccountUsage> {
    let start = utc_day(now);
    // The upper bound is optional; omitting it avoids querying into tomorrow
    // while limit=1 selects today's UTC bucket.
    let query = [
        ("start_time", start.timestamp().to_string()),
        ("bucket_width", "1d".to_owned()),
        ("limit", "1".to_owned()),
    ];
    let mut usage = AccountUsage::empty(Some(0));
    for_results::<OpenAiTokens, _>(client, base, OPENAI_USAGE, key, false, &query, |item| {
        add(&mut usage.input_tokens, item.input_tokens)?;
        add(&mut usage.output_tokens, item.output_tokens)?;
        add(&mut usage.cached_input_tokens, item.input_cached_tokens)?;
        add(
            usage.requests.as_mut().expect("OpenAI supplies requests"),
            item.num_model_requests,
        )
    })
    .await?;

    let mut cost = 0.0;
    let result =
        for_results::<OpenAiCost, _>(client, base, OPENAI_COST, key, false, &query, |item| {
            if !item.amount.currency.eq_ignore_ascii_case("usd") {
                bail!("non-USD cost in {OPENAI_COST}");
            }
            add_cost(&mut cost, item.amount.value)
        })
        .await
        .map(|()| cost);
    usage.set_cost(result);
    Ok(usage)
}

pub async fn fetch_anthropic(
    client: &reqwest::Client,
    base: &str,
    key: &str,
    now: SystemTime,
) -> Result<AccountUsage> {
    let start = utc_day(now);
    let query = [
        (
            "starting_at",
            start.to_rfc3339_opts(SecondsFormat::Secs, true),
        ),
        ("bucket_width", "1d".to_owned()),
        ("limit", "1".to_owned()),
    ];
    // The usage report does not expose a request count. Cache creation counts as
    // input, but only cache reads are included in cached_input_tokens.
    let mut usage = AccountUsage::empty(None);
    for_results::<AnthropicTokens, _>(client, base, ANTHROPIC_USAGE, key, true, &query, |item| {
        let mut input = item.uncached_input_tokens;
        add(&mut input, item.cache_creation.ephemeral_5m_input_tokens)?;
        add(&mut input, item.cache_creation.ephemeral_1h_input_tokens)?;
        add(&mut input, item.cache_read_input_tokens)?;
        add(&mut usage.input_tokens, input)?;
        add(&mut usage.output_tokens, item.output_tokens)?;
        add(&mut usage.cached_input_tokens, item.cache_read_input_tokens)
    })
    .await?;

    let mut cost = 0.0;
    let result =
        for_results::<AnthropicCost, _>(client, base, ANTHROPIC_COST, key, true, &query, |item| {
            if !item.currency.eq_ignore_ascii_case("usd") {
                bail!("non-USD cost in {ANTHROPIC_COST}");
            }
            let cents: f64 = item
                .amount
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid cost amount"))?;
            add_cost(&mut cost, cents / 100.0)
        })
        .await
        .map(|()| cost);
    usage.set_cost(result);
    Ok(usage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration as StdDuration, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const NOW: u64 = 1_735_819_200; // 2025-01-02 12:00:00 UTC
    type Fixture = (&'static str, u16, &'static str);

    async fn mock(fixtures: Vec<Fixture>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (path, status, body) in fixtures {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0u8; 1024];
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0 && bytes.len() + n <= 16_384);
                    bytes.extend_from_slice(&buffer[..n]);
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8(bytes).unwrap();
                assert!(request.starts_with(&format!("GET {path}?")));
                requests.push(request);
                let reply = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
            requests
        });
        (base, task)
    }

    fn request_url(request: &str) -> reqwest::Url {
        let path = request
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        reqwest::Url::parse(&format!("http://localhost{path}")).unwrap()
    }

    fn timestamp() -> SystemTime {
        UNIX_EPOCH + StdDuration::from_secs(NOW)
    }

    #[tokio::test]
    async fn openai_auth_daily_counts_and_both_paginations() {
        let (base, task) = mock(vec![
            (OPENAI_USAGE, 200, r#"{"data":[{"results":[{"input_tokens":100,"input_cached_tokens":20,"output_tokens":8,"num_model_requests":2}]}],"has_more":true,"next_page":"second-usage"}"#),
            (OPENAI_USAGE, 200, r#"{"data":[{"results":[{"input_tokens":50,"output_tokens":5,"num_model_requests":3}]}],"has_more":false,"next_page":null}"#),
            (OPENAI_COST, 200, r#"{"data":[{"results":[{"amount":{"value":0.11,"currency":"usd"}}]}],"has_more":true,"next_page":"second-cost"}"#),
            (OPENAI_COST, 200, r#"{"data":[{"results":[{"amount":{"value":0.25,"currency":"usd"}}]}],"has_more":false,"next_page":null}"#),
        ]).await;
        let result = fetch_openai(&reqwest::Client::new(), &base, "admin-secret", timestamp())
            .await
            .unwrap();
        assert_eq!(
            (
                result.input_tokens,
                result.output_tokens,
                result.cached_input_tokens,
                result.requests
            ),
            (150, 13, 20, Some(5))
        );
        assert_eq!(result.cost_usd, Some(0.36));
        assert_eq!(result.cost_error, None);
        let requests = task.await.unwrap();
        for request in &requests {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization: bearer admin-secret\r\n")
            );
            let url = request_url(request);
            let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["start_time"], "1735776000");
            assert!(!query.contains_key("end_time"));
            assert_eq!(query["bucket_width"], "1d");
            assert_eq!(query["limit"], "1");
        }
        assert_eq!(
            request_url(&requests[1])
                .query_pairs()
                .find(|(key, _)| key == "page")
                .unwrap()
                .1,
            "second-usage"
        );
        assert_eq!(
            request_url(&requests[3])
                .query_pairs()
                .find(|(key, _)| key == "page")
                .unwrap()
                .1,
            "second-cost"
        );
    }

    #[tokio::test]
    async fn anthropic_auth_cache_cents_and_pagination() {
        let (base, task) = mock(vec![
            (ANTHROPIC_USAGE, 200, r#"{"data":[{"results":[{"uncached_input_tokens":10,"cache_creation":{"ephemeral_5m_input_tokens":2,"ephemeral_1h_input_tokens":3},"cache_read_input_tokens":5,"output_tokens":7}]}],"has_more":true,"next_page":"usage-2"}"#),
            (ANTHROPIC_USAGE, 200, r#"{"data":[{"results":[{"uncached_input_tokens":1,"cache_creation":{},"cache_read_input_tokens":2,"output_tokens":4}]}],"has_more":false,"next_page":null}"#),
            (ANTHROPIC_COST, 200, r#"{"data":[{"results":[{"amount":"123.45","currency":"USD"}]}],"has_more":true,"next_page":"cost-2"}"#),
            (ANTHROPIC_COST, 200, r#"{"data":[{"results":[{"amount":"2.55","currency":"USD"}]}],"has_more":false,"next_page":null}"#),
        ]).await;
        let result = fetch_anthropic(&reqwest::Client::new(), &base, "admin-secret", timestamp())
            .await
            .unwrap();
        assert_eq!(
            (
                result.input_tokens,
                result.output_tokens,
                result.cached_input_tokens,
                result.requests
            ),
            (23, 11, 7, None)
        );
        assert_eq!(result.cost_usd, Some(1.26));
        assert_eq!(result.cost_error, None);
        let requests = task.await.unwrap();
        for request in &requests {
            let headers = request.to_ascii_lowercase();
            assert!(headers.contains("\r\nx-api-key: admin-secret\r\n"));
            assert!(headers.contains("\r\nanthropic-version: 2023-06-01\r\n"));
            let url = request_url(request);
            let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(query["starting_at"], "2025-01-02T00:00:00Z");
            assert!(!query.contains_key("ending_at"));
            assert_eq!(query["bucket_width"], "1d");
        }
        assert_eq!(
            request_url(&requests[1])
                .query_pairs()
                .find(|(key, _)| key == "page")
                .unwrap()
                .1,
            "usage-2"
        );
        assert_eq!(
            request_url(&requests[3])
                .query_pairs()
                .find(|(key, _)| key == "page")
                .unwrap()
                .1,
            "cost-2"
        );
    }

    #[tokio::test]
    async fn cost_failure_preserves_usage_without_leaking_body_or_credentials() {
        let (base, task) = mock(vec![
            (OPENAI_USAGE, 200, r#"{"data":[{"results":[{"input_tokens":4,"output_tokens":1,"num_model_requests":1}]}],"has_more":false}"#),
            (OPENAI_COST, 403, "admin-secret: private billing response"),
        ]).await;
        let result = fetch_openai(&reqwest::Client::new(), &base, "admin-secret", timestamp())
            .await
            .unwrap();
        assert_eq!(
            (result.input_tokens, result.requests, result.cost_usd),
            (4, Some(1), None)
        );
        let error = result.cost_error.unwrap();
        assert!(error.contains("403") && error.contains(OPENAI_COST));
        assert!(!error.contains("admin-secret") && !error.contains("private billing response"));
        assert_eq!(task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn malformed_usage_fails_and_non_usd_or_missing_cost_is_not_zero() {
        let (base, task) = mock(vec![
            (ANTHROPIC_USAGE, 200, r#"{"data":[{"results":[{"uncached_input_tokens":1,"cache_creation":{},"output_tokens":2}]}],"has_more":false}"#),
        ]).await;
        assert!(
            fetch_anthropic(&reqwest::Client::new(), &base, "admin-secret", timestamp())
                .await
                .is_err()
        );
        assert_eq!(task.await.unwrap().len(), 1);

        for cost in [
            r#"{"data":[{"results":[{"amount":"10.5","currency":"EUR"}]}],"has_more":false}"#,
            r#"{"data":[{"results":[{"currency":"USD"}]}],"has_more":false}"#,
        ] {
            let (base, task) = mock(vec![
                (
                    ANTHROPIC_USAGE,
                    200,
                    r#"{"data":[{"results":[]}],"has_more":false}"#,
                ),
                (ANTHROPIC_COST, 200, cost),
            ])
            .await;
            let result =
                fetch_anthropic(&reqwest::Client::new(), &base, "admin-secret", timestamp())
                    .await
                    .unwrap();
            assert_eq!(result.cost_usd, None);
            assert!(result.cost_error.is_some());
            assert_eq!(task.await.unwrap().len(), 2);
        }
    }
}
