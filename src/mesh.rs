use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_MODELS: usize = 16;
const MAX_MODEL_NAME_CHARS: usize = 96;
const MAX_MODEL_STATE_CHARS: usize = 32;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeshStatus {
    pub daemon_state: Option<String>,
    pub inflight: Option<u64>,
    pub models: Vec<MeshModel>,
    pub model_count: usize,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeshModel {
    pub name: String,
    pub state: Option<String>,
    pub active_nodes: Option<u64>,
    pub node_count: Option<u64>,
    pub active_demand: Option<u64>,
    pub request_count: Option<u64>,
    pub last_active_secs_ago: Option<u64>,
    pub local_slots_busy: Option<u64>,
    pub local_slots_total: Option<u64>,
    pub queue_ms: Option<f64>,
    pub tokens_per_second: Option<f64>,
}

#[derive(Deserialize)]
struct StatusResponse {
    runtime: Option<Runtime>,
    node_state: Option<String>,
    inflight_requests: Option<u64>,
    routing_metrics: Option<StatusRoutingMetrics>,
    my_hostname: Option<String>,
}

#[derive(Deserialize)]
struct Runtime {
    daemon_state: Option<String>,
}

#[derive(Deserialize)]
struct StatusRoutingMetrics {
    local_node: Option<LocalNodeMetrics>,
}

#[derive(Deserialize)]
struct LocalNodeMetrics {
    current_inflight_requests: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ModelsEnvelope {
    Array(Vec<ModelResponse>),
    Inventory { mesh_models: Vec<ModelResponse> },
}

#[derive(Deserialize)]
struct ModelResponse {
    model: Option<String>,
    name: Option<String>,
    state: Option<String>,
    status: Option<String>,
    id: Option<String>,
    active_nodes: Option<ActiveNodes>,
    node_count: Option<u64>,
    active_demand: Option<u64>,
    request_count: Option<u64>,
    last_active_secs_ago: Option<u64>,
    routing_metrics: Option<ModelRoutingMetrics>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ActiveNodes {
    Count(u64),
    Nodes(Vec<String>),
}
#[derive(Deserialize)]
struct ModelRoutingMetrics {
    avg_queue_wait_ms: Option<f64>,
    avg_tokens_per_second: Option<f64>,
}
#[derive(Deserialize)]
struct LlamaSlots {
    #[serde(default)]
    instances: Vec<LlamaInstance>,
    slots: Option<SlotOwner>,
    items: Option<SlotCounts>,
}

#[derive(Deserialize)]
struct LlamaInstance {
    model: String,
    items: Option<SlotCounts>,
}

#[derive(Deserialize)]
struct SlotOwner {
    model: Option<String>,
}

#[derive(Deserialize)]
struct SlotCounts {
    slots_busy: Option<u64>,
    slots_total: Option<u64>,
}

fn parse_status(body: &[u8]) -> Result<StatusResponse> {
    let status: StatusResponse = serde_json::from_slice(body)
        .map_err(|_| anyhow!("invalid response schema from /api/status"))?;
    if status.runtime.is_none()
        && status.routing_metrics.is_none()
        && status.my_hostname.is_none()
        && status.node_state.is_none()
        && status.inflight_requests.is_none()
    {
        bail!("invalid response schema from /api/status");
    }
    Ok(status)
}

fn parse_models(body: &[u8]) -> Result<(usize, Vec<MeshModel>)> {
    // Accept the observed management envelope and the bare-array legacy shape.
    let envelope: ModelsEnvelope = serde_json::from_slice(body)
        .map_err(|_| anyhow!("invalid response schema from /api/models"))?;
    let entries = match envelope {
        ModelsEnvelope::Array(entries)
        | ModelsEnvelope::Inventory {
            mesh_models: entries,
        } => entries,
    };
    let count = entries.len();
    let mut models = Vec::with_capacity(count.min(MAX_MODELS));
    for entry in entries {
        let name = entry
            .model
            .or(entry.name)
            .or(entry.id)
            .ok_or_else(|| anyhow!("model name missing from /api/models"))?;
        if models.len() < MAX_MODELS {
            let name: String = name
                .trim()
                .chars()
                .filter(|character| !character.is_control())
                .take(MAX_MODEL_NAME_CHARS)
                .collect();
            if name.trim().is_empty() {
                bail!("model name missing from /api/models");
            }
            models.push(MeshModel {
                state: entry.state.or(entry.status).map(|state| {
                    state
                        .chars()
                        .filter(|character| !character.is_control())
                        .take(MAX_MODEL_STATE_CHARS)
                        .collect()
                }),
                name,
                active_nodes: entry.active_nodes.map(|nodes| match nodes {
                    ActiveNodes::Count(count) => count,
                    ActiveNodes::Nodes(nodes) => nodes.len() as u64,
                }),
                node_count: entry.node_count,
                active_demand: entry.active_demand,
                request_count: entry.request_count,
                last_active_secs_ago: entry.last_active_secs_ago,
                local_slots_busy: None,
                local_slots_total: None,
                queue_ms: entry
                    .routing_metrics
                    .as_ref()
                    .and_then(|m| m.avg_queue_wait_ms),
                tokens_per_second: entry.routing_metrics.and_then(|m| m.avg_tokens_per_second),
            });
        } else if !name
            .trim()
            .chars()
            .filter(|character| !character.is_control())
            .take(MAX_MODEL_NAME_CHARS)
            .any(|character| !character.is_whitespace())
        {
            bail!("model name missing from /api/models");
        }
    }
    Ok((count, models))
}

fn add_local_slots(models: &mut [MeshModel], name: &str, counts: &SlotCounts) {
    let Some((busy, total)) = counts
        .slots_busy
        .zip(counts.slots_total)
        .filter(|(busy, total)| busy <= total)
    else {
        return;
    };
    if let Some(model) = models.iter_mut().find(|model| model.name == name) {
        let next = model
            .local_slots_busy
            .unwrap_or(0)
            .checked_add(busy)
            .zip(model.local_slots_total.unwrap_or(0).checked_add(total));
        if let Some((busy, total)) = next {
            model.local_slots_busy = Some(busy);
            model.local_slots_total = Some(total);
        }
    }
}

fn apply_local_slots(body: &[u8], models: &mut [MeshModel]) {
    let Ok(slots) = serde_json::from_slice::<LlamaSlots>(body) else {
        return;
    };
    if slots.instances.is_empty() {
        if let (Some(owner), Some(counts)) = (slots.slots, slots.items)
            && let Some(model) = owner.model
        {
            add_local_slots(models, &model, &counts);
        }
    } else {
        for instance in slots.instances {
            if let Some(counts) = instance.items {
                add_local_slots(models, &instance.model, &counts);
            }
        }
    }
}

async fn get(client: &reqwest::Client, base: &str, path: &'static str) -> Result<Vec<u8>> {
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow!("request failed for {path}"))?;
    if !response.status().is_success() {
        bail!("{path} returned HTTP {}", response.status());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("reading response failed for {path}"))?
    {
        if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
            bail!("{path} response exceeds size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Read the local management API; routing observations belong to this queried node.
pub async fn fetch(client: &reqwest::Client, base: &str) -> Result<MeshStatus> {
    let status = parse_status(&get(client, base, "/api/status").await?)?;
    let (model_count, mut models) = parse_models(&get(client, base, "/api/models").await?)?;
    // Local llama slot diagnostics are optional and never treated as mesh-wide load.
    if !models.is_empty()
        && let Ok(body) = get(client, base, "/api/runtime/llama").await
    {
        apply_local_slots(&body, &mut models);
    }
    Ok(MeshStatus {
        daemon_state: status
            .runtime
            .and_then(|runtime| runtime.daemon_state)
            .or(status.node_state)
            .map(|state| {
                state
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(MAX_MODEL_STATE_CHARS)
                    .collect::<String>()
            })
            .filter(|state| !state.is_empty()),
        inflight: status
            .routing_metrics
            .and_then(|metrics| metrics.local_node)
            .and_then(|node| node.current_inflight_requests)
            .or(status.inflight_requests),
        models,
        model_count,
        error: None,
    })
}
pub fn unavailable(error: String) -> MeshStatus {
    MeshStatus {
        daemon_state: None,
        inflight: None,
        models: Vec::new(),
        model_count: 0,
        error: Some(error),
    }
}

/// Collect in the background; no local HTTP delay can block host sampling.
pub async fn watch_local(port: u16) -> Result<watch::Receiver<MeshStatus>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    let base = format!("http://127.0.0.1:{port}");
    let initial = fetch(&client, &base)
        .await
        .unwrap_or_else(|error| unavailable(error.to_string()));
    let (tx, rx) = watch::channel(initial);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            interval.tick().await;
            let status = fetch(&client, &base)
                .await
                .unwrap_or_else(|error| unavailable(error.to_string()));
            if tx.send(status).is_err() {
                break;
            }
        }
    });
    Ok(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn fetch_reads_both_management_routes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            for (path, body) in [
                (
                    "/api/status",
                    r#"{"node_state":"ser\u001bving","inflight_requests":0,"runtime":{"models":[]},"routing_metrics":{"local_node":{"current_inflight_requests":5}}}"#,
                ),
                (
                    "/api/models",
                    r#"{"mesh_models":[{"name":"unsloth/qwen","status":"warm","active_nodes":["node-id","This node"],"node_count":3,"active_demand":1,"request_count":7,"routing_metrics":{"avg_queue_wait_ms":4.5,"avg_tokens_per_second":33.0}}]}"#,
                ),
                (
                    "/api/runtime/llama",
                    r#"{"instances":[{"model":"unsloth/qwen","items":{"slots_busy":2,"slots_total":4}}]}"#,
                ),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0u8; 1024];
                    let n = socket.read(&mut buffer).await.unwrap();
                    assert!(n > 0 && request.len() + n < 8192);
                    request.extend_from_slice(&buffer[..n]);
                    if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                        break;
                    }
                }
                assert!(request.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let result = fetch(&reqwest::Client::new(), &base).await.unwrap();
        server.await.unwrap();
        assert_eq!(result.daemon_state.as_deref(), Some("serving"));
        assert_eq!(result.inflight, Some(5));
        assert_eq!(result.model_count, 1);
        assert_eq!(result.models[0].name, "unsloth/qwen");
        assert_eq!(result.models[0].state.as_deref(), Some("warm"));
        assert_eq!(result.models[0].active_nodes, Some(2));
        assert_eq!(result.models[0].active_demand, Some(1));
        assert_eq!(result.models[0].local_slots_busy, Some(2));
        assert_eq!(result.models[0].local_slots_total, Some(4));
        assert_eq!(result.models[0].queue_ms, Some(4.5));
        assert_eq!(result.models[0].tokens_per_second, Some(33.0));
        assert!(result.error.is_none());
    }

    #[test]
    fn management_payload_preserves_optional_observations() {
        let status = parse_status(
            br#"{"runtime":{"daemon_state":"ready_proxying","capabilities":{}},"routing_metrics":{"local_node":{"current_inflight_requests":3,"unrelated":42}}}"#,
        )
        .unwrap();
        assert_eq!(
            status.runtime.unwrap().daemon_state.as_deref(),
            Some("ready_proxying")
        );
        assert_eq!(
            status
                .routing_metrics
                .unwrap()
                .local_node
                .unwrap()
                .current_inflight_requests,
            Some(3)
        );

        let fallback = parse_status(br#"{"node_state":"serving","inflight_requests":0}"#).unwrap();
        assert_eq!(fallback.node_state.as_deref(), Some("serving"));
        assert_eq!(fallback.inflight_requests, Some(0));

        let (count, models) = parse_models(
            br#"[{"model":"qwen","active_nodes":2,"node_count":4,"active_demand":3,"request_count":9,"routing_metrics":{"avg_queue_wait_ms":12.5,"avg_tokens_per_second":42.25,"targets":[]},"other":true},{"id":"fallback-id"}]"#,
        )
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(models[0].name, "qwen");
        assert_eq!(models[0].active_nodes, Some(2));
        assert_eq!(models[0].node_count, Some(4));
        assert_eq!(models[0].active_demand, Some(3));
        assert_eq!(models[0].request_count, Some(9));
        assert_eq!(models[0].queue_ms, Some(12.5));
        assert_eq!(models[0].tokens_per_second, Some(42.25));
        assert_eq!(models[1].name, "fallback-id");
        assert_eq!(models[1].active_nodes, None);
        assert_eq!(models[1].queue_ms, None);
    }

    #[test]
    fn malformed_inventory_is_not_reported_as_empty() {
        for body in [
            br#"{}"#.as_slice(),
            br#"{"data":[]}"#,
            br#"[{"active_nodes":3}]"#,
            br#"[{"model":"\n\t"}]"#,
            br#"[{"model":"qwen","active_nodes":"unknown"}]"#,
            br#"[{"model":"qwen","routing_metrics":[]}]"#,
            br#"{"mesh_models":null}"#,
            br#"{"mesh_models":[{"name":"qwen","active_nodes":{"node":"local"}}]}"#,
            br#"{"mesh_models":[{"name":"qwen","active_nodes":[42]}]}"#,
        ] {
            assert!(parse_models(body).is_err());
        }
        assert!(parse_status(br#"[]"#).is_err());
        assert!(parse_status(br#"{}"#).is_err());
        assert!(parse_status(br#"{"unrelated":true}"#).is_err());
        assert!(parse_status(br#"{"my_hostname":"legacy"}"#).is_ok());
        assert!(
            parse_status(
                br#"{"routing_metrics":{"local_node":{"current_inflight_requests":"unknown"}}}"#
            )
            .is_err()
        );
        assert!(parse_models(b"[]").unwrap().1.is_empty());
        assert!(parse_models(br#"{"mesh_models":[]}"#).unwrap().1.is_empty());
    }

    #[test]
    fn names_and_inventory_are_bounded() {
        let long = "n".repeat(128);
        let entries = (0..20)
            .map(|_| serde_json::json!({ "model": long }))
            .collect::<Vec<_>>();
        let (count, models) = parse_models(&serde_json::to_vec(&entries).unwrap()).unwrap();
        assert_eq!(count, 20);
        assert_eq!(models.len(), MAX_MODELS);
        assert_eq!(models[0].name.chars().count(), MAX_MODEL_NAME_CHARS);
        assert_eq!(
            parse_models(br#"[{"model":"foo\u0000bar"}]"#).unwrap().1[0].name,
            "foobar"
        );
        let mut malformed = entries;
        malformed[16] = serde_json::json!({"node_count": 1});
        assert!(parse_models(&serde_json::to_vec(&malformed).unwrap()).is_err());
    }
    #[test]
    fn local_slot_pressure_is_per_model_and_ignores_invalid_or_missing_counts() {
        let (_, mut models) = parse_models(br#"[{"model":"local"},{"model":"remote"}]"#).unwrap();
        apply_local_slots(
            br#"{"instances":[{"model":"local","items":{"slots_busy":1,"slots_total":2}},{"model":"local","items":{"slots_busy":0,"slots_total":2}},{"model":"remote","items":{"slots_busy":9,"slots_total":2}}]}"#,
            &mut models,
        );
        assert_eq!(
            models[0].local_slots_busy.zip(models[0].local_slots_total),
            Some((1, 4))
        );
        assert_eq!(models[1].local_slots_busy, None);
        apply_local_slots(
            br#"{"slots":{"model":"remote"},"items":{"slots_busy":0,"slots_total":4}}"#,
            &mut models,
        );
        assert_eq!(
            models[1].local_slots_busy.zip(models[1].local_slots_total),
            Some((0, 4))
        );
        apply_local_slots(b"{}", &mut models);
        assert_eq!(models[0].local_slots_total, Some(4));
    }
}
