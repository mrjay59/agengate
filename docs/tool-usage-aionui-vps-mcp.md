# Panduan Penggunaan Tool AionUI & vps-mcp

Dokumen ini merangkum cara pakai tool yang benar untuk menghindari error parameter (mis. `Error: 'command'`) dan loop retry.

## Prinsip umum

- Panggil tool **sesuai nama dan schema persis** (nama field harus sama).
- Jangan menebak nama parameter. Jika ragu, cek schema tool yang tersedia di request.
- Jangan menaruh **kode JavaScript/Code Mode** (`await`, `tools.*`, `Promise.all(`, `search(`) ke dalam argumen command shell.
- Jika tool gagal karena parameter salah, baca pesan error lalu perbaiki nama/isi argumen (jangan ulangi payload yang sama).

---

## 1) vps-mcp (tool VPS / node)

Tool vps-mcp dipanggil sebagai tool langsung (bukan dibungkus JS). Gunakan nama parameter persis seperti di bawah.

### `run_command`
Menjalankan shell command di node VPS.

**Schema:**
```json
{
  "command": "string (WAJIB) - shell command yang dieksekusi",
  "node": "string (WAJIB) - nama node, contoh: node-ai / node-asterisk / node-web / all",
  "timeout": 30
}
```

**Contoh benar:**
```json
{
  "command": "systemctl status agentgate --no-pager",
  "node": "node-ai",
  "timeout": 60
}
```

**Contoh salah (penyebab error `Error: 'command'`):**
```json
{
  "cmd": "systemctl status agentgate --no-pager",
  "node": "node-ai",
  "timeout": 60
}
```
Salah karena field wajib bernama `command`, bukan `cmd`.

> Catatan: `timeout` adalah detik (integer). Jangan kirim nilai sangat besar seperti `60000` kecuali memang dimaksudkan detik.

### `upload_file`
Upload file lokal ke node VPS via SFTP.

**Schema:**
```json
{
  "local_path": "string (WAJIB)",
  "remote_path": "string (WAJIB)",
  "node": "string (WAJIB)"
}
```

**Contoh benar:**
```json
{
  "local_path": "C:\\Users\\EDN\\Documents\\AION\\project\\EdnAgentService\\frontend\\dist\\app.js",
  "remote_path": "/project-ai/EAS/frontend/dist/app.js",
  "node": "node-ai"
}
```

### `download_file`
Download file dari node VPS ke lokal.

**Schema:**
```json
{
  "remote_path": "string (WAJIB)",
  "local_path": "string (WAJIB)",
  "node": "string (WAJIB)"
}
```

### `list_dir`
List isi direktori di node.

**Schema:**
```json
{
  "path": "string (opsional, default ~ / /root)",
  "node": "string (WAJIB)",
  "limit": 20
}
```

### `list_nodes`
List node VPS yang dikonfigurasi.

**Schema:** `{}` (tanpa parameter)

### `check_status`
Cek node reachable (ping/ssh banner).

**Schema:**
```json
{ "node": "string (WAJIB) - nama node atau 'all'" }
```

### `system_info`
Ambil ringkasan sistem (CPU/RAM/disk/uptime/OS/kernel).

**Schema:**
```json
{ "node": "string (WAJIB) - nama node atau 'all'" }
```

### `service_mgmt`
Kelola service systemd.

**Schema:**
```json
{
  "service": "string (WAJIB) - contoh: nginx, docker, agentgate",
  "action": "status|start|stop|restart|enable|disable (WAJIB)",
  "node": "string (WAJIB)"
}
```

---

## 2) AionUI `ExecCommand` (shell tool)

`ExecCommand` adalah tool shell (AionUI). Ini **berbeda** dari `run_command` vps-mcp.

**Schema (AionUI):**
```json
{
  "cmd": "string (WAJIB) - shell command string"
}
```

**Contoh benar:**
```json
{ "cmd": "docker ps --format '{{.Names}}'" }
```

**Contoh salah:**
```json
{ "command": "docker ps" }
```
Salah untuk ExecCommand karena param yang diharapkan adalah `cmd`.

### Aturan penting ExecCommand
- `cmd` harus **shell command string** yang valid untuk shell target (PowerShell/cmd di Windows, bash/sh di Linux).
- **JANGAN** isi `cmd` dengan JavaScript/Code Mode, contoh yang salah:
  - `await Promise.all([...])`
  - `tools.vps.run_command(...)`
  - `search(...)`
- Jika tidak ada tool `execute` (Code Mode) di request, jangan tulis kode JS. Panggil tool yang tersedia langsung sesuai schema masing-masing.

---

## 3) Bedakan `ExecCommand` vs `run_command`

| Tool | Fungsi | Param command | Catatan |
|---|---|---|---|
| `ExecCommand` (AionUI shell) | Jalankan shell command lokal/sesuai konteks AionUI | `cmd` | Hanya untuk ExecCommand |
| `run_command` (vps-mcp) | Jalankan shell command di node VPS | `command` | Wajib juga `node` |

Kesalahan umum: memakai `cmd` untuk `run_command` (atau sebaliknya). Selalu ikuti schema tool yang dipanggil.

---

## 4) Pola deploy yang benar (contoh: deploy ke `node-ai:/project-ai/EAS`)

Prompt yang terlalu singkat seperti "deploy ke node-ai:/project-ai/EAS" sering bikin agent eksplorasi (`system_info`, dll) tanpa selesai. Gunakan instruksi yang eksplisit:

**Template prompt yang jelas:**
> Deploy artefak `<path-lokal>` ke `node-ai:/project-ai/EAS/<tujuan>`.
> Langkah: (1) upload file dengan `upload_file` (local_path, remote_path, node=`node-ai`), (2) jalankan perintah restart/build dengan `run_command` (command, node=`node-ai`, timeout=...), (3) verifikasi hasil (ls/systemctl/curl). Jangan cek `system_info` kecuali diminta.

**Contoh urutan tool (benar):**

1. Upload file (tool `upload_file`):
```json
{
  "local_path": "C:\\Users\\EDN\\Documents\\AION\\project\\EdnAgentService\\frontend\\dist\\index.html",
  "remote_path": "/project-ai/EAS/frontend/dist/index.html",
  "node": "node-ai"
}
```

2. Jalankan command deploy/restart (tool `run_command`):
```json
{
  "command": "cd /project-ai/EAS && docker compose up -d --build",
  "node": "node-ai",
  "timeout": 300
}
```

3. Verifikasi (tool `run_command`):
```json
{
  "command": "ls -la /project-ai/EAS/frontend/dist && docker compose -f /project-ai/EAS/docker-compose.yml ps",
  "node": "node-ai",
  "timeout": 60
}
```

**Catatan:**
- Jika banyak file (mis. `dist/*`), lebih aman upload per file/folder yang jelas, atau arsipkan dulu lalu extract di node.
- `scp ...` lewat shell lokal butuh SSH/key/path yang benar; untuk deploy antar-node VPS lebih langsung pakai `upload_file` + `run_command` vps-mcp.
- Hindari loop: jika dapat error parameter, koreksi nama field sesuai schema lalu lanjutkan langkah deploy.

---

## 5) Checklist cepat saat tool error

- `Error: 'command'` pada `run_command` → ganti `cmd` menjadi `command`.
- `Missing required parameter: cmd` pada `ExecCommand` → ganti `command` menjadi `cmd`.
- `ExecCommand.cmd` berisi JS (`await/tools.*`) → jangan pakai JS; panggil tool langsung / pakai shell command asli.
- Timeout kecil saat command lama → naikkan `timeout` (detik) secukupnya.
- Agent muter-muter cek `system_info` → perjelas prompt dengan langkah deploy + kriteria sukses.
