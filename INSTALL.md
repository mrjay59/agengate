# AgentGate Installation Guide

Install and deployment guide for **AgentGate v0.3.51** on Windows, Linux, macOS, Docker, and VPS — including joining an existing device to a master/node cluster as an execution node.

AgentGate is an OpenAI-compatible gateway (`/v1/chat/completions`, `/v1/models`, `/health`). A standalone instance listens on `127.0.0.1:8787` by default; the proven cluster deployment overrides the bind to `0.0.0.0:8780` (tailnet) via CLI flags.

> **CLI syntax (important):** `--config` is a global option and goes **before** the subcommand:
> `agentgate --config <path> serve --host 0.0.0.0 --port 8780`
> Host/port flags on `serve` override `[server] host/port` from the config file. On a fresh install pick **one** source of truth (config values **or** flags) — do not be surprised by `8780` vs `8787` mismatches.

## Release assets (v0.3.51)

Download from [GitHub Releases](https://github.com/mrjay59/agengate/releases/tag/v0.3.51). Each ZIP contains the binary at its root (`agentgate.exe` on Windows, `agentgate` elsewhere). Verify the download against `SHA256SUMS.txt` in the same release.

| Platform | Asset |
|---|---|
| Windows x86_64 | `agentgate-windows-x86_64.zip` |
| Windows ARM64 | `agentgate-windows-aarch64.zip` |
| Linux x86_64 | `agentgate-linux-x86_64.zip` |
| Linux ARM64 | `agentgate-linux-aarch64.zip` |
| macOS x86_64 | `agentgate-macos-x86_64.zip` |
| macOS ARM64 | `agentgate-macos-aarch64.zip` |

Direct URL pattern:
`https://github.com/mrjay59/agengate/releases/download/v0.3.51/<asset>`

## Modes at a glance

`[cluster].mode` in the config (`src/config.rs`):

| Mode | Role |
|---|---|
| `standalone` (default) | Single gateway, executes locally. No cluster. |
| `master` | Coordinator/router. Selects a node per request (least-inflight weighted, sticky sessions) and proxies `/v1/chat/completions` to it (SSE streaming passthrough). Executes locally only if `[cluster.master] can_execute = true`. |
| `node` | Worker. Auto-joins the master at startup (`POST /internal/cluster/join`), sends periodic heartbeats with real inflight count, executes proxied requests. |

Proven production topology (v0.3.51):

- Master (router-only, `can_execute = false`): `node-ai` — `http://100.80.212.87:8780`
- Node: `node-asterisk` — `http://100.67.164.27:8780`
- Node: `local-pc` (Windows) — `http://100.118.190.97:8780`

Each node caps concurrent work at `cluster.max_active_sessions` (default **3**). A full node rejects new work; the master fails over to another node. When a node disables a model (quota exhausted / unavailable / deprecated), the disable propagates through the master to all other nodes — expect a model to disappear cluster-wide, not just on one node. Quota cooldown default is 600s; re-enable manually with `agentgate --config <cfg> modelfree enable`.

## Before you install

| Item | Recommendation |
|---|---|
| Config file | Start from `agentgate.example.toml`, or copy a known-good full config from an existing node and change only `[cluster]` (see node sections below). Save as `agentgate.toml`. |
| Local-only use | Keep `server.host = "127.0.0.1"`. |
| Network / tailnet / VPS use | Bind beyond loopback **only** with `server.api_keys` set. Use the same key list on master and all nodes; clients authenticate against the master. |
| Secrets | Provider keys via environment variables (e.g. `NVIDIA_API_KEY`). Never commit secrets into config files in git. |
| Provider CLIs | Install every CLI provider you enable (primarily `opencode`). It must be on `PATH` for the exact user/session that runs AgentGate: Windows check `where.exe opencode`; Linux check `command -v opencode` **as the service user**. |
| Firewall / tailnet | Master must reach the node on its `node_url` port, and the node must reach the master on `master_url`. On a tailnet install both URLs use the devices' `100.x` addresses (or `*.ts.net` names). Do not expose `8780`/`8787` to the public internet. |

---

## 1) Install a cluster node on a new device (Windows)

Use this when the goal is *"install agentgate on this device and join it to the cluster as a node"*.

> **Prerequisite check only — do not stop here.** Confirming Tailscale is installed/logged in (`tailscale status`) is just step 0: note this device's own `100.x` IP from that output, because you will need it as `node_url` below. After the check passes, **continue with steps 1–6 until the node appears in the master's registry.** Reporting "Tailscale already installed" is not completion of an agentgate install.

### Step 0: prerequisites

```powershell
where.exe opencode        # provider CLI must be found
& "$env:ProgramFiles\Tailscale\tailscale.exe" status --peers=false
# note this device's 100.x address, e.g. 100.101.248.109
curl.exe -s http://100.80.212.87:8780/health   # master must be reachable; expect {"status":"ok"}
```

### Step 1: install the binary

```powershell
$asset = if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') { 'agentgate-windows-aarch64.zip' } else { 'agentgate-windows-x86_64.zip' }
New-Item -ItemType Directory -Force "$env:USERPROFILE\bin", "$env:USERPROFILE\.config\agentgate", "$env:LOCALAPPDATA\Temp\opencode"
Invoke-WebRequest "https://github.com/mrjay59/agengate/releases/download/v0.3.51/$asset" -OutFile "$env:USERPROFILE\Downloads\$asset"
# optional but recommended: compare Get-FileHash output with SHA256SUMS.txt from the release page
Get-FileHash "$env:USERPROFILE\Downloads\$asset" -Algorithm SHA256
Expand-Archive -Force "$env:USERPROFILE\Downloads\$asset" "$env:USERPROFILE\Downloads\agentgate-extract"
Move-Item -Force "$env:USERPROFILE\Downloads\agentgate-extract\agentgate.exe" "$env:USERPROFILE\bin\agentgate.exe"
& "$env:USERPROFILE\bin\agentgate.exe" --version   # expect: agentgate 0.3.51
```

### Step 2: create the node config

Fastest proven path: copy a known-good full config from an existing node (e.g. `agentgate.local-node.toml` from `local-pc`) and change **only** `[cluster] node_id` / `node_url` (plus `server.api_keys` if you rotate keys; adjust `[defaults] workdir` if it contains machine-specific paths). Otherwise start from `agentgate.example.toml` in the repo and apply the fragments below. Save as:

`%USERPROFILE%\.config\agentgate\agentgate.local-node.toml`

```toml
[server]
host = "127.0.0.1"        # overridden by --host/--port flags in the launcher below
port = 8787
api_keys = ["<long-random-key>"]   # required when binding 0.0.0.0; use the same key cluster-wide
request_timeout_secs = 300

[defaults]
workdir = "."
max_concurrency_per_provider = 2
model_cache_ttl_secs = 900
first_token_timeout_secs = 300

# Enable only providers whose CLI/keys you actually installed (opencode is the proven primary).
[[provider]]
id = "opencode"
enabled = true

[bridge]
max_runs_per_key = 2
max_parked_runs = 2
max_steps = 20
call_ttl_secs = 120
park_ttl_secs = 120
passthrough_host_mcp = true
emit_unregistered_tools = true
passthrough_mcp_allowlist = ["*"]
passthrough_mcp_denylist = []
allow_client_mcp = true
reroute_free_models = true

[bridge.isolation]
mode = "selective"
allowed_builtins = []
disabled_builtins = []
minimal_free_model = true

# Token-saver limits. Keep [limits] and [bridge.limits] identical (proven config does).
# max_inject=64 / max_tools=256 keep bridged sessions under provider tool-count limits.
[bridge.limits]
max_inject = 64
max_tools = 256
max_prompt_chars = 24000
max_result_bytes = 32768
max_history_messages = 12
priority_tool_prefixes = ["team_", "aionui-team", "vps-mcp", "vps_", "list_nodes", "run_command", "check_status", "list_dir", "system_info", "service_mgmt", "mcp__aionui-browser_", "glob", "skill_local", "check_mcp_local"]

[limits]
max_inject = 64
max_tools = 256
max_prompt_chars = 24000
max_result_bytes = 32768
max_history_messages = 12
priority_tool_prefixes = ["team_", "aionui-team", "vps-mcp", "vps_", "list_nodes", "run_command", "check_status", "list_dir", "system_info", "service_mgmt", "mcp__aionui-browser_", "glob", "skill_local", "check_mcp_local"]

[cluster]
mode = "node"
node_id = "<unique-node-id>"                          # e.g. home-pc
master_url = "http://100.80.212.87:8780"              # master (node-ai) in the proven topology
node_url = "http://<this-device-tailscale-ip>:8780"   # must be reachable FROM the master
tailscale_only = true       # proven nodes currently run false; true requires 100.* / *.ts.net / loopback URLs
max_active_sessions = 3
# join_token / node_auth_token: optional. If set, set the same value on master and all nodes.
```

Worked example for a home device at `100.101.248.109`: `node_id = "home-pc"`, `node_url = "http://100.101.248.109:8780"`, `master_url = "http://100.80.212.87:8780"`.

### Step 3: create the launcher

`%USERPROFILE%\.config\agentgate\start-agentgate-node.ps1` (based on the proven local-pc launcher; note it restarts any existing `agentgate` process first — intended for a dedicated node host):

```powershell
$ErrorActionPreference = "SilentlyContinue"
$env:AGENTGATE_BRIDGE_TIMEOUT_SECS = "300"
$exe = "$env:USERPROFILE\bin\agentgate.exe"
$config = "$env:USERPROFILE\.config\agentgate\agentgate.local-node.toml"
$logDir = "$env:LOCALAPPDATA\Temp\opencode"
New-Item -ItemType Directory -Force $logDir | Out-Null
$log = "$logDir\agentgate-local.log"
$err = "$logDir\agentgate-local.err.log"
Get-Process -Name agentgate -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Seconds 1
# Master-push update (Windows): swap a binary staged by /internal/cluster/update-binary, if any.
$stagedNew = "$exe.new"
if (Test-Path $stagedNew) { Move-Item -Force $stagedNew $exe }
Start-Process -FilePath $exe -ArgumentList "--config `"$config`" serve --host 0.0.0.0 --port 8780" -WindowStyle Hidden -RedirectStandardOutput $log -RedirectStandardError $err
```

### Step 4: trial-run manually first

```powershell
& "$env:USERPROFILE\.config\agentgate\start-agentgate-node.ps1"
curl.exe -s http://127.0.0.1:8780/health
Get-Content "$env:LOCALAPPDATA\Temp\opencode\agentgate-local.err.log" -Tail 30
```

Expect `{"status":"ok"}`. Do not proceed to the Scheduled Task until the manual run is healthy and the join (step 6) verifies.

### Step 5: auto-start at logon (Scheduled Task)

```powershell
$action  = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File $env:USERPROFILE\.config\agentgate\start-agentgate-node.ps1"
$trigger = New-ScheduledTaskTrigger -AtLogOn -User $env:USERNAME
Register-ScheduledTask -TaskName 'AgentGate-Node-Local' -Action $action -Trigger $trigger -Force
Start-ScheduledTask -TaskName 'AgentGate-Node-Local'
Get-ScheduledTask -TaskName 'AgentGate-Node-Local'
```

### Step 6: verify the join (completion criteria)

```powershell
# On the new node:
curl.exe -s http://127.0.0.1:8780/health
# On any tailnet device (or the master): the new node_id MUST appear, healthy, version 0.3.51
curl.exe -s http://100.80.212.87:8780/internal/cluster/nodes
curl.exe -s http://100.80.212.87:8780/internal/cluster/status
```

The install is done only when the master registry lists your `node_id` with `"healthy": true` and `"version": "0.3.51"`, and a chat request sent to the **master** URL executes on a node. See [Verification](#verification-checklist) and `docs/agentgate-cluster.md`.

---

## 2) Install a cluster node on a new device (Linux)

Same completion criteria as Windows: binary installed, node-mode config in place, systemd running, node visible + healthy in the master's registry.

> **Prerequisite check only:** `tailscale status` confirms the tailnet IP you will use as `node_url` and that the master is reachable. Continue to the binary/config/service steps below — a Tailscale check alone is not an agentgate installation.

### Step 0: prerequisites

```bash
command -v opencode || echo "MISSING: install/configure the opencode CLI for the service user first"
tailscale status --peers=false   # note this device's 100.x address
curl -s http://100.80.212.87:8780/health   # expect {"status":"ok"}
```

### Step 1: install the binary

```bash
cd /tmp
ARCH=$(uname -m)   # x86_64 or aarch64
curl -fLO "https://github.com/mrjay59/agengate/releases/download/v0.3.51/agentgate-linux-${ARCH}.zip"
sha256sum "agentgate-linux-${ARCH}.zip"   # compare with SHA256SUMS.txt from the release
unzip -o "agentgate-linux-${ARCH}.zip"
sudo install -m 0755 agentgate /usr/local/bin/agentgate
agentgate --version    # expect: agentgate 0.3.51
```

> **Old-glibc hosts (Debian 11 / Proxmox VE 7, `GLIBC_2.34 not found`):** since v0.3.46 the Linux x86_64 ZIP contains a **statically linked musl** binary with no glibc version requirement — just download, extract, and install it (no apt or compiler needed on the host). Releases up to v0.3.45 ship a dynamic-glibc x86_64 binary (needs glibc <= 2.35, i.e. Debian 12 / Ubuntu 22.04+); on such old hosts use the v0.3.46+ static build or build from source. Recommended on Proxmox anyway: run AgentGate inside a Debian 12 LXC/VM instead of on the hypervisor host. **Never upgrade glibc on a Proxmox host just for this binary.** The Linux ARM64 build remains dynamic glibc <= 2.35 for now (Debian 12+).

### Step 2: create the node config

Copy a known-good full config from an existing Linux node (`/root/.config/agentgate.toml` on `node-asterisk`) and change only `[cluster] node_id` / `node_url`, or start from `agentgate.example.toml` and apply the same fragments as in the Windows section above (server/defaults/provider/bridge/limits/cluster). Target path on the proven nodes:

`/root/.config/agentgate.toml` with `[cluster] mode = "node"`, your unique `node_id`, `master_url = "http://100.80.212.87:8780"`, `node_url = "http://<this-device-tailscale-ip>:8780"`, `max_active_sessions = 3`. Keep `[limits]` and `[bridge.limits]` identical (`max_inject=64`, `max_tools=256`, `max_prompt_chars=24000`, `max_result_bytes=32768`, `max_history_messages=12`).

### Step 3: systemd service

Proven effective unit on `node-asterisk` (existing nodes compose it from a base unit plus drop-ins; a fresh install can use this single unit directly):

```ini
# /etc/systemd/system/agentgate.service
[Unit]
Description=AgentGate OpenAI-compatible CLI Gateway
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
Group=root
WorkingDirectory=/opt/agentgate
ExecStart=/usr/local/bin/agentgate --config /root/.config/agentgate.toml serve --host 0.0.0.0 --port 8780
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=info
Environment=AGENTGATE_BRIDGE_TIMEOUT_SECS=300

[Install]
WantedBy=multi-user.target
```

`User=root` matches the proven deployment because the provider CLIs (e.g. `opencode`) are configured under `/root` there. If you use a dedicated user instead, that user must have the provider CLIs on its `PATH` and its own provider configs/credentials — see the generic standalone unit in section 4.

Optional drop-in used on the proven nodes (MCP orphan watchdog):

```ini
# /etc/systemd/system/agentgate.service.d/20-orphan-watchdog.conf
[Service]
Environment=AGENTGATE_MCP_ORPHAN_THRESHOLD_SECS=3600
Environment=AGENTGATE_MCP_ORPHAN_DRY_RUN=false
```

### Step 4: start and verify

```bash
sudo mkdir -p /opt/agentgate
sudo systemctl daemon-reload
sudo systemctl enable --now agentgate
sudo systemctl status agentgate --no-pager
curl -s http://127.0.0.1:8780/health            # {"status":"ok"}
journalctl -u agentgate -n 100 --no-pager       # look for startup + cluster join lines
curl -s http://100.80.212.87:8780/internal/cluster/nodes   # new node_id present, healthy=true, version 0.3.51
```

> **Subsequent updates without SSH:** once this node has `join_token`/`node_auth_token` configured (or `allow_binary_update = true` in `[cluster]`), the next release binary can be pushed from the master — see "Update binary via master (tanpa SSH)" in `docs/agentgate-cluster.md`.

On the master, each join logs an event you can grep for: `journalctl -u agentgate | grep cluster.join`.

---

## 3) Standalone quick start (single machine, no cluster)

### Windows

```powershell
# binary from the release ZIP (section 1, step 1), then:
Copy-Item agentgate.example.toml agentgate.toml
notepad agentgate.toml    # at minimum: [server] host/port/api_keys
& "C:\Tools\agentgate\agentgate.exe" --config .\agentgate.toml serve
```

Safer local-only minimum:

```toml
[server]
host = "127.0.0.1"
port = 8787
api_keys = ["change-me"]
```

### Linux/macOS

```bash
agentgate --config ~/.config/agentgate/agentgate.toml serve
# or with explicit bind (overrides config):
agentgate --config ~/.config/agentgate/agentgate.toml serve --host 127.0.0.1 --port 8787
```

---

## 4) Linux standalone/VPS with a dedicated service user (non-cluster)

For a VPS exposing a single gateway (no cluster, no `/root` provider CLIs), a hardened dedicated-user unit is a good starting point. Adjust user, paths, `MemoryMax`, and `TasksMax` to your machine:

```ini
# /etc/systemd/system/agentgate.service
[Unit]
Description=AgentGate OpenAI-compatible AI gateway
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=agentgate
Group=agentgate
WorkingDirectory=/var/lib/agentgate
ExecStart=/usr/local/bin/agentgate --config /etc/agentgate/agentgate.toml serve
Restart=on-failure
RestartSec=5
KillMode=control-group
TasksMax=1024
MemoryMax=8G
NoNewPrivileges=true
PrivateTmp=true
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
```

```bash
sudo mkdir -p /etc/agentgate /var/lib/agentgate
sudo cp agentgate.example.toml /etc/agentgate/agentgate.toml   # then edit: server.api_keys, providers
sudo useradd --system --home /var/lib/agentgate --shell /usr/sbin/nologin agentgate || true
sudo chown -R agentgate:agentgate /var/lib/agentgate /etc/agentgate
sudo systemctl daemon-reload
sudo systemctl enable --now agentgate
sudo systemctl status agentgate --no-pager
journalctl -u agentgate -f
```

Remember: provider CLIs must be installed and configured **for the `agentgate` user** (its `PATH` and home), or the gateway will start but provider calls will fail.

---

## 5) Master install (cluster coordinator)

The proven master is a Linux host running the same binary with a master config (section 2 steps 1–4, with this `[cluster]` block instead):

```toml
[cluster]
mode = "master"
node_id = "node-ai"
tailscale_only = false

[cluster.master]
can_execute = false        # router-only (proven). true = master also executes locally.
self_node_id = "node-ai"
scheduler = "least_inflight_weighted"
sticky_session = true
```

A Windows master works the same way (binary + master config + launcher/task from section 1). After starting the master, verify `GET /internal/cluster/status` returns `"mode": "master"` and then join nodes per sections 1–2.

---

## 6) macOS (binary + launchd/manual)

```bash
curl -fLO https://github.com/mrjay59/agengate/releases/download/v0.3.51/agentgate-macos-$(uname -m | sed 's/x86_64/x86_64/;s/arm64/aarch64/').zip
unzip -o agentgate-macos-*.zip
sudo install -m 0755 agentgate /usr/local/bin/agentgate
mkdir -p ~/.config/agentgate
cp agentgate.example.toml ~/.config/agentgate/agentgate.toml
nano ~/.config/agentgate/agentgate.toml
agentgate --config ~/.config/agentgate/agentgate.toml serve
```

launchd user agent (`~/Library/LaunchAgents/com.agentgate.server.plist`):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
  <dict>
    <key>Label</key>
    <string>com.agentgate.server</string>
    <key>ProgramArguments</key>
    <array>
      <string>/usr/local/bin/agentgate</string>
      <string>--config</string>
      <string>/Users/YOUR_USER/.config/agentgate/agentgate.toml</string>
      <string>serve</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>/tmp/agentgate.out.log</string>
    <key>StandardErrorPath</key>
    <string>/tmp/agentgate.err.log</string>
  </dict>
</plist>
```

```bash
launchctl load ~/Library/LaunchAgents/com.agentgate.server.plist
launchctl start com.agentgate.server
tail -f /tmp/agentgate.err.log
```

---

## 7) Docker / container

A `Dockerfile` is included in the repository (Rust builder → slim Debian runtime).

```bash
docker build -t agentgate:local .
docker run --rm -p 8787:8787 \
  -v $(pwd)/agentgate.toml:/app/agentgate.toml:ro \
  -e RUST_LOG=info \
  agentgate:local \
  /app/agentgate --config /app/agentgate.toml serve --host 0.0.0.0 --port 8787
```

Windows PowerShell:

```powershell
docker run --rm -p 8787:8787 `
  -v ${PWD}\agentgate.toml:/app/agentgate.toml:ro `
  -e RUST_LOG=info `
  agentgate:local `
  /app/agentgate --config /app/agentgate.toml serve --host 0.0.0.0 --port 8787
```

Notes: the container contains only AgentGate — CLI providers (e.g. `opencode`) must also exist inside the image/container if used. Mount required provider credentials/configs. Do not expose the port publicly without `server.api_keys`. Cluster node mode inside Docker is possible with the same `[cluster]` config, but the node must be reachable at its advertised `node_url` from the master.

---

## Verification checklist

Run after any install (standalone, node, or master):

```bash
# Version (expect: agentgate 0.3.51)
agentgate --version

# Health
curl -s http://127.0.0.1:8787/health        # standalone default port
curl -s http://127.0.0.1:8780/health        # cluster deployment (flag-overridden port)

# Models (when api_keys are set)
curl -s http://127.0.0.1:8787/v1/models -H "Authorization: Bearer <key>"

# Cluster: master registry + status (disabled_models, per-node inflight/healthy/version)
curl -s http://<master-url>/internal/cluster/nodes
curl -s http://<master-url>/internal/cluster/status

# Logs
# Windows:  type %LOCALAPPDATA%\Temp\opencode\agentgate-local.err.log
# Linux:    journalctl -u agentgate -f
```

End-to-end cluster check: send a chat completion to the **master** URL. It should be proxied to a healthy node (check the master/node logs; the response provenance shows the executing node). A node install is complete only when its `node_id` appears in the master registry as healthy on version 0.3.51.

---

## VPS deploy checklist

- [ ] **Binary installed**: `/usr/local/bin/agentgate` (or known Windows/macOS path); `--version` reports 0.3.51.
- [ ] **Config placed**: known path (`/etc/agentgate/agentgate.toml`, `/root/.config/agentgate.toml`, or `%USERPROFILE%\.config\agentgate\...`), readable by the service user.
- [ ] **API keys set**: `server.api_keys` has strong random keys before any non-loopback bind; same keys on master + nodes.
- [ ] **Bind address safe**: `127.0.0.1` + reverse proxy, or tailnet-only `0.0.0.0` with keys; never public without keys.
- [ ] **Firewall/tailnet**: master↔node ports reachable only where needed (`8780` cluster / `8787` standalone); Tailscale ACLs reviewed.
- [ ] **Service supervision**: systemd enabled + `Restart=on-failure`, or Windows Scheduled Task `AgentGate-Node-Local` registered and tested.
- [ ] **Provider CLIs installed**: required CLIs on `PATH` **for the service user/session**, with provider auth configured.
- [ ] **Provider secrets**: environment variables/systemd `Environment=`/drop-ins; no secrets in git.
- [ ] **Health + join verified**: `/health` OK; for nodes, master `/internal/cluster/nodes` shows the node healthy at 0.3.51.
- [ ] **Logs monitored**: Windows err log or `journalctl -u agentgate`.
- [ ] **Update plan**: back up old binary, replace, restart, re-run verification (version + health + registry).

### Upgrade / reinstall

Replace the binary with the new release asset, restart the service/task, then re-run the verification checklist. For cluster nodes, confirm the registry shows the new version after the restart (the node re-joins/re-heartbeats automatically). To remove a Windows node: `Unregister-ScheduledTask -TaskName 'AgentGate-Node-Local' -Confirm:$false` and stop the process. To remove a Linux node: `sudo systemctl disable --now agentgate`.

---

## Auth & API key safety

- **Never bind `0.0.0.0` without `server.api_keys`.** An unprotected gateway exposes your upstream providers and burns quota.
- Use long random keys; rotate when shared. Use the same key list on the master and every node so master→node proxying authenticates; clients use that key against the master URL.
- Prefer tailnet-only reachability or reverse-proxy TLS (HTTPS) when exposed beyond localhost.
- Keep provider credentials in environment variables, not committed config.
- Restrict firewall/Tailscale ACL access to trusted devices/IPs.
- If `join_token`/`node_auth_token` are configured, cluster endpoints require them as `Authorization: Bearer <token>` — set the same value on master and nodes, or joining fails.

---

## Troubleshooting

| Symptom | Likely cause | What to check / fix | Docs |
|---|---|---|---|
| Node does not appear in master registry | Node never joined, wrong `master_url`, master unreachable from node, or `node_url` unreachable from master | From the **node**: `curl http://<master>/health`. From the **master**: `curl http://<node_url>/health`. Check node log for join errors, unique `node_id`, and matching `join_token` if used | [`docs/agentgate-cluster.md`](./docs/agentgate-cluster.md) |
| Node listed but `healthy=false` / stale | Heartbeats stopped: node process down, or Tailscale disconnected on the node | Check service/task status + node logs; `tailscale status` on the node; restart the node service | [`docs/agentgate-cluster.md`](./docs/agentgate-cluster.md) |
| `tailscale_only` rejection on join/proxy | `tailscale_only = true` but a URL is not `100.*` / `*.ts.net` / loopback | Use tailnet IPs or `*.ts.net` names for both URLs, or set `tailscale_only = false` (proven nodes) | [`docs/agentgate-cluster.md`](./docs/agentgate-cluster.md) |
| Requests rejected "node busy/full" (429) or "all nodes busy" | Node(s) at `max_active_sessions` (default 3) concurrent sessions; master `can_execute=false` with all nodes full | Wait for sessions to finish, add nodes, or raise `max_active_sessions` per node deliberately | [`docs/agentgate-cluster.md`](./docs/agentgate-cluster.md) |
| A model got disabled on **all** nodes at once | Model-disable propagation: one node hit quota/unavailable/deprecated and notified the master | Check master `GET /internal/cluster/status` → `disabled_models`. Wait out the 600s quota cooldown, or run `agentgate --config <cfg> modelfree enable` on the node(s) | [`docs/agentgate-cluster.md`](./docs/agentgate-cluster.md), [`CHANGELOG.md`](./CHANGELOG.md) |
| Wrong port (connecting to 8787, nothing listening; or vice versa) | `--host/--port` flags override config; cluster runs use 8780, standalone default is 8787 | Check the actual ExecStart/launcher arguments; align config and flags to one source of truth | This guide, sections 1–2 |
| Agent stopped after "Tailscale already installed" | The Tailscale check was mistaken for the whole install task | Continue: install binary → node config → launcher/service → verify join in master registry (sections 1–2) | This guide, sections 1–2 |
| `too_many_tools` / tool count rejected | Provider tool-count limits, or injected tool set too large | Keep `max_inject = 64` and `max_tools = 256` in both `[limits]` and `[bridge.limits]`; reduce client tools | [`docs/tool-handling.md`](./docs/tool-handling.md) |
| `quota_exceeded`, `429`, `provider.free-limit` | Upstream quota/rate limit exhausted; failing model fails over (directly to `opencode/9router/free-forever` for quota-disabled opencode free models) and is disabled | Wait/reset window, switch model, or re-enable with `modelfree enable`; check logs for failover | [`docs/spec_free_model_combo.md`](./docs/spec_free_model_combo.md), [`docs/TRANSPORT_HARDENING.md`](./docs/TRANSPORT_HARDENING.md) |
| Windows: service/task starts but provider CLI not found | `opencode` not on `PATH` for the task's user/session | `where.exe opencode` in the same session context; install/configure the CLI for that user | This guide, "Before you install" |
| Windows: launcher `.ps1` blocked | Execution policy | The Scheduled Task uses `-ExecutionPolicy Bypass`; for manual runs use `powershell -ExecutionPolicy Bypass -File ...` | This guide, section 1 |
| Linux: gateway runs but provider calls fail | CLI missing from systemd `PATH`/home for the service user | `systemctl show agentgate -p Environment`; install CLIs under `/usr/local/bin` and configure provider auth for the service user (proven cluster nodes centralize this under `/root`) | This guide, sections 2/4 |
| `version 'GLIBC_2.32/2.33/2.34' not found` (e.g. Debian 11 / Proxmox VE 7 host) | Pre-v0.3.51 release binary built against newer glibc than the host provides | Use the static musl Linux x86_64 build (v0.3.51+; no apt/compiler needed), build from source on that host, or run AgentGate in a Debian 12 LXC/VM. Do **not** upgrade glibc on a Proxmox hypervisor host | This guide, section 2 |
| `401 Unauthorized` | Missing/wrong `Authorization: Bearer ...` key | Match client key to `server.api_keys` (same key on master + nodes); restart after config change | [`README.md`](./README.md) |
| `model not found` | Model not configured/discovered | Check `/v1/models`, provider config, provider CLI install, model cache/ID | [`agentgate.example.toml`](./agentgate.example.toml), [`docs/http_gateway.md`](./docs/http_gateway.md) |
| `ECONNREFUSED` / connection refused | Service not running/listening, wrong host/port, firewall/tailnet path blocked | `systemctl status`/task state, service logs, `curl` the exact bind address:port from the expected client side | [`docs/LINUX_VPS_DIAGNOSIS.md`](./docs/LINUX_VPS_DIAGNOSIS.md) |
| `Broken pipe (os error 32)` | Client disconnected mid-stream or upstream pipe closed | Check client timeout/disconnect behavior; retry; inspect logs for upstream exit | [`docs/TRANSPORT_HARDENING.md`](./docs/TRANSPORT_HARDENING.md) |
| Windows path on Linux gateway (code appears "cut") | Client sent a Windows absolute path to a Linux gateway whose workdir has no such file | Use paths relative to the session workdir, inline content, or run the node on Windows for Windows paths | [`docs/CROSS_PLATFORM_PATHS.md`](./docs/CROSS_PLATFORM_PATHS.md) |

### Verified provider mappings note

Some HTTP providers need exact endpoint/field mappings. Use only mappings marked verified in docs/config (e.g. NVIDIA NIM: [`docs/PROVIDER_NVIDIA_NIM.md`](./docs/PROVIDER_NVIDIA_NIM.md); the example config includes that verified block, disabled by default — set `NVIDIA_API_KEY` and `enabled = true`). Confirm request/response compatibility (`tool_choice`, `response_format`, streaming, model IDs) before enabling new mappings.

---

## Related docs

- [README.md](./README.md)
- [CHANGELOG.md](./CHANGELOG.md)
- [agentgate.example.toml](./agentgate.example.toml)
- [docs/agentgate-cluster.md](./docs/agentgate-cluster.md)
- [docs/http_gateway.md](./docs/http_gateway.md)
- [docs/TRANSPORT_HARDENING.md](./docs/TRANSPORT_HARDENING.md)
- [docs/spec_free_model_combo.md](./docs/spec_free_model_combo.md)
- [docs/CROSS_PLATFORM_PATHS.md](./docs/CROSS_PLATFORM_PATHS.md)
- [docs/BUILD_AND_RELEASE.md](./docs/BUILD_AND_RELEASE.md)
