# AgentGate Master/Node (Multi-VPS) — Draft Spec

Status: draft (planning)
Date: 2026-12-08
Scope: planning only (no implementation in this change)

## 1. Goal

Scale AgentGate from single-gateway deployments to a multi-VPS fleet (>10 nodes) with:

- 1 **master** gateway that receives client requests (AionUI/OpenAI-compatible).
- N **agent-nodes** (AgentGate instances) that execute requests.
- Master can **also act as a node** (participates in execution pool).
- Load balancing across registered nodes, including parallel distribution to idle nodes.
- Private node-to-node communication over **Tailscale**.
- Minimal behavior change for existing single-node deployments.

Non-goals (phase 1):
- Multi-region consensus / distributed transactions.
- Cross-node shared session memory.
- Automatic binary rollout (can be phase 2).

## 2. Current Baseline (as of local+node deploy 2026-12-08)

- AgentGate runs as a single node (`agentgate serve --host 0.0.0.0 --port 8780`).
- Systemd-managed on node-ai / node-asterisk.
- OpenCode bridge is the active path; MCP shim fix deployed (tools file + string env).
- Observed request sizes are large (examples from node-ai logs): `input_bytes` ~330k-380k per turn.
- Node-ai merges host MCP allowlist (`ssh-vps`, `vps-ssh`, `vps-utama`); node-asterisk currently has no host MCP allowlist (safe by design).

## 3. Field Issues to Address (inputs)

1. **Workdir/path confusion (high):** AgentGate/bridge sering tidak tahu path direktori kerja proyek yang benar; model kadang mencari path Linux di host Windows (atau sebaliknya), lalu minta user cek log manual untuk bukti. 
   - Root cause candidates: bridge menjalankan opencode di temp workdir (`agentgate/sessions/<id>/work`), prompt/context tidak menyertakan `workspace_root`/OS yang jelas, log path berbeda per OS (Windows temp file vs Linux journald).
   - Requirement: inject explicit runtime context (`os`, `workspace_root`, `session_workdir`, `log_path/journalctl hint`) into bridge prompt/config; provide a stable `agentgate logs`/`agentgate status` command and API for evidence.

2. **Auto node registration:** saat user install AgentGate di VPS baru lalu set `mode node` (join ke master), master harus mendeteksi penambahan node secara otomatis (tanpa edit config manual di master untuk kasus normal).

3. **Master juga node + parallel fan-out:** master bisa ikut jadi node eksekusi. Jika ada traffic masuk dan ada 10 node idle, master membagikan request ke node-node idle tersebut secara paralel (untuk request independen/batch) dan juga bisa memakai dirinya sendiri.

## 4. Proposed Topology

```text
AionUI / Client
      |
      | HTTPS (public) or tailnet
      v
AgentGate MASTER (control + data plane, can also execute)
  - auth/rate-limit
  - routing/load-balance
  - node registry/health
  - request admission/budget
  - local executor (optional, enabled by default)
      |
      | HTTP over Tailscale (private)
      +-------------------+-------------------+-------------------+
      v                   v                   v                   v
(node-master local)  AgentGate NODE ai   AgentGate NODE ast   AgentGate NODE n
  - local opencode/bridge
  - local MCP/tools/policy
  - executes request
  - returns stream/result
```

## 5. Roles

### 5.1 Master (agentgate-master)

Responsibilities:
- Accept `/v1/chat/completions` (and existing API surface).
- Authenticate client tokens (existing config).
- Register/track nodes (static + auto-join).
- Select target node(s) (scheduler).
- Forward request/stream to node(s).
- Aggregate health/metrics and expose admin endpoints.
- Enforce global limits (max inflight, per-model quotas, request size).

Master-as-node (required by design):
- Master has a local executor and is registered as `node_id=<master-id>` in the same pool.
- Scheduling treats master like any other eligible node (with weight/max_inflight).
- Can be disabled by config (`master.can_execute=false`) for control-plane-only deployments.

### 5.2 Node (agentgate-node)

Responsibilities:
- Accept only master traffic (tailnet ACL / token).
- Run existing AgentGate execution path unchanged.
- Report health/capacity/capabilities.
- Keep local model/provider/MCP config.
- On startup in node mode: auto-register (join) to master.

Node identity:
- `node_id` (stable, e.g. `node-ai`)
- `tailscale_ip` / `tailscale_dns`
- `capabilities` (providers/models/mcp/tools)
- `max_concurrency`, `weight`, `tags`
- `version`, `os`, `workspace_mode`

## 6. Communication (Tailscale)

- All master<->node traffic uses Tailscale IP/DNS (e.g. `100.x.y.z` or `node-ai.tailnet-*.ts.net`).
- Nodes bind AgentGate to tailnet interface (or firewall to tailnet only).
- Master uses node tailnet address from registry.
- Security:
  - Tailscale ACLs restrict port 8780 to master only.
  - Separate `node_auth_token` (master->node) distinct from client API tokens.
  - Join token for auto-registration (`cluster.join_token`), rotatable.
  - Optional mTLS later (not required phase 1 due to tailnet).

## 7. Auto-Registration / Join Flow (requirement #2)

### 7.1 Node join

Command/config example (mode/URLs are config-only; there are no `--mode`/`--master-url` serve flags):

```toml
[cluster]
mode = "node"
node_id = "my-node"
master_url = "http://<master-tailscale>:8780"
node_url = "http://<this-node-tailscale>:8780"
join_token = "..."   # optional; same value on master
```

- `agentgate --config <node.toml> serve --host 0.0.0.0 --port 8780`

On node startup:
1. Node collects identity/capabilities (`node_id`, tailscale IP/DNS, models/providers, max inflight, tags, version).
2. Node calls `POST /internal/cluster/join` on master with join token.
3. Master validates token, upserts node record, marks `healthy/pending`.
4. Master starts health polling; node starts heartbeat loop.
5. Node appears in master pool automatically (no manual master config edit required).

### 7.2 Re-join / drift

- Re-join is idempotent (same `node_id` updates address/capabilities).
- Master keeps last-seen timestamp and version.
- If node IP changes (tailscale reassign/DNS), heartbeat re-register updates record.

## 8. Request Routing / Load Balancing

### 8.1 Scheduling inputs

- Node healthy (`/health` ok, heartbeat fresh).
- Node supports requested model/provider/capabilities.
- Current inflight / max concurrency.
- Recent error rate / p95 latency.
- Weight/tag affinity (optional).
- Master-local executor included as candidate when enabled.

### 8.2 Algorithm (phase 1)

- **Least-inflight weighted** among eligible nodes.
- **Sticky session** by `session_id` (preferred) to preserve local session/tool continuity.
- Fallback: reroute to another node on connect/5xx/timeout before first token; after stream starts, do not silently reroute.

### 8.3 Parallel distribution (requirement #3)

When multiple independent requests arrive (or a batch) and multiple nodes are idle:
- Master dispatches requests in parallel across idle nodes (including master if enabled).
- Concurrency cap per node (`max_inflight`) prevents overload.
- No artificial single-queue bottleneck in master except admission control.

Example: 10 idle nodes + master => 11 schedulable workers; 10 incoming independent requests can be assigned in one scheduling pass.

Important constraint:
- A single streaming chat request is assigned to one node. Parallelism applies across requests/sessions, not by splitting one response stream across nodes.

### 8.4 Session affinity

AgentGate/OpenCode bridge uses local session state/workdirs and may capture CLI session IDs. Phase 1 should use sticky routing by `session_id` to avoid cross-node context loss.

Future phase:
- shared session metadata store (SQLite/Postgres) + resumable context.

## 9. Workdir/Path Context Fix (requirement #1)

Problem: model/bridge loses track of real project path and OS-specific log locations.

Planned fixes:
- Pass explicit runtime context to bridge prompt metadata:
  - `host_os` (windows/linux), `workspace_root`, `cwd`, `session_workdir`, `node_id`.
  - `log_hint` (Windows: `...\agentgate-local.err.log`; Linux: `journalctl -u agentgate.service ...`).
- Include this in "rendered prompt for CLI" logs (debug) and in structured error responses.
- Add commands/API:
  - `agentgate status` (shows config, workspace_root, log location, mode/node_id)
  - `agentgate logs --tail 100` (platform-aware)
  - `GET /internal/runtime/context`
- Ensure tool/path errors echo resolved path + OS to reduce wrong Linux-path guesses on Windows.

## 10. API / Config Changes (proposed)

### 10.1 Config mode

```toml
[cluster]
mode = "standalone" # standalone | master | node
node_id = "node-ai"
master_url = "http://100.x.x.x:8780" # node mode
join_token = "..."
node_auth_token = "..."
tailscale_only = true

[cluster.master]
can_execute = true          # master is also a node
self_node_id = "node-master"
scheduler = "least_inflight_weighted"
sticky_session = true

# optional static seed nodes (bootstrap); auto-joined nodes are added dynamically
nodes = [
  { id = "node-ai", url = "http://100.64.0.2:8780", weight = 1, max_inflight = 8, tags = ["opencode","vps"] }
]
```

### 10.2 Endpoints (internal)

- `GET /health` (existing)
- `GET /internal/cluster/info` (node id, mode, caps, version)
- `GET /internal/cluster/status` (inflight, load, queue, recent errors)
- `POST /internal/cluster/register` (node auto-join)
- `POST /internal/cluster/heartbeat` (node heartbeat / re-register)
- `GET /internal/runtime/context` (path/log context)

Master admin:
- `GET /admin/nodes`
- `POST /admin/nodes/drain`
- `POST /admin/nodes/enable`

## 11. Failure Handling

- Health check every 5-10s (HTTP `/health` + `/internal/cluster/status`).
- Mark node `degraded` on consecutive failures; `down` after threshold.
- Circuit breaker per node (open on repeated 5xx/timeouts).
- Retry policy:
  - Safe to retry before upstream stream starts.
  - Do not retry after partial streamed output unless client supports idempotent resume.
- Drain mode: stop new assignments, finish inflight.
- Master-as-node follows same health/concurrency accounting.

## 12. Token/Input Size Reduction (issue #2)

Observed: large `input_bytes` (300k+). Main causes: full transcript replay + tool schema/context growth.

Plan (priority order):

P0 (safe, config-level):
- Lower `max_history_messages` for bridge prompts.
- Lower/trim `max_prompt_chars` and `max_result_bytes`.
- Keep `max_inject` bounded and tighten `priority_tool_prefixes` per use case.
- Disable unused host MCP passthrough on nodes without need.
- Dedupe tool schemas by tool name+server.

P1 (code):
- Compress/summarize old tool results in replay (keep last N full, summarize older).
- Strip verbose metadata from historical tool outputs before replay.
- Prefer `resume_cli_sid` continuation to avoid full replay when safe.
- Add prompt budget telemetry: `raw_messages`, `rendered_messages`, `tool_schema_bytes`, `history_bytes`, `final_prompt_bytes`.

P2 (architecture):
- Session sticky routing (master) to maximize resumable CLI sessions.
- Optional per-session rolling summary memory.

## 13. Rollout Plan

Phase 0 (now):
- Stabilize single-node fixes (done local + node-ai + node-asterisk).
- Confirm no unknown tool / no too_many_tools / no raw leak.

Phase 1 (MVP master/node):
- Add `cluster.mode=node/master` config.
- Auto-join/register + heartbeat + static seed support.
- Master proxy + least-inflight + sticky by session_id.
- Master-as-node enabled.
- Tailscale-only bind/firewall docs.

Phase 2:
- Drain/maintenance controls.
- Metrics dashboard (`/admin/nodes`).
- Better parallel batch admission.

Phase 3:
- Autoscaling policy / model-aware routing.
- Shared session metadata and smarter failover.

## 14. Test Checklist

- Single-node regression: existing direct mode unchanged.
- Node auto-join: node mode startup registers on master automatically.
- Master-as-node: master receives and executes traffic when selected.
- 10 idle nodes + master: 10 independent requests distributed in parallel (no single-node bottleneck).
- Sticky session: same `session_id` stays on same node.
- Failover before first token works.
- No failover after stream started (guard).
- Node down -> removed from scheduling.
- Tailscale ACL blocks non-master access to node port.
- Tool calls / MCP (`vps_*`, agentgate shim) work through master.
- No `too_many_tools`; prompt bytes reduced by configured limits.
- Path/log context visible in status/log hints (no wrong-OS path confusion).

## 15. Open Decisions

- Bind strategy: tailnet-only vs public+firewall.
- Shared auth model for master->node (static token vs mTLS).
- Registry source of truth: static TOML + dynamic in-memory (MVP) vs SQLite persistence.
- Default for master-as-node in small deployments (`true` recommended).
- Session stickiness key when client omits session id (hash of api key + conversation fingerprint).

## 11.1 MVP Implementation Status (2026-12-08, local source)

Implemented (compile-green, no node deploy):
- src/cluster.rs: in-memory node registry, join/heartbeat/list/status, least-inflight weighted scheduler, sticky session mapping, node join/heartbeat loop function.
- src/config.rs: [cluster] config skeleton + 
ode_url.
- src/service.rs: ServiceRegistry.cluster registry.
- src/api.rs: internal endpoints POST /internal/cluster/join, POST /internal/cluster/heartbeat, GET /internal/cluster/nodes, GET /internal/cluster/status.
- src/api.rs: master-mode proxy for /v1/chat/completions (sticky + least-inflight weighted), master can execute locally, seed-node registration. Streaming passthrough via Body::from_stream.
- src/main.rs: node mode spawns join/heartbeat loop.
- Tests: cluster::tests::{selects_least_inflight_weighted, sticky_session_prefers_same_node} pass.

Remaining gaps:
- No drain/enable admin endpoints yet.
- No active health probing loop / stale-node eviction policy beyond TTL-on-read.
- No tailscale-only enforcement.
- Proxy does not yet rewrite/normalize all forwarding headers and has no retry/failover-on-first-byte.
- Session state remains local to node (sticky routing required).
