# AgentGate — Live Diagnosis & Follow-up (2026-11-30, 12:40–12:52)

Continuation of `AUDIT_ALL_PATHS.md`. This report records the **live runtime state**
observed after the gateway binary was rebuilt, and the fixes applied in this session.

## 1. Deployment state (corrects earlier conclusion)

| Item | Observation |
|---|---|
| Source version | `0.3.45` (`Cargo.toml`), git `v0.3.43-3-g7857683` |
| Binary | `C:\Users\EDN\bin\agentgate.exe`, built **12:40:42**, PID 21304 (`serve`) started **12:40:52** |
| `/health` | `200 {"status":"ok"}` on `127.0.0.1:8780` |

**The earlier "running binary is stale v0.3.8" conclusion is obsolete.** The live binary
already contains the stdin fixes: `src/provider.rs` (12:38:42), `src/transport.rs`
(12:39:37), `src/provider/bridge/opencode.rs` (11:46:10).

## 2. P0 regression found — config discovery (FIXED)

`src/config.rs` was modified at **12:48:59**, i.e. *after* the binary build, so this
change is **not yet in the running binary**. The uncommitted patch rewrote
`find_config_path()` to prefer `~/.config/agentgate/agentgate.toml` over the legacy
`%APPDATA%\agentgate.toml`.

Problem: `C:\Users\EDN\.config\agentgate\agentgate.toml` (generated 12:46:21) contains:

```toml
host = "127.0.0.1"
api_keys = []
```

while the authoritative live config `C:\Users\EDN\AppData\Roaming\agentgate.toml`
(12:48:59) contains `host = "0.0.0.0"`, `api_keys = ["default_key"]`,
`first_token_timeout_secs = 300`, `reroute_free_models = true`,
`minimal_free_model = true`.

Therefore **rebuilding/deploying the current source unchanged would silently switch
the gateway to localhost with no auth → ECONNREFUSED for remote clients** — exactly the
reported symptom.

**Fix applied:** `find_config_path()` now checks the legacy
`%APPDATA%\agentgate.toml` *before* the XDG `~/.config` path, preserving existing
deployments. Doc-comment updated to match the real search order.

**Verification:** `cargo check --quiet` → exit 0 (warnings only).

Note: step 1 still checks `cwd/agentgate.toml` first. Start the gateway from a
directory without a local `agentgate.toml` (e.g. `C:\Users\EDN\bin`) or the project
template (`host = "127.0.0.1"`) will win.

## 3. Config sanity

`max_tools` appearing twice is **not** a duplicate-key bug: the values live in
different TOML tables — `[bridge.limits] max_tools = 258` and `[limits] max_tools = 128`.
TOML parses this correctly; effective ceiling for the bridge is 258.

The stale `~/.config/agentgate/agentgate.toml` is now ignored as long as the legacy
AppData config exists. It can be deleted or corrected for cleanliness.

## 4. mcp-shim / opencode churn

Observed 10 `agentgate.exe mcp-shim --session ... --token ...` processes spawned
between 12:44:47 and 12:49:30 (~one every 10–50 s), each paired with a fresh
`opencode.exe run --model opencode/hy4-flash-free -` (no `--session` flag).

Root cause chain:

1. Tool-enabled requests take the one-shot `run` path; each invocation creates a new
   opencode session and a new MCP shim — session reuse (`--session ses_...`) is not
   used on this path.
2. `opencode/hy4-flash-free` is not in the provider's advertised `models` list and
   the free-tier quota is exhausted → request fails → transient retry spawns yet
   another fresh child.
3. Shim cleanup relies on `AGENTGATE_SHIM_IDLE_TIMEOUT_SECS` (300 s),
   `AGENTGATE_SHIM_MAX_LIFETIME_SECS` (300 s), a process-level hard exit timer, and a
   watchdog that exits after two consecutive 404s from
   `/_bridge/preflight/{session_id}` (`src/provider/bridge/shim.rs`).

By ~12:52 the count had dropped back to 3 processes, confirming the leak is **bounded**
but churn continues with each failed request.

## 5. Status of previously identified fixes

| Issue | Status |
|---|---|
| MCP/local tools not discovered | Implemented (v0.3.39+); live config enables `passthrough_host_mcp` + `allow_client_mcp` |
| Raw broken-pipe OS error reaching client | Fixed (v0.3.36) + stdin-unavailable handling in current patch |
| Free-model quota churn | `reroute_free_models=true`, fail-fast for quota-disabled (v0.3.41) — but no healthy destination for exhausted free tier |
| SSE top-level error chunk | Fixed (v0.3.40); timeouts now 300 s |
| Metrics label maps unbounded | Fixed (`MAX_LABEL_SERIES=2048` half-map eviction) |
| 13 zombie opencode processes | Process-group kill + session reuse (v0.3.19/0.3.37) |
| `bridge.rs` HashMaps | Still process-lifetime; 600 s cleanup task sweeps parked runs |

## 6. Recommended actions

1. **Do not deploy a rebuild of the unmodified source** — ship the `find_config_path()`
   fix first (done in working tree).
2. Rebuild and restart `agentgate serve` from a directory without a local config,
   then re-check `/health` and remote reachability.
3. Move traffic off the exhausted free tier (or restore quota); the current
   `hy4-flash-free` requests cannot succeed and drive the process churn.
4. Add `--session` reuse to the tool-enabled `run` path to stop spawning a fresh shim
   per request.
5. Housekeeping: remove/refresh stale `~/.config/agentgate/agentgate.toml`, stray
   `agentgate.toml.testbak`, `nonexistent-test-gateway.json`, `docs/*tmp*`, build logs.
6. Re-run the full `cargo test` suite once the gateway is stable (67 tests expected).

## 7. Tooling note

The `agentgate` MCP tool channel failed with `channel closed` / `Connection closed`
during this segment (itself a symptom of the shim churn). Investigation continued with
direct local filesystem tools; all findings above were verified locally.
