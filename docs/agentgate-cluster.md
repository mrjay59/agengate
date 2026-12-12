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
- `POST /internal/cluster/update-binary` — (node) terima push binary dari master.
- `POST /internal/cluster/rollback-binary` — (node) rollback ke backup terakhir.
- `POST /internal/cluster/nodes/:id/update-binary` — (master) orkestrasi update satu node.
- `POST /internal/cluster/nodes/:id/rollback-binary` — (master) orkestrasi rollback satu node.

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

- Jika proxy ke node gagal (error koneksi/5xx/429), master mencoba kandidat node lain (MVP: sampai 3 percobaan).
- **Rotasi Model yang Dikelola Master**: Master kini secara cerdas merutekan permintaan ke node-node di mana model yang diminta aktif dan tidak dinonaktifkan karena kuota. Jika semua node dengan model asli ditemukan dinonaktifkan karena kuota, master akan mencoba melakukan failover permintaan ke `opencode/9router/free-forever` pada node sehat mana pun, memastikan ada cadangan yang tersedia.
- Quota/unavailable pada model: untuk request **non-streaming** yang diproxy master, node tidak langsung degrade ke `free-forever` — error quota dimunculkan ke master yang me-retry model yang sama di node lain; attempt terakhir master mengizinkan node degrade lokal ke free-forever (`x-agentgate-allow-failover`) sehingga jawaban tetap diberikan. Untuk **streaming**, failover internal ke free-forever tetap dipakai sebagai pengaman (stream SSE yang sudah ter-commit tidak bisa di-retry pindah node), tetapi reroute preemptive dilewati pada attempt cluster agar model yang diminta benar-benar dicoba di node itu dulu.
- Jika target terpilih adalah master/self, request diproses lokal.
- Node yang drained tidak dipilih.

### Failover HTTP di master (`quota_failover_mode = "http"`)

- Worker hanya melayani model yang sehat di node-nya dan **tidak pernah**
  degrade lokal untuk request hasil forward master.
- Bila semua node yang dicoba membalas quota/no-route untuk model asli,
  master mengeksekusi failover **sendiri via HTTP** ke 9router
  (OpenAI-compatible, tanpa spawn CLI), sekali jalan — bukan loop pool model.
- Provider HTTP dikonfigurasi lewat `agentgate.toml`:

  ```toml
  [[provider]]
  id = "9router"
  type = "http_openai_compatible"
  mode = "http"
  base_url = "http://127.0.0.1:20128/v1"   # lokal (Docker 9router) atau publik
  auth_type = "bearer"
  api_key_env = "NINEROUTER_API_KEY"       # systemd EnvironmentFile mode 600
  enabled = true
  bridge = false
  models = ["9router/free-forever"]        # upstream: "free-forever"

  [cluster.master]
  quota_failover_mode = "http"
  quota_failover_provider = "9router"
  quota_failover_model = "9router/free-forever"
  ```

- Fallback konfigurasi: bila provider di atas belum terdaftar/aktif, master
  membaca `provider.9router` (`baseURL` + `apiKey`, daftar `models`) dari
  `~/.config/opencode/opencode.json` (`$OPENCODE_CONFIG` didahulukan bila ada).
- Mode default (`""`/`"node"`) = perilaku lama: free-forever di worker lalu
  satu attempt terakhir dengan `x-agentgate-allow-failover`. Bila mode
  `"http"` diminta tetapi tidak ada provider HTTP yang tersedia, master
  jatuh kembali ke perilaku lama dengan log `cluster.master_http_failover.unavailable`.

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

## State model disabled per node

- Saat sebuah node men-disable model (quota habis, model
  unavailable/no-route, atau deprecated), node mengirim
  `POST /internal/cluster/model-disabled` ke master **dan**
  melaporkan snapshot model yang sedang disabled pada setiap
  `join`/`heartbeat` (interval 10 detik). Dengan begitu master tetap
  punya data per node walau master baru restart.
- Master mencatat disable itu pada record node asal saja
  (`GET /internal/cluster/nodes` → `nodes[].disabled_models`) dan
  **tidak** mem-broadcast ke node lain. Node lain tetap melayani model
  tersebut selama model masih aktif di sana.
- Saat merutekan permintaan, master memilih node yang sehat dan model
  yang diminta **tidak** ada di `disabled_models` node tersebut. Kunci
  model dinormalisasi (prefix `agg/` dibuang, huruf kecil) agar cocok
  dengan id yang dikirim worker.
- Bila tidak ada node yang masih punya model asli, master langsung
  mencoba `opencode/9router/free-forever` pada node sehat mana pun —
  atau, bila `cluster.master.quota_failover_mode = "http"`, mengeksekusi
  failover HTTP ke 9router di master sendiri (lihat sub-bab di atas).
- Cooldown quota 600 detik; deprecated/no-route didisable sampai hari
  UTC berikutnya. Re-enable manual:
  `agentgate --config <cfg> modelfree enable` (per node).

## Update binary via master (tanpa SSH)

Master dapat mendorong binary AgentGate baru ke node tanpa SSH per node. Operator mengunggah binary yang benar untuk platform node ke master; master mengorkestrasi drain → push → verifikasi → undrain.

Alur per node:

1. Master men-drain node (scheduler berhenti memilihnya) dan menunggu inflight dilaporkan 0 (timeout 120 dtk; bila timeout node tetap drained dan endpoint balas 409).
2. Master meneruskan byte binary + header `x-update-version` + `x-update-sha256` ke `POST /internal/cluster/update-binary` node.
3. Node memverifikasi sha256, menulis ke file staging, menjalankan `<staging> --version` (harus mengandung versi yang diharapkan), mem-backup binary berjalan ke `<exe>.bak-<versi-lama>`, lalu swap: rename atomik di Linux; di Windows binary yang sedang jalan tidak bisa ditimpa sehingga ditaruh sebagai `<exe>.new` untuk di-swap launcher saat start berikutnya.
4. Node keluar dengan kode 75 agar supervisor me-restart (systemd `Restart=on-failure` / NSSM). Node Windows berbasis Scheduled Task sekali-jalan tetap mati sampai launcher dijalankan lagi (launcher di `INSTALL.md` sudah menangani swap `.new`).
5. Master menunggu node rejoin dengan versi target (dari heartbeat registry, timeout 90 dtk) lalu undrain. Gagal verifikasi → node tetap drained (409) agar tidak menerima traffic dalam keadaan tidak jelas; rollback tersedia.

Contoh (dari mesin operator mana pun yang bisa menjangkau master):

```bash
sha256sum agentgate-linux-x86_64
curl -X POST http://<master>:8780/internal/cluster/nodes/<node_id>/update-binary \
  -H "Authorization: Bearer <token-cluster>" \
  -H "x-update-version: 0.3.47" \
  -H "x-update-sha256: <sha256-file>" \
  --data-binary @agentgate-linux-x86_64

# Rollback ke backup terakhir di node:
curl -X POST http://<master>:8780/internal/cluster/nodes/<node_id>/rollback-binary \
  -H "Authorization: Bearer <token-cluster>"
```

Keamanan:

- Endpoint node hanya menerima bila `cluster.allow_binary_update` tidak `false` **dan** token Bearer cocok bila token terkonfigurasi; secara default update hanya diizinkan bila `join_token`/`node_auth_token` terpasang (`allow_binary_update = true` = opt-in eksplisit). Tanpa keduanya → 403.
- Push binary pada dasarnya setara akses root di node; pertahankan token tetap rahasia dan tailnet-only (`tailscale_only`) bila memungkinkan.
- Self-update master lewat endpoint cluster sengaja ditolak (400) — update binary master secara langsung lalu restart servicenya.

Limitasi:

- Binary yang lolos `--version` tapi crash saat boot tidak bisa di-rollback dari jauh (tidak ada proses yang mendengarkan); master melaporkan 409 dan node tetap drained sampai diperbaiki manual. Pemeriksaan `--version` pra-swap menangkap binary rusak/arsitektur salah lebih awal.
- Upload dilakukan per binary/platform: operator mengunggah file yang cocok untuk node tujuan.

## Catatan limitasi MVP

- Belum ada health probing aktif penuh (freshness/TTL saat list/select + heartbeat).
- Belum ada circuit breaker/latency scoring.
- Retry/failover belum mencakup semua skenario mid-stream.
- Session state tetap lokal di node (butuh sticky routing).
- Belum ada auto-provision/deploy node.
- Registry `disabled_models` di master bersifat in-memory, tetapi node
  melaporkan ulang snapshot model disabled pada setiap join/heartbeat,
  jadi state per node pulih dengan sendirinya setelah master restart.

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
