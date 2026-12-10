# Changelog — AgentGate

## 0.3.45 — 2026-12-10

### Cluster (master/node)
- Master/node MVP hardening: least-inflight weighted scheduler fed by real
  per-node inflight heartbeats, sticky sessions, streaming proxy with
  failover (incl. HTTP 429 from a full node).
- Per-node active-session cap (`cluster.max_active_sessions`, default 3):
  a full node rejects new work with a clear message and the master fails
  over to another node.
- Model-disable propagation: when a node disables a model (quota
  exhausted / unavailable / deprecated), it notifies the master
  (`POST /internal/cluster/model-disabled`); the master records it
  (visible in `GET /internal/cluster/status` → `disabled_models`) and
  broadcasts it to all other nodes, which apply it to their persisted
  quota state — no node keeps calling a dead model.
- Quota cooldown shortened from 12h to 600s (upstream free limits reset
  within minutes); deprecated/no-route models stay disabled longer.
  Re-enable anytime with `agentgate modelfree enable`.

### Reliability / failover
- `provider.no-route` / “Model unavailable: …” errors are now detected and
  fail over **directly** to `opencode/9router/free-forever` (single
  attempt) while disabling the failing model; previously this error form
  surfaced terminally because it matched no unavailable-pattern.
- Invalid stream events (malformed upstream SSE): separate failover
  budget, suppression decoupled from quota candidacy, and bounded
  same-model retries on the native path — these no longer surface as
  `⚠️ provider emitted an invalid stream event` while recovery is
  available.
- Orphan cleanup: if a client disconnects mid-stream, the bridge session
  is now reliably closed (drop guard) instead of leaving the CLI child
  generating upstream.
- Deprecated-model detection (`has been deprecated`) now disables and
  fails over automatically (e.g. `tinsel-alpha-free` → replacement);
  `opencode/flint-40b-free` removed from the shipped model list.

### Token saver / prompt rendering
- Bounded rendered prompts: history window 12, prompt budget 24.000 bytes,
  per-part clip 8.192 bytes (configurable via `[limits]`/`[bridge.limits]`
  and `AGENTGATE_MAX_*` env vars).
- Pinned blocks that survive window truncation: original user task,
  client system prompt (now forwarded instead of stripped, clipped to
  8.192 bytes), a compact path-history index (≤2.048 bytes), and a
  `[session_history]` pointer to the full on-disk conversation file so
  the model can search older context itself when needed.
- Runtime note + stale-claim scrub: earlier assistant messages falsely
  claiming “no local exec tool” are replaced during rendering, and the
  prompt states the authoritative tool list (including ExecCommand
  parameter guidance: no `workdir` parameter, no `&&` chaining on
  PowerShell 5.1, use absolute paths).
- Multi-line prompts on the native path now go through stdin instead of a
  CLI argument (Windows `.cmd` shim truncated them at the first newline).

### Bridge / MCP fixes
- **Shim tools-file loader bug**: the `mcp-shim` loader only read the
  inline `AGENTGATE_SHIM_TOOLS` env var while all config builders pass
  `AGENTGATE_SHIM_TOOLS_FILE`; the shim exited code 1, opencode reported
  “mcp connect failed server=agentgate”, and bridged client tools
  (ExecCommand/Read/Glob/…) never reached the model. The loader now falls
  back to the file.
- Free-model detection refresh (incl. `big-pickle`) at startup and every
  12h watcher tick; config `models=` lists updated accordingly.
- Dynamic workspace context: client-provided `cwd`/`workspace_root` are
  honoured in the injected runtime context (defaults to the workspace,
  not the temp session folder).

### Observability
- `token.input` logged before each request and `token.output`/`run.end`
  after (including error/timeout paths), with estimated token counts and
  duration; timeout logs now carry both the attempted and originally
  requested model.

### Ops
- Local Windows node can auto-start at logon via Scheduled Task
  `AgentGate-Node-Local` (`start-agentgate-node.ps1` + node config).
- MCP orphan watchdog env (`AGENTGATE_MCP_ORPHAN_*`) documented in the
  example config; systemd drop-in used on the Linux nodes.

Note: the 0.3.43 GitHub release was replaced by this release; older
releases (≤0.3.25) remain available for reference.
