# AgentGate remediation — 30 Nov 2026
# REVIEW THIS FILE BEFORE RUNNING. Dry-run by default; pass -Apply to execute.
#
#   powershell -ExecutionPolicy Bypass -File .\docs\REMEDIATE_20261130.ps1
#   powershell -ExecutionPolicy Bypass -File .\docs\REMEDIATE_20261130.ps1 -Apply
#
# Prerequisite: reconnect the "agentgate" MCP server from AionUI /mcps first,
# otherwise shell tools routed through the gateway will keep returning
# "channel closed" (stdio shim exited with code 255).

param([switch]$Apply)

$ErrorActionPreference = "Stop"
$project = "C:\Users\EDN\Documents\AION\project\agentgate"
$bin     = "C:\Users\EDN\bin\agentgate.exe"
$health  = "http://127.0.0.1:8780/health"

function Show-Step([string]$title) { Write-Host "`n=== $title ===" -ForegroundColor Cyan }
function Ask([string]$msg) {
    if (-not $Apply) { Write-Host "  [DRY-RUN] $msg" -ForegroundColor Yellow; return $false }
    $a = Read-Host "  $msg [y/N]"
    return ($a -match '^(y|ya|yes)$')
}

Show-Step "1. Orphaned processes (inspection only)"
$zombies = @(Get-CimInstance Win32_Process | Where-Object {
    $_.Name -eq 'opencode.exe' -and $_.CommandLine -match 'opencode\.exe\s+run\s+--model'
})
$shims = @(Get-CimInstance Win32_Process | Where-Object {
    $_.Name -eq 'agentgate.exe' -and $_.CommandLine -match 'mcp-shim'
})
$zombies | Select-Object ProcessId, @{N='MB';E={[math]::Round($_.WorkingSetSize/1MB,1)}}, CommandLine |
    Format-Table -AutoSize | Out-String -Width 200 | Write-Host
$shims | Select-Object ProcessId, @{N='MB';E={[math]::Round($_.WorkingSetSize/1MB,1)}}, CommandLine |
    Format-Table -AutoSize | Out-String -Width 200 | Write-Host
Write-Host "  zombies=$($zombies.Count) shims=$($shims.Count)  (shims may belong to OTHER active sessions)"

Show-Step "2. Kill orphaned 'opencode run' zombies only"
if (Ask "Kill $($zombies.Count) zombie opencode process(es)?") {
    foreach ($p in $zombies) { Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue }
    Write-Host "  killed."
}
# Shims are deliberately NOT killed automatically: they can belong to other
# conversations. Kill manually only after verifying the owning session is gone.

Show-Step "3. Commit working-tree fixes (so a rebuild from HEAD keeps them)"
if (Ask "git add -A && git commit?") {
    Push-Location $project
    git add -A
    git commit -m "fix: timeouts 300s, session reuse, unavailable failover, stdin recovery, modelfree CLI"
    Pop-Location
}

Show-Step "4. Rebuild and deploy binary"
if (Ask "cargo build --release and copy to $bin?") {
    Push-Location $project
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
    Copy-Item ".\target\release\agentgate.exe" $bin -Force
    Pop-Location
    & $bin --version
}

Show-Step "5. Restart gateway server (WARNING: drops all active sessions)"
if (Ask "Stop current gateway on port 8780 and start $bin serve?") {
    $owner = (Get-NetTCPConnection -State Listen -LocalPort 8780 -ErrorAction SilentlyContinue).OwningProcess
    if ($owner) { Stop-Process -Id $owner -Force }
    Start-Process -FilePath $bin -ArgumentList "serve" -WindowStyle Hidden
    Start-Sleep -Seconds 3
}

Show-Step "6. Verify"
try {
    $r = Invoke-WebRequest -Uri $health -UseBasicParsing -TimeoutSec 5
    Write-Host "  health: $($r.Content)"
} catch { Write-Host "  health FAILED: $($_.Exception.Message)" -ForegroundColor Red }
Get-Process opencode, agentgate -ErrorAction SilentlyContinue |
    Select-Object Id, ProcessName, @{N='MB';E={[math]::Round($_.WorkingSet64/1MB,1)}} |
    Format-Table -AutoSize | Out-String -Width 200 | Write-Host

Write-Host "`nDone. If gateway-backed tools still fail, reconnect MCP 'agentgate' from AionUI /mcps."
