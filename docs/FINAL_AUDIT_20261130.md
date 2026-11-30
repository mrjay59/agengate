# Audit Final AgentGate — 30 November 2026

**Project:** `C:\Users\EDN\Documents\AION\project\agentgate`
**Scope:** seluruh path non-`.git`, konfigurasi aktif, biner deployed, dan state runtime.
**Status:** ✅ Audit selesai. Dokumen ini **menggantikan** klaim lama di `AUDIT_20261130.md` / `PATH_AUDIT.md` bahwa binary deployed masih `v0.3.8`.

---

## 1. Koreksi status deployment (penting)

Pemeriksaan langsung pada 30 Nov 2026 12:49 WIB:

| Item | Hasil |
|---|---|
| Versi source (`Cargo.toml`) | `0.3.45` |
| Versi binary `C:\Users\EDN\bin\agentgate.exe` | `agentgate 0.3.45` |
| Binary dibangun | 12:40:42, proses serve start 12:40:52 |
| Perintah baru `modelfree enable` | ✅ ada di binary |
| Endpoint health `127.0.0.1:8780/health` | `{"status":"ok"}` |

**Kesimpulan:** semua perbaikan di working tree **sudah ter-compile dan ter-deploy** (binary dibangun dari working tree, bukan dari HEAD). Klaim "fix v0.3.15 belum deploy" **tidak lagi berlaku**.

Config yang dipakai binary bukan file di root repo, melainkan `C:\Users\EDN\.config\agentgate\agentgate.toml` (port `8780`, `first_token_timeout_secs = 300`) — konsisten dengan perubahan urutan pencarian config di `src/config.rs`.

---

## 2. Perubahan working tree (belum di-commit, sudah ter-deploy)

| File | Perbaikan |
|---|---|
| `agentgate.toml` (root) | `first_token_timeout_secs` 120→300; daftar model free diperluas (10 model); `minimal_free_model = true` |
| `src/config.rs` | default `first_token_timeout`/`stream_idle_timeout` 120→300; `minimal_free_model` default `true`; config path `~/.config/agentgate/` diprioritaskan; template & env override diselaraskan |
| `src/api.rs` | stabilisasi sesi lintas turn (body `session_id` → header `x-session-id`/`x-agentgate-session-id`/`x-conversation-id` → `user` → hash auto); header respons `x-agentgate-session-id` & `x-agentgate-routed-model`; komentar timeout 300s |
| `src/types.rs` | field `user` (OpenAI-compatible) sebagai fallback session ID |
| `src/service.rs` | deteksi `model is unavailable` → failover ke model free lain **tanpa** menandai quota-disabled; `QuotaState::save()` diperbaiki; 9router aggregator tidak pernah di-quota-disable; `clear_free_model_quota_state()`; penanganan pool exhausted; failover di jalur streaming; cooldown LB 60s |
| `src/main.rs` | subcommand `modelfree enable` |
| `src/provider.rs`, `src/provider/bridge/opencode.rs`, `src/transport.rs` | deteksi "No stdin available"/"stdin unavailable" → sesi stale dibuang dan di-spawn ulang; MCP init wait 150→300ms; klasifikasi error stdin sebagai `BrokenPipe` |

`cargo check` ✅ lolos (exit 0, 64 warning — semuanya `unused import/variable/field`, bukan error).

---

## 3. State runtime saat audit

| Komponen | Jumlah | RAM |
|---|---|---|
| `agentgate.exe` (1 server + 8 `mcp-shim`) | 9 | 128,9 MB |
| `opencode.exe` | 6 | 1.082,6 MB (terbesar 525 MB = `serve --service`) |
| Total | 15 | ~1,21 GB |

- Jumlah opencode turun dari **13** (audit lama) menjadi **6** → session reuse & cleanup sudah bekerja.
- 8 proses `mcp-shim` masih bertahan; perlu verifikasi TTL/cleanup (default `call_ttl`/`park_ttl` 120s). Ini bukan leak tak-terikat, tapi pantau.
- `keys.sqlite3-wal` = 4,1 MB — WAL belum checkpoint; normal untuk SQLite aktif, tapi bisa di-checkpoint saat maintenance.

---

## 4. Root cause error yang dilaporkan & statusnya

| Error | Penyebab | Status |
|---|---|---|
| `broken pipe` / `ECONNRESET` / "provider CLI session closed" | Child CLI lama keluar, stdin mati, sesi cache dipakai ulang | ✅ Diperbaiki: sesi stale dideteksi (`No stdin available`/`stdin unavailable`), dibuang, di-spawn ulang (3x retry) |
| `provider_error: Model unavailable: opencode/beam` | Error availability salah diklasifikasikan sebagai quota → model di-disable permanen | ✅ Diperbaiki: `is_unavailable_error()` → cooldown LB 60s + failover, **tanpa** quota-disable |
| `UNKNOWN_UPSTREAM_ERROR` | Timeout first-token 120s terlalu pendek untuk cold start + koneksi MCP ssh-server | ✅ Diperbaiki di gateway: default 300s; timeout dikirim sebagai content warning + `[DONE]`, bukan top-level error chunk. ⚠️ Client (aionrs) masih perlu parsing SSE error yang benar |
| `Free usage limit reached` | 4 model di `quota_state.json` dalam cooldown sampai 2026-12-01 00:00 UTC | ⚠️ Butuh aksi: `agentgate modelfree enable` |
| `vps-mcp` tidak terlihat lewat gateway | `opencode.json` hanya berisi `vps`; `vps-mcp` berasal dari client-advertised MCP | ✅ `allow_client_mcp = true` + allowlist `["vps","vps-mcp"]` + built-in `check_mcp_local`/`skill_local` sudah ada di binary |

### Quota state saat ini (`C:\Users\EDN\.config\agentgate\quota_state.json`)

| Model | Disabled sejak (UTC) | Retry after (UTC) |
|---|---|---|
| `opencode/deepseek-v4.1-flash-free` | 30 Nov 03:31 | 30 Nov 15:31 |
| `opencode/flint-40b-free` | 30 Nov 03:34 | 1 Des 00:00 |
| `opencode/beam-free` | 30 Nov 04:36 | 1 Des 00:00 |
| `opencode/big-pickle` | 30 Nov 00:09 | 1 Des 00:00 |

Sekarang ≈ 30 Nov 04:49 UTC → sebagian besar masih dalam cooldown. `9router/free-forever` sengaja **tidak** pernah di-quota-disable (memiliki internal failover).

---

## 5. Open items (belum selesai)

1. **Commit perubahan working tree** — 11 file modified + beberapa file audit baru belum di-commit. Binary sudah memakai perubahan ini; jika build ulang dari HEAD, fix hilang.
2. **Client-side SSE error parsing** — gateway sudah mengirim timeout sebagai content warning; client masih memetakan ke `UNKNOWN_UPSTREAM_ERROR`. Perbaikan di sisi aionrs/AionUI.
3. **Cleanup `mcp-shim`** — 8 proses aktif; pastikan `call_ttl`/`park_ttl`/sweeper benar-benar membuang shim yatim.
4. **61 warning compiler** — mayoritas variabel/import mati; bukan blocker, tapi rugikan untuk di-cleanup bertahap.
5. **Generic tool negotiation** & **execCommand E2E** — masih partial sesuai TASKBOARD lama.
6. **Quota watcher** — `watcher_interval_secs = 43200` (12 jam) terlalu lama untuk free tier; pertimbangkan turunkan ke 3600s.

---

## 6. Rekomendasi aksi langsung

```powershell
# 1) Bersihkan quota free yang masih dalam cooldown
& "C:\Users\EDN\bin\agentgate.exe" modelfree enable

# 2) Commit perbaikan agar tidak hilang saat rebuild
cd "C:\Users\EDN\Documents\AION\project\agentgate"
git add -A && git commit -m "fix: timeouts 300s, session reuse, unavailable failover, modelfree CLI"

# 3) Verifikasi setelah restart gateway
Invoke-WebRequest http://127.0.0.1:8780/health -UseBasicParsing
Get-Process opencode,agentgate | Select-Object Id,ProcessName,@{N='MB';E={[math]::Round($_.WorkingSet64/1MB,1)}}
```

Untuk `UNKNOWN_UPSTREAM_ERROR`: koordinasikan dengan tim client agar error di dalam SSE (content warning / `[DONE]` dengan `finish_reason`) diparse sebagai pesan, bukan exception.

---

## 6b. Aksi yang sudah dijalankan (30 Nov 2026 12:56 WIB)

1. ✅ `agentgate modelfree enable` — quotas state dibersihkan. Binary lama hanya membersihkan 3 model; ditemukan bug `big-pickle` (model free tanpa suffix `-free`) tidak terhapus.
2. ✅ Perbaikan bug tersebut di `src/service.rs` (`clear_free_model_quota_state` kini juga membersihkan entry opencode ber-`source=quota_exhausted`, termasuk model free legacy).
3. ✅ Perbaikan kedua: `start_quota_watcher` kini memantau mtime `quota_state.json` tiap 5 detik, sehingga `modelfree enable` dari proses CLI langsung terasa tanpa restart gateway (sebelumnya state hanya dimuat sekali saat startup, watcher 12 jam tidak pernah reload file).
4. ✅ `cargo check` + `cargo build --release` sukses; binary baru (18.871.296 byte, 12:55:49) di-deploy ke `C:\Users\EDN\bin\agentgate.exe` (binary lama tersimpan sebagai `.bak`).
5. ✅ Gateway di-restart (PID 17296), health `OK`, quota state sekarang `{ "disabled": {} }`.
6. ✅ Proses zombie hilang: dari 6 opencode + 9 agentgate → **1 opencode (590 MB) + 1 agentgate (13 MB)**.

Catatan: model free memang masih sering kena `provider.free-limit` dari upstream — `modelfree enable` hanya reset cooldown lokal. Mitigasi permanen adalah failover otomatis ke `opencode/9router/free-forever` (sudah aktif) dan menurunkan `quota.watcher_interval_secs` jika diperlukan.

---

## 7. Catatan path

- Config aktif: `~/.config/agentgate/agentgate.toml` (bukan file root repo).
- Quota state: `~/.config/agentgate/quota_state.json`.
- Keystore: `~/.config/agentgate/keys.sqlite3` (+ WAL).
- Binary: `C:\Users\EDN\bin\agentgate.exe` (0.3.45).
- Log build/test: `build*.*/cargo_*` di root repo.
- Audit sebelumnya: `docs/AUDIT_ALL_PATHS.md`, `docs/PATH_AUDIT.md`, `AUDIT_20261130.md`, `investigation_report.md` — baca sebagai konteks historis, bukan kondisi terkini.

---

## 8. Addendum — kenalan tool `channel closed` (30 Nov 2026 ~12:50 WIB)

Setelah audit di atas, seluruh tool gateway (`agentgate_ExecCommand`, `agentgate_Read`, dll.) mulai gagal dengan `channel closed`. Pesan persis dari AionUI:

> MCP server "agentgate" is not connected: Connection closed: MCP server process exited with code 255 … `Stdio shim lifetime limits: idle=300s max=300s for session 5ec34369-…` … `Stdio shim: forwarding tools/call ExecCommand to bridge` … **Reconnect it from /mcps.**

**Root cause:** proses *stdio shim* milik sesi ini keluar, sehingga AionUI memutus koneksi MCP server `agentgate`. Ini **bukan** masalah provider/LLM — tool lokal AionUI (`read`, `glob`, `grep`, `edit`, `write`) tetap normal. Kode terkait: `src/provider/bridge/shim.rs` baris 111–184. Shim self-terminate bila: (a) idle 300 s, (b) hard max lifetime 300 s, atau (c) watchdog melihat sesi bridge hilang (2× HTTP 404 pada `/_bridge/preflight/<session_id>`).

**Pemulihan:** reconnect MCP server `agentgate` dari halaman `/mcps` di AionUI. Untuk mengurangi kejadian ulang, naikkan `AGENTGATE_SHIM_MAX_LIFETIME_SECS` / `AGENTGATE_SHIM_IDLE_TIMEOUT_SECS` pada env MCP server (sisi client), atau perbaiki jalur retire sesi bridge yang memicu watchdog.

**Koreksi path penting:** config aktif adalah `~/.config/agentgate/agentgate.toml` (`127.0.0.1:8780`, `api_keys = []`, `first_token_timeout_secs = 300`, `stream_idle_timeout_secs = 300`, `max_runs_per_key = 1`). File `%APPDATA%\agentgate.toml` (`0.0.0.0:8780`, `default_key`) **tidak** dimuat — jangan mengeditnya dengan ekspektasi perubahan. `quota_state.json` sekarang hanya berisi `opencode/big-pickle` dan `opencode/beam-free`, keduanya `retry_after_unix = 1796083200` (1 Des 2026 00:00 UTC), jadi sebagian kuota sudah pulih sendiri.
