# AgentGate — Final Verified Status (2026-11-30)

> Tindak lanjut dari `AUDIT_20261130.md`, `docs/AUDIT_ALL_PATHS.md`, dan `docs/PATH_AUDIT.md`.
> Semua angka di bawah **diverifikasi langsung dari runtime + source**, bukan dari audit lama.

## 1. Deployment Gap — ✅ RESOLVED

| Item | Audit lama | Sekarang (terverifikasi) |
|---|---|---|
| Source (`Cargo.toml`) | 0.3.45 | 0.3.45 |
| Binary `target/release/agentgate.exe` | 0.3.45 | 0.3.45, SHA256 `4AC1E92F…554B1BF` |
| Binary `C:\Users\EDN\bin\agentgate.exe` | **0.3.8 (stale)** | **0.3.45 — hash identik** `4AC1E92F…554B1BF` |
| Proses gateway live (PID 21304) | v0.3.8 | start 12:40:52, setelah rebuild binary 12:40:42 → **v0.3.45 aktif** |
| `Health` endpoint | — | `{"status":"ok"}` |
| `modelfree enable` command | tidak ada | ✅ tersedia di binary live |

**Kesimpulan:** semua perbaikan source (session reuse, keep-alive, quota failover, builtin MCP/skill tools,
SSE error chunk, bounded metrics) **sudah aktif di runtime**. Rekomendasi P1 audit lama sudah terpenuhi.

## 2. Build & Test — ✅ HEALTHY

- `cargo check --tests` → **exit 0** (compile error `E0061` lama sudah tidak ada).
- `cargo test --lib` → **143 passed, 0 failed** (0.50s).
- Test observability baru (`metric_label_maps_are_bounded`) lolos → unbounded `HashMap` metrik sudah dibatasi
  oleh `MAX_LABEL_SERIES`.
- Sisa **61 warnings** di lib (unused import/var/field, `private_interfaces`) — non-blocking, tidak mengganggu
  fungsi. Bisa dibersihkan bertahap via `cargo fix`, tapi tidak mendesak.

## 3. Timeout — ✅ SEBAGIAN BESAR RESOLVED

| Timeout | Nilai runtime saat ini | Sumber | Status |
|---|---|---|---|
| `first_token_timeout` | **300s** | `defaults.first_token_timeout_secs = 300` (toml:54) | ✅ sudah dinaikkan |
| `stream_idle_timeout` (SSE) | **300s** | `defaults` tidak di-override → `default_stream_idle_timeout() = 300`; env `AGENTGATE_STREAM_IDLE_TIMEOUT_SECS` tidak diset | ✅ aman |
| `request_timeout` | 600s | hardcoded `service.rs:384` | ✅ |
| `turn_timeout` | 120s | hardcoded `service.rs:385` | ⚠️ masih 120 (butuh code change jika ingin naik) |
| `call_ttl_secs` | 120s | `[bridge]` toml:143 | ⚠️ masih 120 |
| `park_ttl_secs` | 120s | `[bridge]` toml:144 | ⚠️ masih 120 |
| `stream_idle_timeout_secs` milik provider NIM | 120s | toml:126 (provider block, **bukan** SSE default) | ✅ tidak relevan untuk SSE opencode |

Catatan: `stream_idle_timeout_secs = 120` di toml:126 sering salah dibaca sebagai timeout SSE gateway;
padahal itu milik provider HTTP NIM (`meta/llama-…`). Timeout SSE gateway memakai `[defaults]` = 300s.

## 4. Proses & RAM — ✅ TIDAK ADA LEAK AKTIF

Snapshot terbaru (beberapa menit setelah snapshot audit lama yang menunjukkan 13 opencode):

- **`opencode run --model …` aktif: tepat 1** (PID 15368, ~102 MB) — yaitu request ini sendiri.
- 13 proses `opencode run` dari snapshot sebelumnya **sudah hilang** → cleanup / session reuse berfungsi.
- `opencode serve --service` (PID 8096, ~524 MB) = server opencode milik AionUI, bukan child gateway.
- Pasangan `acp` + `serve --stdio` (20388/24928, 23084/22804) = MCP/IDE client, normal.
- 8 `agentgate mcp-shim` × ~10–16 MB = shim MCP aktif, normal.
- Gateway PID 21304 ≈ 35 MB WS.

**Kesimpulan:** klaim "13 zombie opencode = RAM leak" dari audit lama **tidak terlihat lagi** pada v0.3.45.
Mitigasi `kill_on_drop`, process group, dan evisi TTL keep-alive nampaknya bekerja.

## 5. Quota / Free Model — ✅ FAILOVER BERKERJA

- Quota state (`~/.config/agentgate/quota_state.json`): hanya **1 model disabled** — `opencode/big-pickle`,
  `retry_after = 2026-12-01 08:00 +08`, belum expired. Model lain sehat.
- `/v1/models` menampilkan banyak free model: `beam-free`, `deepseek-v4.1-flash-free`, `flint-40b-free`,
  `hy4-flash-free`, `iceman-free`, `mimo-v2.6-flash-free`, `nemotron-*`, `seaglass-alpha-free`, …
- Live metrics `/_metrics` membuktikan failover aktif:
  - `agentgate_quota_errors_total{model="opencode/beam-free"} 1`
  - `agentgate_lb_selection_total{from="opencode/beam-free",to="opencode/iceman-free",reason="quota_exhausted"} 1`
  - `agentgate_lb_selection_total{reason="free_policy"} 1`
  - `agentgate_runs_active 1`
- `minimal_free_model = true` ✅ dan `reroute_free_models = true` ✅ di toml.

**Kesimpulan:** error `no healthy free alternative` dari audit lama **tidak terjadi lagi** — masih ada pool
free model yang sehat dan LB failover jalan. Jika semua disable, jalankan:
`C:\Users\EDN\bin\agentgate.exe modelfree enable`.

## 6. MCP Local Tools — ✅ TERDEPLOY

- `check_mcp_local` & `skill_local` ada di `bridge.rs` dan dieksekusi lokal di `api.rs` (tanpa roundtrip client).
- `passthrough_host_mcp = true` + allowlist `["vps","vps-mcp"]` → MCP `vps-mcp` dari AionUI ikut di-inject.
- 8 `mcp-shim` aktif = koneksi MCP client berjalan.

⚠️ **Sisa issue (P1, perlu fix di sisi klien/SSH):** `ECONNRESET`/`ECONNREFUSED` pada tunnel SSH ke VPS
masih bisa terjadi. Tidak ada retry/circuit-breaker di shim; kegagalan → spawn opencode baru. Ini bukan bug
gateway, tapi stabilitas jaringan/AionUI. Rekomendasi: retry + circuit breaker di MCP shim (medium-term).

## 7. Client Error Mapping — ⚠️ MASIH OPEN (di luar gateway)

`UNKNOWN_UPSTREAM_ERROR` adalah kode **client-side (aionrs)**. Gateway mengirim error di dalam SSE stream
(HTTP 200, `finish_reason:"error"`, object `error`); klien mengharapkan HTTP 5xx → mapped ke kode generik.
Fix harus di `aionrs`: parse SSE error chunk tanpa bergantung pada HTTP status.

## 8. Ringkasan Status Akhir

| # | Temuan audit lama | Status sekarang |
|---|---|---|
| P0 | Deployment gap v0.3.8 vs v0.3.45 | ✅ RESOLVED (binary live = v0.3.45, hash cocok) |
| P0 | RAM leak 13 opencode / no session reuse | ✅ TIDAK TERLIHAT LAGI (1 opencode aktif = request ini) |
| P0 | Timeout 120s terlalu agresif | ✅ first_token & stream_idle = 300s; ⚠️ turn/call_ttl/park_ttl masih 120s |
| P0 | Free-limit tanpa failover sehat | ✅ failover + LB aktif, hanya big-pickle disabled s/d 1 Des |
| P1 | MCP local tools tidak discoverable | ✅ check_mcp_local/skill_local + passthrough_HOST_MCP aktif |
| P1 | SSH MCP ECONNRESET/REFUSED | ⚠️ OPEN (jaringan/shim, bukan gateway) |
| P1 | `UNKNOWN_UPSTREAM_ERROR` di klien | ⚠️ OPEN (fix di aionrs) |
| P2 | Build error E0061 | ✅ RESOLVED (cargo check --tests exit 0) |
| P2 | Unbounded metrik HashMap | ✅ RESOLVED (MAX_LABEL_SERIES, test lolos) |
| P2 | 61 warnings | ⚠️ cosmetic, non-blocking |

**Action paling berdampak berikutnya (butuh keputusan/user):**
1. Naikkan `turn_timeout` 120→300 (code, rebuild, redeploy + restart gateway) — **jangan restart saat sesi
   ini masih lewat gateway**, karena akan memutus koneksi ini sendiri.
2. Opsional: naikkan `call_ttl_secs`/`park_ttl_secs` 120→300 di `agentgate.toml` (efek setelah restart).
3. Circuit-breaker + retry di MCP shim untuk tunnel SSH.
4. Fix aionrs agar parse SSE error chunk.

---
*Diverifikasi: 2026-11-30 ~12:50 +08. Read-only kecuali pembuatan laporan ini. Tidak ada restart gateway.*
