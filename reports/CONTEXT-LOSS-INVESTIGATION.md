# Investigasi kehilangan konteks teammate (Core-Cluster Dev dkk.)

**Tanggal:** 2026-12-16 · **Status:** investigasi selesai (lead);
perbaikan belum dikerjakan — menunggu keputusan user. Deploy 0.3.77
ditahan atas instruksi user sampai kasus ini dipahami.

## Gejala yang diamati user + lead

- Core-Cluster Dev berulang kali berakhir **idle tanpa laporan dan
  tanpa edit kode** (≥4 siklus wake → idle), termasuk setelah
  instruksi pendek dan imperatif.
- Portal UI Designer pola sama: idle berulang, satu laporan keliru
  (menyimpulkan "SSH blocked" untuk node-ai, padahal akses vps-mcp
  dari lead berhasil), belum menghasilkan implementasi.
- Turn Core pernah menggantung ±1 jam pada tool-call Grep
  (kasus terpisah, sudah diperbaiki di 0.3.76 — lihat
  `STREAM-HOLD-ORPHAN-ROOTCAUSE.md`).
- Backend tim degradasi pasca restart server: `team_spawn_agent`,
  `team_clear_agent_context`, dan sebagian `team_task_update`
  error generik; `team_send_message`/`team_read_messages` masih
  jalan. Shutdown untuk slot lama diminta lead; slot lama masih
  terdaftar idle (belum terkonfirmasi hilang).

## Bukti gateway (lokal-pc, err log)

| Metrik | 12:37 WITA hari ini |
|---|---|
| `resumed_cli=true` | **0** |
| `resumed_cli=false` | 29 |
| `model.pin.preferred` | **0** |

- Setiap turn teammate di-render **penuh** (sampel: 39/39 dan 26/26
  pesan, prompt di bawah budget) — gateway *tidak* memotong konteks
  pada sampel hari ini. Jadi "kehilangan konteks" bukan truncation
  sisi gateway.
- Pinning efektif-model (0.3.75/0.3.76) **tidak pernah terpicu**
  untuk trafik ACP teammate. Penyebab terkuat dari kode:
  pencatatan pin di jalur stream (`src/api.rs`) hanya terjadi bila
  stream selesai tanpa error (`usage_error.is_none()`), sedangkan
  stream ACP teammate normalnya berakhir lewat pola
  disconnect/tool-call (transport abort) — pin tidak tercatat.
  Ditambah pin store + quota state bersifat in-memory: restart
  gateway (08:40, 11:11 hari ini) menghapus keduanya.
- Log cleanup 0.3.76 terverifikasi hidup dan kini melaporkan
  `pending tool calls` (0) — perbaikan hold-orphan bekerja di sisi
  observabilitas.

## Bukti harness (AionUI/server)

- Mesin reboot ~08:40 (proses ACP teammate respawn 08:49/09:15);
  server AionUI restart ~11:38 — turn yang sedang berjalan mati di
  tengah (background shell ter-cancel "server restarted" terlihat
  di sesi lead), dan pesan antar-agent terdeliver sebagai antrean
  *background* sehingga sering terlambat/tidak urut.
- Store percakapan AionUI (`aionui-backend.db`) terukur **471 MB**
  pada 11:57 — kandidat kuat pemicu compaction/summarization di
  sisi host ACP: instruksi lama task bisa hilang dari pandangan
  model tanpa jejak di log gateway (gateway hanya menerima apa
  yang host kirim). Mekanisme persisnya **belum terbukti** dari
  luar; perlu pemeriksaan setelan/log ACP AionUI.
- Idle setelah turn adalah perilaku normal sistem; yang abnormal
  adalah turn berakhir **tanpa laporan** berulang kali.

## Kesimpulan berperingkat

1. **Restart harness yang membunuh turn di tengah jalan** +
   antrean pesan background yang terlambat — menjelaskan
   "instruksi hilang" paling langsung hari ini.
2. **Konteks percakapan raksasa ter-compaction di sisi host ACP**
   (diduga; DB 471 MB) — menjelaskan kesimpulan keliru dan
   lupa-tugas setelah turn panjang.
3. **Gateway selalu cold (resumed 0/29, pin 0)** — bukan pemotong
   konteks, tetapi membuat setiap turn mahal dan rapuh terhadap
   pola disconnect khas ACP.
4. **Backend tim degradasi pasca-restart** — respawn/clear-context
   tidak bisa dipakai saat dibutuhkan.

## Rekomendasi (belum dieksekusi)

1. Catat pin pada akhir stream ACP yang menghasilkan output walau
   berakhir disconnect (longgarkan syarat `usage_error.is_none()`
   untuk kasus tool-calls terdeliver), agar pinning benar-benar
   engage untuk teammate.
2. Kurangi restart server di jam kerja; restart terbukti membunuh
   turn teammate.
3. Periksa setelan compaction/retensi percakapan AionUI dan
   pertimbangkan pruning `aionui-backend.db` (tindakan UI/user).
4. Pulihkan backend tim (restart layanan AionUI dari UI adalah
   kandidat perbaikan tercepat), lalu respawn teammate dengan
   brief self-contained yang pendek.
5. Deploy 0.3.77 (portal) **ditahan** sesuai instruksi user
   sampai keputusan lanjutan; fitur portal tidak terkait dengan
   kasus konteks ini secara langsung.
