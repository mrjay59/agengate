# Audit — Quota Free Cepat Habis (lanjutan) + team_* tools

**Tanggal**: 2026-12-01
**Project**: `C:\Users\EDN\Documents\AION\project\agentgate`
**Pertanyaan user**: "audit tool team_* apa bisa digunakan ?" dan "kenapa sering kali limit quota free cepat habis".

## 0. Jawaban: tool `team_*`

- **Tidak tersedia** di environment ini. Daftar tool yang bisa dipakai: `read`, `write`, `edit`, `glob`, `grep`, `question`, `skill`, `subagent`, `webfetch`, `websearch`, `opencode_*`, `vps_*`, `experimental_image_generate`.
- Tidak ada MCP resource yang exposed (`opencode_list_mcp_resources` → kosong), jadi tidak ada `team_*` tool yang bisa dipanggil.
- Semua audit dilakukan via file/code (read/grep/edit) dan report markdown.

## 1. Status repo saat ini

- Branch `main`, HEAD `0a3a147`. Working tree **dirty** (in-progress fixes).
- `Cargo.toml` version `0.3.4`. `cargo check` exit 0 (warnings only).
- Binary berjalan `C:\Users\EDN\bin\agentgate.exe` build 2026-11-30 12:40 — **stale** vs source (src terakhir 12:48+). Perlu rebuild+deploy sebelum efek fix dirasakan.
- Proses leak: 10 `agentgate.exe` + 9 `opencode.exe` shim ≈ 1.6 GB WS. Ini kontributor quota (setiap instance punya state/concurrency sendiri, scan ganda).

## 2. Root cause quota free cepat habis (temuan)

### RC-1. `is_free_model` tidak mengenali `9router/free-forever`
Di 4 lokasi (`opencode.rs:1090`, `provider.rs:1865/2202`, `service.rs:1464/2821`) klasifikasi free hanya suffix `-free`. Model aggregator `opencode/9router/free-forever` (nama tidak ends-with `-free`) dianggap **paid** → mendapat config penuh (permission/tools block) → memicu `provider.free-limit` di upstream. **Ini penyebab utama churn quota.**
- **Fix diterapkan**: semua 4 lokasi sekarang juga menganggap `free-forever`/`free_forever`/`== "free"` sebagai free → aggregator mendapat minimal config (MCP-only), tidak inject permission block.

### RC-2. Minimal config masih merge host/client MCP passthrough
`build_minimal_mcp_config` tetap memanggil `merge_host_mcp_servers`/`merge_client_mcp_servers` jika flag aktif → menambah tool/MCP server ke config free model → prompt lebih besar → quota lebih cepat.
- **Fix diterapkan**: pada jalur free model, panggil dengan `passthrough_host_mcp=false`, allowlist kosong, `allow_client_mcp=false`, `client_mcp_servers=None`. Log tetap ada. Core tools tetap via shim (`AGENTGATE_SHIM_TOOLS`).

### RC-3. `wait_for_mcp_initialize` default 300ms (audit G9)
Setiap spawn bayar 300ms sleep; dengan banyak spawn → latensi & resource. 
- **Fix diterapkan**: default diturunkan ke 200ms (env `AGENTGATE_MCP_INIT_WAIT_MS` tetap override).

### RC-4. Konsentrasi trafik ke aggregator + skip-disable
`reroute_free_models = true` merutekan semua free request ke `9router/free-forever`. Jika aggregator quota-exhausted, skip-disable (uncommitted) membuatnya tidak pernah cooldown → request berulang hit 429 → quota runs out. Trade-off didokumentasikan; disarankan evaluasi cooldown pendek (60s) untuk aggregator daripada skip total.

### RC-5. Proses leak (operasional)
10 `agentgate.exe` + 9 `opencode` shim. Setiap instance scan model (`opencode models`) dan spawn shim → kuota ganda. Perlu cleanup selektif setelah deploy binary baru.

### RC-6. Open items dari audit sebelumnya (masih open)
- G6 retry/backoff 429 (medium) — belum diimplementasi.
- G7 metric quota — sudah ada di `metrics.rs` + `record_quota_error_if_needed` di service; parser belum panggil (optional).
- G8 dynamic tool limit by bytes — belum.
- G10-G12, G15 — sebagian sudah (max_steps 25, call_ttl 120, request_timeout 120, bridge_turn_timeout 120). `first_token_timeout_secs` masih 300 di toml (audit sarankan 30) — trade-off cold load.
- G13 tool result cache — belum (high effort).

## 3. Perubahan kode yang diterapkan pada sesi ini

| File | Perubahan |
|------|-----------|
| `src/provider/bridge/opencode.rs` | `is_free_model` + free-forever; minimal config skip passthrough host/client MCP; wait default 200ms |
| `src/provider.rs` (×2) | `is_free_model` + free-forever |
| `src/service.rs` (×2) | `is_free_model`/`is_free` + free-forever |

Semua perubahan minimal, tidak mengubah signature publik.

## 4. Rekomendasi lanjut (prioritas)

1. **Rebuild & deploy** binary baru (source dirty). Stop PID listener 8780, backup, replace, start, verifikasi `/health`.
2. **Cleanup orphan** agentgate/opencode setelah deploy (selektif, jangan kill semua tanpa cek parent).
3. **Evaluasi** `reroute_free_models`: jika ingin distribusi quota, set `false` agar request pakai model yang dipilih user; failover tetap jalan saat 429.
4. **Evaluasi** `passthrough_host_mcp`: jika AionUI butuh vps tools pada free model, nyalakan kembali tapi monitor quota; default minimal path sekarang skip.
5. **Implement G6** retry/backoff 429 (medium) untuk resilience.
6. **Turunkan** `first_token_timeout_secs` ke 120/60 jika latensi cold-load tidak masalah (mengurangi slot terkunci).
7. **Monitor** `agentgate_quota_errors_total` di `/metrics` untuk validasi fix.

## 5. Catatan team_* (ulang)

Tidak ada tool `team_*` yang bisa dipakai; audit dilakukan via file. Jika user punya MCP server team, daftarkan di config OpenCode lalu restart session.
