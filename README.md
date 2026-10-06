# meshtop

A btop-inspired multi-host terminal dashboard. Run `meshtop` to see this machine and its local mesh-llm models without pairing an agent; signed-in Codex and Claude Code can also supply consumer subscription information. For additional systems, explicitly pair read-only agents over authenticated Iroh/QUIC. Each visible host has a panel for CPU model, history and per-core utilization, load, memory, swap, network rates, disks, uptime, processes, reachability, and sample age. Supported GPUs report utilization, VRAM, temperature, and clocks when the driver exposes them. Optional organization API billing usage remains separate from consumer subscriptions.

## Install

Build on each machine with a Rust toolchain (verified with Rust 1.97.1):

```sh
cargo install --path . --locked
```

From this workspace without an installed Rust toolchain, `nix shell nixpkgs#rustc nixpkgs#cargo --command cargo build --locked` builds the binary. Run commands from this repository (`meshtop/`), not the parent sibling workspace.
If `meshtop` on `PATH` comes from an independently pinned Nix profile, this checkout's Cargo build does not replace that binary; update the Nix package's source pin and reinstall it before expecting the installed command to use these defaults.

## Run locally

```sh
meshtop
```

`meshtop` starts one local dashboard without a viewer key or agent. It polls this machine's mesh-llm loopback management API (port 3131) and shows **MESH unavailable** without dropping host metrics when the daemon is down. It also shows ChatGPT / Codex and Claude subscription quotas from authenticated `omp usage` when OMP is installed; no second sign-in or Claude status-line setup is needed in that case. Press `q` to exit. `meshtop watch --once` prints the same default sources as JSON; `meshtop watch --mesh-llm-port PORT` changes the local management port.

Remote hosts and organization API usage are optional. `meshtop watch --host ...` keeps the local mesh and subscriptions alongside paired agents by default; `--no-local` and `--no-subscriptions` exclude those panels when wanted.

## Pair additional systems

1. On the **viewer** machine, run `meshtop id`. Save the printed endpoint ID. This creates `~/.local/state/meshtop/viewer.key` if missing.
2. On **each monitored** machine, run `meshtop agent --viewer <VIEWER-ID>`. Save the `agent id` printed at startup; repeat this command under a service manager for persistent monitoring. Each agent uses its own `~/.local/state/meshtop/agent.key`.
3. On the viewer, start the dashboard with one entry per agent:

   ```sh
   meshtop watch --host desktop=<DESKTOP-AGENT-ID> --host server=<SERVER-AGENT-ID>
   ```

   Or store the roster in `hosts.toml`:

   ```toml
   [[hosts]]
   name = "desktop"
   id = "<DESKTOP-AGENT-ID>"

   [[hosts]]
   name = "server"
   id = "<SERVER-AGENT-ID>"
   ```

   Then run `meshtop watch --hosts-file hosts.toml`. `--host` entries may be combined with the file. The host label in the dashboard comes from this pinned roster, not from the agent's hostname; the name `local` is reserved for the default local panel.

The viewer identity and each agent identity are persistent 32-byte secrets, stored in separate owner-only 0600 files on Unix. Protect and back up these keys; do not copy one agent's key onto another machine. Changing the viewer key requires updating `--viewer` on every agent; changing an agent key requires updating its roster ID. The protocol does not automatically discover or enroll systems: only the configured roster is shown.

On a systemd user host, persist an agent with a unit at `~/.config/systemd/user/meshtop-agent.service` (replace the viewer ID and executable path):

```ini
[Unit]
Description=Read-only meshtop agent

[Service]
ExecStart=%h/.cargo/bin/meshtop agent --viewer <VIEWER-ID>
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
```

Run `systemctl --user daemon-reload && systemctl --user enable --now meshtop-agent.service`. Keeping user services running after logout requires the host's user-lingering policy; the unit does not change that policy. For private routing, add `--direct-only --bind <LOCAL-IP:PORT>` to `ExecStart` and configure the corresponding pinned address in the roster.

### Local and remote mesh telemetry

Both bare `meshtop` and `meshtop watch` query local mesh-llm on port 3131 by default. Each **remote** `meshtop agent --viewer <VIEWER-ID>` also queries its own loopback mesh-llm daemon on port 3131 without an extra flag; use `--mesh-llm-port PORT` to customize or `--no-mesh-llm` to omit those remote model details. The local sampler and agents poll `http://127.0.0.1:PORT/api/status` and `/api/models` every three seconds; they optionally read `/api/runtime/llama` for **local** busy/total slots per model. Use the management port, not the inference port (9337). The mesh panel reports daemon state, local inflight requests, reported model status, active/total node counts, local slot load, demand and observed request count or throughput when available. These observations belong to the **queried node**, not mesh-wide load. Missing metrics are omitted; a failed mesh query is marked unavailable without making the host snapshot fail. Models are capped at 16 per host snapshot, with the full reported model count and a truncation indicator; check mesh-llm's local management API directly for larger inventories. `mesh: null` means collection was disabled on that agent or it predates mesh telemetry.

### Consumer subscriptions

The viewer runs `omp usage --json --redact` once per minute when OMP is installed. Its authenticated `openai-codex` and Anthropic OAuth usage reports supply provider-reported quota percentages and reset times, without meshtop reading OMP's auth files or copying tokens. Multiple accounts keep separate, numbered quota windows; emails and account IDs are neither displayed nor included in `--once` output. A report with no current quota shows **NO QUOTA**, not 0%. OMP may not report a Claude plan, even when it reports Claude quota.

When OMP has no current ChatGPT / Codex quota, meshtop can fall back to a signed-in Codex CLI through the [documented app-server `account/read` and `account/rateLimits/read` RPCs](https://learn.chatgpt.com/docs/app-server#auth-endpoints). Sign in to Codex with ChatGPT, not an API key. These are **Codex subscription** windows, not overall ChatGPT chat usage or OpenAI API billing.

When OMP has no current Claude quota, the fallback reads `claude auth status --json` for the plan and a local cache of Claude Code's [documented `statusLine` quota fields](https://code.claude.com/docs/en/statusline#rate-limit-usage). For this fallback only, configure the following once in `~/.claude/settings.json` **if you do not already use a custom status line**; merge it with your other settings rather than replacing them:

```json
{
  "statusLine": {
    "type": "command",
    "command": "meshtop claude-statusline",
    "refreshInterval": 60
  }
}
```

Open Claude Code and make a first request to populate the fallback cache. Claude runs the status-line command with its own JSON on stdin, displays the short result, and stores **only derived quota windows** in `~/.local/state/meshtop/claude-subscription.json` (owner-only 0600). Do not replace an existing custom status line without intentionally integrating this command. Expired windows are hidden; if no current quota remains or the cache is older than two minutes, the fallback shows **NO QUOTA**. Subscription sources run only on the viewer, never on paired agents; meshtop does not extract tokens or call provider subscription endpoints itself.

### Optional organization API usage

For **organization API usage** on the viewer, inject `OPENAI_ADMIN_KEY` and/or `ANTHROPIC_ADMIN_KEY` into the viewer process environment via your secret manager, then run `meshtop watch` as usual. Add `--no-local --no-subscriptions` for an API-only view. Credentials stay on the viewer and are never transmitted to an agent or stored in the roster. The viewer polls each configured API account once a minute, reporting today's UTC input, output, cached-input tokens, OpenAI completion requests, and reported USD costs. Anthropic's organization messages report has no request count; that field is omitted. Anthropic cached input counts cache reads; its total input also includes cache creation. Provider reports generally lag real-time use (Anthropic says usually within five minutes). Cost-report errors are shown separately, never as $0. Anthropic Priority Tier costs are not included in its cost report.

These are [OpenAI organization usage/cost APIs](https://developers.openai.com/api/reference/resources/admin/subresources/organization/subresources/usage/methods/completions) and [Anthropic organization Usage & Cost Admin APIs](https://platform.claude.com/docs/en/manage-claude/usage-cost-api), **not** consumer ChatGPT/Claude subscription usage. OpenAI needs an organization admin API key; Anthropic needs a suitable organization Admin API credential. Anthropic's Admin API does not support individual accounts or Claude Enterprise analytics keys. Standard project/workspace API keys cannot substitute for these permissions. Mesh management and [model listing](https://meshllm.cloud/docs/pages/api-reference/) are loopback-only; there is no remote HTTP control surface.

### Direct-only / private network

Default Iroh configuration uses Number 0's DNS address lookup and relays when needed. For a private network, both sides can disable discovery and public relays. Give the agent a UDP listening address and provide its reachable address to the viewer:

```sh
# Monitored machine (open the chosen UDP port in its firewall):
meshtop agent --viewer <VIEWER-ID> --direct-only --bind 0.0.0.0:4242
# Viewer machine (use the agent ID and its real reachable IP):
meshtop watch --direct-only --host 'server=<SERVER-AGENT-ID>@192.0.2.10:4242'
```

For a roster file, add `address = "192.0.2.10:4242"` to every `[[hosts]]` entry. `--direct-only` rejects hosts without explicit addresses. For a same-machine test, use agent `--bind 127.0.0.1:0` and copy its printed `direct address:` into the `@IP:PORT` suffix. Direct-only requires IP reachability; it does not traverse NAT or establish VPN connectivity on its own.

### Controls and scripted sample

Hosts appear together in a responsive grid, with colored CPU, memory, VRAM, and disk meters plus textual status and sample age. Green `ON` is a recent snapshot, yellow `STALE` means no successful update in 10 seconds, and red `OFF` means the last request failed. The last successful sample stays visible with its error and age; it is never presented as current. Subscription cards show reported plans and quota windows or yellow `NO QUOTA` when no current percentage exists; API account cards show their UTC report day and age. Accounts go stale after two minutes; API reports also go stale on UTC day rollover.

In the overview, `j`/`k` or arrows scroll rows, Tab/PageDown and Shift-Tab/PageUp page, and Enter or `1`–`9` opens a host's diagnostic view. In that view, Tab/Shift-Tab changes host; `j`/`k`, arrows, and PageUp/PageDown scroll processes; `c`/`m`/`i`/`n` sort by CPU/RAM/PID/name; `/` filters names and PIDs (Enter/Esc finishes, Backspace edits, `x` clears); `T` toggles the process tree, `d`/Enter shows full selected-process details, and Space pauses/resumes the process list without pausing other telemetry. `N`, `D`, and `G` select network interface, disk mount, and GPU, each with its own bounded history. Memory, traffic, disk I/O, CPU, and GPU histories are maintained per host. `?` opens keyboard help; Esc returns to the overview; `q` quits.

`o` opens options: keys `1`–`6` toggle resource panels, `p` cycles layout presets, `t` changes theme, `g` changes graph symbols, and `+`/`-` adjust sampling between 500 ms and 10 s. Settings persist in `$XDG_CONFIG_HOME/meshtop/ui.conf` or `~/.config/meshtop/ui.conf`. Mouse clicks select hosts, processes, and options; wheel scrolling moves through the grid or process list. On the local host only, `s` requests SIGTERM, `K` requests SIGKILL, and `S` accepts a signal number from 1 to 64 for the selected process. All require explicit `y` confirmation; the target's PID and start time are rechecked immediately before delivery via Linux pidfds. Agents never accept process commands, and remote detail views cannot signal processes.

CPU and GPU model labels stay visible in compact cards. A short CPU card keeps
the reported model and utilization on the same line, truncating the name before
the percentage and meter; long GPU labels also truncate before their busy
percentage and meter. Taller cards show separate model rows.

`meshtop watch --once` fetches this machine, its mesh-llm daemon, and both consumer subscription sources as `{"hosts":[...],"accounts":[...]}` JSON. Use `--host`/`--hosts-file` to include agents; organization API rows are included when their admin keys are configured. The command exits nonzero if a requested host, subscription source, API usage report, or cost report fails; JSON still contains successful rows and per-source errors. An unavailable local mesh daemon is recorded under the local host's `snapshot.mesh.error` without failing system sampling. Use `--once` for scripts and non-interactive terminals. CPU and process percentages need a sampling interval; the sampler warms up before its first report. Network and disk I/O rates require two successful polls, so they are zero in a one-shot sample. Local JSON includes bounded process command lines and usernames; keep it private. Paired remote agents omit both fields.

## Scope and security

- The agent admits only its configured viewer's authenticated Iroh endpoint ID. The viewer pins every agent ID. An ID is not a hostname, and a reachable relay does not grant telemetry access. One viewer connection is served at a time.
- The wire protocol has a versioned ALPN, one-byte read-only request, a 512 KiB bounded JSON response, and deadlines. No remote command, process arguments, environment variables, usernames, input injection, or host-control endpoint exists. Local-only process signals and local command lines/usernames never cross Iroh. Process **names**, mount paths, network interfaces, and CPU/GPU model names are visible to the paired viewer; treat the viewer key and dashboard as sensitive.
- Mesh model IDs, route counts and demand can contain sensitive operational information. Local mode only queries the loopback management API; remote mesh collection is **enabled by default** on each agent and can be disabled with `--no-mesh-llm` before pairing. Agents send bounded summaries (16 models, capped names and numeric counters) over authenticated snapshots, never mesh management tokens or controls. Organization API credentials and OMP subscription usage stay on the viewer; neither credentials nor account usage are forwarded through Iroh.
- Collection is capped at 256 CPU cores, 32 nonzero disks, 128 network interfaces, 1024 processes, 8 combined GPUs, and 16 mesh models per sample; up to 64 configured hosts. GPU discovery inspects at most 128 DRM entries at agent startup. AMD counters use read-only sysfs; NVIDIA telemetry requires the installed `nvidia-smi` driver utility; Intel uses read-only i915/xe sysfs counters and, for engine utilization, `intel_gpu_top` with access to performance counters. Vendor commands are run with bounded output and deadlines; missing or inaccessible counters are unavailable, never interpreted as zero. Unsupported accelerators (including Tenstorrent) are not GPU telemetry sources. Each viewer reconnects after failures. A connection failure can still mean local routing, DNS, relay, firewall, host sleep, or network problems; it is not a health diagnosis.
- Default Iroh DNS and relays are third-party connectivity dependencies and can observe routing metadata, not the authenticated QUIC sample payload. Direct-only avoids those dependencies but requires reachable UDP addresses.
- This repository owns the monitor and its maintenance. It does not add Tile workspace telemetry or claim deployment/readiness on arbitrary networks. Repeatability: `cargo test --locked` includes a real local Iroh authorization/snapshot exchange; `watch --once` can exercise two separately keyed local agents. Neither proves WAN/relay availability or arbitrary-host correctness.

## License

AGPL-3.0-only. See [LICENSE](LICENSE). This implementation does not incorporate btop source code.
