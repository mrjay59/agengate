# Portal Integration Notes

## Summary
Smoke test script created (`scripts/portal_smoke.py`).

## Contract Checklist & Assumptions
- **Auth**: Frontend `portal.html` sends JSON `{"api_key": "..."}` to
  `POST /auth/login`; the backend also accepts `Authorization: Bearer <key>`.
  Session cookie is `ag_portal` (HttpOnly, SameSite=Strict, 12h).
- **CSRF**: `X-Portal-CSRF: 1` header required for cookie-authenticated
  mutative endpoints (enforced in `main.rs` middleware, `/auth/login`
  exempt; bearer-authenticated cluster calls unaffected).
- **SSE**: `GET /internal/cluster/events` supports cookie auth (or cluster
  bearer), sends an initial `node-snapshot` JSON frame, then routing and
  update-progress events as default SSE messages.
- **Update**: `POST /internal/cluster/update-all` accepts the portal JSON
  `{version, artifacts:{platform: base64}}` and the raw-binary +
  `x-update-version` format. Empty body => 400 (no push).

## Lead review (0.3.68)
The earlier "backend missing" assessment is superseded: portal backend is
implemented (`src/portal.rs`, handlers in `src/api.rs`, routes registered,
event hooks wired) and verified:
- `cargo test --lib`: 187 passed (Windows + WSL).
- `cargo test --test portal_update_all_test`: 6 passed.
- `scripts/portal_smoke.py` against a locally built 0.3.68 binary: 7/7
  (login, /auth/me, nodes, SSE snapshot, update-all dry-run 400, CSRF 403
  negative, CSRF-positive validation 400).
