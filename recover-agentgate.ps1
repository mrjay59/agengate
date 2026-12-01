# recover-agentgate.ps1 — recovery dari process leak + deploy fix yang belum terpasang
# Jalankan: PowersShell (Admin tidak wajib, tapi disarankan)
# Dibuat: 2026-11-30 — berdasarkan audit session ini.

$ErrorActionPreference = 'Continue'
$bin = 'C:\Users\EDN\bin\agentgate.exe'
$src = 'C:\Users\EDN\Documents\AION\project\agentgate'

Write-Host '=== 1. Matikan orphan opencode.exe + agentgate mcp-shim/serve ==='
Get-CimInstance Win32_Process |
  Where-Object { $_.Name -eq 'opencode.exe' -or $_.CommandLine -match 'agentgate\.exe' } |
  ForEach-Object {
    Write-Host ("  kill PID {0} ({1})" -f $_.ProcessId, $_.Name)
    Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
  }
Start-Sleep -Seconds 2

Write-Host '=== 2. Build ulang dengan perubahan yang belum terpasang ==='
Push-Location $src
try {
  cargo build --release
  if ($LASTEXITCODE -ne 0) { throw "cargo build gagal (exit $LASTEXITCODE)" }
  Copy-Item 'target\release\agentgate.exe' $bin -Force
  Write-Host "  binary baru: $((Get-Item $bin).Length) bytes, $((Get-Item $bin).LastWriteTime)"
}
finally { Pop-Location }

Write-Host '=== 3. Start gateway ==='
Start-Process -FilePath $bin -ArgumentList 'serve' -WindowStyle Hidden
Start-Sleep -Seconds 3

Write-Host '=== 4. Verifikasi ==='
try {
  $r = Invoke-WebRequest -Uri 'http://127.0.0.1:8780/health' -UseBasicParsing -TimeoutSec 5
  Write-Host "  health => $($r.StatusCode) $($r.Content)"
} catch { Write-Host "  health GAGAL: $($_.Exception.Message)" }

Write-Host '=== 5. Cek sisa proses ==='
Get-CimInstance Win32_Process |
  Where-Object { $_.Name -eq 'opencode.exe' -or $_.CommandLine -match 'agentgate\.exe' } |
  Select-Object ProcessId, Name | Format-Table -AutoSize | Out-String | Write-Host
Write-Host 'Selesai.'
