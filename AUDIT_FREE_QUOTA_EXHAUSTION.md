# AgentGate — Audit: Kenapa Limit Quota Free Cepat Habis

**Project**: `C:\Users\EDN\Documents\AION\project\agentgate`
**Date**: 2026-12-01
**Fokus**: Root cause kuota free-tier (opencode `*-free`, `9router/free-forever`) cepat habis, plus rekomendasi mitigasi.
**Metode**: Static code audit (read-only) + runtime snapshot (binary stale v0.3.8 vs source 0.3.4).

---

## 1. Ringkasan Eksekutif

Kuota free cepat habis **bukan karena satu bug**, melainkan kombinasi dari:

1. **Konsentrasi beban**: `reroute_free_models = true` (default) memaksa **semua** model `*-free` (10 model) di-reroute ke **satu** aggregator `opencode/9router/free-forever`. Aggregator menanggung 100% traffic free-tier → quota upstream (opencode free-limit) terkuras paling cepat.
2. **Deployment gap**: binary yang berjalan (v0.3.8) **tidak** memiliki classifier `is_quota_error` yang mengenali `provider.free-limit` (free-limit bukan HTTP 429). Akibatnya tidak ada failover → retry berulang pada model yang sudah exhausted → burn kuota tambahan.
3. **Aggregator sempat di-disable** (binary lama memanggil `mark_model_quota_disabled` pada 9router) → semua traffic free terblokir 12 jam ("no healthy free alternative").
4. **Cooldown 12 jam + watcher 12 jam** → model disabled lama; recovery lambat; saat re-enable, traffic langsung membanjiri lagi.
5. **Sticky session (SessionId)** mem-pin sesi ke satu model; jika model itu disabled, failover churn berulang.
6. **Replay re-sends seluruh transcript** per turn (`max_prompt_chars=64000`, `max_history_messages=80`) → token burn tinggi per request.
7. **Cold-start timeout 120s** → timeout → retry → spawn tambahan → konsumsi kuota parsial (upstream tetap menghitung request yang dibatalkan).
8. **Tidak ada cap global proses opencode** → leak (9–13 proses) → cold start lebih sering → lebih banyak quota burn.

---

## 2. Bukti dari Kode

### 2.1 Konsentrasi beban ke 9router

`agentgate.toml` (line 153–155):
```toml
# Preemptively reroute opencode free-tier models (*-free, except 9router/free-forever)
# to opencode/9router/free-forever to avoid provider.free-limit churn.
reroute_free_models = true
```

`src/service.rs` (≈ line 2822):
```rust
let is_free = ml.ends_with("-free") || ml == "free";
if disabled || (reroute_free_models && is_free && !ml.contains("9router/free-forever") ...) {
    // build candidates from opencode_free_models, EXCLUDING 9router/free-forever
    // filter: (ends_with("-free") || contains("free-forever")) && !contains("9router/...")
    ...
    // LB select → usually 9router/free-forever fallback
}
```

`src/service.rs::free_model_candidates` (line 531–557):
```rust
let is_free = |model| {
    let fallback = ml.contains("9router/free-forever") || ml.contains("9router/free_forever");
    !fallback && (ml.ends_with("-free") || ml == "free" || ml.contains("free-forever"))
};
```
→ Kandidat free = 10 model individual; **9router/free-forever tidak masuk kandidat** (dianggap aggregator, bukan kandidat pool).

Konsekuensi: dengan `reroute_free_models=true`, **semua** request ke model `*-free` di-redirect ke 9router. 10 model individual tidak pernah dipakai langsung → 9router menanggung seluruh beban → quota upstream `9router/free-forever` habis paling cepat. Ironisnya, fitur yang dimaksud "menghindari churn" justru **memusatkan** churn ke satu titik.

### 2.2 Classifier quota lama tidak mengenali free-limit

`src/service.rs::is_quota_error` (line 77–84):
```rust
fn is_quota_error(e: &str) -> bool {
    lower.contains("provider.free-limit")
        || lower.contains("free usage limit")
        || lower.contains("http 429") ...
}
```
→ Sudah benar di source. **Tapi binary yang berjalan (v0.3.8) tidak memilikinya** (audit doc: v0.3.8 classifier hanya deteksi HTTP 429). Free-limit bukan HTTP 429 → tidak diklasifikasi → tidak ada failover → retry pada model exhausted → burn tambahan.

### 2.3 Aggregator sempat di-disable

`src/service.rs::mark_model_quota_disabled` (line 442–482): di source baru ada guard:
```rust
if ml.contains("9router/free-forever") || ml.contains("9router/free_forever") {
    tracing::warn!(... "Skipping quota-disable for 9router aggregator");
    return;
}
```
→ Tidak ada di binary lama → 9router di-disable 12 jam → "no healthy free alternative".

### 2.4 Cooldown & watcher 12 jam

- `default_cooldown()` = 43200s (12h) di `src/gateway/store.rs:23`.
- `PoolConfig::default().cooldown_on_quota_secs` = 43200.
- `QuotaConfig::default().cooldown_secs` = 43200, `watcher_interval_secs` = 43200.
- `mark_model_quota_disabled` set `retry_after_unix = now + 43200`.

→ Sekali disabled, model "mati" 12 jam. Saat re-enable, traffic langsung membanjiri lagi (tidak ada ramp-up / gradual).

### 2.5 Sticky session

`PoolConfig::default().sticky_key = StickyKey::SessionId` (`store.rs:456`).
`lb.rs::select`: jika sticky key ada dan saved model masih eligible → pakai model yang sama.
→ Sesi panjang mem-pin ke satu model; jika model itu disabled mid-session, failover terjadi tapi sticky map bisa stale → churn.

### 2.6 Replay re-sends transcript

`agentgate.toml`:
```toml
max_prompt_chars = 64000
max_history_messages = 80
```
`config.rs` comment: "A replay re-sends the whole transcript, so this budget must stay small."
→ Setiap turn tool-loop re-send full history → token burn tinggi per request multi-turn.

### 2.7 Tool injection

`bridge.limits.max_inject = 10`, `max_tools = 256`, `max_result_bytes = 262144`.
→ 10 tools di-inject ke free model (schema JSON). Jika schema besar (MCP tools), prompt membengkak → lebih cepat hit free-limit (provider.free-limit sensitif terhadap ukuran config/injection).

### 2.8 Cold-start timeout 120s

`agentgate.toml`: `first_token_timeout_secs = 120`, `stream_idle_timeout_secs = 120` (config), `call_ttl_secs = 120`, `park_ttl_secs = 120`, `turn_timeout = 120s` (hardcoded service.rs).
→ Cold start opencode + connect MCP ssh-server + antrean free-tier > 120s → timeout → retry → spawn tambahan → konsumsi kuota parsial.

### 2.9 Proses leak / tidak ada cap

Audit: 9–13 opencode processes, 128–708 MB WS. `provider.rs` memiliki 3 static `OnceLock<RwLock<HashMap>>` yang tidak pernah di-evict. Tidak ada cap `max_opencode_processes`.
→ Cold start lebih sering (karena proses lama tidak di-reuse di v0.3.8) → lebih banyak quota burn.

### 2.10 is_free_model terlalu longgar (false positive)

`AUDIT_QUOTA_LIMIT.md` §3.A: `is_free_model` pakai `contains("-free") || contains("free")` → false positive pada model dengan kata "free" → minimal config dipaksa pada model berbayar → kehilangan isolation → tool schema tidak di-filter → prompt lebih besar → quota burn.

### 2.11 Quota state persistence path tidak pasti

`QuotaState::quota_state_path` di source baru di-set dari path config. Audit sebelumnya tidak menemukan file `quota_state.json` di path proyek/temp. Jika state hilang antar restart → model re-enable → immediate re-exhaustion.

### 2.12 max_concurrency_per_provider = 2

`agentgate.toml` line 52: `max_concurrency_per_provider = 2`.
→ Request ke-3+ antri; antrean memperpanjang latency → timeout → retry → quota burn.

---

## 3. Rantai Kausal (Causal Chain)

```
reroute_free_models=true
   → semua *-free → 9router/free-forever
   → 9router menanggung 100% beban free-tier
   → upstream opencode free-limit tercapai lebih cepat
   → (binary lama) is_quota_error tidak kenal free-limit → tidak failover
   → retry berulang pada model exhausted → burn tambahan
   → (binary lama) mark_model_quota_disabled(9router) → 9router disabled 12h
   → "no healthy free alternative" untuk semua traffic free
   → client retry otomatis (aionrs) → amplifikasi
```

Ditambah:
- cold start 120s timeout → retry → spawn → quota parsial
- replay full transcript → token burn
- 10 tools injected → prompt besar
- process leak → cold start lebih sering

---

## 4. Rekomendasi (Prioritas)

### P0 — Immediate (deploy + config)

1. **Deploy binary terbaru** (dengan fix `is_quota_error`, `is_unavailable_error`, skip-disable 9router, `clear_free_model_quota_state`). Binary source sudah build; tinggal replace `C:\Users\EDN\bin\agentgate.exe` + restart.
2. **Ubah `reroute_free_models` strategi** (bukan hanya on/off). Opsi:
   - **Opsi A (recommended)**: `reroute_free_models = false` → distribusikan beban ke 10 model individual via LB (round-robin/weighted). Lebih tahan, karena satu model exhausted tidak mematikan seluruh free-tier.
   - **Opsi B**: tetap reroute tapi LB memilih di antara {9router + healthy free models} (bukan hanya 9router).
   - **Opsi C**: reroute hanya jika model asli disabled (lazy), bukan preemptive.
3. **Naikkan timeout**: `first_token_timeout_secs=300`, `stream_idle_timeout_secs=300`, `call_ttl_secs=300`, `park_ttl_secs=300`, `turn_timeout=300`.
4. **Turunkan cooldown**: `cooldown_secs` 43200 → 1800 (30 menit) atau 3600 (1 jam) agar recovery lebih cepat; watcher interval tetap 12h (re-check periodik).
5. **Bersihkan quota state**: jalankan `agentgate modelfree enable` (source baru) atau hapus `quota_state.json` agar 9router re-enable.

### P1 — Short-term (1–2 jam)

6. **Fix `is_free_model`** → suffix/exact match (`ends_with("-free")`) untuk hindari false positive (lihat `AUDIT_QUOTA_LIMIT.md` §3.A).
7. **Dynamic tool limit berbasis bytes** (bukan count 10): kurangi ke 5–6 tools untuk free model, atau filter by schema size.
8. **Kurangi `max_prompt_chars`** untuk free model: 64000 → 32000 (kurangi token burn per replay).
9. **Kurangi `max_history_messages`**: 80 → 20 (cukup untuk konteks, kurangi replay).
10. **Turunkan `max_steps`**: 25 → 12 (batasi tool-loop per request).
11. **Turunkan `max_inject`**: 10 → 5.
12. **Retry/backoff untuk 429/free-limit**: exponential backoff 1s/2s/4s, max 3, hanya jika belum ada output (hindari hang).
13. **Turunkan `cleanup_interval`**: 600s → 60s (sweep map global).
14. **Cap `max_opencode_processes`**: kill oldest saat > 3.
15. **Sweep 3 static OnceLock map** berkala (atau pindah ke BridgeServer).

### P2 — Medium-term (1–2 hari)

16. **Sticky key untuk free pool**: ubah dari `SessionId` ke `None` atau `ApiKey` agar distribusi lebih merata (hindari pin ke model disabled).
17. **Ramp-up setelah re-enable**: saat model re-enable, jangan langsung 100% traffic; gunakan weight rendah dulu.
18. **Metric counter**: `agentgate_quota_errors_total{provider,model}` + alert jika > threshold.
19. **Warm-up / pre-spawn opencode** di bridge untuk eliminasi cold start.
20. **Probing aktif di quota watcher** (opt-in) untuk re-enable lebih cepat.

### P3 — Long-term

21. **Client-side (aionrs)**: parse SSE error chunk (`finish_reason: "error"`) tanpa butuh HTTP status; implement backoff di client.
22. **Circuit-breaker di MCP shim** untuk SSH tunnel.

---

## 5. Perubahan Config yang Disarankan (agentgate.toml)

```toml
[defaults]
max_concurrency_per_provider = 4   # was 2

[bridge]
max_steps = 12                      # was 25
reroute_free_models = false          # was true — distribusikan beban
# minimal_free_model tetap true

[bridge.limits]
max_inject = 5                      # was 10
max_tools = 128                     # was 256
max_prompt_chars = 32000            # was 64000
max_result_bytes = 131072           # was 262144

[limits]
max_inject = 5
max_tools = 128
max_prompt_chars = 32000
max_result_bytes = 131072
max_history_messages = 20            # was 80

[quota]
watcher_interval_secs = 43200       # tetap 12h
cooldown_secs = 3600                # was 43200 — recovery lebih cepat
```

Dan di `[defaults]`: `first_token_timeout_secs = 300`.

Di `service.rs`: `turn_timeout = Duration::from_secs(300)` (was 120).

Di `store.rs` PoolConfig default: `cooldown_on_quota_secs = 3600` (was 43200) — atau override via admin pool config.

---

## 6. File Kunci

| File | Relevansi |
|------|-----------|
| `agentgate.toml` (line 52, 141–155, 176–188) | concurrency, max_steps, reroute, limits |
| `src/service.rs` (77–96, 442–482, 531–648, 2813–2890) | classifier, mark_quota_disabled, free_model_candidates, reroute logic |
| `src/gateway/store.rs` (12, 23, 441, 456) | DEFAULT_FREE_POOL/FALLBACK, cooldown default, sticky_key |
| `src/gateway/lb.rs` (80–92, 129–204) | cooldown, select, sticky |
| `src/config.rs` (288–291, 304–307, 461–492) | reroute_free_models, minimal_free_model, QuotaConfig |
| `src/provider/bridge/opencode.rs` (≈714–801) | is_free_model, build_minimal_mcp_config |
| `src/provider.rs` (14–25, 1321–1480) | static maps, persistent sessions |

---

## 7. Kesimpulan

Kuota free cepat habis terutama karena **konsentrasi beban ke satu aggregator (9router)** akibat `reroute_free_models=true`, diperburuk oleh **deployment gap** (classifier lama tidak mengenali free-limit, aggregator sempat di-disable), **cooldown 12 jam**, **replay full transcript**, dan **cold-start timeout 120s**. Perbaikan paling berdampak: (1) deploy binary terbaru, (2) ubah strategi reroute agar distribusikan beban (atau matikan), (3) naikkan timeout, (4) turunkan cooldown & token budget. Kombinasi ini diperkirakan mengurangi laju exhaust kuota free secara signifikan.