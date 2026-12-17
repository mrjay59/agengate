# Reinvestigasi Context Loss (Pasca 0.3.78 - 0.3.81)
**Tanggal:** 2026-12-17  
**Status:** READ-ONLY Investigasi & Laporan  

---

## 1. Verifikasi Implementasi vs Rekomendasi 16 Des
- **Pin saat disconnect / sukses:** Diimplementasikan melalui `should_record_model_pin` dan pencatatan pin pada penyelesaian stream/sukses. Namun, metrik live menunjukkan `model.pin.preferred = 0` karena pin sering tidak cocok atau di-bypass saat reroute kuota.
- **Pin consultation stream (0.3.79):** Sudah terintegrasi di jalur stream untuk pemilihan model awal berbasis session pin.
- **Per-(session,model) stored CLI session + no-evict + miss-reason (0.3.81):** Terimplementasi di `src/provider.rs`, mencegah eviksi akibat beda model, namun `resumed_cli=false` masih tinggi (~69% di node-asterisk) karena faktor `force_fresh` dan gap gateway.

---

## 2. Gap Gateway Kritis yang Terlewat (Temuan Live Log & Kode)
1. **Urutan Error Handling vs Client Gone (`src/service.rs:3817` vs `:3908`):**
   - `skip_retry_when_client_gone` dijalankan **sebelum** blok failover model *unavailable* / *quota*. 
   - Ketika klien/proxy memutus koneksi atau menerima frame error instan, failover dilewati total dan model mati (contoh: `seaglass-alpha-free`) tidak pernah di-disable atau dimasukkan ke cooldown.
2. **Refresh Katalog Model Quota Watcher (`src/service.rs:1044-1102` & `src/provider.rs:2376-2379`):**
   - Quota watcher hanya menyegarkan dari daftar TOML statis (`scan_models` stub), bukan katalog live `opencode models`. Akibatnya, model mati upstream terus dihidupkan kembali dalam rotasi load-balancer.

---

## 3. Gap Sisa & Bukti File:Baris
- **Stabilitas `derive_auto_session_id` (`src/api.rs`):** Bergantung pada hash prompt/header; perubahan kecil pada riwayat awal atau struktur prompt dapat mengubah session ID auto, memutus kontinuitas sesi CLI.
- **Render Conversation Caps (`src/provider.rs`):** Pembatasan `max_history_messages=12` dan `max_prompt_chars=24000` pada fresh spawn memotong konteks lama secara agresif, dirasakan pengguna sebagai "kehilangan konteks" (terutama pada jalur HTTP failover `http.payload_windowed`).
- **In-Memory Store Batasan:** Pin store dan stored session map bersifat in-memory; restart gateway langsung melenyapkan pin dan sesi aktif, memaksa cold spawn penuh.

---

## 4. Rekomendasi Perbaikan Berperingkat
1. **Urutan Failover Prioritas Tinggi (`src/service.rs`):** Ubah urutan sehingga pemeriksaan model *unavailable* / *quota error* dieksekusi **sebelum** pengecekan `client_gone`, memastikan model mati tetap masuk daftar cooldown/disabled walau klien terputus.
2. **Live Catalog Sync:** Hubungkan quota watcher ke CLI live model scan agar model yang sudah mati upstream (`provider.no-route`) otomatis ter-prune dari LB.
3. **Persistensi Pin & Sesi Opsional:** Pertimbangkan persistensi ringan untuk pin store dan session pointer jika stabilitas lintas restart diperlukan.
