# Continuation producer guard — verification note (0.3.75)

## Finding (from STREAM_CONTINUATION_ANALYSIS.md)

Live stream continuation is unreachable by design in the current
architecture: the stream loop takes the session event receiver, and
`register_continuation` has a single (non-stream) call site. Replay is
the continuation mechanism; `ses_` resume on follow-up spawns mitigates
its cost.

## Hazard guarded

`wait_for_continuation` previously fell through to the child-process
wait/kill path when `event_rx` was already taken by the stream loop.
Killing the child there would sever the still-streaming CLI process.

## Fix (src/provider/bridge/opencode.rs)

- Receiver `None` → `warn!(target: "continuation.producer", ...)` and
  return `Err("provider_error: continuation receiver unavailable
  (stream mode)")` immediately, without touching the child. The caller
  falls back to replay.
- `keep_alive` sessions: after a continuation timeout the live CLI
  child is preserved (`warn!` + skip wait/kill) instead of being taken
  and killed. The flag is plumbed from `BridgeConfig.keep_alive`
  through `OpenCodeSession::spawn`.

## Verification

- `cargo test --lib`: 201 passed, 0 failed (2026-12-15), including the
  pre-existing continuation/bridge suites.
- No live-traffic claim is made here: stream-mode continuation remains
  replay-based by design; this change only removes the child-kill
  hazard on that unreachable path and preserves keep_alive children.
