# Investigasi Timeout http_provider ke 9router (node-ai)

## Temuan Utama
1. **Penyebab Timeout:** Timeout (120s) terjadi karena total deadline request (client-side `reqwest` timeout). Durasi timeout pada journalctl (120,002-120,006 ms) konsisten dengan `timeout_secs = 120` pada konfigurasi default `ProviderMapping`.
2. **Kinerja Upstream (9router):** 9router sehat untuk payload kecil (TTFT ~2s). Untuk payload besar (contoh 217KB+ payload pesan), TTFT bisa mencapai 30-50s. Dengan payload concurrent, upstream melambat dan melampaui deadline 120s.
3. **Korelasi Data:** Timeout hanya terjadi pada 0,5% total request (4 timeout dari 785 sukses), menunjukkan bottleneck hanya saat payload sangat besar diproses secara concurrent.

## Analisis Ranking Akar Penyebab
1. **Total Deadline Terlalu Ketat:** Timeout 120s tidak cukup untuk payload besar (500KB+ input) yang diproses concurrent (load avg ~10 pada 12 core).
2. **Concurrency pada Payload Besar:** POST concurrent ke endpoint `free-forever` menambah latensi pemrosesan hingga melewati deadline.
3. **Penyebab Bukan Idle Timeout:** Timeout terhitung pada total durasi request, bukan idle selama streaming.

## Opsi Perbaikan (Tanpa Mengubah Kode)
1. **Naikkan Timeout:** Tingkatkan `timeout_secs` untuk provider mapping khusus `9router` (misal 300s) untuk mengakomodasi pemrosesan payload besar.
2. **Rate Limiting/Concurrency:** Implementasikan throttle atau batasan concurrency untuk payload input > 200KB pada sisi AgentGate sebelum forward ke 9router.
3. **Retry/Failover:** Pertimbangkan `retry_policy` yang lebih agresif untuk `9router` pada error `timeout` (saat ini hanya timeout 120s statis).

## File Referensi
- `src/provider/mappings.rs:162`: `timeout_secs: 120` (default mapping).
- `src/provider/http.rs:182`: `.timeout(Duration::from_secs(config.timeout_secs.max(1)))`.

## Audit Kode (lead, menggantikan auditor yang tidak mengirim laporan)

1. **Dua lapis timeout, keduanya 120 dtk di node-ai.**
   - Total: `src/provider/http.rs:182` — `.timeout(timeout_secs)` pada reqwest client; berlaku per attempt dari connect sampai body selesai, termasuk menunggu header/token pertama di `send()`.
   - Stream idle: `src/provider/http.rs:458,549` — `tokio::time::timeout(idle_timeout, stream.next())` per chunk SSE; hanya mulai bekerja SETELAH header diterima. Error user (`error sending request ... duration_ms=120002..120006`, output 0) berasal dari lapis total saat menunggu respons pertama, bukan idle.
   - Default keduanya dari `default_http_timeout()=120` (`src/config.rs:797-799,818-820,839`); mapping generator juga 120 (`src/provider/mappings.rs:162,169`). Config node-ai provider `9router` hanya menulis `timeout_secs = 120` — tidak ada `stream_idle_timeout_secs`, jadi idle ikut default 120.

2. **Retry tidak jalan untuk provider 9router di node-ai (penyebab durasi tepat 120 dtk).**
   - Kelas `Timeout` sebenarnya retryable (`src/transport.rs:80-93`) dan `send()` memakai `retry_with_backoff` (`src/provider/http.rs:619`), tetapi `max_retries` config memakai `#[serde(default)]` polos = **0 bila tidak ditulis di TOML** (`src/config.rs:800-802`).
   - Blok `9router` di `/root/.config/agentgate.toml` node-ai (baris ~273) tidak mempunyai `max_retries`/`retry_backoff_ms` sama sekali → efektif 0 → satu attempt langsung gagal (`src/transport.rs:402-408`). Ini konsisten dengan `duration_ms` tepat 120.002–120.006 (bukan ±360 dtk untuk 3 attempt).
   - Catatan: provider hasil mapping generator memang menyetel `max_retries: 2` (`src/provider/mappings.rs:163`), tetapi provider TOML tidak mewarisi itu.

3. **Tidak ada failover setelah timeout di model tujuan.**
   - `cluster.master_http_failover` adalah keputusan pra-eksekusi saat semua node gagal untuk model ASLI (`src/api.rs:394-410,576-615`); setelah master mengeksekusi `9router/free-forever`, error timeout dari eksekusi itu terminal ke client.
   - Pemicu failover lanjutan hanya error kelas kuota (429/free-limit); timeout bukan kuota (`src/transport.rs:77-97`).

4. **Windowing HTTP hanya batas jumlah, bukan byte.**
   - `apply_http_payload_window` (`src/service.rs:1551-1587`) hanya memangkas `max_history_messages` (jumlah pesan) dan `max_inject` (jumlah tool). Tidak ada batas byte/total karakter. Pesan tersisa (tool result besar) tetap bisa ratusan KB — cocok dengan `input_bytes=369–504KB` pada run yang timeout.

5. **Bukan regresi 0.3.79–0.3.81.** `src/provider/http.rs` terakhir berubah di `fc27ed3` (v0.3.31); mekanisme timeout + default retry 0 adalah perilaku lama yang kini lebih sering terekspos karena payload sesi yang panjang dan lebih banyak trafik HTTP failover/pinned ke `free-forever` setelah fix pinning.

## Rekomendasi terurut (keputusan user)
1. Config node-ai (mitigasi cepat, restart service): provider `9router` tambahkan `timeout_secs = 300`, `stream_idle_timeout_secs = 120` (tetap), `max_retries = 1` + `retry_backoff_ms` wajar. Catatan: retry menembak ulang payload raksasa yang sama; tanpa byte-cap kemungkinan timeout berulang dan latensi total membengkak.
2. Fix kode (akar): byte-budget pada `apply_http_payload_window` (mis. total byte pesan+tool, drop pesan tertua/tool-result terbesar) di samping batas jumlah yang ada.
3. Opsional: naikkan default mapping `timeout_secs` hanya bila disepakati untuk semua provider HTTP mapping, bukan hanya 9router.
