# Stream terminal fail-fast (0.3.75)

## Symptom

When the internal provider failover chain ended with no meaningful
output, the stream completed silently: the API layer only saw the
absence of a first token and burned its 90s + 120s first-token timers
(~210s silence) before retrying/failing.

## Root cause

In `src/service.rs` the failover loop captured chain errors
(`captured_or_err`) for logging, but the DONE-without-output branch
only logged `provider stream DONE` and never forwarded a terminal
error across the `RunEvent` channel.

## Fix

- Record the last captured chain error in `last_chain_err_message`
  (`Option<String>`, set where `captured_or_err` is handled).
- On DONE with `had_meaningful_output == false`, emit a terminal
  `RunEvent::Error { code: "no_meaningful_output" }` carrying the last
  chain error (or a generic message when none was captured), so the
  API layer fails fast instead of waiting out the first-token timers.

## Verification

- `cargo test --lib`: 201 passed, 0 failed (2026-12-15).
- Related: session effective-model pinning (same release) reduces how
  often the chain is entered at all by keeping consecutive turns on the
  last successful model.
