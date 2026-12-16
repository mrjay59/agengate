# Context Loss on Failover + Node Switch — Investigation (2026-12-16)

**Status:** implementation pending (working tree); no deploy.

---

## Executive Summary

When an agentgate session **fails over** (e.g., quota-exhausted model rerouted to `9router/free-forever`) or the **master redirects the client to another healthy node**, the next turn is a **cold CLI spawn** (`resumed_cli=false`). Agentgate currently applies the **12-message history window** (`max_history_messages=12`) even on fresh spawns, discarding 40+ prior messages. The CLI starts with truncated context → the model goes "off track" (wrong task, hallucinated progress).

This is distinct from the token saver problem (0.3.81). Token saver tries to *keep* context via `--session` resume; context loss happens when resume is impossible (cross-node, fresh spawn) and the replay itself is windowed.

---

## Evidence

### 1. Window applies to fresh spawns

`src/provider.rs:2602` (non-stream) and `3027` (stream):

```rust
let mut user_message = render_conversation(
    render_messages,
    Some(self.max_prompt_chars),
    Some(self.max_result_bytes),
    Some(self.max_history_messages),   // <-- always 12, even on fresh
);
```

`render_conversation` (`1471+`) slices to the last `N` messages (with snap-back logic). A 52-message conversation → only ~12 reach the CLI.

### 2. `resumed_cli=true` = 0 on asterisk/node-5 (24h)

```text
asterisk: resumed_cli=true 0 / 302 renders
node-5:   resumed_cli=true 0 / 292 renders
```

Every turn is a fresh spawn. Window truncation happens every turn.

### 3. Cross-node: no shared CLI session state

- `persistent_opencode_sessions` = in-memory HashMap per process (not shared)
- `opencode.db` (SQLite) = local file per node
- Master redirect → new node has no `ses_...` → `resume miss` → cold spawn

### 4. Force-fresh bug (partially fixed by 0.3.81)

Old keying: `session_id` only. Lookup on model B could return model A's entry → `--session ses_A` passed to model B spawn → context mix-up.  
0.3.81 (working tree) re-keys to `(session_id, model)` — model A's entry is never visible under model B. **Structurally fixed.**

---

## Root Causes (ranked)

| # | Cause | Impact |
|---|-------|--------|
| 1 | **Fresh spawn replay windowed** (12 msgs) | Primary — direct context loss on every failover/node-switch |
| 2 | **No cross-node CLI session sharing** | Secondary — forces fresh spawn on redirect; requires shared DB |
| 3 | **Force-fresh resume bug (old keying)** | Fixed by 0.3.81 per-model keying |

---

## Recommended Fixes

### R1 (Immediate, working tree): Widen replay on fresh spawns

On `resumed_cli=false` (cold spawn), pass `max_history_messages=None` to `render_conversation`; keep byte budget (`max_prompt_chars=96000`, `max_result_bytes=16384`) as backstop. Resume path unchanged (delta render + window).  
**Location:** two render call sites (non-stream ~2602, stream ~3027).  
**Cost:** fresh spawn prompt bytes ↑ (25–80 KB → full history within budget). Acceptable: fresh spawns are rare after 0.3.79/0.3.80 deploy (pin stabilizes model, token saver hits).

### R2 (Roadmap): Shared CLI session state

Replicate `persistent_opencode_sessions` + `opencode.db` across nodes (or persist agentgate-side full history for replay). Not in scope this round.

### R3 (Already done): Per-model keying (0.3.81)

`persistent_opencode_sessions` key = `(session_id, model)`. Force-fresh on model A→B no longer passes model A's session to model B spawn. Structurally prevents cross-model context mix-up.

---

## Acceptance Criteria

| Metric | Target |
|--------|--------|
| Fresh spawn (`resumed_cli=false`) prompt contains **full history within byte budget** (not truncated to 12 msgs) | ✅ |
| Resume path (`resumed_cli=true`) unchanged (delta + window) | ✅ |
| All 211+ lib tests pass | ✅ |
| Cross-node redirect on failover → agent stays on task (manual smoke) | manual verify |

---

## Implementation Notes

- Change is conditional on `resumed_cli` boolean (already computed before render).
- `max_history_messages=None` → `render_conversation` sees `history_window=0` → full message array (bounded by byte budget).
- ponytail: token cost on fresh spawn ↑, but fresh spawns ↓ due to pinning + token saver.