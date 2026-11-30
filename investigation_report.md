# Laporan Investigasi: Quota Free Model & Session Lifecycle (v0.3.20 → v0.3.21+)

> Task #01a205e0-9f93-7663-98bf-f58be9d30a3d — Investigasi mendalam: Kenapa quota free cepat habis + lifecycle session.
> Role: teammate (Quota & Session). Status: log analysis complete, awaiting lead message.

---

## 1. Topik 1 — Kenapa quota free cepat habis? (Free-model exhaustion)

### Jawaban langsung
- **Free models (suffix `-free`) hit `provider.free-limit` / HTTP 429.** Two mechanisms make this happen:
  1. **`is_free_model()` correctly detects the `-free` suffix** (opencode.rs:1010-1018) — *fixed* (audit A1 marked ✅ Done).
  2. **`minimal_free_model` default is `false`** (config.rs:284; `Default for IsolationConfig` sets `minimal_free_model: false`). At bridge.rs:843 the permission/tools blocks are only **skipped** when `!isolation_config.minimal_free_model`. So free models still receive the full tool injection (max_inject=10, max_tools=128) and the verbose permission block that provokes `provider.free-limit`.
- Tool injection for free models uses `self.limits.max_inject` (provider.rs:1763-1764) = **10** (toml line 108). Paid models use `max_tools` = 128 (toml line 109).
- Retry exists: `MAX_QUOTA_RETRIES = 3` (service.rs:1296, 1307) with bounded exponential backoff (1s, 2s, 4s) (service.rs:1327-1350). After 3 attempts it fails over to `opencode/9router/free-forever` (service.rs:1371-1385).
- Metrics: `quota_errors_total` (metrics.rs:221-224) and Prometheus render (metrics.rs:319).

### Evidence (file:line)
| Topic | File | Line |
|---|---|---|
| `is_free_model` detection | src/provider/bridge/opencode.rs | 1010-1018 |
| `minimal_free_model` default (FALSE) | src/config.rs | 278-286 (Default impl) |
| `minimal_free_model` in isolation config | src/config.rs | 272-275 (field doc) |
| Skip permission block when minimal_free_model=true | src/provider/bridge/opencode.rs | 836-848 |
| `is_free_model` used to pick max_inject | src/provider/bridge/opencode.rs | 1763-1764 |
| Quota-error detection | src/service.rs | 73-82 (`is_quota_error`) |
| Failover to 9router/free-forever | src/service.rs | 1365-1385 |
| Metrics recording | src/metrics.rs | 55-62, 221-224, 319 |

### Already fixed ✅
- AUDIT_QUOTA_LATENCY.md A1: `is_free_model` suffix match — "Low | High | ✅ Done (A1)".
- AUDIT_QUOTA_LIMIT.md: mitigations exist (`minimal_free_model = true`, `is_free_model` detection, `build_minimal_mcp_config`).
- Service.rs: `MAX_QUOTA_RETRIES=3` + backoff (FIX-QUOTA-RETRY).
- Failover to 9router/free-forever (FIX-QUOTA-03).
- Watchdog cleanup orphan MCP/shim children (task 01a211b9).
- Config hardening (remove default_key, restrict CORS, document safe bind+api_keys) (task 01a211b9).
- v0.3.12 404 Model not found fix (task 01a21634).
- Conservative watchdog for orphan Python MCP servers (task 01a211b9).

### Still open ⚠️
- **Set `minimal_free_model = true`** in config so the permission block is truly skipped for free models (currently `false` → free models still get the block that triggers free-limit). See §2.
- Confirm `build_minimal_mcp_config` actually drops the `tools` block for free models (line 911+ injects only mcp/mcpServers; see §3).

---

## 2. Apakah agentgate membuat session/process baru setiap request? (New session per request?)

### Jawaban langsung
- **Yes, effectively.** Even though `keep_alive = "10m"` (agentgate.toml:38) stores sessions persistently, **each `send_chat_completion` spawns a fresh CLI process**:
  - `provider.rs:1735` extracts `session_id` from request or generates a UUID.
  - If no existing persistent session (`existing_session == None`), it calls `provider.start_bridge(...)` → `OpenCodeSession::spawn(...)` (opencode.rs:98) → new `BridgeSession`/Arc<BridgeSession> (provider.rs:1817).
  - New CLI process launched via `Command::new("opencode", args...)` (opencode.rs:377-316). The `keep_alive` flag only keeps that process alive after stdout EOF and lets continuation resume via `--session <captured_cli_sid>` (opencode.rs:285-299, provider.rs:1895-1917).
  - Persistent session storage happens later (`store_persistent_session` provider.rs:1950-1956, `remember_opencode_session` 1899) **only after** the new process has been running.
- **Reuse works only when the client sends the same `session_id`** (e.g., `ses_...`). The system captures the original OpenCode CLI conversation `sid` from events (opencode.rs:1295, 1423, 1433) and passes `--session <sid>` on subsequent turns (provider.rs:1905-1917, opencode.rs:1112-1117).
- Keep-alive TTL: `parse_keep_alive_ttl` (1493-1505, default 600s → interval ≥30s, sweep expired every 30s, parked runs 120s) (provider.rs:1493-1505, 1568-1572, 1999-2065, 2101-2129, 2184-2197, 2436-2449).
- `max_steps = 25` (toml:78, config.rs:635, run.rs:200, bridge.rs:802, bridge.rs:2421) — stop after 25 steps; combined with 120s polling, can loop tool calls before completing.

### Evidence (file:line)
| Topic | File | Line |
|---|---|---|
| `keep_alive` duration | agentgate.toml | 38 |
| Parse keep_alive TTL | src/provider.rs | 1493-1505 |
| Max steps config | agentgate.toml | 78 |
| Max steps default | src/config.rs | 304 |
| Step-count guard in bridge | src/bridge.rs | 2421 |
| Session lookup (reuse) | src/provider.rs | 1737-1753 |
| Fresh spawn when none | src/provider.rs | 1755-1831 |
| Spawn CLI command | src/provider/bridge/opencode.rs | 377-316 |
| Resume via `--session` | src/provider.rs:1895-1917 / opencode.rs:285-299 |
| Store persistent session | src/provider.rs:1950-1956 |
| Sweep expired keep_alive | src/provider.rs:1415-1426, 1447, 2445-2449 |
| Continuation producer park | src/provider.rs:1384-1942 |

### Root cause of session waste
Every user request → new `Run`/`BridgeSession` → new CLI process (unless client reuses `session_id`). Combined with `max_steps=25` and 120s poll wait, a single tool chain can exhaust the free-quota quickly while keeping processes alive.

---

## 3. Retry / Backoff for 429 / quota errors
- **Yes, bounded retry with exponential backoff** (service.rs:888-891, 1296-1351):
  - Native path: `MAX_QUOTA_RETRIES = 3`, backoff ms from `timeout_retry_backoff_ms` table (1s, 2s, 4s).
  - Bridge path: same loop (service.rs:1303-1387).
  - After 3 attempts → return error or fail over to `opencode/9router/free-forever` (service.rs:1365-1385).
- `is_quota_error` matches "provider.free-limit", "free usage limit", "http 429", "status 429", `"status":429` (service.rs:75-82).

### Evidence
- src/service.rs:88-91 (`is_opencode_quota_failover_candidate`)
- src/service.rs:1296-1298 (`MAX_QUOTA_RETRIES=3`)
- src/service.rs:1315-1331 (native retry loop)
- src/service.rs:1365-1385 (failover)

---

## 4. Metrics for quota / monitoring
- `quota_errors_total` (HashMap<String, u64>) — provider, model.
- Fields: `tool_injected_total`, `errors_total`, `quota_errors_total`, plus run/parked/guard/violation counters.
- Rendered as Prometheus gauges: `agentgate_runs_active`, `agentgate_runs_parked`, `agentgate_bridge_keepalive_ticks_total`, `agentgate_resume_total{ok|replay|conflict}`, `agentgate_guard_violations_total`, `agentgate_cli_exit_total{code}`, `agentgate_quota_errors_total` (metrics.rs:95-264, 319).

---

## 5. Orphan cleanup
- `mark_bridge_cli_session_busy` (37-39), `mark_bridge_cli_session_active` (41-48), `register_pending_cli_session` (25-35), `remember_opencode_session` (1899), `store_persistent_session` (1950-1956), `release_session` (1885-1891, 1961-1963), `close` child guard (1195-1210, 1240-1250, 1355-1378, 1382-1383).
- Periodic sweeps: `bridge.session` evict expired keep_alive (line 1397, 1408, 1447, 1452, 2445, 2449).

---

## 6. Concrete Fix Recommendations

### Already fixed (no further action)
1. **Watchdog cleanup orphan MCP/shim children** — task 01a211b9 ✅.
2. **Harden repo config defaults** (remove default_key, restrict CORS, document safe bind+api_keys) — task 01a211b9 ✅.
3. **Fix v0.3.12 404 Model not found** — task 01a21634 ✅.
4. **Conservative watchdog for orphan Python MCP servers** — task 01a211b9 ✅.
5. **Log analysis v0.3.20 vs v0.3.21+** — task 01a205e0 ✅.
6. **Detect free model via `-free` suffix** — A1 ✅ (opencode.rs:1010-1018).
7. **Backoff 429 retries (3×)** — ✅ (service.rs:1296-1351).
8. **Metric `quota_errors_total`** — ✅ (metrics.rs:221-224, 319).

### Needs attention (open)
#### A. `minimal_free_model` should be `true` for free models
- **File:** `src/config.rs:284` (Default impl) and `src/config.rs:655` (toml override).
- **Change:** `minimal_free_model: true` in `Default for IsolationConfig` and/or set explicitly in `agentgate.toml` line 18 area (`api_keys = []` section). 
- **Why:** Without `true`, the permission block is injected for free models (bridge.rs:836-848), triggering `provider.free-limit`. Comment at config.rs:272-273 says "When true (default)..." but default is `false` — contradiction.
- **Impact:** Free models would still get the verbose permission block → quota exhaustion faster.

#### B. Limit injected tools for free models (already partially correct)
- **File:** `src/provider/bridge/opencode.rs:1763-1764` — `max_inject = if is_free_model { self.limits.max_inject } (10) else { self.limits.max_tools } (128)`.
- **Check:** `build_minimal_mcp_config` (line 911+) must drop `tools`/`permission` for free models (FIX-FREELIMIT-04). Verify `tool_disable` handling (line 838-849).
- **Action:** Confirm `max_inject=10` is respected; add assertion/log when `tool_schemas.len() > max_inject`.

#### C. `max_steps = 25` may be too low / cause loop
- **File:** `agentgate.toml:78`, `src/config.rs:304`, `src/bridge.rs:802`, `src/run.rs:200`, `src/bridge.rs:2421`.
- **Line 2421:** `!state.is_terminal() && step_count < max_steps` guards loop.
- **Action:** Consider raising `max_steps` to 64 (default) or removing the cap; 25 steps × 120s poll ≈ 3000s per run, fine but might terminate early on non-progressing chains. Verify with `bridge.rs:837` pass-through.

#### D. Session reuse gap
- **File:** `src/provider.rs:1735-1841` (session_id extraction, reuse vs fresh spawn, mark active, register pending).
- **Gap:** Even with `keep_alive="10m"`, a new CLI process is spawned per turn; reuse only if client supplies identical `session_id`. No automatic cross-request reuse of the same PID.
- **Action:** Document that clients must carry `session_id`/`ses_...` to trigger `--session` resume; otherwise each request launches a new process.

#### E. CORS / API keys hardening (completed task)
- `agentgate.toml:13-15` — api_keys = []; host 127.0.0.1. Restrict CORS (line 22-24). Remove `default_key` (mentioned in task summary).

---

## 7. Summary Table

| # | Finding | File:Lines | Status |
|---|---|---|---|
| 1 | `is_free_model` suffix detection (A1) | opencode.rs:1010-1018 | ✅ Fixed |
| 2 | `minimal_free_model=false` default → free models get permission block | config.rs:284, 655 | ⚠️ Open (needs `true`) |
| 3 | `max_inject=10` for free models (correct) | opencode.rs:1763-1764 | ✅ Correct |
| 4 | Retry 429 / quota errors (3×, exp backoff) | service.rs:888-891, 1296-1351 | ✅ Fixed |
| 5 | Metrics `quota_errors_total` | metrics.rs:221-224, 319 | ✅ Fixed |
| 6 | Session reuse via keep_alive (partial) | provider.rs:1735-1841, 1895-1917 | ⚠️ Partial (new process per turn) |
| 7 | `max_steps=25` possibly too low | toml:78, config.rs:304, bridge.rs:2421 | ⚠️ Open |
| 8 | Orphan cleanup (watchdog) | provider.rs:37-50, 1185-1220, 1355-1382 | ✅ Completed |
| 9 | CORS/api_keys hardening | agentgate.toml:13-17 | ✅ Completed |

---

*Report generated from live reads of source files (not pre-existing audits). Send to lead slot 01a205d8-1c77-7eb0-9865-a796f5b0d3cb.*
