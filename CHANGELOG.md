# Changelog — AgentGate

## 0.3.80 — 2026-12-16

### Parser: recover bracket-style textual tool calls instead of leaking raw
- Textual tool calls emitted as `[Edit]` + JSON payload lines (plus
  an optional trailing `,{...}` reason object) leaked verbatim as
  assistant content: recovery was single-line function-call style,
  and the scrub gate only triggered on `[tool_call`-style markers.
- The JSON text-part path now accumulates brace-balanced JSON
  payloads after bracket tool headers and recovers them into
  structured ToolCalls; unrecoverable bracket blocks are stripped
  by the scrub backstop (surrounding prose preserved).
- Tests: 208 lib tests pass (2 new bracket recovery/scrub tests).

## 0.3.79 — 2026-12-16

### Gateway: consult session pin in stream pre-turn reroute
- The stream pre-turn reroute block in `service.rs` previously jumped
  straight to `9router/free-forever` (quota-disabled path) or the
  free-pool LB pick (`free_policy` path, still enabled by
  `reroute_free_models=true` in older node configs) without ever
  consulting the session's pinned effective model — so pins recorded
  by the 0.3.78 fix were still bypassed and turns kept rotating
  models. The block now prefers a healthy pinned model first
  (`model.pin.preferred`), falling back to the existing paths.
- Verified live on 0.3.78 before this fix: small/tool/large turns
  complete without hangs; a disconnect-orphaned tool-call hold now
  logs `bridge.tool_call.channel_closed` via the sweep and its
  pending entry is cleaned (0.3.76 behavior confirmed).
- Tests: 206 lib tests pass.

## 0.3.78 — 2026-12-16

### Gateway: record effective-model pin on disconnect-after-output endings
- Stream pin recording no longer requires a clean stream end: when a
  stream produced tool-calls or consumed tokens, the effective model
  is pinned even if the ending recorded a usage error (the normal ACP
  pattern, where the client disconnects after receiving tool_calls
  to execute them). Previously pins were almost never recorded for
  teammate traffic (`model.pin.preferred` stayed 0), so every turn
  cold-started on the requested model again.
- Root-cause analysis: `reports/CONTEXT-LOSS-INVESTIGATION.md`.
- Tests: 206 lib tests pass (1 new pin-predicate test).

## 0.3.77 — 2026-12-16

### Portal: Add Provider from 9router catalog
- New admin endpoint `GET /admin/9router-catalog` proxies the
  9router `/v1/models` catalog server-side (key from
  `NINEROUTER_API_KEY` env file, never returned to the browser),
  grouped by model-id prefix with counts and model lists.
- Portal Providers page gains an "Add from 9router" panel: groups
  are listed with counts/samples, and adding one creates provider
  `9router-<prefix>` (HTTP OpenAI-compatible,
  `api_key_env=NINEROUTER_API_KEY`) via the existing providers API.
- Docs: `reports/9ROUTER-ENDPOINTS.md` (verified catalog),
  `reports/OPENCODE-API-INVESTIGATION.md` (opencode api server-mode
  evaluation; hybrid recommendation).
- Tests: 205 lib tests pass (1 new grouping test); local smoke
  verified catalog fetch and add-provider round-trip.

## 0.3.76 — 2026-12-16

### Fix stream-mode tool-call hold orphan (client hang)
- Tool-call holds now run as independent waiter tasks decoupled from
  the MCP handler lifetime: a client/session disconnect no longer
  cancels a hold silently — it resolves, times out (logged), or
  closes with a logged `channel_closed` outcome, and its
  `pending_calls` entry is always cleaned up.
- The cleanup loop sweeps orphaned `pending_calls` whose issuing
  session is gone (logged `bridge.tool_call.orphaned`) and reports
  the pending count.
- `/_bridge/resolve` answers `session_gone` (logged) instead of the
  misleading `tool_already_resolved` when the issuing session was
  torn down; dead-receiver resolutions are logged.
- Root cause: `reports/STREAM-HOLD-ORPHAN-ROOTCAUSE.md` (the
  2026-12-16 Grep hang incident).
- Tests: 204 lib tests pass (3 new hold/sweep regressions).

## 0.3.75 — 2026-12-15

### Effective-model pinning + fail-fast terminal errors + producer guard
- Session effective-model pinning: the last successful model per
  session is remembered (bounded store: cap 512, TTL 1h) and preferred
  over the load-balancer pick when the requested model is
  quota-disabled, so consecutive turns stay on the same model and
  `ses_` resume + delta prompts can engage instead of alternating
  original↔free-forever every turn. Pins record on successful stream
  completion and non-stream bridge success.
- Fail-fast terminal stream errors: when the internal failover chain
  ends with no meaningful output, the last captured provider error is
  surfaced immediately as a terminal `RunEvent::Error`
  (`no_meaningful_output`) instead of leaving the API layer to burn
  the 90s+120s first-token timers (the 210s silence incident).
- Continuation producer guard: `wait_for_continuation` returns an
  error (triggering replay fallback) without touching the child when
  the event receiver was already taken by the stream loop, and
  keep_alive sessions preserve their live CLI child instead of
  killing it after a continuation timeout.
- Analysis docs: `reports/STREAM_CONTINUATION_ANALYSIS.md`,
  `reports/VERIFY-CONTINUATION-KILL.md`,
  `reports/STREAM_TERMINAL_ERROR_FIX.md`.
- Tests: 201 lib tests pass (2 new: pin store TTL/cap eviction,
  reroute prefers pinned effective model).

## 0.3.74 — 2026-12-15

### Parser: recover textual tool calls from JSON text parts (raw-leak fix)
- The OpenCode JSONL `text` part path only scrubbed leaked tool-call
  lines (dropping them) and never ran recovery, so model-emitted
  textual calls like `agentgate_Glob({"pattern":"/market.kt"})`
  either leaked as raw assistant text or vanished without executing.
  The text branch now recovers each line via
  `try_recover_tool_call` (which strips `agentgate_`/`agentgate__`
  MCP namespace prefixes and resolves canonical registered names)
  into structured `ToolCalls`, emitting the remaining prose as text
  in order. Malformed lines remain suppressed (defense in depth).
  Verified by new unit test over a JSON text part containing prose
  plus two `agentgate_Glob(...)` lines.

## 0.3.73 — 2026-12-15

### Bridge tool-call holds: TTL aligned to 600s + wait observability
- Template `call_ttl_secs` raised 120 → 600 to match the code default
  (`default_600`). Long client tools (e.g. Grep over large trees)
  previously expired at 120s despite the shim keepalive (the hold
  ticker only logs; it never extended the deadline), causing
  timeout/retry loops that looked like the teammate was stuck on a
  tool. Shim idle (900s) already outlasts the new TTL.
- Hold/resolve/timeout logs now carry `tool` and `waited_ms` on both
  hold paths (shim `hold_tool_call` and `execute_tool`), so stuck or
  slow tools are diagnosable from the journal alone. Node configs
  should set `call_ttl_secs = 600` under `[bridge]` (deploy updated
  live configs accordingly).

## 0.3.72 — 2026-12-15

### Stop healthy-model rotation (ses_ resume can engage) + portal session UX
- `reroute_model_for_quota_with_session` no longer rotates healthy free
  models to a random other free model every turn (the former
  `free_policy` branch). Reroute now happens only when the requested
  model is quota-disabled; mid-stream single failover to
  `opencode/9router/free-forever` is unchanged. Measured before the
  fix: ~98% of consecutive same-session turns changed model, which
  evicted the stored CLI session every time and forced full replay
  (avg ~37KB prompt/turn on asterisk). Healthy models now stay pinned
  across turns so `ses_` resume + delta prompts can engage.
- Portal: expired/missing sessions on admin pages now show a clear
  “Sesi berakhir atau belum login — silakan masuk kembali” notice and
  return to the login page instead of dumping the raw backend 403;
  dev-skip warns that Admin pages require a login session. Traffic
  table timestamps now carry millisecond precision.

## 0.3.71 — 2026-12-15

### Providers populated in portal + resume-fallback content safety + traffic table
- Gateway admin `list_providers` now merges config providers
  (`agentgate.toml [[provider]]`) with gateway-store providers
  (dedup by id, gateway wins; type normalized to cli/http; `enabled`
  from config; `source` = gateway|config; secrets never emitted), so
  the portal Providers page populates on master where providers live
  in config, not in `gateway.json`.
- Resume safety: after spawning, the provider recomputes effective
  resume state by comparing the session's captured CLI session id
  against the requested one. A fresh fallback spawn (resume failed
  in the factory) now renders the full history instead of a delta
  tail a fresh CLI session cannot contextualize; logged as
  `bridge.cli_session.resume_failed_fallback`.
- Portal traffic page: canvas paint colors are literal palette values
  (CSS `var()` is invalid for canvas styles and rendered the whole
  animation black-on-dark), the animation loop is single-chain
  guarded, and a live outbound table (Waktu/Event/Tujuan/Model/
  Session/Detail, newest-first capped at 100) records every routing
  event including `http-failover` shown as 9router (master failover).

## 0.3.70 — 2026-12-15

### Portal UI redesign + gateway admin accepts portal session cookie
- Portal frontend redesigned as a dark glassmorphism single-file UI
  (AionUI skills): polished login page, richer node/provider cards with
  loading/empty/error states, responsive grid.
- Traffic animation fixed: the old loop iterated `Map.forEach` as
  `(value, index, array)`, producing NaN angles so node circles never
  drew. Nodes now get stable sorted angles, SSE node records merge
  instead of being overwritten by partial event payloads, and packets
  travel master↔node with per-event-type coloring/flashes.
- Providers page now populates: `gateway::admin::authorize` accepts a
  valid portal session cookie (`ag_portal`, scopes admin/*) in addition
  to Bearer admin keys (fail-closed otherwise), so portal-originated
  admin calls authenticate; keys list shape `{keys,total}` unwrapped
  in the UI. Providers render as cards (type/enabled/models/details).

## 0.3.69 — 2026-12-14

### Fix node5 restart flap: procps `kill` mis-parse self-SIGTERM
- Root cause (strace-verified on node5): session close issued the
  process-group kill by shelling out to `/usr/bin/kill -TERM -<pgid>`.
  Debian 11's procps-ng 3.3.17 `kill` mis-parses the negative-pgid
  argument and issues `kill(0, SIGTERM)` instead — signaling the
  caller's whole process group. The `kill` child inherits agentgate's
  pgid, so every bridge session close SIGTERMed the gateway itself
  (~2ms after close; 30 restarts in 100 minutes under traffic, healed
  only by systemd `Restart=always`). Asterisk (procps-ng 4.0.4) parses
  correctly and never flapped.
- `kill_process_group_safely` now signals via `libc::kill(-pgid, sig)`
  directly (no external binary, no parser), keeping the existing
  own-group-leader guard. The MCP orphan watchdog's unguarded
  `kill -TERM -<pid>` site gets the same guarded libc treatment.
  Regression test spawns a child in its own pgid and asserts the group
  kill terms it without signaling the test process.

## 0.3.68 — 2026-12-14

### Portal dashboard backend + session-resume fix + quota error leak fix
- **Portal** (`/portal`, `/auth/login|logout|me`, SSE
  `/internal/cluster/events`, update-all orchestrator
  `POST /internal/cluster/update-all[/cancel]`): admin-key login with
  bounded sessions (`ag_portal` cookie, 12h TTL, cap 128), cookie-or-cluster
  auth with CSRF on cookie mutations, initial `node-snapshot` + routing
  event hooks (`selected`/`retry`/`http-failover`/`precommit-reject`/
  `quota-notice`). Update-all accepts the portal JSON format
  `{version, artifacts:{platform: base64}}` and the raw-binary +
  `x-update-version` format; sequential per-node push with cooperative
  cancel; Windows nodes report `manual_action_required` (staged `.new`).
- **Session resume actually engages**: `--session ses_…` resume was gated
  on `keep_alive`, but one-shot `opencode run` children exit every turn, so
  live clusters measured `resumed_cli=true` 0/216 turns. Capture is now
  independent of `keep_alive`, stored with the model it was captured under
  (bounded: 6h TTL, cap 512 with oldest-first eviction), and a quota
  reroute only invalidates the stored session when the target model
  differs — steady-state failover to the same target keeps resume.
  Streaming capture now logs `bridge.cli_session.captured`.
- **Quota-disabled errors no longer leak to clients**: forwarded streaming
  requests for a model the node knows is quota-disabled now fail as HTTP
  429 before any SSE bytes (previously an SSE error event raced the
  master's pre-commit buffer behind the early role chunk and reached the
  user). The master pre-commit classifier also treats the early
  role-only chunk as keepalive, so in-stream quota errors are reliably
  rejected and retried elsewhere.
- Removed dead global pending-chain CLI-session registrations that stored
  the agentgate session id (not `ses_…`) into a map nothing read.

## 0.3.67 — 2026-12-14

### Session longevity: capture CLI session id in the stdout reader
- The opencode bridge stdout reader now captures the CLI `ses_…` id
  from every event into the shared cell. Previously capture only
  happened inside `wait_for_completion` consumers, which the
  streaming path bypasses — so `cli_session_id()` after a streamed
  turn was still `None`, the remembered id was wiped each turn, and
  every HTTP round-trip cold-spawned a new CLI session (measured on
  local-pc: 15 one-second muse-ember sessions/day, cache_read=0,
  vs direct-CLI long sessions at ~97% prompt-cache reads).
- With capture fixed, the 0.3.66 capture-after-stream + TTL-touch
  reuse logic can actually resume the same CLI conversation across
  turns. Memory bounds unchanged (cap 4, TTL from keep_alive,
  eviction closes child trees).

## 0.3.66 — 2026-12-14

### Bridge session longevity: true resume reuse + quota probe suppression
- Root cause of cold spawns: the streaming bridge path captured the
  CLI session id **before** consuming events (always `None` for fresh
  spawns) and wiped the remembered id every turn, forcing a cold CLI
  spawn with full system/tool/window overhead per HTTP round-trip
  (measured: 15 one-second sessions/day on local-pc muse-ember,
  `tokens_cache_read=0`, vs direct-CLI long sessions at ~97% cache).
  Capture now happens after the stream completes successfully.
- Reused persistent sessions refresh their TTL timestamp, so an
  actively-used conversation is not evicted mid-flight; the existing
  bounds are unchanged (cap `AGENTGATE_MAX_PERSISTENT_SESSIONS`
  default 4, TTL from `keep_alive`, LRU/TTL eviction closes the child
  tree via the guarded group kill).
- Quota probe suppression: native, bridge, and streaming paths now
  fail fast from quota state when the target model is still
  quota-disabled (after the existing free-pool reroute attempt for
  direct requests), instead of spawning upstream to rediscover the
  exhaustion. Forwarded cluster requests surface the quota error
  immediately so the master pre-commit buffer can retry elsewhere
  without burning an upstream call.
- `keep_alive` enablement now uses the parsed
  `is_keep_alive()` semantics in all paths (was `is_some()`).
- Verified on Windows and WSL-Linux (check --all-targets + 172 lib
  tests) before tagging.

## 0.3.65 — 2026-12-14

### Routing failover hardening + raw tool-echo recovery
- Master proxy now buffers the prefix of streamed worker responses
  (16 KB / 30 s total deadline, keepalives do not count as meaningful):
  a quota/provider error detected before any meaningful byte was
  flushed to the client is returned as a pre-commit failure so the
  master retries the same model on another node, then falls through
  to the master HTTP 9router failover. Meaningful content flushes the
  buffer once and chains the rest of the stream unchanged.
- Master attempt bound now follows the registered node count
  (min 3) instead of a fixed 3, so a fourth healthy node is tried
  before changing models.
- Sticky sessions pointing at a node are reset when that node reports
  a model-disabled notice, so the next request re-pins to a healthy
  node instead of burning its first attempt on the quota-dead one.
- Parser recovery: free-model text shaped like `Name({...})` whose
  name resolves to a registered/builtin tool is converted into a
  structured `tool_calls` event instead of leaking as raw content;
  the stateless scrub backstop gained the same function-call shape.
- Verified on Windows and WSL-Linux (check --all-targets + 171 lib
  tests) before tagging.

## 0.3.64 — 2026-12-12

### P0 token reduction: history window + tool cap on HTTP paths
- HTTP execution (stream and non-stream, including the cluster
  master's 9router quota failover) now applies the configured
  `limits.max_history_messages` window (default 12) before the
  request leaves the gateway, mirroring the CLI render-time
  semantics: leading System messages kept, start snapped back over
  orphan Tool results, extended to the latest genuine user
  instruction within a bounded cap. Previously these paths forwarded
  the client's full history (240+ messages / 400–670 KB observed).
- HTTP-bound tool definitions are capped to `limits.max_inject`
  (default 64) with `priority_tool_prefixes` tools kept first,
  matching the bridge free-model precedent; drops are logged as
  `http.payload_windowed`. CLI/bridge render paths are unchanged.
- Verified on Windows and WSL-Linux (`cargo check --all-targets` +
  `cargo test --lib`, 170 tests) before tagging.

## 0.3.63 — 2026-12-12

### Hotfix: missing `Self::` on unix-only pgid helper broke Linux/macOS builds
- `process_group_id_for_pid` in `sweep_orphan_pids_on_startup` was
  called unqualified inside a `#[cfg(unix)]` block (E0425 on
  Linux/macOS CI; invisible to Windows check). Now `Self::`-qualified.
  Verified with a local WSL `cargo check --all-targets` +
  `cargo test --lib` before tagging.

## 0.3.62 — 2026-12-12

### Hotfix: Linux build broke on undeclared `nix` dependency
- 0.3.61's orphan-sweep guards imported `nix::unistd::getpgid`, but
  `nix` is not a direct dependency — Linux CI failed while Windows
  check stayed green (cfg'd out). Replaced with `libc::getpgid` /
  `libc::getpgrp` (already used elsewhere in the codebase).

## 0.3.61 — 2026-12-12

### Startup orphan sweep + process-group isolation for all CLI spawns
- Every CLI spawn path now uses `process_group(0)` (native provider,
  ollama CLI, bridge sessions, stdio shim), so a child's `kill(0)`
  can never reach the gateway's own process group.
- Bridge spawn registers the child pid as a tracked orphan
  (`register_orphan_pid`), and serve startup now actually sweeps:
  tracked pids from a previous instance (with self / own-process-group
  guards) plus a `/proc` scan that kills ppid=1 opencode trees whose
  cwd belongs to a past agentgate session workdir. The standalone
  `opencode serve --service` daemon is explicitly skipped on both
  Unix (args check) and Windows (command-line check).
- Windows caveat: the wmic CSV parsing in the scan sweep is
  conservative (pid often parses to 0 → no-op); the tracked-pid
  sweep (`taskkill /T`) remains the effective Windows cleanup.
- Live motivation: node5 carried a ~1 GB orphaned opencode daemon
  and repeated SIGTERM flaps; main-process RSS itself was flat
  (12–52 MB) on all nodes — the leak was child trees only.
- 168 lib tests pass (2 new orphan-sweep tests).

## 0.3.60 — 2026-12-12

### Hotfix: serve startup must register HTTP providers as HTTP
- The `serve` provider loop in `main.rs` CLI-registered every
  `[[provider]]` entry, ignoring the HTTP branch in
  `register_configured`. HTTP providers from `agentgate.toml`
  (9router, nvidia) therefore never registered at startup
  (`provider_unavailable`, bogus CLI entry). The loop now branches
  on `type = "http_openai_compatible"` like `register_configured`.
- 166 lib tests pass; live-verified on node-ai (provider registers at
  startup, master HTTP failover executes against local 9router).

## 0.3.59 — 2026-12-12

### Hotfix: HTTP catalog ids must win over the legacy alias table
- `provider_for_model` now exact-matches the raw model id against
  registered HTTP catalogs before alias resolution. Live configs alias
  `9router/free_forever` to the CLI `opencode/9router/free-forever`,
  which sent 0.3.58 master HTTP failovers down the CLI path
  (`No chat_cmd defined for provider 9router`). 166 lib tests pass.

## 0.3.58 — 2026-12-12

### Hotfix: master HTTP failover fell through to "all cluster nodes failed"
- 0.3.57's `master_http_fallthrough` branch exited the cluster block
  into the legacy tail, returning `502 all cluster nodes failed`
  instead of executing the HTTP failover locally. The tail now only
  runs when not falling through; live-verified on node-ai with a model
  quota-disabled on every node.

## 0.3.57 — 2026-12-12

### Cluster failover: master executes HTTP 9router failover
- New `[cluster.master] quota_failover_mode = "http"`: workers only ever
  serve models that are healthy on their node. When every tried node
  surfaces quota/no-route for the original model, the master executes
  the failover itself over HTTP against an OpenAI-compatible 9router
  provider — once, no pool looping, no CLI degrade on a worker.
- `quota_failover_provider` / `quota_failover_model` select the target
  (default `9router` / `9router/free-forever`; upstream model is the
  part after the provider prefix).
- The HTTP provider is configured via `agentgate.toml`
  (`[[provider]] type = "http_openai_compatible"`, key from
  `api_key_env`); when not registered, the master lazily registers the
  same provider from `opencode.json` (`provider.9router` baseURL +
  apiKey). If neither exists it logs
  `cluster.master_http_failover.unavailable` and falls back to the
  legacy worker degrade.
- Explicitly pinned HTTP providers now keep their model id verbatim in
  the local execution path (legacy alias table no longer remaps
  `9router/free-forever` back to the CLI opencode provider).
- Default mode (`""`/`"node"`) is unchanged legacy behaviour.
- 165 lib tests pass (4 new: config parse, opencode.json provider
  parse, 9router HTTP resolution/upstream stripping, failover plan).

## 0.3.56 — 2026-12-12

### Session-id matching (choice A) + process-group kill guard
- The fallback auto session id is now derived from a stable anchor
  (model + caller identity + first message + first non-system message)
  instead of the whole pre-assistant prefix, so every turn of the same
  conversation matches the same session id and keeps its CLI context
  even when the client never sends `session_id`. Different chats still
  differ by their opening user message; clients needing isolation
  should send an explicit `session_id` / `x-session-id`.
- Bridge session cleanup (`close()` and wait paths in the
  opencode/gemini/claude/ollama providers) now verifies the target
  process group before signalling it: the group signal is skipped
  unless the child is its group leader and the group is not
  agentgate's own. Live journals showed the gateway receiving SIGTERM
  within milliseconds of orphan-guard session closes (a child sharing
  the gateway's group, or forwarding `kill(0, SIGTERM)`), which — with
  systemd `Restart=on-failure` — left node5 permanently dead. Nodes
  should use `Restart=always`.
- 161 lib tests pass (3 new auto-session-id tests).

## 0.3.55 — 2026-12-11

### Cluster routing: per-node model state (master-managed rotation)
- Every node now reports its currently quota-disabled models on
  `join` and on each `heartbeat`, so the master keeps an accurate
  per-node view (`GET /internal/cluster/nodes` →
  `nodes[].disabled_models`) and routes the requested model to a node
  where it is still active.
- The master no longer broadcasts a disable to every node. A quota or
  no-route failure only marks the model disabled on the node that hit
  it; other nodes keep serving the model while it is active there.
- Model keys are normalized (strip `agg/`, lowercase, tolerate missing
  provider prefix) on both the report and the routing side, fixing
  misses when clients send `agg/opencode/...` but workers report the
  bare id (or vice versa).
- Per-node state is updated even when another node already reported a
  longer cooldown, so a second node's failure is never lost.
- If no node still has the original model, the master retries
  `opencode/9router/free-forever` on a healthy node.

## 0.3.53 — 2026-12-11

### Cluster routing: master-managed model rotation and failover
- The master now intelligently routes requests to nodes where the requested model is active and not quota-disabled. This prevents the master from attempting to use a model on a node that is known to have it disabled due to quota exhaustion.
- If all nodes with the original model are found to be quota-disabled, the master will attempt to failover the request to `opencode/9router/free-forever` on any healthy node, ensuring a fallback is available.
- This enhances the cluster's resilience against `provider_error: Free usage limit reached` by leveraging the `ModelDisabledNotice` mechanism to inform master routing decisions.

## 0.3.52 — 2026-12-11

### Context-exceeded recovery (resumed CLI sessions)
- Upstream `context_exceeded` errors (a resumed opencode CLI session that
  accumulated past the model limit, or a native request carrying the
  client's full history) are now recovered automatically instead of
  surfacing as a terminal warning: native path shrinks the history
  (system + first user instruction + last 16) and retries once; bridge
  paths clear the CLI session chain and retry once on a fresh session
  with the bounded full replay. Streaming retries only when no
  meaningful output was emitted yet.
- Forced-fresh CLI sessions on retry go through the existing
  closed-channel kill path, so no orphan CLI processes are left behind.

## 0.3.51 — 2026-12-11

### Fix: streaming cluster requests blocked by quota no-spawn guard
- Regression in 0.3.50: the streaming preemptive reroute was skipped for
  cluster-proxied requests, but the no-spawn guard below it still
  returned `quota_exceeded: ... is quota-disabled and no healthy free
  alternative is available` instantly whenever the requested model was
  locally quota-disabled — even though healthy alternatives existed.
  The guard is now subject to the same `quota_failover_allowed` check:
  cluster first attempts actually try the requested model, and the
  in-stream free-forever failover remains the safety net.

## 0.3.50 — 2026-12-11

### Streaming: first-token timeout retry
- When an opencode provider stream produces no event within the
  first-token budget (90s first attempt / 120s retry for remote opencode;
  configured budget unchanged for other providers), the stream is now
  retried once on a fresh CLI session — switching to
  `opencode/9router/free-forever` unless already there — instead of
  ending the turn after one long silence. The hung CLI child is killed
  via the existing closed-channel drop path. Previously this surfaced as
  a terminal warning with no recovery attempt.

### Cluster routing: quota errors surface to the master for cross-node retry
- Non-streaming requests proxied by the master now surface
  quota/unavailable errors instead of degrading locally to free-forever
  on the first node; the master retries the same model on another node
  and only its final attempt allows the node to degrade
  (`x-agentgate-allow-failover`), preserving an answer.
- Streaming requests keep the in-node failover as a safety net (a
  committed SSE stream cannot be retried on another node) but skip the
  preemptive reroute on cluster attempts so the requested model is
  actually tried on that node first.

## 0.3.49 — 2026-12-11

### Token saver: instruction protection + client-cleared results
- The latest genuine user instruction inside the window is now protected
  from budget eviction (its clip cost is reserved up front and it is
  rendered separately if it falls in the evicted zone). Previously giant
  tool results could pack it out entirely, leaving the model with no task
  at all ("empty memory" greetings mid-task).
- The `[user task]` pin is suppressed when a genuine instruction survives
  inside the window (it is protected there instead of duplicated by a
  stale pin).
- Tool results the client replaced with `[Tool result cleared]` are
  rendered with an explicit annotation (output unavailable here; re-run
  narrowly) instead of a bare placeholder the model misreads.
- Runtime note: process large CSV/log files via ExecCommand scripts
  rather than reading them whole, quote paths containing spaces, match
  filter values semantically (no vs false/0) after inspecting distinct
  values, and never use the session state file as a data source.

## 0.3.48 — 2026-12-11

### Token saver: marked head+tail truncation for tool outputs
- Tool results and tool-call arguments are now clipped head+tail with an
  explicit `[truncated N bytes in middle]` marker (per-part cap raised
  8192 → 16384, still bounded by the total prompt budget). Previously a
  plain prefix cut made large file reads look syntactically broken (cut
  mid-function, closing braces missing), causing models to dump entire
  files back as raw text instead of using Edit/Write tools; the tail
  (closing structure) is now preserved and the cut is labeled.
- Runtime note now tells models a marked truncation does not mean the
  file is broken: re-read specific ranges instead of rewriting whole
  files, and never paste entire file contents into a reply.

## 0.3.47 — 2026-12-11

### Token saver: turn-aware history window
- The rendered history window no longer cuts raw last-N messages blindly: it
  never starts on an orphan tool result and extends (bounded) to include
  the latest genuine user instruction, so the current tool exchange stays
  intact instead of leaving the model to guess the next step.
- The `[user task]` pin now carries the **latest** dropped user instruction
  (skipping AionUI compaction summaries) instead of the first one, which in
  long multi-task sessions revived stale tasks.
- New `[recent actions before window]` block lists the last 8 tool
  executions from before the window so the model can see which steps are
  already done instead of restarting or inventing progress.
- Runtime note now forbids simulated `[assistant]`/`[user]` dialogue and
  claiming results without a preceding tool result (the "Panggilan
  paralel:" echo failure mode).
- Fixed pre-existing compile breakage in
  `tests/bridge_session_registration_test.rs` (`with_bridge` /
  `build_cli_provider` gained a `RuntimeContext` parameter), which was
  failing CI `cargo check`; aligned its system-message assertion with the
  deliberate system-forwarding pin.

### Cluster: master-push binary update (tanpa SSH)
- New node endpoints `POST /internal/cluster/update-binary` and
  `POST /internal/cluster/rollback-binary`: sha256-verified staged
  replacement (pre-swap `--version` check, `<exe>.bak-<version>` backup,
  atomic rename on Linux, `<exe>.new` staging on Windows), then exit(75)
  so the supervisor (systemd `Restart=on-failure` / NSSM) relaunches the
  new binary.
- New master endpoints `POST /internal/cluster/nodes/:id/update-binary`
  and `.../rollback-binary`: drain → wait inflight 0 → push → wait for
  rejoin with the expected version (registry heartbeat) → undrain.
  Failures leave the node drained with a Conflict explaining recovery.
- Gated by cluster token by default (`cluster.allow_binary_update`
  explicit opt-out/in); master self-update via cluster is rejected.
  Operator flow is a single curl upload of the release binary to the
  master — no per-node SSH needed for subsequent updates.

## 0.3.46 — 2026-12-11

### Linux binary: static musl (no glibc requirement)
- The Linux x86_64 release asset is now a fully static musl (static-pie)
  binary: it runs on old-glibc hosts such as Debian 11 / Proxmox VE 7
  (`GLIBC_2.34 not found` on those hosts is fixed). CI verifies the artifact
  has no `PT_INTERP` segment and smoke-runs it. Linux ARM64 remains a
  dynamic glibc build (≤ 2.35, i.e. Debian 12+) for now.

### `agentgate init` and config defaults aligned with the current deployment
- `agentgate init` template refreshed: token-saver limits 64/256 in both
  `[limits]` and `[bridge.limits]` with `priority_tool_prefixes`, bridge MCP
  passthrough enabled (`passthrough_host_mcp`, `emit_unregistered_tools`,
  `allow_client_mcp`, `reroute_free_models`), request timeout 300s, a
  `[cluster]` skeleton (standalone default with commented node/master
  examples), documented `[quota]` defaults (600s cooldown), and the current
  opencode free-model seed list (`flint-40b-free` removed).
- Code defaults for `[limits]` aligned to 64/256 so configs without a
  `[limits]` section no longer silently hide bridged client tools.
- `init` now honors an explicit `--config` path (previously ignored) and
  prints the path actually written; `serve`/`models`/`test`/`spike-bridge`
  help text completed. `agentgate.example.toml` gained matching
  `[bridge]`/`[limits]`/`[cluster]` sections.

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
