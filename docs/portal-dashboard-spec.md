# Spesifikasi Portal Dashboard AgentGate

Status: DRAFT v1 (audit source 2026-12-14, base binary 0.3.65). Dokumen ini adalah
spesifikasi implementasi — bukan deskripsi fitur yang sudah ada. Semua endpoint yang
disebut "baru" belum terimplementasi.

## 1. Pendahuluan

Portal dashboard adalah antarmuka web yang disajikan **langsung oleh binary
agentgate master** (satu binary, tanpa proses/server terpisah) untuk:

1. Melihat daftar node cluster dan status kesehatannya.
2. Melihat (secara animasi) ke node mana master mendistribusikan request.
3. Login ke portal.
4. Mengelola API key, provider CLI (opencode dkk.), dan provider HTTP.
5. Update binary semua node dengan satu klik (one-click all-node update).

Non-goals v1: sistem username/password multi-user, billing, edit config file mentah
(editor TOML di browser), dan pengelolaan node non-cluster (standalone tetap didukung
sebagai tampilan read-only).

## 2. Inventori endpoint yang sudah ada (terverifikasi dari source)

Router utama terdaftar di `src/api.rs` fungsi `api()` (±baris 30–81):

| Grup | Method & Path | Auth aktual | Source |
|---|---|---|---|
| Public | `GET /` | tanpa auth | `api.rs:30` |
| Public | `GET /v1/models`, `POST /v1/chat/completions` | keystore middleware bila lifecycle auth aktif; tanpa auth bila nonaktif (perilaku default saat ini) | `api.rs:31-32` |
| Ops | `GET /health`, `GET /_metrics` | tanpa auth | `api.rs:33-34` |
| Bridge internal | `/_bridge/mcp/:session_id` (POST/DELETE), `/_bridge/resolve/:call_id`, `/_bridge/preflight/:session_id` | token sesi bridge | `api.rs:35-37` |
| Cluster | `POST /internal/cluster/join`, `POST /internal/cluster/heartbeat` | `cluster_auth_ok`: Bearer == `cluster.join_token` atau `cluster.node_auth_token`; **terbuka bila kedua token kosong** (dev default) — bukan keystore scope | `api.rs:39-40,2365` |
| Cluster | `GET /internal/cluster/nodes`, `GET /internal/cluster/status` | `cluster_auth_ok` (sama seperti di atas) | `api.rs:41,44` |
| Cluster | `POST /internal/cluster/nodes/:id/drain`, `.../enable` | `cluster_auth_ok` | `api.rs:42-43` |
| Cluster | `POST /internal/cluster/model-disabled` | `cluster_auth_ok` | `api.rs:45` |
| Cluster | `POST /internal/cluster/update-binary`, `POST /internal/cluster/rollback-binary` (sisi node) | `cluster_auth_ok`; update juga digate `allow_binary_update` di config node | `api.rs:46-47` |
| Cluster | `POST /internal/cluster/nodes/:id/update-binary`, `.../rollback-binary` (master-push) | `cluster_auth_ok` | `api.rs:48-49` |
| Gateway admin | `/admin/providers` CRUD + `POST /admin/providers/*id` (test), `/admin/models` CRUD + `POST /admin/models/sync`, `/admin/combos` CRUD, `/admin/proxies` CRUD+test, `/admin/pools` PUT | `require_admin` (`src/admin.rs:49`): no-op bila lifecycle auth nonaktif; selain itu API key env admin, `[auth] admin_keys`, atau keystore key berscope `admin` | `api.rs:52-65` |
| Keystore admin | `/admin/keys` GET/POST, `/admin/keys/:id` GET/PATCH, `/:id/revoke`, `/:id/rotate`, `/admin/usage`, `/admin/quotas` (+ per-key) | `require_admin` (bootstrap: pembuatan key pertama diizinkan saat store kosong) | `api.rs:69-75`, `admin.rs:49-67` |
| Legacy alias | `POST /admin/provider`, `/admin/key`, `/admin/proxy`, `/admin/skill`, `/admin/mcp` | handler legacy di `api.rs` | `api.rs:77-81` |
| Runtime | `GET /internal/runtime/context` | tanpa auth khusus di handler | `api.rs:64` |

Fakta penting untuk desain portal:

- **Tidak ada sistem sesi/cookie login** — autentikasi yang ada murni Bearer API key
  (keystore `agk_…`, scope per-key) dan token cluster terpisah.
- **Tidak ada feed event routing** — keputusan distribusi master hanya ada sebagai
  log tracing (`cluster.proxy.failover`, `cluster.master_http_failover`, `cluster.join`,
  dst. di `src/api.rs`) dan state registry (`src/cluster.rs`).
- Data node per record (`NodeRecord`, `src/cluster.rs:12`): `id, url, mode, weight,
  max_inflight, tags, can_execute, version, last_seen_ms, healthy, inflight, drained,
  disabled_models` (map model→status disabled per node).

## 3. Login page (BARU)

Prinsip v1: **API key admin sebagai kredensial login** (tidak ada username/password).

- Halaman `/portal/login`: form satu field "Admin API Key" + tombol Masuk.
- `POST /auth/login` (BARU): body `{"api_key": "…"}`; server memvalidasi dengan
  urutan yang sama seperti `require_admin` (`admin.rs:49`): key env admin →
  `[auth] admin_keys` → keystore `authenticate()` dan wajib berscope `admin`.
  Sukses → buat sesi server-side (token acak 256-bit, store in-memory bounded:
  maks 128 sesi, TTL 12 jam sliding) dan set cookie **`ag_portal`**:
  `HttpOnly; Secure (bila request HTTPS); SameSite=Strict; Path=/portal`.
  Status salah-format/unauthorized mengembalikan 401 generik yang sama (tanpa
  membocorkan alasan).
- `GET /auth/me` (BARU): identitas sesi saat ini (nama key, scopes, kedaluwarsa) —
  untuk header portal dan gating menu frontend.
- `POST /auth/logout` (BARU): hapus sesi server-side + `Set-Cookie` kedaluwarsa.
- **CSRF**: semua mutasi ber-cookie wajib header kustom `X-Portal-CSRF: 1`
  (didukung `SameSite=Strict` sebagai lapis kedua); request tanpa header ditolak 403.
- Bila lifecycle auth **nonaktif** di server (`auth_enabled()` false — default saat
  ini), portal terbuka tanpa login dalam mode "dev" dengan banner peringatan
  eksplisit; login page dilewati. Ini disengaja agar tidak mengunci operator dari
  instalasi default, dan harus dicatat di UI.
- Rate limit login: maks 5 percobaan gagal / menit / IP (in-memory).

## 4. Halaman daftar node

- Sumber data: `GET /internal/cluster/nodes` (sudah ada) — polling **2 detik**
  (cukup untuk inflight; traffic animasi memakai SSE di §5).
- Tampilan per node: nama/id, URL, versi binary, status sehat (healthy/drained),
  inflight/max_inflight (bar), model yang sedang disabled beserta countdown
  `retry_after` bila aktif, dan terakhir terlihat (last_seen).
- Aksi: **Drain** / **Enable** (`POST .../nodes/:id/drain|enable`, sudah ada) dengan
  dialog konfirmasi; tombol dinonaktifkan untuk node master itu sendiri sesuai
  `can_execute`/mode.

## 5. Visualisasi traffic master→node (animasi, endpoint BARU)

Endpoint baru: `GET /internal/cluster/events` (SSE, auth sesi portal **atau**
Bearer admin — pola broadcast meniru `BridgeServer::subscribe_tool_events`
(`src/bridge.rs:320`) dengan penanganan `RecvError::Lagged` seperti di
`src/provider.rs`).

Emitter di-hook pada titik yang sudah ada di master loop `src/api.rs`:

| Event | Titik hook | Field wajib |
|---|---|---|
| `selected` | target dipilih di cluster loop (±`api.rs:465`) | `ts, request_id, session_id, model, node_id, attempt` |
| `precommit-reject` | `proxy_chat_to_node` mengembalikan Err quota dari buffer (§0.3.65) | `ts, node_id, model, reason` |
| `retry` | `cluster.proxy.failover` / `cluster.proxy.error` (±`api.rs:487,493`) | `ts, from_node, status/error, attempt` |
| `http-failover` | branch `master_http_fallthrough` (±`api.rs:520`) | `ts, original_model, failover_model, provider_id` |
| `quota-notice` | `record_model_disabled` (`src/cluster.rs:376`) | `ts, origin_node_id, model, retry_after_unix` |
| `node-snapshot` | heartbeat 10 dtk / join, sebagai jantung animasi | `ts, nodes[]` (ringkasan inflight per node) |

Contoh payload:

```json
{"ts": 1797237944798, "event": "http-failover", "request_id": "9c2f…",
 "session_id": "auto:07276f…", "original_model": "agg/opencode/big-pickle",
 "failover_model": "9router/free-forever", "provider_id": "9router"}
```

Kebijakan stream: live-only (tanpa replay historis; snapshot node dikirim segera
setiap client connect), channel broadcast terbatas (512) — client yang lag
menerima event `resync` berisi snapshot terbaru lalu melanjutkan. Frontend
menggambar satu simpul master di tengah dan satu simpul per node; setiap event
`selected/retry/http-failover` menganimasikan paket sepanjang busur
master→node (atau node→master untuk balasan), dengan intensitas animasi proporsional
inflight dari `node-snapshot`.

## 6. Halaman API keys & providers

### 6.1 API keys (memakai ulang endpoint yang ada)

`POST /admin/keys` dengan payload persis `CreateKeyRequest` (`src/keystore.rs:56`):
`name` (wajib), `scopes[]`, `allowed_providers[]`, `allowed_models[]`,
`expires_at` (unix, null=never), `max_uses_total`, `quota{...}`.
Respons berisi `secret` plaintext **sekali ini saja** — UI menampilkan modal
"salin sekarang" dan tidak pernah lagi menampilkannya (list hanya metadata).
Aksi lain: PATCH (edit), revoke, rotate (secret baru tampil sekali), serta panel
usage/quota dari `GET /admin/usage` dan `/admin/quotas`.

### 6.2 Providers CLI & HTTP (memakai ulang endpoint yang ada)

Form dibagi dua mode yang memetakan persis ke `ProviderConfig` (`src/config.rs:714`):

- **CLI (opencode/gemini/ollama/…)**: `id, bin, models[], models_cmd[], chat_cmd[],
  keep_alive, transport, enabled`.
- **HTTP (`type="http_openai_compatible"`)**: `id, base_url, chat_completions_path,
  models_path, auth_type (bearer|header|none), api_key_env` (direkomendasikan;
  `api_key` inline hanya dengan peringatan), `api_key_prefix, mapping_status,
  timeout_secs, max_retries, forward_tools/tool_choice/response_format/stream,
  default_model, models[]` seed-catalog.
- Setelah simpan: tombol **Test** (`POST /admin/providers/*id` sudah ada) dan
  **Sync models** untuk HTTP (`POST /admin/models/sync`).
- Secret yang tersimpan tidak pernah dirender kembali (field api_key selalu
  kosong/tertutup di UI edit).

## 7. One-click all-node update

Yang sudah ada: push per node `POST /internal/cluster/nodes/:id/update-binary`
(kini dipakai operator manual; drain otomatis, tunggu rejoin 90 dtk, undrain;
gagal → 409 + node tertinggal drained).

Usulan portal:

- Endpoint orkestrasi BARU `POST /admin/portal/update-all` (scope admin):
  body `{version, artifacts: {linux_x86_64: {sha256, upload_id|url}, windows_x64: {...}}}`,
  menjalankan push **sekuensial per node** memakai handler yang sama, mengembalikan
  `202` + stream progresnya lewat `/internal/cluster/events`
  (event `update.progress` per node: queued→drained→pushing→restarting→rejoined|failed).
- UI: pilih versi → tabel node dengan versi target per platform → tombol
  "Update All" (konfirmasi) → progres per baris node secara langsung.
- **Caveat Windows (wajib tampil di UI)**: binary Windows ter-stage sebagai
  `.new` dan baru terpasang setelah swap manual/launcher; status node Windows
  ditampilkan sebagai `manual-action-required` sampai launcher startup
  (task terpisah) landing. Rollback per node memakai endpoint yang sudah ada.
- Global kill-switch: tombol berhenti di tengah jalan menghentikan antrean
  (node yang sedang diproses dibiarkan menyelesaikan siklusnya).

## 8. Arsitektur frontend

- **Satu binary tetap**: aset portal diembed ke binary agentgate dan disajikan dari
  router yang sama di path `/portal/*` (login di `/portal/login`).
- Pilihan embed: **satu file HTML mandiri** (`include_str!` — inline CSS/JS vanilla,
  tanpa build step/toolchain npm baru). Trade-off: tidak ada framework komponen,
  tetapi nol dependensi build dan perilaku identik di semua platform — sesuai
  kendala distribusi single-binary saat ini. Migrasi ke framework JS penuh hanya
  bila kebutuhan melebihi kemampuan satu file (keputusan fase-2).
- Komunikasi: SSE untuk events (§5), polling 2 dtk untuk node list sampai SSE
  tersedia, fetch biasa untuk CRUD admin.

## 9. Keamanan

- Matriks scope: halaman & aksi `/admin/*` mengikuti `require_admin`
  (`admin.rs:49`); cluster endpoints mengikuti `cluster_auth_ok`
  (`api.rs:2365`) — portal memakai sesi login untuk keduanya melalui header sesi
  yang diterjemahkan server menjadi identitas yang sesuai per grup.
- Cookie sesi: `HttpOnly`, `SameSite=Strict`, `Secure` bila HTTPS, TTL 12 jam.
- CSRF: header kustom wajib pada semua mutasi cookie-authenticated.
- Secret: plaintext API key baru tampil sekali; `api_key` provider tidak pernah
  di-render; log audit aksi admin mengikuti pola event tracing yang sudah ada
  (mis. `key.created` di `admin.rs:95`) dan ditambah untuk
  login/logout/update-all.
- Cache: respons halaman portal berheader `Cache-Control: no-store`.

## 10. Milestone

**MVP**
- Login API-key (sesi cookie), node list + drain/enable, halaman API keys
  (create/list/revoke/rotate), halaman providers (CLI + HTTP + test),
  one-click update per node dari UI (push manual yang sudah ada).
- Kriteria terima: login→daftar node sesuai registry live; create key tampil
  sekali; tambah provider HTTP 9router lalu test sukses; update satu node
  terpantau sampai rejoin.

**Phase 2**
- Animasi traffic SSE (§5), orchestrasi update-all dengan progres stream,
  panel usage/quota, riwayat event routing.
- Kriteria terima: animasi mengikuti keputusan routing nyata (selected/retry/
  http-failover) dengan latensi tampil <1 dtk sejak event; update-all
  menyelesaikan semua node eligible tanpa campur tangan terminal.

## 11. Risiko & pertanyaan terbuka

- **Backpressure SSE**: saat failover storm (teramati 318 event http-failover/24j
  di master) broadcast 512 harus cukup dengan kebijakan drop+resync (§5).
- **Launcher swap Windows** belum ada — one-click update Windows baru tuntas
  end-to-end setelah itu; sampai saat itu UI menandainya manual-action-required.
- **Login API-key** berarti sesi portal sekuat key admin itu sendiri; rotasi key
  harus menginvalidasi sesi turunannya (dirancang: sesi menyimpan hash key).
- Apakah portal boleh terbuka saat lifecycle auth nonaktif (mode dev §3)?
  Default spec: ya, dengan banner peringatan — perlu konfirmasi produk.
