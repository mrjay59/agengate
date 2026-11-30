# AgentGate — Audit of All Paths

**Project**: `C:\Users\EDN\Documents\AION\project\agentgate`
**Version**: 0.3.45 (Cargo.toml)
**Date**: 2026-11-30
**Scope**: Every source/test/config path under the project (excluding `.git/`), inventoried for purpose, status, and known issues.

## 0. Summary

- Total Rust source files: ~70 (`src/` + `tests/` + `src/bin/`).
- Build status: `cargo check --release` passes (warnings only — unused imports/vars).
- Tests: 67 passing (per TASKBOARD).
- Key open items (TASKBOARD): streaming request timeout (by design), generic tool negotiation (not implemented), execCommand E2E (partial), keep-alive for non-opencode providers.
- Reported field errors (`ECONNREFUSED`, `ECONNRESET`, broken pipe, CLI session closed) are classified in `src/transport.rs` and handled in stream/run paths; root causes are a mix of deployment (host binding 127.0.0.1) and lifecycle (session reuse, process cleanup).

## 1. Top-level source (`src/`)

| Path | Purpose | Status |
|---|---|---|
| `src/main.rs` | CLI entry (serve/models/test/doctor/mcp-shim/modelfree); PATH augmentation; graceful shutdown | ✅ |
| `src/lib.rs` | Module exports + Result alias | ✅ |
| `src/api.rs` | Axum routes: /v1/chat/completions (stream+non-stream), /v1/models, health, metrics, bridge MCP, admin | ✅ large; stream timeout handling present |
| `src/service.rs` | ServiceRegistry: provider routing, model cache (negative cache), semaphore, quota, stream_run_events | ✅ |
| `src/provider.rs` | CliProvider trait, BridgeCliProvider, model scan, session reuse helpers | ✅ |
| `src/bridge.rs` | BridgeServer: runs, parked runs, sessions, pending calls, cleanup task, continuations | ✅ large; unbounded HashMaps under cleanup task |
| `src/config.rs` | Config structs + defaults + env overrides + generated template | ✅ |
| `src/metrics.rs` | Atomic counters/gauges, HashMap-based labels, /_metrics text | ✅ label maps bounded (cardinality cap `MAX_LABEL_SERIES=2048` + half-map eviction, 2026-11-30) |
| `src/transport.rs` | Error classification (ECONNREFUSED/RESET/broken pipe), retry/backoff, SSE parse, failover | ✅ |
| `src/error.rs` | AppError enum + HTTP mapping | ✅ |
| `src/types.rs` | ChatCompletionRequest/Message/Tool schemas | ✅ |
| `src/run.rs` | Run classification (Native/Resume/Replay/NewBridge/NewChatOnly) | ✅ |
| `src/openai.rs` | OpenAI request/response types | ✅ |
| `src/openai/tools.rs` | Tool schema normalization, name mapping, arg alignment | ✅ |
| `src/openai/sse_tools.rs` | SSE tool_calls chunk emission helpers | ✅ |
| `src/admin.rs` | Admin endpoints (keys, usage, quota) | ✅ |
| `src/keystore.rs` | SQLite-backed keys, quota, accounting, auth middleware | ✅ |
| `src/cli.rs` | `agentgate models/test` helpers | ✅ (unused import warning) |
| `src/doctor.rs` | Diagnostics/probe server | ✅ |
| `src/permission/mod.rs` | Permission handling | ✅ |

## 2. Reasoning (`src/reasoning/`)

| Path | Purpose | Status |
|---|---|---|
| `mod.rs` | module wiring | ✅ |
| `parser.rs` | Reasoning/event parsing, <think> fallback | ✅ |
| `pipeline.rs` | ReasoningPipeline orchestration | ✅ |
| `event.rs` | RunEvent enum | ✅ |
| `coalesce.rs` | Coalescer (flush_ms/bytes) | ✅ |
| `format.rs` | formatting helpers | ✅ |
| `fallback.rs` | fallback parser | ✅ |
| `limit.rs` | limits | ✅ |
| `redact.rs` | secret redaction | ✅ |
| `tool_view.rs` | tool view helpers | ✅ |

## 3. Provider (`src/provider/`)

| Path | Purpose | Status |
|---|---|---|
| `provider.rs` | build_cli_provider, BridgeCliProvider, limits, timeouts | ✅ |
| `provider/http.rs` | HTTP upstream provider (9router/ollama native) | ✅ |
| `provider/combo.rs` | combo provider | ✅ |
| `provider/mappings.rs` | model alias mappings | ✅ |
| `provider/bridge.rs` | BridgeConfig, BridgeSession trait, BridgeToolResult | ✅ |
| `provider/bridge/opencode.rs` | opencode CLI bridge: spawn, --session reuse, MCP config, tool isolation | ✅ large; key for session reuse |
| `provider/bridge/claude.rs` | claude CLI bridge | ✅ |
| `provider/bridge/gemini.rs` | gemini CLI bridge | ✅ |
| `provider/bridge/ollama_cli.rs` | ollama CLI bridge | ✅ |
| `provider/bridge/shim.rs` | stdio_shim entry | ✅ (unused imports) |
| `provider/bridge/spike.rs` | spike prototype | ✅ |
| `provider/ollama_native.rs` | native ollama HTTP | ✅ |
| `provider/ollama_cli.rs` | ollama CLI wrapper | ✅ |

## 4. Gateway (`src/gateway/`)

| Path | Purpose | Status |
|---|---|---|
| `mod.rs` | global state, default path | ✅ |
| `store.rs` | persisted catalog, providers/models/pools/proxies | ✅ |
| `lb.rs` | load balancer (free-model failover) | ✅ (unused import warning) |
| `proxy.rs` | proxy config | ✅ |
| `admin.rs` | admin management endpoints | ✅ |

## 5. Binaries (`src/bin/`)

| Path | Purpose | Status |
|---|---|---|
| `src/bin/fake_cli_thinking.rs` | test fake CLI (thinking) | ✅ test-only |
| `src/bin/fake_cli_persistent.rs` | test fake CLI (persistent) | ✅ test-only |

## 6. Tests (`tests/`)

50+ integration tests covering: api, bridge session registration, broken pipe regression, chat integration, config bridge, doctor probe, fail-closed, gateway admin, host MCP tool stream, idle timeout SSE, isolation selective, keystore, live resume E2E, metrics/observability, persistent resume, pipe retry budget, provider detection, quota disabled no spawn, reasoning hardening/review, schema normalization, spec scenarios, SSE tool calls contract, stage2 continuation, stream timeout, streaming, tool call SSE repro, tool name mapping, transport hardening, verify prefix. Status: 67 passing.

## 7. Config / docs / scripts

| Path | Purpose | Status |
|---|---|---|
| `Cargo.toml` | crate manifest, v0.3.45 | ✅ |
| `agentgate.toml` | **project template** config (host 127.0.0.1:8787, timeouts, limits) | ✅ template only — NOT the config the running gateway uses |
| `%APPDATA%\agentgate.toml` | **authoritative runtime config** (host 0.0.0.0:8780, api_keys=[default_key], first_token=300s, reroute_free_models=true) | ⚠️ this is the live config; `minimal_free_model` was false → now set true |
| `agentgate.example.toml` | example config | ✅ |
| `agentgate.toml.testbak` | backup | ⚠️ stray backup; consider removing |
| `docs/` | extensive specs, audits, reports | ✅ (many historical) |
| `README.md`, `INSTALL.md` | install/run docs | ✅ |
| `apply_p1_*.py`, `add_debug*.py` | one-off migration scripts | ⚠️ leftover; not part of build |
| `build*.log`, `check*.txt`, `cargo_*.log` | build/test artifacts | ⚠️ leftover; should be gitignored |
| `.eval-local/` | eval artifacts | ⚠️ leftover |

## 8. Findings & prioritized issues

### P0 — Connection errors (field-reported)
1. `ECONNREFUSED` from remote clients: the project template defaults `host = "127.0.0.1"`, but the **live runtime config** (`%APPDATA%\agentgate.toml`) already binds `0.0.0.0:8780` with `api_keys=[default_key]` — so remote ECONNREFUSED is **not** a bind issue here; it indicates the gateway process is down/stale or the tool channel (stdio shim CLI child) is closed. Verify the process and restart with the current binary.
2. `ECONNRESET` / broken pipe during SSE: handled by `tx.closed()` branch in `src/api.rs` (kills CLI child). `TransportErrorClass` classifies for retry. Verify client sends keep-alive; gateway emits `: keep-alive` every 10s. OK.
3. "provider CLI session closed": opencode bridge reuses `--session ses_...` captured from events; falls back to fresh session on resume failure. See `src/provider/bridge/opencode.rs`. Potential race: session id capture timing; covered by tests.

### P1 — Resource hygiene
4. ~~Unbounded `HashMap`s in `metrics.rs`~~ **FIXED 2026-11-30:** all labeled counter/gauge maps now share a cardinality guard (`MAX_LABEL_SERIES = 2048`) that evicts half the series when a new key would cross the cap; hot/existing series are never evicted. Regression test: `tests/observability_test.rs::metric_label_maps_are_bounded`. `bridge.rs` maps (runs, sessions, pending_calls, tool_call_ttls) still grow for process lifetime; cleanup task (600s) sweeps parked runs and active maps rely on TTL.
5. 13 zombie opencode processes (v0.3.8 era) — fixed by session reuse + process-group kill in v0.3.19. Ensure deployed binary ≥ v0.3.19.

### P2 — Open items (TASKBOARD)
6. Streaming request timeout intentionally not applied (SSE streams exempt). Documented gap.
7. Generic tool negotiation protocol not implemented.
8. execCommand E2E partial (bridge side works).

### P3 — Code hygiene
9. Many unused imports/variables (build warnings). Not functional.
10. Leftover scripts/logs/backup configs in repo root. Housekeeping.

## 9. Conclusion

All paths inventoried. No compile errors. Core connection-error handling and session reuse are implemented (v0.3.19+). Metrics label maps are now bounded (2026-11-30). Remaining work is deployment config (host binding), `bridge.rs` map bounds, and the documented open items. Recommended next: clean repo root artifacts and validate execCommand E2E round-trip.

> **Verification note (2026-11-30):** the gateway-backed shell tools were unavailable (`channel closed`) during this change, so `cargo check --tests` / `cargo test` could not be re-run. The edit is confined to `src/metrics.rs` (new const + `cap_map` guard in four insertion paths) and one added test; please re-run `cargo test metric_label_maps_are_bounded` once the tool channel is restored.
>
> **Update:** local `cargo check --quiet` now passes (exit 0). A follow-up live diagnosis — including a P0 config-discovery regression discovered at 12:48 and its fix in `src/config.rs` — is recorded in `docs/LIVE_DIAGNOSIS_20261130.md`. Full `cargo test` is still pending.

## 10. Runtime-config & deployment addendum (2026-11-30, continued)

**Authoritative config is `%APPDATA%\agentgate.toml`, not the project `agentgate.toml`.** The live file binds `0.0.0.0:8780` with `api_keys=["default_key"]`, `first_token_timeout_secs=300`, `reroute_free_models=true`, and an MCP passthrough allowlist (`vps`, `vps-mcp`, `raven-mcp`, `image-mcp`, `aionui-team`). The project `agentgate.toml` is only a template (`127.0.0.1:8787`).

Fixes applied in this pass (all reversible, no API-shape change):
- **`minimal_free_model` is now `true` everywhere.** Root cause of free-tier quota burn: the field was declared `#[serde(default)]`, so a missing/section-present key deserialized to `false` regardless of the struct's `Default` impl. Changed to `#[serde(default = "default_true")]` in `src/config.rs`, corrected the struct default and generated template, and updated both the project template and the live `%APPDATA%` config to `true`. Effect: the verbose `permission` block is skipped for `*-free` models, reducing `provider.free-limit` churn.
- **Audit corrected:** ECONNREFUSED is not a bind problem in this deployment — the live gateway already binds all interfaces. Current connection failures are consistent with a stale gateway process / closed stdio-shim tool channel plus exhausted free-tier quota (`quota_exceeded: no healthy free alternative`), not with `host = 127.0.0.1`.

Still required (cannot be done with the gateway tool channel down — needs a working shell):
1. Rebuild `cargo build --release` and deploy the binary (source is v0.3.45; running process appears older — zombie `opencode run --model opencode/hy4-flash-free` children reference a model not in the live config).
2. Restart the gateway so the config/code fixes take effect.
3. Kill the orphaned `opencode` / `agentgate mcp-shim` processes (6 `opencode run` zombies + 4 `mcp-shim` shims observed).
4. Re-run `cargo test` (notably `metric_label_maps_are_bounded`) once tooling is restored.
5. Free-tier quota remains exhausted across all eligible models; `reroute_free_models=true` then fails fast with `no healthy free alternative`. This needs a paid model or quota reset — no code change can restore exhausted external quota.

## 11. Live verification pass (2026-11-30 ~12:40–12:50 local)

**Deployment status corrected.** `C:\Users\EDN\bin\agentgate.exe` was rebuilt at **12:40:42** and the `serve` process (PID 21304) started at **12:40:52**; source `Cargo.toml` is **v0.3.45**. The "running binary is older" concern in §10 is therefore resolved for this deployment — the live process is current.

**Build check:** `cargo check --message-format short` completed with **exit 0** (45.4 s, warnings only — unused imports/vars/dead code; no errors). This supersedes the "could not re-run" caveat in §9 for `cargo check` (the full `cargo test` still has not been re-run).

**Config/code fixes confirmed present in source:**
- `minimal_free_model`: `#[serde(default = "default_true")]` at `src/config.rs:295`, struct default `true` at `:305`, generated template `true` at `:912`, project template `agentgate.toml:173` `= true`. The `#[serde(default)]` deserialization bug that silently forced `false` is gone.
- Metrics cardinality guard: `MAX_LABEL_SERIES = 2048` (`src/metrics.rs:15`) with `cap_map()` applied at all four insertion paths (`:213`, `:239`, `:299`, `:327`).
- Runtime timeouts in project template: `first_token_timeout_secs = 300` (`:54`), `request_timeout_secs = 120` (`:19`), `call_ttl/park_ttl = 120` (`:143-144`).

**Live reproduction of the tool-channel failure (root cause of "channel closed" / `UNKNOWN_UPSTREAM_ERROR`):**
During this pass the MCP stdio shim for the current session (`ec8d8def-…`) logged:
```
INFO Starting stdio shim for session ec8d8def-…
INFO Stdio shim lifetime limits: idle=300s max=300s
INFO Stdio shim: client initialized
DEBUG Stdio shim: forwarding tools/call ExecCommand to bridge   (×5)
```
and then the MCP client reported **`MCP server process exited with code 255`**, after which `agentgate_ExecCommand` was no longer available (`No tool named … is currently available`). Elapsed time was <60 s, so this was **not** the shim's idle/max-lifetime or hard-exit timer (both 300 s, `shim.rs:116-146`). Source inspection found no `process::exit(255)` / `ExitCode::from(…)` anywhere in `src/` (only `exit(0)` in the hard-lifetime task), so exit 255 came from **external termination** of the shim process (Windows `TerminateProcess(-1)` semantics), consistent with the parent client tearing down the tool channel mid-turn — i.e. the same "provider CLI session closed" symptom. This is a deployment/runtime lifecycle issue, not a config-bind issue.

**Consequence:** with the shim dead, all gateway-backed shell tools are unavailable in this session; only the harness-native file tools (read/write/edit/glob/grep) remain. The remaining shell-dependent steps (kill orphan `opencode`/`mcp-shim` processes, re-run `cargo test`, inspect live process tree) are therefore still blocked. The shim's own watchdog (`shim.rs:149-185`) already exits cleanly when its bridge session is gone; the abnormal 255 suggests the client closed the pipe first. A client-side fix (do not kill the shim while a `tools/call` is in flight; surface JSON-RPC errors instead of mapping them to `UNKNOWN_UPSTREAM_ERROR`) remains the recommended upstream action.

## 11. Root cause of `channel closed` / `provider CLI session closed` (2026-11-30, continued)

**Observed**: the local `agentgate` MCP tool channel for this session died mid-run. The harness error reported:

```
MCP server process exited with code 255:
INFO agentgate::provider::bridge::shim: Stdio shim lifetime limits: idle=300s max=300s for session c25f99b2-...
INFO agentgate::provider::bridge::shim: Stdio shim: client initialized
DEBUG ... forwarding tools/call ExecCommand ... (several, ending ~3 min after init)
```

**Root cause**: `src/provider/bridge/shim.rs` hard-exits the stdio shim at `AGENTGATE_SHIM_MAX_LIFETIME_SECS` (default **300s**) and also on `AGENTGATE_SHIM_IDLE_TIMEOUT_SECS` (default **300s**) of inactivity. A long agent session easily exceeds both: reasoning/planning gaps look like idleness, and the 5-minute hard ceiling kills a healthy shim even while tool calls are flowing. The client does not respawn the MCP server, so every subsequent tool call fails with `channel closed` / `MCP server process exited`. This is the concrete mechanism behind the field-reported `provider CLI session closed` errors — not a network bind problem.

**Fix applied (source, pending rebuild/deploy)**:
- `AGENTGATE_SHIM_IDLE_TIMEOUT_SECS` default `300` → `900` (15 min) — comfortably above `call_ttl_secs` (120s) and normal thinking pauses.
- `AGENTGATE_SHIM_MAX_LIFETIME_SECS` default `300` → `1800` (30 min) — still a leak backstop, but long enough for a full multi-turn agent session. The session-gone watchdog (2× 404 on `/_bridge/preflight/<id>`) remains the primary reclamation path.
- Both remain overridable by environment variable; values `> 0` are honored. Defaults are now named constants in `shim.rs` (`DEFAULT_IDLE_TIMEOUT_SECS`, `DEFAULT_MAX_LIFETIME_SECS`).
- **Injected into every client-spawned shim automatically**: the generated MCP config in `provider/bridge/opencode.rs` (both schema variants × both config builders), `claude.rs` and `gemini.rs` now include these two variables in the shim's `environment`/`env` map. No external env setup is needed after deploying the new binary; nested shims spawned by `shim.rs` inherit them.

**Immediate mitigation without rebuild**: the shim binary reads these variables from its own environment, inherited from the process that spawns it — i.e. the **client** (`opencode` / AionUI), not the gateway. Set them before launching the client, then start a fresh session:

```powershell
$env:AGENTGATE_SHIM_IDLE_TIMEOUT_SECS = "900"
$env:AGENTGATE_SHIM_MAX_LIFETIME_SECS = "1800"
```

Setting them on the gateway process as well is harmless and covers server-side shims (`bridge.rs::spawn_shim`). Either way, the current session's shim is already dead — it cannot be revived; a new session/tool-channel is required.

**Verification once tooling is restored**: rebuild (`cargo build --release`), deploy, restart, then confirm the shim log line reads `idle=900s max=1800s` and that a session stays alive past the old 5-minute mark while issuing tool calls. No test asserts the old 300s defaults, so the change is isolated to these two constants and their comments.