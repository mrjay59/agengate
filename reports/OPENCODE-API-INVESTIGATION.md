# Investigasi `opencode api` (server mode) vs spawn `opencode run`

**Tanggal:** 2026-12-16 · **CLI:** opencode v2.5.1 (lokal, Windows)
**Metode:** instance `opencode serve` sekali-pakai di `127.0.0.1:14099`
(workdir temp, password throwaway via env), spec OpenAPI diambil dari
server itu sendiri, satu prompt minimal model free (`9router/free-forever`).
Read-only terhadap gateway/node; tanpa deploy; tanpa secret tercetak.

Catatan konteks: investigasi ini diambil alih lead setelah teammate
Core berulang kali idle tanpa laporan (backend tim degradasi pasca
restart server; spawn/clear-context tool juga error).

## Permukaan API

- `GET /openapi.json` (butuh auth) → **171 path, 212 operation**.
- Auth: **wajib password** (`OPENCODE_PASSWORD` di env client;
  basic-auth user `opencode` bekerja). Tanpa auth → 401
  `Authentication required`. Password instance dicetak serve ke log
  startup — bridge harus mengelolanya sebagai secret lokal node.
- `/` melayani web UI (HTML); API di bawah `/api/...`.

Operation kunci (dari spec):

| Operation | Method & Path | Fungsi |
|---|---|---|
| `session.create` | POST `/api/session` | buat sesi; body semua opsional: `{id,parentID,title,agent,model,location,metadata,permissions}`, `model` = `{id,providerID,variant}` |
| `session.list` / `session.get` / `session.remove` / `session.fork` | `/api/session...` | CRUD + fork sesi |
| `session.switchModel` | POST `/api/session/{id}/model` | ganti model sesi |
| `session.prompt` | POST `/api/session/{id}/prompt` | enqueue prompt; body wajib `text`, opsional `{id,files,agents,skills,metadata,delivery,resume}` |
| `session.inbox.list/update/cancel` | `/api/session/{id}/inbox...` | antrean pesan sesi |
| `experimental.session.wait` | POST `/api/experimental/session/{id}/wait` | tunggu sesi idle (eksperimental) |
| `event.subscribe` | GET `/api/event` | **SSE** stream event sesi/server |
| `session.message.list/get` | GET `/api/session/{id}/message...` | baca transkrip |
| `session.permission.create/list/get`, `session.permission.reply` | `/api/session/{id}/permission...` | gerbang izin tool; reply `{decision: once\|always\|reject, message}` |
| `permission.request.list` | GET `/api/permission/request` | daftar permintaan izin |
| `session.shell` | POST `/api/session/{id}/shell` | jalankan perintah shell di sesi (`{command}`) |
| `pty.*`, `experimental.persistentPty.*` | `/api/pty...` | terminal persisten |
| `server.pair` / `server.connect` | — | pairing/koneksi server |

Tidak ditemukan operation `session.abort` eksplisit pada filter
abort; pembatalan berjalan tampaknya lewat inbox-cancel / semantics
prompt `delivery` — **belum terkonfirmasi**.

## Hasil eksperimen live

1. **Buat sesi**: `POST /api/session {"model":{"providerID":"9router","id":"free-forever"}}`
   → 200, respons `{data:{id:"ses_...", ...}}`.
2. **Prompt itu async**: `POST .../prompt {"text":"Reply with exactly PINGOK..."}`
   → 200 dalam **2,4 detik** berisi echo pesan user (bukan jawaban).
   Prompt kedua membalas dalam **0,012 detik** — enqueue murni.
3. **Client putus ≠ generasi mati (bukti kunci):** panggilan
   `experimental.session.wait` di-kill timeout curl pada 120s, namun
   `GET .../message` sesudahnya **memuat jawaban assistant (PINGOK)**.
   Generasi selesai di sisi server walau subscriber/waiter sudah
   pergi — beda fundamental dari jalur `run` saat ini, di mana
   disconnect client meng-abort stream dan membunuh CLI yang sedang
   hold tool-call (insiden 2026-12-16, lihat
   `STREAM-HOLD-ORPHAN-ROOTCAUSE.md`).
4. **`experimental.session.wait` tidak andal pada percobaan ini:**
   tidak kembali dalam 120s pada dua percobaan walau assistant sudah
   selesai. Bridge harus bersandar pada SSE `/api/event` + polling
   `session.message.list`, bukan wait eksperimental ini.
5. **Probe tool tidak tuntas (bukan kegagalan API):** prompt kedua
   ("baca ping.txt pakai read tool") berhenti di upstream —
   assistant message menunjukkan `retry attempt 10` dengan
   `provider.rate-limit` 429 dari agregator free. Model tidak pernah
   sampai memanggil tool, jadi alur permission-reply belum
   tereksersis. Tidak ada request permission yang muncul selama
   polling 36 detik.

## Perbandingan dengan jalur sekarang (`opencode run` per turn)

| Aspek | `run` stdio (sekarang) | `serve` + API |
|---|---|---|
| Cold spawn per turn | Ya — proses baru tiap turn; `resumed_cli=false` 26/26 hari ini | Satu proses serve persisten; sesi `ses_` hidup di server |
| Token/cache | Replay penuh tiap turn (prompt_bytes besar) | Sesi server-side; `session.list` menunjukkan sesi-sesi gateway punya `cache.read` besar (store sesi sama) |
| Client disconnect saat generate | Abort stream + sesi ditutup (hold yatim) | Prompt ter-enqueue; generasi lanjut; client reconnect via SSE/list |
| Tool calls | MCP bridge + hold ke client; continuation stream-mode unreachable by design | Tool **dieksekusi server sendiri**; client hanya menjawab permission (`once/always/reject`) |
| Client-tools arbitrer (shim ACP) | Didukung via MCP hold | **Tidak ada padanan langsung** — perlu plugin/tool-provider (operation `plugin.*` ada; belum diprobe) |
| Pengawasan proses | Anak CLI berumur pendek, dibersihkan per turn | Daemon serve berumur panjang: perlu supervisi memori/lifetime + manajemen password/port |

## Pemetaan ke kebutuhan bridge AgentGate

- Chat streaming → `event.subscribe` (SSE) dipetakan ke `RunEvent`: **bersih**.
- Kirim prompt → `session.prompt`: **bersih**, plus `resume`/`delivery`.
- Model pinning → sesi tersimpan server + `session.switchModel`: **lebih bersih** dari pin in-memory gateway.
- Cancel → **belum jelas** (tidak ada abort op eksplisit ditemukan).
- Client tools / MCP tools → **celah utama**: serve mengeksekusi tool
  internalnya; tool eksternal gateway (MCP shim, client ACP) butuh
  registrasi plugin — ini pekerjaan migrasi terbesar dan belum terbukti.
- Permission mode default serve perlu kebijakan eksplisit dari bridge
  (auto-`once`? mengikuti profil sesi?) — keputusan keamanan.

## Rekomendasi: hibrida di belakang capability flag

1. **Jangan rip-and-replace.** Keuntungan nyata serve-mode
   (disconnect-tolerant, tanpa cold spawn, sesi persisten) relevan
   untuk trafik chat murni, tetapi celah client-tools/MCP adalah
   jantung bridge saat ini.
2. Prototipe backend `serve` terpisah di belakang flag untuk trafik
   **tanpa client-tools** (pure chat/completion), ukur cache-read dan
   perilaku disconnect; jalur `run` tetap default.
3. Sebelum adopsi lebih luas, buktikan tiga hal yang belum terbukti
   di sini: (a) registrasi tool eksternal via plugin, (b) semantik
   cancel/abort, (c) perilaku serve di Linux node (master/node5) +
   supervisi password/port.
4. Kelas kegagalan hold-orphan memang hilang secara arsitektural di
   jalur ini, tetapi 0.3.76 sudah menutupnya secara taktis di jalur
   `run`; urgensi migrasi karena itu sedang, bukan mendesak.

## Batas bukti

Satu mesin (Windows lokal), satu sesi, model free yang kena
rate-limit pada prompt kedua, wait eksperimental menggantung,
permission/tool flow belum tereksersis. Angka katalog 9router tidak
berubah oleh investigasi ini.
