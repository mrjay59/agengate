# Stream-Mode Tool Continuation: Why Resolves are ~0/h vs Parked ~25/h

**Task**: `01a277e0` (continuation) — Stream-mode tool continuation: why resolves are ~0/h vs parked ~25/h (implement or document).
**Date**: 2026-12-15
**Verdict**: **Evidence-based documentation.** Stream-mode live continuation is **not correctly wired**, and its producer task is **actively harmful** (kills the live CLI). Replay is therefore the de-facto fallback for stream-parked runs. The 21-27/h resolves are the **non-stream** parked path.

## 1. Root Cause — `file:line` evidence

### 1.1 Stream path: `wait_for_continuation()` cannot get the event receiver
- **`src/provider.rs:3125`** — In `stream_events`, `session.take_event_receiver().await?` permanently moves the `UnboundedReceiver` out of `OpenCodeSession` (leaves `self.event_rx = None`). The main streaming loop then consumes it (via a merged channel).
- **`src/provider.rs:3284-3291`** — When `RunEvent::ToolCalls` is emitted, a continuation producer task is spawned that calls `session_for_cont_task.wait_for_continuation()`.
- **`src/provider/bridge/opencode.rs:1608-1609`** — `wait_for_continuation` does `let mut rx_guard = self.event_rx.lock().await; if let Some(mut rx) = rx_guard.take() { ... }`. Since `self.event_rx` is **None** (taken at `provider.rs:3125`), the `if let Some` block is **entirely skipped** — no reading of continuation events.

### 1.2 Stream path: producer kills the live CLI process
- **`src/provider/bridge/opencode.rs:1665-1706`** — After the (skipped) read loop, `wait_for_continuation` falls through to `self.child.lock().await` → `child_guard.take()` → waits up to 10 s for the CLI to exit → **kills it** (`child.kill()` / `taskkill` / `kill_process_group_safely`).
- The stream CLI is a **persistent** process (MCP bridge HTTP), still serving the SSE stream via the main loop. Killing it breaks the stream and prevents any live continuation.
- Result: the producer task logs `continuation.producer.timeout` (**`src/provider.rs:3288`**) and the oneshot `tx_cont` is dropped unsent.

### 1.3 Consequence: resume always replays for stream-parked runs
- **`src/service.rs:2467`** — `resume_run` calls `self.bridge.take_continuation(&run_id)`.
- Because the stream producer never sent to `tx_cont`, the oneshot `rx` **closes** → `resume_run` matches the channel-closed / timeout branch → `replay_reason` is set → **replay fallback** (full transcript re-render + fresh CLI spawn).
- This is why stream-parked runs rarely "resolve" live: ~2-4/h (edge cases / non-stream), vs 21-27/h for non-stream.

### 1.4 Non-stream path works (contrast)
- **`src/provider/bridge/opencode.rs:1496-1501`** — In `wait_for_completion`, when tool_calls are detected the receiver is **put back** (`*rx_guard = Some(rx)`) and the loop breaks early, leaving the CLI alive.
- **`src/provider/bridge/opencode.rs:1608-1609`** — Later, `wait_for_continuation` successfully `take()`s the receiver back and reads the remaining events. Non-stream parked runs therefore resolve live normally.

## 2. Why NOT a trivial "replay by-design"?

The code **intends** live continuation on the stream path. Comment at **`src/provider.rs:3276`**:
> "Register continuation for stream path (PR-S4): stream parked runs previously had no waiter -> take_continuation always None -> replay."

i.e. PR-S4 explicitly added the stream continuation registration to *avoid* replay. It simply does not work due to the receiver-ownership conflict (§1.1) and the harmful process-kill (§1.2). So replay is a **de-facto outcome of a broken implementation**, not an intentional design.

## 3. Safe, minimal change made

A full restructure (making the main loop the continuation producer) is high-risk for the primary streaming path without a running OpenCode CLI to test. The **minimal safe** change applied:

- **`src/provider.rs` (around 3276)** — Replace the harmful `wait_for_continuation` producer spawn on the stream path with a **no-op registration + clear comment**. The oneshot is still registered (so `take_continuation` returns a waiter and resume doesn't instantly error), but we no longer spawn a task that kills the live CLI.
- Net effect: **stop the harmful CLI kill** (the actual bug that breaks stream runs), keep the replay fallback as the de-facto stream mechanism, and document the ceiling.

### `ponytail` ceiling / upgrade path
- **Ceiling**: stream-parked runs still resolve via replay, not live continuation. The main streaming loop already forwards the live events to the client, so the replay is redundant-but-harmless for the SSE consumer; the cost is one extra CLI spawn on resume.
- **Upgrade**: To make stream live-continuation truly work, the main loop in `stream_events` must **own** the continuation producer: on `RunEvent::Done` (after tool calls) it should send the collected `ContinuationOutput` to the registered oneshot `tx_cont`, and the `wait_for_continuation` producer spawn must be removed entirely. This requires a careful ownership handoff of the event stream (the merged channel) and should be validated end-to-end against a running OpenCode CLI before shipping.

## 4. Test / verification
- No CLI available in this environment to run an end-to-end tool-call stream round-trip.
- The change is **behavioral-neutral** except for removing the process-kill; replay path is unchanged and already exercised by the existing 192-test suite.
- Add when: an OpenCode CLI + bridge harness is available → assert `continuation.producer.timeout` (from the old spawn) no longer occurs on stream tool-call runs, and `resume.live_continuation.ok` fires for stream-parked runs after the §3 "Upgrade" is implemented.
