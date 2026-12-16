# Root cause: stream-mode tool-call hold orphan → client hang (kasus Core, 2026-12-16)

## Insiden

Sesi teammate Core-Cluster Dev menggantung >20 menit pada tool-call
`Grep` (UI AionUI tidak pernah menerima hasil). Bukan fase CLI run:
semua proses idle (0 CPU), gateway 0 active runs sejak 09:45 lokal.

## Timeline (gateway lokal, err log; UTC di log, lokal = UTC+8)

| Waktu (Z) | Kejadian |
|---|---|
| 01:31:11 | run iceman-free gagal → failover free-forever, bridge session `efe9efd6` |
| 01:31:29 | `bridge.tool_call.hold` mcp_id=3,4 timeout=600 (CLI memanggil tool via MCP) |
| 01:31:30 | `run.end` — dan `agentgate.transport: client disconnected; aborting provider stream` |
| 01:31:31 | `OpenCode session efe9efd6 closed` (CLI child ditutup) |
| sesudahnya | tidak ada `bridge.tool_call.resolved`/`.timeout` untuk mcp_id 3/4 — selamanya |

## Mekanisme (kode)

1. **Hold hidup di handler MCP.** `api.rs:2074` (handler MCP bridge)
   memanggil `hold_tool_call` (`bridge.rs:718-784`): future handler
   menunggu di `select!` antara channel hasil, ticker keepalive
   250ms, dan deadline 600s. Timeout me-log `bridge.tool_call.timeout`
   (bridge.rs:753/779) — tapi hanya bila future masih hidup.
2. **Disconnect client membunuh sesi segera.** SSE client putus →
   transport meng-abort provider stream di detik yang sama
   (`client disconnected; aborting provider stream`), sesi bridge
   ditutup 1 detik kemudian. CLI child mati; koneksi HTTP MCP-nya
   putus → future hold ter-cancel **senyap**: tidak ada cabang
   resolved/timeout yang tereksekusi, keepalive berhenti.
3. **Entry `pending_calls` yatim tidak pernah disapu.** Loop cleanup
   (`bridge.rs:1518-1552`) menyapu sessions, tool_call_queue,
   tool_call_ttls, continuations, provider_sessions — tetapi tidak
   pernah `pending_calls`. Entry dengan sender yatim menumpuk sampai
   sesi dibuang.
4. **Jalan pulang hasil tool sudah tertutup.** Client mengeksekusi
   Grep lalu POST `/_bridge/resolve/{id}` (`api.rs:2127`): sesi sudah
   hilang → `404 tool_already_resolved` (kode menyesatkan, dan jalur
   ini tidak me-log apa pun). Bila entry masih ada, `tx.send` gagal
   senyap (`let _ =`, bridge.rs:953/963).
5. **Stream continuation memang tanpa producer (by design).**
   Jalur stream hanya mendaftarkan waiter (`provider.rs:3279-3287`,
   tx sengaja di-drop) agar resume jatuh ke replay — bandingkan
   jalur non-stream yang men-spawn producer
   (`provider.rs:2734-2755`). Jadi tidak ada pihak yang menghidupkan
   kembali turn setelah tool result tiba; replay pun tidak terjadi
   karena tidak ada request susulan yang masuk.

## Kendala inti

Kopling tiga hal di mode stream: (a) disconnect client = abort +
tutup sesi **tanpa memeriksa hold yang masih pending** (grace 0
detik); (b) lifetime hold terikat pada koneksi HTTP MCP dari CLI,
sehingga kematian sesi membatalkan hold tanpa jejak; (c) tidak ada
sweep/laporan untuk `pending_calls` yatim dan tidak ada sinyal
terminal ke client. Client yang menutup SSE untuk mengeksekusi tool
— perilaku normal loop ACP — karenanya memicu kehancuran sesi yang
sedang menunggu hasil tool-nya sendiri.

## Opsi perbaikan (belum diimplementasi)

- **B+C (disarankan, terbatas):** pisahkan hold dari lifetime handler
  MCP (spawn task mandiri; hasil disimpan mailbox `pending_calls`,
  menunggu tidak terikat koneksi CLI), dan tambahkan sweep
  `pending_calls` di cleanup loop: entry yatim/expired → log
  `bridge.tool_call.timeout` + resolve dengan error result. Ubah
  respons `/ _bridge/resolve` untuk sesi hilang menjadi kode jujur
  (`session_gone`) dan beri log.
- **A (jangka panjang):** saat disconnect, bila sesi punya pending
  holds, park sesi (mekanisme parked_runs sudah ada) selama jendela
  `call_ttl` alih-alih menutup; resume via producer stream-mode.
- Hindari: grace-period delay di transport disconnect (rapuh).

## Bukti negatif yang mendukung

Tidak ada event `T01:31` disconnect lain; tidak ada request susulan
sesi `ec8b9476` setelah 01:31:11; cleanup gateway sehat (log
kondisional `bridge.rs:1550`); HTTP gateway responsif (portal 200
28ms saat diagnosis) — kerusakan hanya pada jalur hold stream-mode.
