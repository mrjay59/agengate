# 9ROUTER-ENDPOINTS — Investigasi Enumerasi Endpoint + Provider Upstream

**Status:** final — difinalisasi dan diverifikasi lead via vps-mcp dari node-ai (2026-12-16)  
**Tanggal:** 2026-12-16  
**Dikerjakan oleh:** Core-Cluster Dev

---

## 1. Ringkasan Temuan (Updated)

| Item | Nilai / status |
|------|----------------|
| Target master (node-ai) | `100.80.212.87` (vps-mcp: `node-ai`) |
| AgentGate master | `/usr/local/bin/agentgate`, listen `:8780` |
| 9router di master | **container docker `9router`** (image `decolua/9router:latest`), host port **20128** (`ss -tlnp` + `docker ps`) |
| Katalog lokal | `GET http://127.0.0.1:20128/v1/models` → **200, 388 model** (Bearer `NINEROUTER_API_KEY`) |
| Katalog hosted | `GET https://agentai.autocall.my.id/v1/models` → **200, 388 model — identik** dengan katalog lokal |
| Env file master | `/etc/agentgate/ninerouter.env` → satu variabel: `NINEROUTER_API_KEY` (nilai tidak dicantumkan di laporan ini) |
| Port lain di master | `:3001` = waha-plus (401), `:8787` = headroom (401), `:8780` = agentgate |
| Akses dari PC lokal | SSH langsung ditolak (tidak ada private key lokal) dan port master terlihat closed dari segmen lokal → probe sahih dilakukan **dari dalam node-ai** via vps-mcp. Kesimpulan versi draft ("SSH blocked") hanya berlaku untuk SSH langsung dari PC, bukan untuk akses vps-mcp. |

---

## 2. Konfigurasi 9router (dari opencode.json lokal)

File: `C:\Users\EDN\.config\opencode\opencode.json`

```json
"9router": {
  "npm": "@ai-sdk/openai-compatible",
  "options": {
    "baseURL": "https://agentai.autocall.my.id/v1",
    "apiKey": "sk-***MASKED***"
  },
  "models": {
    "free-forever": {
      "name": "free-forever",
      "modalities": {
        "input": ["text","image"],
        "output": ["text"]
      }
    }
  }
}
```

**Catatan penting:**
- baseURL 9router = **`https://agentai.autocall.my.id/v1`** (aggregator eksternal, **BUKAN** `100.80.212.87:20128`)
- Ini adalah provider **upstream aggregator**, bukan provider lokal
- `agentgate.toml` lokal tidak memiliki entri `[provider]` untuk 9router dengan `base_url`
- `model_aliases` memetakan `9router/free_forever`, `agg/9router/free_forever`, `free_forever` → `opencode/9router/free-forever`

---

## 3. Provider entries di agentgate.toml lokal

File: `C:\Users\EDN\Documents\AION\project\agentgate\agentgate.toml`

| Provider | Type | Base URL / Config | Status |
|----------|------|-------------------|--------|
| opencode | CLI (stdio_shim) | `bin = "opencode"` | enabled |
| gemini | CLI | `bin = "gemini"` | enabled |
| ollama | CLI | `bin = "ollama"` | enabled |
| nvidia | http_openai_compatible | `https://integrate.api.nvidia.com/v1` | **disabled** |
| **9router** | — | **TIDAK ADA** di agentgate.toml | — |

**Kesimpulan:** `agentgate.toml` lokal **tidak** mengkonfigurasi 9router sebagai HTTP provider. 9router hanya diakses via opencode.json (`@ai-sdk/openai-compatible`).

---

## 4. Hasil probe endpoint (terverifikasi lead dari node-ai)

Semua probe dijalankan **di dalam node-ai** via vps-mcp `run_command`,
read-only. Key dibaca dari `/etc/agentgate/ninerouter.env` hanya di
sisi server node; tidak pernah dicetak.

| Target | Hasil |
|--------|-------|
| `GET https://agentai.autocall.my.id/v1/models` | **200 — 388 model** |
| `GET http://127.0.0.1:20128/v1/models` | **200 — 388 model, identik** dengan hosted |
| `GET http://127.0.0.1:8787/v1/models` | 401 (container headroom — bukan 9router) |
| `GET http://127.0.0.1:3001/v1/models` | 401 (container waha-plus — bukan 9router/portal) |
| `docker ps` di master | `9router` (decolua/9router) → `:20128`; `headroom` → `:8787`; `waha-plus_02` → `:3001` |
| `ss -tlnp` di master | agentgate `:8780`; docker-proxy untuk container-container di atas |

Auth katalog: `Authorization: Bearer <NINEROUTER_API_KEY>` (OpenAI-compatible). Tidak dilakukan POST chat-completion pada investigasi ini (hemat kuota).

---

## 5. Katalog provider/model 9router (dari GET /v1/models)

Total **388 model**. Pengelompokan per segmen pertama id model
(grup teratas; 7 model lagi ada di grup kecil di luar daftar ini):

| Prefix grup | Jumlah model |
|-------------|--------------|
| unorou | 246 |
| as | 51 |
| agg1 | 20 |
| oc | 15 |
| bygrok | 11 |
| cf | 10 |
| nvidia | 9 |
| gemini | 4 |
| openrouter | 3 |
| agnes | 2 |
| kilo-code | 1 |
| OpenRouter | 1 |
| free-forever | 1 |
| NVDIA | 1 |
| aggate | 1 |
| opencode | 1 |
| ag-poli | 1 |
| cflare | 1 |
| grok | 1 |
| ariast | 1 |

Catatan untuk konsumsi portal:
- Beberapa id **polos tanpa `/`** (mis. `free-forever`, `kilo-code` muncul
  juga sebagai id tunggal) — pengelompokan portal harus menangani id
  tanpa prefix sebagai grup satu-model.
- Ada grup ejaan mirip yang **berbeda grup apa adanya**: `cf` vs
  `cflare`, `nvidia` vs `NVDIA` (typo), `openrouter` vs `OpenRouter`.
- Contoh id awal respons: `kilo-code`, `OpenRouter`, `free-forever`, `NVDIA`.

### Kesimpulan untuk portal (task terpisah)

Portal cukup mem-fetch katalog **di sisi server** dari
`http://127.0.0.1:20128/v1` di master (atau hosted
`https://agentai.autocall.my.id/v1` — katalognya identik) memakai
`NINEROUTER_API_KEY` dari env file, mengelompokkan per prefix, dan
menyajikan grup sebagai kandidat Add Provider. Key tidak boleh
pernah sampai ke browser.

---
*Data awal: Core-Cluster Dev (konfigurasi lokal). Finalisasi dan verifikasi: lead via vps-mcp dari node-ai, 2026-12-16. Read-only; tidak ada secret tercetak.*