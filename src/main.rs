mod accounts;
mod claude_subscription;
mod codex_subscription;
mod collector;
mod gpu_backends;
mod identity;
mod mesh;
mod model;
mod omp_subscription;
mod process_action;
mod subscription;
mod transport;
mod ui;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::future::Future;
use std::io::{self, Read};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, endpoint::presets};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

const DIAL_TIMEOUT: Duration = Duration::from_secs(8);
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(4);
const RETRY_DELAY: Duration = Duration::from_secs(2);
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const SUBSCRIPTION_PROVIDERS: [ui::Provider; 2] = [ui::Provider::ChatGpt, ui::Provider::Claude];

#[derive(Parser)]
#[command(
    version,
    about = "Monitor this machine, local mesh-llm, and signed-in subscriptions; use `watch` for remote hosts"
)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create or display the stable viewer identity to authorize on agents.
    Id {
        #[arg(long)]
        key: Option<PathBuf>,
    },
    /// Serve snapshots to exactly one pinned viewer identity.
    Agent {
        #[arg(long, help = "Endpoint ID printed by `meshtop id` on the viewer")]
        viewer: EndpointId,
        #[arg(long)]
        key: Option<PathBuf>,
        #[arg(long)]
        name: Option<String>,
        #[arg(
            long,
            help = "Only use direct IP routes; no DNS discovery or public relays"
        )]
        direct_only: bool,
        #[arg(long, help = "Optional local IP:port, e.g. 127.0.0.1:0")]
        bind: Option<SocketAddr>,
        #[arg(long, value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..), conflicts_with = "no_mesh_llm", help = "Local mesh-llm management port (default: 3131)")]
        mesh_llm_port: Option<u16>,
        #[arg(long, help = "Do not collect local mesh-llm on this agent")]
        no_mesh_llm: bool,
    },
    /// Watch local and/or pinned remote hosts (or print JSON with --once).
    Watch {
        #[arg(long = "host", value_name = "NAME=ENDPOINT_ID[@IP:PORT]")]
        hosts: Vec<String>,
        #[arg(
            long,
            value_name = "FILE",
            help = "TOML file with [[hosts]] name, id, optional address"
        )]
        hosts_file: Option<PathBuf>,
        #[arg(long)]
        key: Option<PathBuf>,
        #[arg(
            long,
            help = "Only use direct IP routes; requires explicit host addresses"
        )]
        direct_only: bool,
        #[arg(
            long,
            help = "Exclude this machine and its loopback mesh-llm daemon (included by default)"
        )]
        no_local: bool,
        #[arg(long, default_value_t = 3131, value_name = "PORT", value_parser = clap::value_parser!(u16).range(1..), help = "Local mesh-llm management port")]
        mesh_llm_port: u16,
        #[arg(
            long,
            help = "Exclude signed-in ChatGPT and Claude subscription quota (included by default)"
        )]
        no_subscriptions: bool,
        #[arg(
            long,
            help = "Fetch hosts and configured accounts once as JSON; do not enter the TUI"
        )]
        once: bool,
    },
    /// Receive Claude Code's documented status-line JSON and record subscription quotas.
    ClaudeStatusline,
}

#[derive(Clone)]
struct Host {
    name: String,
    id: EndpointId,
    address: EndpointAddr,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostFile {
    hosts: Vec<HostEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostEntry {
    name: String,
    id: String,
    address: Option<SocketAddr>,
}

#[derive(Clone)]
struct AccountSpec {
    provider: ui::Provider,
    key: String,
}

#[derive(Serialize)]
struct OnceResult {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    snapshot: Option<model::Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct OnceAccount {
    provider: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    period_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<accounts::AccountUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subscription: Option<subscription::SubscriptionUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct OnceReport {
    hosts: Vec<OnceResult>,
    accounts: Vec<OnceAccount>,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    match Args::parse().command.unwrap_or(Command::Watch {
        hosts: Vec::new(),
        hosts_file: None,
        key: None,
        direct_only: false,
        no_local: false,
        mesh_llm_port: 3131,
        no_subscriptions: false,
        once: false,
    }) {
        Command::Id { key } => {
            let key = key
                .map(Ok)
                .unwrap_or_else(|| identity::default_path(false))?;
            println!("{}", identity::load_or_create(&key)?.public());
        }
        Command::Agent {
            viewer,
            key,
            name,
            direct_only,
            bind,
            mesh_llm_port,
            no_mesh_llm,
        } => {
            let mesh_llm_port = (!no_mesh_llm).then_some(mesh_llm_port.unwrap_or(3131));
            let key = key
                .map(Ok)
                .unwrap_or_else(|| identity::default_path(true))?;
            let secret = identity::load_or_create(&key)?;
            let endpoint = bind_endpoint(secret, direct_only, true, bind).await?;
            println!("agent id: {}", endpoint.id());
            println!("authorized viewer: {viewer}");
            for addr in endpoint.addr().ip_addrs() {
                println!("direct address: {addr}");
            }
            println!("Ctrl-C to stop");
            let result = tokio::select! {
                result = transport::serve(endpoint.clone(), viewer, name, mesh_llm_port) => result,
                signal = tokio::signal::ctrl_c() => signal.context("waiting for Ctrl-C"),
            };
            endpoint.close().await;
            result?;
        }
        Command::ClaudeStatusline => {
            let mut input = Vec::new();
            io::stdin().take(64 * 1024 + 1).read_to_end(&mut input)?;
            let path = claude_subscription::default_path()?;
            println!("{}", claude_subscription::capture(&input, &path)?);
        }
        Command::Watch {
            hosts,
            hosts_file,
            key,
            direct_only,
            no_local,
            mesh_llm_port,
            no_subscriptions,
            once,
        } => {
            let peers = load_hosts(hosts_file.as_deref(), &hosts)?;
            let accounts = configured_accounts()?;
            let local = !no_local;
            if local && peers.iter().any(|peer| peer.name == "local") {
                bail!(
                    "remote host name 'local' conflicts with the default local panel; rename it or pass --no-local"
                );
            }
            let subscriptions = !no_subscriptions;
            let endpoint = if peers.is_empty() {
                None
            } else {
                let key = key
                    .map(Ok)
                    .unwrap_or_else(|| identity::default_path(false))?;
                let secret = identity::load_or_create(&key)?;
                Some(bind_endpoint(secret, direct_only, false, None).await?)
            };
            let client = if accounts.is_empty() {
                None
            } else {
                Some(
                    reqwest::Client::builder()
                        .timeout(Duration::from_secs(8))
                        .build()?,
                )
            };
            let result = if once {
                show_once(
                    endpoint.as_ref(),
                    peers,
                    local,
                    mesh_llm_port,
                    subscriptions,
                    &accounts,
                    client.as_ref(),
                )
                .await
            } else {
                let (updates, rx) = mpsc::channel(64);
                let (account_updates, account_rx) = mpsc::channel(8);
                let (rate, interval) = watch::channel(SAMPLE_INTERVAL);
                let mut labels = Vec::with_capacity(peers.len() + usize::from(local));
                if local {
                    labels.push("local".into());
                    tokio::spawn(watch_local(
                        mesh_llm_port,
                        updates.clone(),
                        interval.clone(),
                    ));
                }
                let offset = usize::from(local);
                for (index, peer) in peers.into_iter().enumerate() {
                    labels.push(peer.name.clone());
                    tokio::spawn(watch_host(
                        endpoint.as_ref().expect("peers require endpoint").clone(),
                        peer,
                        index + offset,
                        updates.clone(),
                        interval.clone(),
                    ));
                }
                let mut providers =
                    Vec::with_capacity(accounts.len() + if subscriptions { 2 } else { 0 });
                if subscriptions {
                    providers.extend(SUBSCRIPTION_PROVIDERS);
                    tokio::spawn(watch_subscriptions(account_updates.clone()));
                }
                for spec in &accounts {
                    providers.push(spec.provider);
                    tokio::spawn(watch_account(
                        client
                            .as_ref()
                            .expect("accounts require HTTP client")
                            .clone(),
                        spec.clone(),
                        account_updates.clone(),
                    ));
                }
                drop(updates);
                drop(account_updates);
                ui::run(labels, rx, providers, account_rx, local, rate)
            };
            if let Some(endpoint) = endpoint {
                endpoint.close().await;
            }
            result?;
        }
    }
    Ok(())
}

async fn bind_endpoint(
    key: SecretKey,
    direct_only: bool,
    server: bool,
    bind: Option<SocketAddr>,
) -> Result<Endpoint> {
    let mut builder = if direct_only {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else {
        Endpoint::builder(presets::N0)
    }
    .secret_key(key);
    if server {
        builder = builder.alpns(vec![transport::ALPN.to_vec()]);
    }
    if let Some(addr) = bind {
        // Specifying an interface must not leave the builder's default wildcard sockets open.
        builder = builder
            .clear_ip_transports()
            .bind_addr(addr)
            .context("invalid bind address")?;
    }
    builder.bind().await.context("binding Iroh endpoint")
}

async fn fetch(endpoint: &Endpoint, peer: &Host) -> Result<model::Snapshot> {
    let connection = timeout(
        DIAL_TIMEOUT,
        endpoint.connect(peer.address.clone(), transport::ALPN),
    )
    .await
    .context("dial timed out")?
    .context("dial failed")?;
    timeout(SAMPLE_TIMEOUT, transport::poll(&connection))
        .await
        .context("sample timed out")?
}

async fn watch_host(
    endpoint: Endpoint,
    peer: Host,
    index: usize,
    updates: mpsc::Sender<ui::Update>,
    interval: watch::Receiver<Duration>,
) {
    loop {
        let connection = timeout(
            DIAL_TIMEOUT,
            endpoint.connect(peer.address.clone(), transport::ALPN),
        )
        .await;
        match connection {
            Ok(Ok(connection)) => loop {
                let result = timeout(SAMPLE_TIMEOUT, transport::poll(&connection))
                    .await
                    .map_err(|_| anyhow::anyhow!("sample timed out"))
                    .and_then(std::convert::identity)
                    .map_err(|error| error.to_string());
                let disconnected = result.is_err();
                if updates
                    .send(ui::Update {
                        host_index: index,
                        result,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                if disconnected {
                    break;
                }
                let delay = *interval.borrow();
                sleep(delay).await;
            },
            Ok(Err(error)) => {
                if updates
                    .send(ui::Update {
                        host_index: index,
                        result: Err(format!("dial failed: {error}")),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Err(_) => {
                if updates
                    .send(ui::Update {
                        host_index: index,
                        result: Err("dial timed out".into()),
                    })
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        sleep(RETRY_DELAY).await;
    }
}
/// The local host is sampled directly: no viewer key, Iroh socket, or agent is needed.
async fn local_snapshot(mesh_port: u16) -> Result<model::Snapshot> {
    let mut collector = collector::Collector::new(None, true)?;
    let mesh = mesh::watch_local(mesh_port).await?;
    sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;
    let mut snapshot = collector.sample();
    snapshot.mesh = Some(mesh.borrow().clone());
    Ok(snapshot)
}

async fn watch_local(
    mesh_port: u16,
    updates: mpsc::Sender<ui::Update>,
    interval: watch::Receiver<Duration>,
) {
    let mut collector = match collector::Collector::new(None, true) {
        Ok(collector) => collector,
        Err(error) => {
            let _ = updates
                .send(ui::Update {
                    host_index: 0,
                    result: Err(error.to_string()),
                })
                .await;
            return;
        }
    };
    let mesh = match mesh::watch_local(mesh_port).await {
        Ok(mesh) => mesh,
        Err(error) => {
            let _ = updates
                .send(ui::Update {
                    host_index: 0,
                    result: Err(error.to_string()),
                })
                .await;
            return;
        }
    };
    sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL).await;
    loop {
        let mut snapshot = collector.sample();
        snapshot.mesh = Some(mesh.borrow().clone());
        if updates
            .send(ui::Update {
                host_index: 0,
                result: Ok(snapshot),
            })
            .await
            .is_err()
        {
            break;
        }
        let delay = *interval.borrow();
        sleep(delay).await;
    }
}

async fn fetch_subscriptions() -> [Result<subscription::SubscriptionUsage, String>; 2] {
    let (chatgpt, claude, omp_error) = match omp_subscription::read().await {
        Ok(reports) => (reports.chatgpt, reports.claude, None),
        Err(error) => (None, None, Some(error.to_string())),
    };
    let (chatgpt, claude) = tokio::join!(
        prefer_omp(chatgpt, codex_subscription::read(), omp_error.as_deref()),
        prefer_omp(claude, claude_subscription::read(), omp_error.as_deref()),
    );
    [chatgpt, claude]
}

async fn prefer_omp<F>(
    report: Option<subscription::SubscriptionUsage>,
    fallback: F,
    omp_error: Option<&str>,
) -> Result<subscription::SubscriptionUsage, String>
where
    F: Future<Output = Result<subscription::SubscriptionUsage>>,
{
    match report {
        Some(report) if !report.windows.is_empty() => Ok(report),
        Some(report) => match fallback.await {
            Ok(fresh) if !fresh.windows.is_empty() => Ok(fresh),
            _ => Ok(report),
        },
        None => fallback
            .await
            .map_err(|error| subscription_error(error, omp_error)),
    }
}

fn subscription_error(error: anyhow::Error, omp_error: Option<&str>) -> String {
    match omp_error {
        Some(omp_error) => format!("{error}; omp usage unavailable: {omp_error}"),
        None => error.to_string(),
    }
}

async fn watch_subscriptions(updates: mpsc::Sender<ui::AccountUpdate>) {
    loop {
        for (provider, result) in SUBSCRIPTION_PROVIDERS
            .into_iter()
            .zip(fetch_subscriptions().await)
        {
            if updates
                .send(ui::AccountUpdate {
                    provider,
                    day: None,
                    result: result.map(ui::AccountReport::Subscription),
                })
                .await
                .is_err()
            {
                return;
            }
        }
        sleep(Duration::from_secs(60)).await;
    }
}

fn configured_accounts() -> Result<Vec<AccountSpec>> {
    let mut accounts = Vec::new();
    for (provider, name) in [
        (ui::Provider::OpenAi, "OPENAI_ADMIN_KEY"),
        (ui::Provider::Anthropic, "ANTHROPIC_ADMIN_KEY"),
    ] {
        match env::var(name) {
            Ok(key) if !key.is_empty() => accounts.push(AccountSpec { provider, key }),
            Ok(_) => bail!("{name} is empty"),
            Err(env::VarError::NotUnicode(_)) => bail!("{name} is not UTF-8"),
            Err(env::VarError::NotPresent) => {}
        }
    }
    Ok(accounts)
}

async fn fetch_account(
    client: &reqwest::Client,
    spec: &AccountSpec,
    now: SystemTime,
) -> Result<accounts::AccountUsage> {
    match spec.provider {
        ui::Provider::OpenAi => {
            accounts::fetch_openai(client, "https://api.openai.com", &spec.key, now).await
        }
        ui::Provider::Anthropic => {
            accounts::fetch_anthropic(client, "https://api.anthropic.com", &spec.key, now).await
        }
        _ => bail!("not an API account provider"),
    }
}

async fn watch_account(
    client: reqwest::Client,
    spec: AccountSpec,
    updates: mpsc::Sender<ui::AccountUpdate>,
) {
    loop {
        let now = SystemTime::now();
        let result = fetch_account(&client, &spec, now)
            .await
            .map(ui::AccountReport::Api)
            .map_err(|error| error.to_string());
        if updates
            .send(ui::AccountUpdate {
                provider: spec.provider,
                day: Some(chrono::DateTime::<chrono::Utc>::from(now).date_naive()),
                result,
            })
            .await
            .is_err()
        {
            break;
        }
        sleep(Duration::from_secs(60)).await;
    }
}

async fn show_once(
    endpoint: Option<&Endpoint>,
    peers: Vec<Host>,
    local: bool,
    mesh_port: u16,
    subscriptions: bool,
    accounts: &[AccountSpec],
    client: Option<&reqwest::Client>,
) -> Result<()> {
    let mut jobs = JoinSet::new();
    if local {
        jobs.spawn(async move {
            let (snapshot, error) = match local_snapshot(mesh_port).await {
                Ok(snapshot) => (Some(snapshot), None),
                Err(error) => (None, Some(error.to_string())),
            };
            (
                0,
                OnceResult {
                    name: "local".into(),
                    id: None,
                    snapshot,
                    error,
                },
            )
        });
    }
    for (index, peer) in peers.into_iter().enumerate() {
        let endpoint = endpoint.expect("peers require endpoint").clone();
        let index = index + usize::from(local);
        jobs.spawn(async move {
            let (snapshot, error) = match fetch(&endpoint, &peer).await {
                Ok(snapshot) => (Some(snapshot), None),
                Err(error) => (None, Some(error.to_string())),
            };
            (
                index,
                OnceResult {
                    name: peer.name,
                    id: Some(peer.id.to_string()),
                    snapshot,
                    error,
                },
            )
        });
    }
    let subscription_count = if subscriptions {
        SUBSCRIPTION_PROVIDERS.len()
    } else {
        0
    };
    let subscription_job = subscriptions.then(|| tokio::spawn(fetch_subscriptions()));
    let mut account_jobs = JoinSet::new();
    for (index, spec) in accounts.iter().cloned().enumerate() {
        let client = client.expect("accounts require HTTP client").clone();
        account_jobs.spawn(async move {
            let now = SystemTime::now();
            let (usage, error) = match fetch_account(&client, &spec, now).await {
                Ok(usage) => (Some(usage), None),
                Err(error) => (None, Some(error.to_string())),
            };
            (
                index + subscription_count,
                OnceAccount {
                    provider: spec.provider.label(),
                    period_utc: Some(
                        chrono::DateTime::<chrono::Utc>::from(now)
                            .date_naive()
                            .to_string(),
                    ),
                    usage,
                    subscription: None,
                    error,
                },
            )
        });
    }
    let mut rows: Vec<Option<OnceResult>> = (0..jobs.len()).map(|_| None).collect();
    while let Some(result) = jobs.join_next().await {
        let (index, row) = result.context("host fetch task failed")?;
        rows[index] = Some(row);
    }
    let mut account_rows: Vec<Option<OnceAccount>> = (0..accounts.len() + subscription_count)
        .map(|_| None)
        .collect();
    while let Some(result) = account_jobs.join_next().await {
        let (index, row) = result.context("account fetch task failed")?;
        account_rows[index] = Some(row);
    }
    if let Some(job) = subscription_job {
        for (index, (provider, result)) in SUBSCRIPTION_PROVIDERS
            .into_iter()
            .zip(job.await.context("subscription fetch task failed")?)
            .enumerate()
        {
            let (subscription, error) = match result {
                Ok(report) => (Some(report), None),
                Err(error) => (None, Some(error)),
            };
            account_rows[index] = Some(OnceAccount {
                provider: provider.label(),
                period_utc: None,
                usage: None,
                subscription,
                error,
            });
        }
    }
    let report = OnceReport {
        hosts: rows
            .into_iter()
            .map(|row| row.expect("host job returned"))
            .collect(),
        accounts: account_rows
            .into_iter()
            .map(|row| row.expect("account job returned"))
            .collect(),
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    if report.hosts.iter().any(|row| row.error.is_some())
        || report.accounts.iter().any(|row| {
            row.error.is_some()
                || row
                    .usage
                    .as_ref()
                    .is_some_and(|usage| usage.cost_error.is_some())
        })
    {
        bail!("one or more telemetry sources could not be sampled");
    }
    Ok(())
}

fn load_hosts(path: Option<&Path>, entries: &[String]) -> Result<Vec<Host>> {
    let mut hosts = Vec::new();
    if let Some(path) = path {
        let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
        if metadata.len() > 32 * 1024 {
            bail!("hosts file exceeds 32 KiB");
        }
        let file: HostFile = toml::from_str(&fs::read_to_string(path)?)
            .with_context(|| format!("parsing hosts file {}", path.display()))?;
        for host in file.hosts {
            hosts.push(parse_host(&host.name, &host.id, host.address)?);
        }
    }
    for entry in entries {
        let (name, target) = entry
            .split_once('=')
            .context("--host must be NAME=ENDPOINT_ID[@IP:PORT]")?;
        let (id, address) = match target.rsplit_once('@') {
            Some((id, addr)) => (id, Some(addr.parse().context("invalid host IP:port")?)),
            None => (target, None),
        };
        hosts.push(parse_host(name, id, address)?);
    }
    if hosts.len() > 64 {
        bail!("provide at most 64 hosts with --host or --hosts-file");
    }
    let mut names = HashSet::new();
    let mut ids = HashSet::new();
    for host in &hosts {
        if !names.insert(&host.name) || !ids.insert(host.id) {
            bail!("host names and endpoint IDs must be unique");
        }
    }
    Ok(hosts)
}

fn parse_host(name: &str, id: &str, addr: Option<SocketAddr>) -> Result<Host> {
    if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
        bail!("host name must be 1..64 bytes without control characters");
    }
    let id: EndpointId = id.parse().context("invalid Iroh endpoint ID")?;
    let mut address = EndpointAddr::new(id);
    if let Some(addr) = addr {
        address = address.with_ip_addr(addr);
    }
    Ok(Host {
        name: name.to_owned(),
        id,
        address,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_duplicate_and_malformed_hosts() {
        let id = SecretKey::generate().public();
        let good = format!("home={id}@127.0.0.1:1234");
        assert_eq!(
            load_hosts(None, std::slice::from_ref(&good)).unwrap()[0]
                .address
                .ip_addrs()
                .count(),
            1
        );
        assert!(load_hosts(None, &[good.clone(), good]).is_err());
        assert!(load_hosts(None, &[format!("bad\nname={id}")]).is_err());
        assert!(load_hosts(None, &[format!("host={id}@not-an-ip")]).is_err());
    }

    #[tokio::test]
    async fn stale_omp_quota_yields_to_current_local_subscription() {
        let stale = subscription::SubscriptionUsage {
            plan: None,
            windows: vec![],
            source: "omp usage".into(),
            note: Some("cached report is stale".into()),
        };
        let current = subscription::SubscriptionUsage {
            plan: Some("Pro".into()),
            windows: vec![subscription::QuotaWindow {
                name: "5h".into(),
                used_percent: 31.0,
                resets_at: None,
                window_minutes: Some(300),
            }],
            source: "Codex app-server".into(),
            note: None,
        };
        let selected = prefer_omp(Some(stale.clone()), async { Ok(current) }, None)
            .await
            .unwrap();
        assert_eq!(selected.windows[0].used_percent, 31.0);
        assert_eq!(selected.source, "Codex app-server");
        let unavailable = prefer_omp(
            Some(stale),
            async { Err(anyhow::anyhow!("not signed in")) },
            None,
        )
        .await
        .unwrap();
        assert!(unavailable.windows.is_empty());
        assert!(unavailable.note.unwrap().contains("stale"));
    }

    #[tokio::test]
    async fn explicit_ipv4_bind_does_not_expose_an_ipv6_wildcard() {
        let endpoint = bind_endpoint(
            SecretKey::generate(),
            true,
            true,
            Some("127.0.0.1:0".parse().unwrap()),
        )
        .await
        .unwrap();
        let addr = endpoint.addr();
        let direct: Vec<_> = addr.ip_addrs().collect();
        assert!(!direct.is_empty());
        assert!(
            direct
                .iter()
                .all(|addr| addr.ip().is_ipv4() && addr.ip().is_loopback())
        );
        endpoint.close().await;
    }
}
