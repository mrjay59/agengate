# AgentGate Cluster (MVP)

Dokumentasi operasional singkat untuk mode cluster AgentGate (master/node).

## Topologi uji (aktual)

- **Master:** `node-ai` (`100.80.212.87:8780`, tailnet)
- **Node:** `node-asterisk` (`100.67.164.27:8780`, tailnet)
- **Node:** `local-pc` (`100.118.190.97:8780`, tailnet)
- Master juga bisa mengeksekusi request (`can_execute=true`).

Alur:
`AionUI/Client -> AgentGate Master -> (pilih node / local executor) -> AgentGate Node`

## Mode

`[cluster].mode`:
- `standalone` (default): perilaku single-node seperti biasa.
- `master`: menerima request, memilih node, bisa juga eksekusi lokal.
- `node`: join ke master, menerima request yang diproxy master.

## Contoh config

### Master (node-ai)

```toml
[cluster]
mode = "master"
node_id = "node-ai"
tailscale_only = false

[cluster.master]
can_execute = true
self_node_id = "node-ai"
scheduler = "least_inflight_weighted"
sticky_session = true
```

### Node (node-asterisk / local-pc)

```toml
[cluster]
mode = "node"
node_id = "node-asterisk"
master_url = "http://100.80.212.87:8780"
node_url = "http://100.67.164.27:8780"
tailscale_only = false
```

Untuk local node, ganti `node_id` dan `node_url` sesuai IP/host lokal (tailnet).

## Endpoint internal cluster

- `POST /internal/cluster/join` — node mendaftar ke master (auto-join).
- `POST /internal/cluster/heartbeat` — heartbeat node.
- `GET /internal/cluster/nodes` — daftar node dari registry master.
- `GET /internal/cluster/status` — status cluster ringkas.
- `POST /internal/cluster/nodes/:id/drain` — tandai node drained (tidak dipilih scheduler).
- `POST /internal/cluster/nodes/:id/enable` — aktifkan kembali node.

Auth (MVP): jika `join_token` / `node_auth_token` dikonfigurasi, endpoint cluster memakai `Authorization: Bearer <token>`.

## Cara join node

1. Jalankan AgentGate node dengan `cluster.mode="node"`.
2. Set `master_url` ke URL master (disarankan tailnet).
3. Set `node_url` ke URL node yang bisa dijangkau master.
4. Saat startup, node memanggil `/internal/cluster/join` lalu mengirim heartbeat berkala.
5. Cek di master: `GET /internal/cluster/nodes`.

## Routing

- Scheduler: **least-inflight weighted** (memilih node sehat, tidak drained, inflight < max_inflight).
- **Sticky session**: request dengan session yang sama cenderung diarahkan ke node yang sama.
- Master bisa ikut pool eksekusi bila `can_execute=true`.
- Request `/v1/chat/completions` diproxy master ke node terpilih (streaming passthrough SSE).

## Failover

- Jika proxy ke node gagal (error koneksi/5xx), master mencoba kandidat node lain (MVP: sampai 3 percobaan).
- Jika target terpilih adalah master/self, request diproses lokal.
- Node yang drained tidak dipilih.

## `tailscale_only`

- Jika `cluster.tailscale_only=true`, URL node untuk join/target proxy harus loopback atau tailnet (`100.*` / `*.ts.net`).
- MVP: validasi berbasis URL (belum validasi source IP request).

## Batas sesi aktif per node

- Setiap node membatasi request aktif bersamaan lewat
  `cluster.max_active_sessions` (default **3**).
- Scheduler master hanya memilih node dengan `inflight < max_inflight`;
  heartbeat node melaporkan inflight real-time agar distribusi menyebar
  ke node yang paling kosong.
- Node yang penuh menolak request baru (429, pesan kapasitas node);
  master menganggapnya gagal-sibuk dan failover ke node lain.
- Bila semua node penuh dan master `can_execute=false`, request ditolak.

## Propagasi model disabled

- Saat sebuah node men-disable model (quota habis, model
  unavailable/no-route, atau deprecated), node mengirim
  `POST /internal/cluster/model-disabled` ke master.
- Master mencatatnya (terlihat di `GET /internal/cluster/status` →
  `disabled_models`) dan broadcast ke node lain (node asal dilewati).
- Node penerima menerapkan disable itu ke quota state persistennya
  sehingga model tersebut tidak dipilih lagi di node mana pun.
  Cooldown quota saat ini 600 detik; deprecated/no-route tetap
  didisable lebih lama. Re-enable manual:
  `agentgate --config <cfg> modelfree enable`.

## Catatan limitasi MVP

- Belum ada health probing aktif penuh (freshness/TTL saat list/select + heartbeat).
- Belum ada circuit breaker/latency scoring.
- Retry/failover belum mencakup semua skenario mid-stream.
- Session state tetap lokal di node (butuh sticky routing).
- Belum ada auto-provision/deploy node.
- Registry `disabled_models` di master bersifat in-memory (hilang saat
  master restart); perlindungan tetap berlaku karena quota state worker
  persisten di disk.

## Bukti uji singkat

- Master registry menunjukkan `local-pc` dan `node-asterisk` join + healthy.
- Request ke master `node-ai` berhasil diproxy ke node (`x-agentgate-node: local-pc`, response OK).
- Prompt dokumentasi via master node-ai dicoba (request diroute ke `local-pc`), tapi respons model free lambat/timeout di sisi client saat pengujian.

Update 2026-12-10 (v0.3.45):

- Topologi uji aktif: master `node-ai` (router-only, `can_execute=false`),
  worker `node-asterisk` + `local-pc` (auto-start Windows via Scheduled
  Task `AgentGate-Node-Local`).
- Terverifikasi: broadcast disable model (subq-savant, deepseek, iceman,
  nemotron, seaglass) tercatat di master dan diterapkan di worker lain
  dalam milidetik; cooldown quota diperpendek ke 600 detik.
- Token saver aktif di semua node (window 12 pesan, budget 24.000 byte)
  dengan pin tugas/system, indeks path-history, dan pointer
  session-history ke file state percakapan penuh.
