# Instalasi AgentGate di Proxmox VE — Node Cluster

Panduan memasang AgentGate sebagai **node cluster** di host Proxmox VE (diuji di node5: Debian 11 / PVE 7, glibc 2.31), bergabung ke master `node-ai` (`http://100.80.212.87:8780`), berjalan sebagai systemd service di port 8780 dan auto-start saat reboot.

> **Kenapa dokumen ini ada:** binary rilis ≤ v0.3.45 adalah binary dynamic-glibc (butuh glibc ≤ 2.35) sehingga di Debian 11/PVE 7 gagal jalan dengan `version 'GLIBC_2.34' not found`. Sejak **v0.3.46** asset Linux x86_64 adalah **binary static musl** (static-pie, tanpa syarat versi glibc) — dokumen ini memakai asset tersebut, jadi **tidak perlu apt/compiler sama sekali di host**.

## Prasyarat

| Item | Cara cek |
|---|---|
| Binary static (v0.3.49+) | `curl -fLO https://github.com/mrjay59/agengate/releases/download/v0.3.49/agentgate-linux-x86_64.zip` berhasil (ukuran ±8,4 MB) |
| Master terjangkau dari node ini | `curl -s http://100.80.212.87:8780/health` → `{"status":"ok"}` |
| IP node ini yang bisa dijangkau master | `tailscale ip -4 \| head -1` (IP `100.x` node ini; dipakai sebagai `node_url`) |
| Provider CLI (opencode) untuk user root | `command -v opencode` — bila kosong, node tetap bisa join + heartbeat, tapi tidak bisa mengeksekusi request (lihat Troubleshooting) |

> Rekomendasi jangka panjang di Proxmox: jalankan AgentGate di dalam **LXC/VM Debian 12** khusus, bukan di host hypervisor. Panduan di bawah ini untuk pemasangan langsung di host (seperti node5) dan sama persis polanya dengan node Linux yang sudah berjalan.

---

## Langkah 1: Unduh dan pasang binary static

Jangan extract langsung di `/tmp` — bila sudah ada direktori bernama `agentgate` di sana, Python gagal dengan `IsADirectoryError: 'agentgate'`. Extract selalu ke subfolder baru:

```bash
mkdir -p /tmp/agx && cd /tmp/agx
curl -fLO https://github.com/mrjay59/agengate/releases/download/v0.3.49/agentgate-linux-x86_64.zip
python3 -m zipfile -e agentgate-linux-x86_64.zip .
ls -l agentgate

./agentgate --version
install -m 0755 ./agentgate /usr/local/bin/agentgate
agentgate --version
```

Output benar: `agentgate 0.3.49` dua kali (dari `./agentgate` dan dari `/usr/local/bin/agentgate`), tanpa error GLIBC. Langkah `./agentgate --version` itu bukti binary jalan di host ini **sebelum** menimpa binary lama.

Opsional, verifikasi checksum terhadap `SHA256SUMS.txt` dari halaman rilis yang sama.

## Langkah 2: Config mode node

```bash
CFG=/root/.config/agentgate/agentgate.toml
agentgate --config $CFG init

sed -i 's/^mode = "standalone"/mode = "node"/' $CFG
sed -i 's|^# node_id = .*|node_id = "node5"|' $CFG
sed -i 's|^# master_url = .*|master_url = "http://100.80.212.87:8780"|' $CFG
sed -i 's|^# node_url = .*|node_url = "http://<IP_NODE5>:8780"|' $CFG

grep -A8 '^\[cluster\]' $CFG
```

- Ganti `<IP_NODE5>` dengan IP tailscale dari langkah Prasyarat (`100.x` milik node5). `node_url` harus bisa dijangkau **master**, bukan modulus dari node ini saja.
- Ganti juga `node_id` bila hostname/nama node Anda berbeda dari `node5` (harus unik di registry master).
- Bila `init` mengeluh file sudah ada, lewati baris `init`-nya — config sudah pernah dibuat.
- Bila cluster Anda memakai `api_keys`, samakan dengan master: `sed -i 's/^api_keys = \[\]/api_keys = ["KEY-CLUSTER"]/' $CFG` (service bind ke `0.0.0.0`).

## Langkah 3: systemd service

```bash
mkdir -p /opt/agentgate
cat > /etc/systemd/system/agentgate.service <<'EOF'
[Unit]
Description=AgentGate OpenAI-compatible CLI Gateway
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=root
Group=root
WorkingDirectory=/opt/agentgate
ExecStart=/usr/local/bin/agentgate --config /root/.config/agentgate/agentgate.toml serve --host 0.0.0.0 --port 8780
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=info
Environment=AGENTGATE_BRIDGE_TIMEOUT_SECS=300

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now agentgate
systemctl status agentgate --no-pager
```

`User=root` mengikuti pola node Linux yang sudah terbukti (node-ai/node-asterisk), karena provider CLI (`opencode`) terkonfigurasi untuk root di sana. Drop-in opsional (watchdog proses MCP yatim) bisa ditambahkan belakangan sebagai `/etc/systemd/system/agentgate.service.d/20-orphan-watchdog.conf` — tidak wajib untuk node baru.

## Langkah 4: Verifikasi join (kriteria selesai)

```bash
curl -s http://127.0.0.1:8780/health
curl -s http://127.0.0.1:8780/internal/cluster/status
curl -s http://100.80.212.87:8780/internal/cluster/nodes
journalctl -u agentgate -n 50 --no-pager | grep -iE 'cluster|join|error'
```

Selesai bila **semua** berikut benar:

- `GET /health` di node → `{"status":"ok"}`.
- Status node sendiri (`/internal/cluster/status` di port 8780 node ini) → `"mode":"node"` (bukan `standalone`).
- Registry master memuat `node5` dengan `"healthy": true`, `"version": "0.3.49"`, dan `last_seen_ms` bergerak tiap ~10 detik (heartbeat).

`systemctl status` hijau saja **bukan** bukti join — instance standalone pun akan tampak Running. Yang menentukan adalah dua cek terakhir di atas.

---

## Troubleshooting

| Gejala | Penyebab | Perbaikan |
|---|---|---|
| `version 'GLIBC_2.32/2.33/2.34' not found` saat menjalankan `agentgate` | Binary lama (≤ v0.3.45, dynamic glibc) di host Debian 11/PVE 7 | Pakai ZIP **v0.3.49+** (static musl) dari Langkah 1. Jangan upgrade glibc/OS host Proxmox demi binary ini |
| `IsADirectoryError: [Errno 21] Is a directory: 'agentgate'` saat extract | Sudah ada direktori `/tmp/agentgate` | Extract ke subfolder baru (`/tmp/agx`) seperti di Langkah 1 |
| `install: omitting directory 'agentgate'` lalu error GLIBC tetap muncul | Extract gagal sehingga `install` tidak memasang apa pun; binary lama tertinggal | Ulangi Langkah 1 persis (extract ke folder bersih, tes `./agentgate --version`, baru `install`) |
| `apt-get update` gagal `401 Unauthorized` dari `enterprise.proxmox.com` | Repo enterprise Proxmox tanpa subscription aktif — dan bila dirantai `apt-get update && apt-get install`, seluruh install ikut batal | Nonaktifkan: `mv /etc/apt/sources.list.d/pve-enterprise.list /etc/apt/sources.list.d/pve-enterprise.list.disabled` (nama file bisa beda; cari dengan `grep -rl enterprise.proxmox.com /etc/apt/sources.list.d/`) |
| `apt-get install` gagal `404 Not Found` dari `security.debian.org` (versi `+deb11u*`) | Index apt basi dibanding isi pool mirror (file keamanan sudah dirotasi), atau bullseye sudah diarsipkan | `apt-get update` lalu install ulang. Bila tetap 404: arahkan baris security ke arsip resmi — `sed -i 's\|http://security.debian.org/debian-security\|http://archive.debian.org/debian-security\|' /etc/apt/sources.list` lalu `apt-get -o Acquire::Check-Valid-Until=false update` dan install dengan opsi yang sama |
| Service `not found` / gagal start | Unit belum ditulis atau belum `daemon-reload`; binary di `/usr/local/bin/agentgate` belum bisa jalan | `journalctl -u agentgate -n 100 --no-pager`; pastikan `agentgate --version` dari path absolut itu berhasil; cek port bebas: `ss -ltnp \| grep 8780` |
| Node tidak muncul di registry master, atau `healthy=false` terus | `master_url` tidak terjangkau dari node, `node_url` salah/tidak terjangkau master, tailscale mati, atau mode masih `standalone` | Dari node: `curl -s http://100.80.212.87:8780/health`. Cek diri sendiri: `curl -s http://127.0.0.1:8780/internal/cluster/status` harus `"mode":"node"`. `grep -A8 '^\[cluster\]' $CFG` harus berisi `mode = "node"` + `node_id`/`master_url`/`node_url` yang benar |
| Node join dan healthy, tapi request yang dirutekan ke sini gagal di eksekusi | `opencode` (atau provider CLI lain) belum terpasang/terkonfigurasi untuk user `root` | `command -v opencode`; install + login provider CLI sebagai root. Master akan failover ke node lain selama ini belum beres, jadi cluster tetap melayani |
| `401 Unauthorized` dari API node | `api_keys` node dan master/client tidak sama | Samakan `server.api_keys` di config node dengan master (Langkah 2), restart service: `systemctl restart agentgate` |

## Upgrade dan uninstall

Upgrade: unduh ZIP rilis terbaru ke folder bersih (Langkah 1), `install` menimpa `/usr/local/bin/agentgate`, lalu `systemctl restart agentgate` dan ulangi verifikasi Langkah 4.

Bila node sudah punya `join_token`/`node_auth_token` yang sama dengan master (atau `allow_binary_update = true` di `[cluster]`), upgrade berikutnya bisa didorong dari master tanpa SSH sama sekali — lihat bagian "Update binary via master" di `docs/agentgate-cluster.md`.

Uninstall:

```bash
systemctl disable --now agentgate
rm /etc/systemd/system/agentgate.service
systemctl daemon-reload
```

## Dokumen terkait

- [INSTALL.md](./INSTALL.md) — panduan instalasi umum semua platform (Windows, Linux, macOS, Docker), termasuk alur node Windows/Linux
- [docs/agentgate-cluster.md](./docs/agentgate-cluster.md) — mode master/node, routing, batas sesi per node, propagasi disable model
- [CHANGELOG.md](./CHANGELOG.md) — catatan rilis (0.3.49: binary Linux x86_64 static musl + template `init` terbaru)
