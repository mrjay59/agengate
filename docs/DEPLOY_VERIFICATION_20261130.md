# AgentGate — Deploy & Runtime Verification (2026-11-30)

**Scope:** Verifikasi akhir setelah serangkaian audit (`AUDIT_20261130.md`, `docs/AUDIT_ALL_PATHS.md`, `docs/PATH_AUDIT.md`, `investigation_report.md`).
**Method:** Live inspection + build + end-to-end HTTP request (bukan sekadar static audit).

---

## 1. Hasil verifikasi (✅)

| Item | Hasil |
|---|---|
| `cargo check` | ✅ Lulus, tanpa error (hanya warnings) |
| `cargo test --no-run` | ✅ Lulus — error `E0061` dari audit lama sudah tidak ada |
| `cargo build --release` | ✅ Lulus (v0.3.45, 18.851.840 bytes) |
| Binary deploy `C:\Users\EDN\bin\agentgate.exe` | ✅ v0.3.45 (sama dengan build, 12:50) |
| Proses gateway live | ✅ PID 4964, mulai 12:50:27, `serve`, v0.3.45 |
| Endpoint health | ✅ `GET http://127.0.0.1:8780/health` → `{"status":"ok"}` |
| Proses opencode | ✅ **1** (`serve --service`), bukan 13 zombie lagi |
| Quota state | ✅ `beam-free` di-re-enable via `agentgate modelfree enable` |

### End-to-end chat (USD 0, free tier)

| Request | Hasil |
|---|---|
| `model=opencode/hy4-flash-free`, `stream=false`, prompt "PONG" | ✅ 200, `"PONG"`, `x-agentgate-session-id: auto:28db…`, `x-agentgate-routed-model: opencode/seaglass-alpha-free` (failover aktif) |
| Request #2 dengan header `x-agentgate-session-id` yang sama | ✅ 200, `"PONG2"`, SID identik, `routed-model: opencode/hy4-flash-free` (rotasi LB), **tanpa spawn opencode baru** |

Kesimpulan: session stabilization, header observability, quota failover, dan LB rotation **berfungsi di runtime**.

---

## 2. Temuan baru (penting)

### 🔴 Config path: gateway TIDAK memakai `agentgate.toml` di project
`find_config_path()` (diubah di `src/config.rs`) memprioritaskan:

```
C:\Users\EDN\.config\agentgate\agentgate.toml   ← DIPAKAI (port 8780)
C:\Users\EDN\Documents\AION\project\agentgate\agentgate.toml  ← port 8787, tidak dipakai
```

Implikasi: mengubah file config di folder project **tidak berpengaruh** pada gateway yang jalan. Semua tuning harus ke `~/.config/agentgate/agentgate.toml`.

Perbedaan aktif (live vs project):

| Key | Live | Project |
|---|---|---|
| `port` | 8780 | 8787 |
| `minimal_free_model` | `true` ✅ | `true` |
| `max_tools` | 128 | 256 |
| models | 7 (plus `big-pickle`, minus `mimo`/`nemotron`/`tidepool`) | 10 |
| `first_token_timeout_secs` | 300 | 300 |
| `stream_idle_timeout_secs` | 300 | 300 |

`/v1/models` mengembalikan 9 model (`agg/…`) — daftar model aktual berasal dari catalog opencode CLI, bukan dari daftar statis config.

### 🟡 `DEFAULT_FREE_FALLBACK = opencode/beam-free`
`src/gateway/store.rs:13` mengubah fallback dari `9router/free-forever` ke `beam-free`. `beam-free` baru saja berada di quota state (disabled) sebelum di-re-enable. `pick_available_free_model_for()` sudah mengecek `is_model_quota_disabled()` dan mencari kandidat lain, tetapi `fallback_selection()` di `lb.rs:236` **tidak** mengecek disabled. Watch item: jika `beam-free` kena free-limit lagi dan kandidat lain habis, fallback bisa mengembalikan model yang disabled.

### 🟡 mcp-shim idle
PID 25244 (`mcp-shim --session 5d2a…`) tetap hidup setelah request selesai (idle 300s by design). Bukan leak — akan exit sendiri. Jika menumpuk, cek `keep_alive`/park TTL.

### 🟡 Client-side SSE error mapping
Gateway mengirim error SSE di dalam stream (HTTP 200, `finish_reason:"error"`). `aionrs` masih memetakan ke `UNKNOWN_UPSTREAM_ERROR`. Perbaikan ada di client, bukan gateway.

---

## 3. Status item lama

| Item | Status sekarang |
|---|---|
| Deployment gap v0.3.8 → v0.3.45 | ✅ Selesai |
| 13 zombie opencode | ✅ Selesai (tinggal 1 `serve --service`) |
| Timeout 120s → 300s | ✅ Aktif di config live |
| MCP discovery `check_mcp_local` / `skill_local` | ✅ Aktif (v0.3.45) |
| `minimal_free_model = true` | ✅ Aktif di config live |
| Quota retry/backoff + failover | ✅ Aktif (terbukti dari E2E) |
| Session reuse via `session_id` / header | ✅ Aktif (terbukti dari E2E) |
| `modelfree enable` CLI | ✅ Berfungsi (cleared 1) |
| Metrics label maps unbounded | ⚠️ Masih open (P2) |
| MCP shim retry/circuit-breaker SSH | ⚠️ Masih open (P1) |
| Client SSE error parsing | ⚠️ Masih open (di `aionrs`) |

---

## 4. Rekomendasi berikutnya

1. **Jangan edit config di folder project untuk tuning live** — edit `~/.config/agentgate/agentgate.toml`, lalu restart gateway.
2. Pertimbangkan kembalikan `DEFAULT_FREE_FALLBACK` ke `opencode/9router/free-forever` (aggregator yang sengaja tidak di-quota-disable), atau buat `fallback_selection()` ikut mengecek status disabled.
3. Turunkan `cleanup_interval` 600s → 60s dan beri batas LRU pada label map di `metrics.rs`.
4. Tambah retry/circuit-breaker pada koneksi SSH MCP shim.
5. Fix `aionrs` agar membaca error chunk di dalam SSE.

---

*Dokumen ini adalah hasil verifikasi langsung. Tidak ada perubahan source yang dilakukan selain re-enable quota state via CLI resmi.*
