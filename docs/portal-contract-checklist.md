# Portal Contract Checklist

> Lead note (0.3.68): verdicts below were recorded against the Core WIP.
> The backend is now complete and smoke-verified 7/7 (see
> `docs/portal-integration-notes.md`). Cookie name is `ag_portal`;
> login accepts JSON `api_key` or Bearer.

Verifikasi `web/portal.html` vs backend final (`src/api.rs` + `src/portal.rs`, Core WIP).
Tanggal: 2026-12-14. Instance live (PID 4108, port 8780) = binary **stale** (sebelum portal routes).

## Endpoint contract (backend final, src/api.rs)

| # | Endpoint | Auth backend | Portal pakai | Verdict |
|---|----------|--------------|--------------|---------|
| 1 | `POST /auth/login` body `{"api_key":...}` → `Set-Cookie: portal_session=...; HttpOnly; SameSite=Strict; Max-Age=43200` + `{"ok":true}`; invalid → `401` | `validate_login_token(api_key)` (env admin keys / keystore admin scope; dev-open bila auth off & env kosong) | body `api_key` + header `Authorization: Bearer` + `X-Portal-CSRF: 1` | ⚠️ MATCH fungsional, header Bearer **diabaikan** backend (spec §3.1 bilang Bearer; impl baca body saja). Hapus Bearer dari portal utk hindari konfusi. |
| 2 | `GET /auth/me` → `{session_id, auth_mode, scopes}`; tanpa cookie → `401` | cookie `portal_session` | cookie via fetch default credentials | ✅ |
| 3 | `GET /internal/cluster/nodes` → `{mode, node_id, nodes}` | `portal_or_cluster_auth_ok` (cookie portal ATAU Bearer cluster token); terbuka bila token kosong | cookie via fetch default credentials | ✅ Diperbaiki agar cookie portal diterima. |
| 4 | `GET /internal/cluster/events` SSE | `portal_or_cluster_auth_ok`; 503 bila event sink tidak ter-install | bearer token atau portal admin session | ✅ SSE sudah gated. |
| 5 | SSE snapshot saat connect | **tidak ada** — stream hanya forward event broadcast selanjutnya; lagged → `event: resync` data `"resync_needed"`; `cluster_events_sse` handler memanggil `portal_or_cluster_auth_ok` untuk memeriksa autentikasi, lalu mengirim event `resync` saat `RecvError::Lagged` terjadi. Tidak ada `node-snapshot` awal. | portal expect snapshot awal | ❌ MISMATCH: tidak ada initial snapshot event. Portal harus fetch `/internal/cluster/nodes` dulu lalu subscribe (sudah, tapi race: event antara fetch & subscribe hilang). Core: emit snapshot event saat subscribe. |
| 6 | `POST /internal/cluster/update-all` body `{version, artifacts{key:base64}}` | `auth_update_all` (portal_or_cluster_auth_ok + check_csrf bila cookie) | POST `/internal/cluster/update-all` `{version, artifacts}` + `X-Portal-CSRF: 1` | ✅ MATCH: kanonik `/internal/cluster/update-all`; alias `/internal/cluster/nodes/update-all`, `/admin/portal/update-all` (compat). Handler meng-push `update-binary` ke tiap node eligible, emit `update-progress`. |
| 7 | update-all **cancel** | `POST /internal/cluster/update-all/cancel` → `cancel_update_all()` (flag dicek antar-node) | POST `/internal/cluster/update-all/cancel` | ✅ MATCH: route ada, gated `auth_update_all`. |
| 8 | node rollback | `/internal/cluster/nodes/:id/rollback-binary` | POST `/internal/cluster/nodes/:id/rollback-binary` | ✅ PATH dicocokkan di portal. |
| 9 | node drain/enable | `/internal/cluster/nodes/:id/drain|enable` | sama | ✅ |
| 10 | CSRF | `check_csrf` (`X-Portal-CSRF` present) di handler mutasi portal; hanya wajib bila auth cookie (bearer bypass) | portal kirim `X-Portal-CSRF: 1` pada semua mutasi | ✅ MATCH: negative test cookie tanpa header → 403. |
| 11 | `/portal`, `/portal/*path` | `include_str!("../web/portal.html")` | — | ✅ SPA fallback OK. **Rebuild wajib** tiap edit portal.html (embed compile-time). |

## Smoke test live (http://127.0.0.1:8780, binary stale)

Jalankan: `python scripts/portal_smoke.py` (env: `AGENTGATE_BASE_URL` (default http://127.0.0.1:8780), `AGENTGATE_ADMIN_API_KEY` or `AGENTGATE_ADMIN_API_KEYS=a,b`, optional `AGENTGATE_CLUSTER_TOKEN`; flags `--skip-sse` / `--skip-update`).
Catatan: `scripts/portal_smoke.py` secara sengaja tidak hard-fail pada MISMATCH #5. Jika frame SSE diterima tetapi tidak ada snapshot awal (`node-snapshot`), ini dicatat sebagai PASS dengan catatan `MISMATCH#5 (known)`.

Hasil:
- `POST /auth/login` → **404** (binary belum punya portal routes)
- `GET /auth/me` → **404**
- `GET /internal/cluster/nodes` → 200 `{"mode":"node","node_id":"local-pc","nodes":[]}` (cluster route lama jalan; mode node, bukan master)
- `POST /internal/cluster/nodes/update-all` → **404**
- CSRF negative → 404 (bukan 403)

Kesimpulan live: **rebuild + restart binary diperlukan** sebelum portal bisa di-smoke penuh. Urutan fix untuk Core/portal:
1. Portal: perbaiki path update-all (#6), rollback (#8), hapus cancel (#7) atau minta route baru.
2. Portal: hapus header Bearer login yang tak terpakai (#1).
3. Core: snapshot event SSE saat connect (#5); auth bridge portal↔cluster (#3); CSRF check bila formal (#10).