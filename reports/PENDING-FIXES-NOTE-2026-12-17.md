# Note: 3 Perbaikan dari Investigasi (dicatat 2026-12-17)

Sumber: `reports/9ROUTER-TIMEOUT-REPORT.md` (commit `0158f70`),
`reports/CONTEXT-LOSS-REINVESTIGATION-2026-12-17.md` (Runtime-Context Dev),
`reports/CONTEXT-LOSS-INVESTIGATION.md` + `reports/CONTEXT-LOSS-FAILOVER-INVESTIGATION.md` (16 Des).
Status dibuat lead setelah verifikasi diff, test, dan metrik log live kedua node.

| # | Perbaikan | Status |
|---|---|---|
| 1 | Timeout HTTP payload besar ke 9router | Mitigasi config LIVE di node-ai; fix kode ter-commit `a819ca6` dan **ter-deploy semua node 2026-12-17** |
| 2 | Gap context-loss pasca 0.3.81 | Investigasi selesai; fix kode ditugaskan ke Core (task `01a28361-b422-71c0-9051-dfe40cae65f2`), belum ter-deploy |
| 3 | Model mati `seaglass-alpha-free` / watcher tidak mem-prune katalog | Scrub config semua node **selesai 2026-12-17**; fix kode menyatu dengan #2 |

---

## Fix 1 — HTTP timeout payload besar (9router, `127.0.0.1:20128`)

Akar penyebab: total deadline reqwest 120 dtk (`src/provider/http.rs:182`,
default `src/config.rs:839`/`src/provider/mappings.rs:162`) habis oleh payload
369–504 KB yang TTFT-nya menembus 120 dtk di upstream free tier; retry efektif
0 karena `max_retries` absen di TOML (`src/config.rs:801-802` serde default 0).
4 timeout / 785 sukses 24 jam; 9router sehat untuk payload kecil (TTFT ±2 dtk).

- [x] **Mitigasi config LIVE node-ai** (2026-12-17): provider `9router` di
  `/root/.config/agentgate.toml` → `timeout_secs = 300`, `max_retries = 1`,
  `retry_backoff_ms = [2000]`, `stream_idle_timeout_secs = 120`.
  Backup: `agentgate.toml.bak-20261217-timeout`. Terverifikasi: service active,
  `/health` ok, chat kecil end-to-end 200 dalam 3,3 dtk.
- [x] **Fix kode byte-budget**: `max_http_payload_bytes` (default 262144) di
  `LimitsConfig` (`src/config.rs`) + byte budget di `apply_http_payload_window`
  (`src/service.rs`). Revisi lead selesai: shadow `dropped_bytes` diperbaiki,
  byte pesan system + tools masuk hitungan budget, nama event tetap
  `http.payload_windowed` dengan field byte baru. 6 unit test terverifikasi
  lulus oleh lead (`cargo test --lib byte_cap`). **Ter-commit `a819ca6`**
  (pushed ke `recover`). **Ter-deploy ke semua node 2026-12-17** atas
  konfirmasi user (Linux sha256 `c60c800a…f6b7e`, Windows `e514c971…27809d`,
  semua melaporkan `agentgate 0.3.81`; node-ai terverifikasi e2e 200).

## Fix 2 — Gap context-loss pasca 0.3.78–0.3.81

Bukti live sejak 2026-12-16 12:00: asterisk `resumed_cli` 27 true / 60 false,
`force_fresh` 30, `model.pin.preferred` = 0 di asterisk **dan** node-ai;
node-ai `http.payload_windowed` = 702. Resume kini jalan sebagian (sebelumnya
0/29 di lokal), pin tetap tidak pernah tercatat.

- [ ] **Urutan failover vs client-gone**: `skip_retry_when_client_gone`
  (`src/service.rs:3817`) berjalan sebelum blok unavailable (`src/service.rs:3908`)
  sehingga failover dilewati dan model mati tidak masuk cooldown.
- [ ] **Live catalog sync**: quota watcher (`src/service.rs:1044-1102`) me-refresh
  dari stub bridge `scan_models` yang mengembalikan daftar TOML statis
  (`src/provider.rs:2376-2379`), bukan katalog live `opencode models`.
- [ ] **Caps & identitas sesi**: `derive_auto_session_id` bergantung hash awal
  (`src/api.rs`); render caps fresh-spawn (`max_history_messages`,
  `max_prompt_chars`); pin/stored-session in-memory hilang saat restart
  (persistensi hanya opsional).
- [ ] Akar `pin.preferred = 0`: bypass reroute kuota + tiadanya sinkronisasi
  katalog live (analisis Runtime, laporan reinvestigasi §2–3).

Implementasi fix #2 dijadwalkan setelah revisi Fix 1 (file yang sama:
`src/service.rs`, `src/provider.rs`), oleh Core-Cluster Dev.

## Fix 3 — Model mati `opencode/seaglass-alpha-free` (watcher ≠ updater TOML)

- Katalog live `opencode models` di node-ai dan asterisk **tidak** memuat
  seaglass, tetapi daftar TOML statis di semua node (termasuk local-pc baris 65)
  masih memuatnya dan gateway `/v1/models` masih menawarkannya.
- Watcher 12 jam hanya me-refresh daftar free-model di memori + re-enable
  quota-disabled; tidak pernah menyunting `agentgate.toml`, dan sumber
  refresh-nya stub statis (lihat Fix 2) sehingga seaglass tidak pernah terprune.
- Korban terbaru: Runtime-Context Dev, 2026-12-17T08:47:10Z di asterisk —
  spawn error `provider.no-route`, lalu `client disconnected; skipping
  retry/failover ... error_class="other"`; seaglass tidak pernah ter-disable
  (0 event), sehingga kesalahan yang sama berulang setiap turn.

- [x] **Ops**: hapus `opencode/seaglass-alpha-free` dari `models` di TOML
  node-ai, node-asterisk, node-5, local-pc + restart. **Selesai 2026-12-17**
  atas konfirmasi user, digabung dalam jendela deploy Fix 1 (satu restart per
  node). Backup per node: `*.bak-20261217-seaglass-scrub`. Terverifikasi:
  `seaglass` = 0 di config dan di `/v1/models` semua node; semua service
  health ok.
- [ ] **Kode**: menyatu dengan Fix 2 — perlakukan unavailable sebelum cek
  client-gone (minimal disable+cooldown tetap dicatat), klasifikasikan
  "model unavailable" di `transport::classify_message` (saat ini `Other`),
  dan hubungkan refresh katalog bridge provider ke scan live.
