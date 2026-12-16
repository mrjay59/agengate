# Token Saver Investigation — node-asterisk (2026-12-16)

Status: 0.3.80 sudah terdeploy ke node-asterisk + node-5 pada 2026-12-16
(sha256 `8f56313a…f15745`); verifikasi R3 berjalan.

## Ringkasan eksekutif

Token saver di asterisk **tidak pernah aktif** pada binary live 0.3.78:
`resumed_cli=true` = **0 dari 314 render** dalam 24 jam terakhir. Setiap turn
melakukan spawn CLI baru dengan replay history penuh (25–80 KB prompt), dan —
lebih boros lagi — turn stream lebih dulu mencoba model asli (mis. `big-pickle`)
yang sudah `quota-disabled`, gagal ±3 detik, lalu retry dengan
`9router/free-forever` memakai prompt utuh yang sama. Biaya per turn efektif
menjadi 2× spawn penuh. Inilah yang membakar kuota `big-pickle` (~2 jam) dan
`muse-ember-1.1-free` (~1 jam) setelah reset.

## Bukti log asterisk (24 jam, journalctl agentgate)

| Event | Jumlah |
|---|---|
| `resumed_cli=true` | **0** |
| `resumed_cli=false` | 314 |
| `bridge.cli_session.captured` | 164 |
| `bridge.cli_session.force_fresh` | 159 |
| `bridge.cli_session.resume_same_model` | 0 |
| `bridge.cli_session.resume_failed_fallback` | 0 |
| `Reusing persistent session` | 0 |
| `model.pin.preferred` | 0 |

Render per model: free-forever 159, hy4-flash 23, iceman 22, big-pickle 21,
muse-ember 20, flint-v1.1 20, deepseek 20. Sesi `auto:*` unik: 94.

`resume_failed_fallback = 0` + `resumed_cli=true = 0` bersama-sama berarti
lookup sesi CLI **selalu kosong sebelum spawn** (bukan gagal saat resume).

### Timeline satu sesi (auto:f3b4f1f79a6fe7b1, model klien big-pickle)

```
01:17:54 big-pickle            msg=52  rend=52 resumed=false bytes=25580
01:17:57 9router/free-forever  msg=52  rend=52 resumed=false bytes=25580
02:33:24 big-pickle            msg=167 rend=167 resumed=false bytes=42935
02:33:27 9router/free-forever  msg=167 rend=167 resumed=false bytes=42935
03:42:59 big-pickle            msg=216 rend=216 resumed=false bytes=79655
03:43:03 9router/free-forever  msg=216 rend=216 resumed=false bytes=79655
```

Detail jendela gagal 01:17:54–01:18:03:

```
Request received: model=agg/opencode/big-pickle stream=true messages=52
token.input input_bytes=84082
Creating bridge provider (stream) model=opencode/big-pickle
WARN CLI completion error: provider_error: CLI produced no output (upstream error...)
WARN quota.model.disabled model=opencode/big-pickle reason=quota_exhausted
WARN quota.model.cooldown pool=free_forever
rerouted via free pool from big-pickle to 9router/free-forever
Forced fresh CLI session (model reroute/quota failover)
token.output prompt_tokens=68   (turn selesai via free-forever)
```

`quota_state.json` asterisk: `opencode/big-pickle` disabled_at
1797371088 (2026-12-15 21:44 UTC), retry_after 1797404681 (2026-12-16
07:04 UTC); `opencode/muse-ember-1.1-free` disabled_at 1797371007,
retry_after 1797403118 (2026-12-16 06:38 UTC). Ketiga attempt big-pickle di
atas terjadi **sebelum** retry_after — stream 0.3.78 tetap mencoba model yang
sudah disabled setiap turn.

Config asterisk (`/root/.config/agentgate.toml`): `keep_alive` dinonaktifkan
(komentar di file: "disabled: prevent opencode RAM accumulation"),
`transport = "stdio_shim"`, `minimal_free_model = false`,
`max_prompt_chars = 96000`. Tanpa keep_alive, satu-satunya jalur token saver
adalah resume `--session` — yang terbukti tidak pernah hit.

## Bukti DB opencode asterisk (`session_v2`, lifetime)

| Model (id) | Sesi | Avg tokens_input | cache_read>0 |
|---|---|---|---|
| free-forever (9router, HTTP) | 9060 | 31301 | 18.3% |
| 9router/free-forever (opencode CLI) | 1047 | 0 | 0% |
| hy4-flash-free | 915 | 8355 | 14.0% |
| iceman-free | ~923 | 13258 | ~21% (avg_cache_read 15358) |
| flint-40b-free | 772 | 9045 | 14.5% |
| **big-pickle** | 661 | **487** | **2.4%** (avg_cache_read 19; 639/661 tokens_input=0) |
| beam-free | 548 | 7231 | 20.6% |
| deepseek-v4.1-flash-free | 418 | 6384 | 14.4% |
| tidepool-alpha-free | 239 | 201 | 1.7% |
| **muse-ember-1.1-free** | 95 | **138** | **1.1%** (avg_cache_read 5; 93/95 tokens_input=0) |
| seaglass-alpha-free | 78 | 20807 | 43.6% |
| flint-v1.1-free | 75 | 20987 | 2.7% |

`session_message` per sesi opencode: big-pickle avg 3.0 / max 3;
muse-ember avg 3.0 / max 3; iceman avg 4.38 / max 66. Sesi opencode untuk
big-pickle/muse tidak pernah mengakumulasi history — konsisten dengan fresh
spawn satu-dua turn setiap kali.

Catatan kejujuran data: untuk big-pickle/muse, upstream zen tampaknya tidak
melaporkan usage secara andal (tokens_input=0 pada >95% sesi), jadi angka
cache% DB untuk kedua model ini **bukan bukti mutlak** cache upstream mati —
tetapi juga tidak ada bukti cache bekerja. Untuk iceman/beam/free-forever,
cache_read besar membuktikan prompt cache upstream bekerja **ketika sesi
terakumulasi**.

Uji CLI langsung (`opencode run --model opencode/big-pickle --format json`
dengan prompt ±29 KB, lalu `--session` turn kedua) di asterisk tidak
konklusif: bare run di `/tmp` hang pada child internal `serve --stdio`
(exit 124, tanpa output). Env spawn agentgate (workdir `opencode.json`
minimal, PATH shim, isolation config) tidak tereplikasi oleh run manual,
jadi jalur uji ini ditinggalkan.

## Mekanisme kode (jalur token saver)

1. `src/provider.rs:2376` — `session_id` = `request.session_id` (auto:… dari
   klien/service) atau UUID baru.
2. `src/provider.rs:2380,2832` — reuse proses persistent hanya jika
   `keep_alive` aktif. Di asterisk nonaktif → tidak pernah.
3. `src/provider.rs:2499,2923` — `stored_opencode_session_for_model`:
   lookup per `persistent_opencode_sessions` (TTL 6 jam, cap 512,
   **evict permanen bila model tersimpan ≠ model diminta**,
   `src/provider.rs:2092-2107`).
4. `src/provider.rs:2498-2507,2922-2931` — `force_fresh` (diset service saat
   reroute kuota, 15 titik di `service.rs` + `api.rs:1148`) tetap boleh
   resume bila tersimpan di model yang sama (`resume_same_model`).
5. `src/provider.rs:2563-2570,2986-2994` — `resumed_cli` hanya true bila
   `--session` yang diminta benar-benar terbawa spawn
   (`should_perform_full_history_replay`).
6. `src/provider.rs:2578-2586,3002-3009` — bila resumed: render hanya delta
   setelah assistant terakhir. Bila tidak: replay semua message.
7. `src/provider.rs:2719-2726,3383-3388` — akhir turn: capture
   `session.cli_session_id()` (`ses_…` dari event CLI,
   `opencode.rs:168-197,1297-1302`) lalu `remember_opencode_session`.
8. `src/provider/bridge/opencode.rs:277-294` — spawn meneruskan
   `--session <ses_…>` bila tersedia.
9. `render_conversation` (`provider.rs:1471+`) — window last-N
   (`max_history_messages=12` di asterisk) + snap-back + budget total
   96000 char, per-part maks 16384. Log `rendered_messages` adalah jumlah
   slice **sebelum** windowing internal, jadi `rend=216` bukan berarti
   216 message terkirim — tetapi `prompt_bytes` 25→80 KB membuktikan volume
   per spawn tetap besar (tool result besar mendominasi window).
10. Pinning: non-stream konsultasi pin ada (`service.rs:968`); stream pada
    binary live 0.3.78 **tidak** konsultasi pin sebelum spawn pertama
    (bukti: `pin.preferred=0/24h`, attempt-disabled berulang). Kode dev
    0.3.79 (`service.rs:3566-3582`) sudah menambahkan konsultasi pin +
    pre-reroute disabled + guard no-spawn (`service.rs:3640+`) — belum
    terdeploy.

## Akar masalah (peringkat dampak)

**RC1 — Stream mencoba model quota-disabled setiap turn (double burn).**
0.3.78 stream tidak pre-check disabled/pin: spawn ke big-pickle (prompt 25–80
KB terkirim ke upstream yang menolak ±3 dtk), baru reroute ke free-forever
dengan prompt penuh yang sama. Setiap turn sesi yang model aslinya disabled
membayar 2× prompt penuh. Inilah kontraktor utama gejala "2 jam habis".

**RC2 — Model efektif bergantian + evict-on-mismatch membunuh resume.**
Stored CLI session disimpan per (sesi, model terakhir). Turn bergantian
big-pickle → free-forever → big-pickle: lookup dengan model berbeda
**menghapus** entri (`provider.rs:2102-2104`), jadi sesi tersimpan tidak
pernah bertahan sampai turn berikutnya dengan model yang sama. Hasilnya
`resumed_cli=true` secara struktural mustahil pada lalu lintas asterisk —
bukan sekadar race. `keep_alive` mati meniadakan jalur cadangan.

**RC3 — Volume replay per spawn besar.**
Klien mengirim history penuh (84 KB pada 52 message); render window efektif
tetap 25–80 KB per spawn (≈6–20k token input). Saat kuota big-pickle/muse
reset dan turn berhasil, puluhan turn aktif cukup untuk menghabiskan kuota
kecil model free zen dalam 1–2 jam. Resume `--session` + delta render
adalah mekanisme penghemat yang seharusnya memotong ini — tetapi RC1+RC2
memastikannya tidak pernah jalan.

**RC4 — Prompt cache upstream big-pickle/muse belum terbukti.**
DB menunjukkan cache_read ≈ 0 untuk keduanya (dengan caveat reporting di
atas). Jika zen untuk model ini tidak mendukung/melaporkan prompt cache,
resume perbaikan pun hanya menghemat volume agentgate→CLI, bukan token
upstream. Ini harus diukur ulang setelah RC1/RC2 dibetulkan (48 jam data
DB), bukan diasumsikan sekarang.

## Rekomendasi

- **R1 (selesai 2026-12-16):** 0.3.79+0.3.80 terdeploy ke asterisk+node-5
  (stream pin consult + pre-turn disabled reroute). Ini mematikan RC1 dan
  menstabilkan model efektif per sesi (prasyarat RC2 membaik).
- **R2 (0.3.81, belum dikerjakan):** kunci stored CLI session per
  `(session_id, model)`; lookup tidak boleh evict-on-mismatch (hanya
  TTL/kapasitas). Tambahkan counter reason miss
  (no_entry/mismatch/expired/capacity) di level debug agar token saver
  terobservasi. Kecil, lokal di `provider.rs`.
- **R3 (verifikasi pasca-deploy, target terukur):**
  `resumed_cli=true` >50% pada sesi multi-turn; `model.pin.preferred` >0;
  render big-pickle saat disabled = 0; tidak ada pasangan render ganda
  (bp→ff) per turn; tren `prompt_bytes`; cache% DB big-pickle/muse setelah
  48 jam.
- **R4 (bila R3 menunjukkan cache bp/muse tetap ±0):** terima limitasi
  upstream — mitigasi bergeser ke pinning sesi ke free-forever (sudah jadi
  fallback default) dan pertimbangkan penurunan budget render khusus free
  model (per-part cap). Jangan lakukan sebelum data R3 ada; pemangkasan
  agresif berisiko regresi context-loss yang pernah terjadi.
- **R5:** jangan aktifkan kembali `keep_alive` untuk mengejar token saver;
  jalur `--session` resume adalah desain yang benar dan lebih murah RAM.

## Multi-node findings (12/2026)

Node lain dalam klaster hampir semua diam pada token saver — tidak ada render,
tidak ada resumed sesi. Traffik nyata hanya di asterisk dan node-5. node-ai
berfungsi sebagai reverse-proxy 9router (:20128) tanpa trafik render sendiri.

| Node | Render | Resumed | force_fresh | Catatan |
|---|---|---|---|---|
| asterisk | 302 | 0 | 153 | Trafik utama; RC1/RC2 aktif |
| node-5 | 292 | 0 | 146 | Pola sama asterisk |
| node-utama | 0 | 0 | 0 | Tidak ada trafik |
| node-web | 0 | 0 | 0 | Tidak ada trafik |
| node-ai | 0 | 0 | 0 | Proxy 9router :20128, bukan renderer |

Artinya: gap token saver klaster-wide, tidak terisolasi pada satu node. R3
diverifikasi pada asterisk **dan** node-5 bersamaan pasca-deploy 0.3.80.

## R3 — Post-deploy verification checklist

| Metrik | Baseline (asterisk) | Target | Sumber query (journalctl) |
|---|---|---|---|
| `resumed_cli=true` share | 0% | >50% sesi multi-turn | `journalctl -u agentgate -g "resumed_cli=true"` |
| `model.pin.preferred` count | 0 | >0 | `journalctl -u agentgate -g "model.pin.preferred"` |
| Render big-pickle saat disabled | >0 | 0 | `journalctl -u agentgate -g "big-pickle.*quota.disabled"` |
| Pasangan render ganda (bp→ff) per turn | >0 | 0 | `journalctl -u agentgate -g "rerouted via free pool"` |
| `prompt_bytes` per spawn | 25–80 KB | turun ≥50% setelah resume | `journalctl -u agentgate -g "prompt_bytes"` |
| cache_read% DB big-pickle/muse | ≈0% | ukur ulang 48 jam post-deploy | DB `session_v2` cache_read>0 |
| `resumed_cli=true` share (node-5) | 0% | >50% | `journalctl -u agentgate -g "resumed_cli=true" --node node-5` |

Pasang R3 ke runbook deploy 0.3.80: gate proceed hanya bila semua target
terpenuhi pada asterisk dan node-5 secara bersamaan.

## Kesimpulan satu baris

Token saver tidak rusak di satu tempat — ia dimatikan oleh kombinasi
keep_alive mati (desain RAM) + stream tanpa pin/pre-check (RC1) + eviction
saat model bergantian (RC2), sehingga setiap turn membayar replay penuh,
sering kali dua kali. Masalah klaster-wide pada asterisk dan node-5.
