param(
    [string]$Mode = 'node',
    [string]$NodeId = $env:COMPUTERNAME.ToLower(),
    [string]$MasterUrl = '',
    [string]$NodeUrl = '',
    [int]$Port = 8780,
    [string]$Version = 'latest',
    [string]$ApiKey = '',
    [string]$InstallDir = "C:\Program Files\AgentGate",
    [switch]$DryRun
)

# --- Configuration defaults ---
$AGENTGATE_BIN = 'agentgate.exe'
$CONFIG_SUBDIR = 'agentgate'
$CONFIG_FILE_NAME = 'agentgate.toml'
$NSSM_BIN = 'nssm.exe'
$NSSM_URL_BASE = 'https://nssm.cc/release/nssm-2.24/win64/'
$NSSM_ARCHIVE_NAME = 'nssm-2.24.zip'
$LOG_DIR = Join-Path $InstallDir 'logs'

# --- Utility functions ---
function Write-Log {
    param([string]$Message)
    Write-Host "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') $Message"
}

function Write-ErrorLog {
    param([string]$Message)
    Write-Error "ERROR: $Message"
    exit 1
}

function Write-WarningLog {
    param([string]$Message)
    Write-Warning "WARNING: $Message"
}

function Invoke-Action {
    param(
        [string]$Description,
        [scriptblock]$Action
    )
    Write-Log "ACTION: $Description"
    if ($DryRun) {
        Write-Host "  [DRY RUN] $($Action -join '; ')"
    } else {
        try {
            & $Action
            if ($LASTEXITCODE -ne 0) {
                Write-ErrorLog "Failed to $Description (exit code $LASTEXITCODE)"
            }
        } catch {
            Write-ErrorLog "Failed to ${Description}: $($_.Exception.Message)"
        }
    }
}

# Dry-run: print plan and exit (skip admin-check, network, download, checksum, all actions)
if ($DryRun) {
    Write-Host "--- AgentGate Install Script (DRY RUN) ---"
    Write-Host "Mode: $Mode"
    Write-Host "Node ID: $NodeId"
    Write-Host "Master URL: $MasterUrl"
    Write-Host "Node URL: $NodeUrl"
    Write-Host "Port: $Port"
    Write-Host "Version: $Version"
    Write-Host "Dry Run: $DryRun"
    Write-Host ""
    Write-Host "Plan:"
    Write-Host "  1. Detect architecture (x64/arm64)"
    Write-Host "  2. Fetch release info from GitHub API"
    Write-Host "  3. Download agentgate-windows-\${ARCH}.zip and SHA256SUMS.txt"
    Write-Host "  4. Verify checksum"
    Write-Host "  5. Extract binary to $InstallDir\$AGENTGATE_BIN"
    Write-Host "  6. Backup existing config to \$CONFIG_DIR\$CONFIG_FILE_NAME.bak.\$(date)"
    Write-Host "  7. Update [cluster] and [server] sections in \$CONFIG_DIR\$CONFIG_FILE_NAME (preserve other sections)"
    Write-Host "  8. Download NSSM (if not present), extract win64\nssm.exe to $InstallDir\$NSSM_BIN"
    Write-Host "  9. Install/configure AgentGate Windows service via NSSM"
    Write-Host "  10. Start service and verify health endpoint"
    exit 0
}

# Admin check (only when NOT dry-run)
if (-not ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-ErrorLog "This script must be run with Administrator privileges."
}

# Detect architecture
$Architecture = $env:PROCESSOR_ARCHITECTURE
if ($Architecture -eq 'AMD64') { $AgentgateArch = 'x64' }
elseif ($Architecture -eq 'ARM64') { $AgentgateArch = 'arm64' }
else { Write-ErrorLog "Unsupported architecture: $Architecture. Only x64 and arm64 are supported." }
Write-Log "Detected architecture: $Architecture ($AgentgateArch)"

# Validate mode
if ($Mode -notin 'node', 'master', 'standalone') {
    Write-ErrorLog "Invalid mode: $Mode. Must be 'node', 'master', or 'standalone'."
}

# Validate MasterUrl for node mode
if ($Mode -eq 'node' -and -not $MasterUrl) {
    Write-ErrorLog "--MasterUrl is required for 'node' mode."
}

# Determine latest version from GitHub if not specified
if ($Version -eq 'latest') {
    Write-Log "Fetching latest release version from GitHub..."
    try {
        $GitHubReleaseInfo = Invoke-RestMethod -Uri 'https://api.github.com/repos/mrjay59/agengate/releases/latest'
        $Version = $GitHubReleaseInfo.tag_name
        if (-not $Version) { Write-ErrorLog "Could not determine latest version from GitHub API. Please specify with --Version <tag>." }
        Write-Log "Latest version detected: $Version"
    } catch {
        Write-ErrorLog "Failed to fetch latest version from GitHub API: $($_.Exception.Message)"
    }
}

# Auto-detect NodeUrl if empty
if (-not $NodeUrl) {
    Write-Log "Attempting to auto-detect NodeUrl..."
    if (Get-Command tailscale -ErrorAction SilentlyContinue) {
        $TsIp = (tailscale ip -4 | Select-Object -First 1).Trim()
        if ($TsIp) {
            $NodeUrl = "http://${TsIp}:${Port}"
            Write-Log "Detected Tailscale IP: $TsIp. Using NodeUrl=$NodeUrl"
        } else {
            Write-WarningLog "Tailscale installed but no IPv4 detected. Falling back to primary LAN IP."
        }
    }
    if (-not $NodeUrl) {
        try {
            $LanIp = (Get-NetIPAddress -AddressFamily IPv4 -InterfaceAlias 'Ethernet', 'Wi-Fi' | Where-Object { $_.IPAddress -ne '127.0.0.1' -and $_.PrefixLength -lt 32 } | Select-Object -ExpandProperty IPAddress -First 1).Trim()
            if ($LanIp) {
                $NodeUrl = "http://${LanIp}:${Port}"
                Write-WarningLog "Using primary LAN IP: $LanIp. NodeUrl set to $NodeUrl. Ensure this IP is reachable by the master."
            } else {
                Write-WarningLog "Could not auto-detect a suitable LAN IP for NodeUrl. Node may not be reachable. Please specify with --NodeUrl <url>."
                $NodeUrl = "http://127.0.0.1:${Port}"
            }
        } catch {
            Write-WarningLog "Could not auto-detect LAN IP: $($_.Exception.Message). Falling back to localhost."
            $NodeUrl = "http://127.0.0.1:${Port}"
        }
    }
}

# --- Main installation logic ---
Write-Log "Starting AgentGate installation..."

# 1. Ensure InstallDir exists
Invoke-Action "Creating installation directory $InstallDir" { New-Item -Path $InstallDir -ItemType Directory -Force | Out-Null }
Invoke-Action "Creating logs directory $LOG_DIR" { New-Item -Path $LOG_DIR -ItemType Directory -Force | Out-Null }

# 2. Download and verify binary
$DownloadUrl = "https://github.com/mrjay59/agengate/releases/download/${Version}/agentgate-windows-${AgentgateArch}.zip"
$Sha256SumsUrl = "https://github.com/mrjay59/agengate/releases/download/${Version}/SHA256SUMS.txt"
$ZipFile = Join-Path ([System.IO.Path]::GetTempPath()) "agentgate-${Version}-${AgentgateArch}.zip"
$Sha256SumsFile = Join-Path ([System.IO.Path]::GetTempPath()) "SHA256SUMS.txt"

Invoke-Action "Downloading agentgate binary from $DownloadUrl" { Invoke-WebRequest -Uri $DownloadUrl -OutFile $ZipFile }
Invoke-Action "Downloading SHA256SUMS.txt from $Sha256SumsUrl" { Invoke-WebRequest -Uri $Sha256SumsUrl -OutFile $Sha256SumsFile }

$ExpectedSha = (Get-Content $Sha256SumsFile | Where-Object { $_ -match "agentgate-windows-${AgentgateArch}.zip" } | ForEach-Object { $_.Split(' ')[0] }).Trim()
if (-not $ExpectedSha) {
    Write-ErrorLog "SHA256 checksum for agentgate-windows-${AgentgateArch}.zip not found in SHA256SUMS.txt"
}

$ActualSha = (Get-FileHash -Path $ZipFile -Algorithm SHA256).Hash.ToLower()
if ($ExpectedSha -ne $ActualSha) {
    Write-ErrorLog "SHA256 checksum mismatch! Expected: $ExpectedSha, Got: $ActualSha"
}
Write-Log "SHA256 checksum verified."

# 3. Install binary
$BackupTs = (Get-Date -Format 'yyyyMMddHHmmss')
$AgentgateExePath = Join-Path $InstallDir $AGENTGATE_BIN

if (Test-Path $AgentgateExePath) {
    Invoke-Action "Backing up existing binary to ${AgentgateExePath}.${BackupTs}" { Copy-Item -Path $AgentgateExePath -Destination "${AgentgateExePath}.${BackupTs}" -Force }
}

Invoke-Action "Extracting binary to $InstallDir" { Expand-Archive -Path $ZipFile -DestinationPath $InstallDir -Force }

# 4. Configure agentgate.toml (pure PowerShell, no python/toml dependency)
$ConfigDir = Join-Path $env:USERPROFILE ".config" $CONFIG_SUBDIR
$ConfigFile = Join-Path $ConfigDir $CONFIG_FILE_NAME

# Helper: escape TOML string (escape backslash and double-quote)
function Escape-TomlString {
    param([string]$Input)
    return $Input -replace '\\', '\\\\' -replace '"', '\"'
}

$ConfigHost = '127.0.0.1'
if ($Mode -ne 'standalone' -or $ApiKey) {
    $ConfigHost = '0.0.0.0'
    if (-not $ApiKey) {
        Write-WarningLog "Binding to 0.0.0.0 without --ApiKey. AgentGate will be publicly accessible without authentication. This is INSECURE for production."
    }
}

# Build new [server] section
$ServerSection = @"
[server]
host = "$ConfigHost"
port = $Port
"@
$EscapedKey = ''
if ($ApiKey) {
    $EscapedKey = Escape-TomlString $ApiKey
    $ServerSection += "api_keys = [`"$EscapedKey`"]"
} else {
    $ServerSection += "api_keys = []"
}

# Build new [cluster] section
$ClusterSection = @"
[cluster]
mode = "$Mode"
node_id = "$NodeId"
allow_binary_update = true
"@
if ($Mode -eq 'node') {
    $ClusterSection += @"
master_url = "$MasterUrl"
node_url = "$NodeUrl"
"@
}
elseif ($Mode -eq 'master') {
    # FIX-CLUSTER-MASTER: can_execute/self_node_id belong under
    # [cluster.master], NOT directly under [cluster] (MasterConfig schema).
    $MasterSection = @"
[cluster.master]
can_execute = false
self_node_id = "${NodeId}-master"
"@
}

# Read existing config, upsert sections preserving other sections
function Upsert-TomlSection {
    param(
        [string[]]$Lines,
        [string]$SectionName,
        [string[]]$NewSectionLines
    )
    $inSection = $false
    $sectionStart = -1
    $sectionEnd = -1
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        $line = $Lines[$i].Trim()
        if ($line -eq "[$SectionName]") {
            $inSection = $true
            $sectionStart = $i
        } elseif ($inSection -and $line -match '^\[.+\]$' -and $line -ne "[$SectionName]") {
            $sectionEnd = $i
            break
        }
    }
    if ($inSection -and $sectionEnd -eq -1) {
        $sectionEnd = $Lines.Count
    }
    if ($sectionStart -ne -1) {
        $prefix = @()
        if ($sectionStart -gt 0) { $prefix = $Lines[0..($sectionStart - 1)] }
        return $prefix + $NewSectionLines + $Lines[$sectionEnd..($Lines.Count - 1)]
    } else {
        return $Lines + @("") + $NewSectionLines
    }
}

$configLines = @()
if (Test-Path $ConfigFile) {
    $configLines = Get-Content $ConfigFile -Raw -ErrorAction SilentlyContinue
    if ($configLines) {
        $configLines = $configLines -split "`r?`n"
    }
}

# FIX-PRESERVE-SERVER: when an existing [server] section is present,
# patch only host/port (and api_keys when -ApiKey given) so unrelated
# keys (e.g. request_timeout_secs) and existing api_keys survive re-runs.
$existingServerLines = @()
$inSrv = $false
foreach ($rawLine in $configLines) {
    $t = $rawLine.Trim()
    if ($t -eq '[server]') { $inSrv = $true; continue }
    if ($inSrv -and $t -match '^\[.+\]$') { break }
    if ($inSrv) { $existingServerLines += $rawLine }
}
if ($existingServerLines.Count -gt 0) {
    $patchedServerLines = @()
    $seenHost = $false; $seenPort = $false; $seenKeys = $false
    foreach ($l in $existingServerLines) {
        if ($l -match '^\s*host\s*=') { $patchedServerLines += "host = `"$ConfigHost`""; $seenHost = $true }
        elseif ($l -match '^\s*port\s*=') { $patchedServerLines += "port = $Port"; $seenPort = $true }
        elseif ($ApiKey -and $l -match '^\s*api_keys\s*=') { $patchedServerLines += "api_keys = [`"$EscapedKey`"]"; $seenKeys = $true }
        else {
            $patchedServerLines += $l
            if ($l -match '^\s*api_keys\s*=') { $seenKeys = $true }
        }
    }
    if (-not $seenHost) { $patchedServerLines += "host = `"$ConfigHost`"" }
    if (-not $seenPort) { $patchedServerLines += "port = $Port" }
    if ($ApiKey -and -not $seenKeys) { $patchedServerLines += "api_keys = [`"$EscapedKey`"]" }
    $ServerSection = "[server]`n" + ($patchedServerLines -join "`n")
}

# Upsert [server], [cluster] (and [cluster.master] in master mode)
$configLines = Upsert-TomlSection $configLines 'server' ($ServerSection -split "`r?`n")
$configLines = Upsert-TomlSection $configLines 'cluster' ($ClusterSection -split "`r?`n")
if ($Mode -eq 'master') {
    $configLines = Upsert-TomlSection $configLines 'cluster.master' ($MasterSection -split "`r?`n")
}

# Write back
if (-not (Test-Path $ConfigDir)) {
    Invoke-Action "Creating config directory $ConfigDir" { New-Item -Path $ConfigDir -ItemType Directory -Force | Out-Null }
}
if (Test-Path $ConfigFile) {
    Invoke-Action "Backing up existing config to ${ConfigFile}.${BackupTs}" { Copy-Item -Path $ConfigFile -Destination "${ConfigFile}.${BackupTs}" -Force }
}
Invoke-Action "Writing config to $ConfigFile" { Set-Content -Path $ConfigFile -Value ($configLines -join "`n") }

# 5. Install/Configure NSSM service
$NssmExePath = Join-Path $InstallDir $NSSM_BIN

if (-not (Test-Path $NssmExePath) -and -not (Get-Command $NSSM_BIN -ErrorAction SilentlyContinue)) {
    Write-Log "NSSM not found. Downloading NSSM..."
    $NssmDownloadUrl = Join-Path $NSSM_URL_BASE $NSSM_ARCHIVE_NAME
    $NssmZipFile = Join-Path ([System.IO.Path]::GetTempPath()) $NSSM_ARCHIVE_NAME

    Invoke-Action "Downloading NSSM from $NssmDownloadUrl" { Invoke-WebRequest -Uri $NssmDownloadUrl -OutFile $NssmZipFile }
    # Extract to temp, then copy win64\nssm.exe to InstallDir
    $NssmTempDir = Join-Path ([System.IO.Path]::GetTempPath()) "nssm-extract"
    if (Test-Path $NssmTempDir) { Remove-Item -Recurse -Force $NssmTempDir }
    Invoke-Action "Extracting NSSM" { Expand-Archive -Path $NssmZipFile -DestinationPath $NssmTempDir -Force }
    $NssmSourceExe = Join-Path $NssmTempDir "win64" $NSSM_BIN
    if (Test-Path $NssmSourceExe) {
        Invoke-Action "Copying nssm.exe to $InstallDir" { Copy-Item -Path $NssmSourceExe -Destination $NssmExePath -Force }
    } else {
        Write-ErrorLog "nssm.exe not found in extracted archive at $NssmSourceExe"
    }
    Remove-Item -Recurse -Force $NssmTempDir -ErrorAction SilentlyContinue
}

# Ensure NSSM is discoverable
if (-not (Get-Command $NSSM_BIN -ErrorAction SilentlyContinue)) {
    if (-not (Test-Path $NssmExePath)) {
        Write-ErrorLog "NSSM.exe is not found after download/extraction. Please ensure it's on PATH or in $InstallDir."
    }
    $env:Path += ";$InstallDir"
    [System.Environment]::SetEnvironmentVariable('Path', $env:Path, [System.EnvironmentVariableTarget]::Process)
}

$AppParameters = "--config `"$ConfigFile`" serve --host $ConfigHost --port $Port"
Write-Log "NSSM AppParameters: $AppParameters"

# Check if service exists
$ServiceExists = Get-Service -Name AgentGate -ErrorAction SilentlyContinue

if ($ServiceExists) {
    Write-Log "AgentGate service already exists. Updating configuration."
    if ($ServiceExists.Status -eq 'Running') {
        Invoke-Action "Stopping AgentGate service for update" { nssm stop AgentGate }
    }
    # Update parameters only (no re-install)
    Invoke-Action "Updating AgentGate service parameters" {
        nssm set AgentGate AppParameters "$AppParameters"
        nssm set AgentGate AppDirectory "$InstallDir"
        nssm set AgentGate AppExit Default Restart
        nssm set AgentGate AppStdout "$(Join-Path $LOG_DIR 'agentgate_stdout.log')"
        nssm set AgentGate AppStderr "$(Join-Path $LOG_DIR 'agentgate_stderr.log')"
        nssm set AgentGate AppRotateFiles 1
        nssm set AgentGate AppRotateOnline 1
        nssm set AgentGate AppRotateBytes 10485760
    }
} else {
    Write-Log "AgentGate service does not exist. Installing new service."
    Invoke-Action "Installing AgentGate service" {
        nssm install AgentGate "$AgentgateExePath"
        nssm set AgentGate AppParameters "$AppParameters"
        nssm set AgentGate AppDirectory "$InstallDir"
        nssm set AgentGate DisplayName "AgentGate"
        nssm set AgentGate Description "AgentGate Daemon Service for Cluster Nodes"
        nssm set AgentGate AppExit Default Restart
        nssm set AgentGate AppStdout "$(Join-Path $LOG_DIR 'agentgate_stdout.log')"
        nssm set AgentGate AppStderr "$(Join-Path $LOG_DIR 'agentgate_stderr.log')"
        nssm set AgentGate AppRotateFiles 1
        nssm set AgentGate AppRotateOnline 1
        nssm set AgentGate AppRotateBytes 10485760
    }
}

Invoke-Action "Starting AgentGate service" {
    try {
        nssm start AgentGate
        Start-Sleep -Seconds 5
    } catch {
        Write-ErrorLog "Failed to start AgentGate service. Check logs for details. Tail of stderr.log: `n$(Get-Content (Join-Path $LOG_DIR 'agentgate_stderr.log') -Tail 20 | Out-String)"
    }
}

# 6. Post-installation checks
Write-Log "Running post-installation checks..."
$HealthCheckUrl = "http://127.0.0.1:${Port}/health"
$MaxAttempts = 6
$Attempt = 0
$Healthy = $false

while ($Attempt -lt $MaxAttempts) {
    Write-Log "Attempt $($Attempt+1)/${MaxAttempts}: Checking health endpoint at $HealthCheckUrl..."
    try {
        Invoke-WebRequest -Uri $HealthCheckUrl -UseBasicParsing -ErrorAction Stop | Out-Null
        Write-Log "AgentGate service is healthy!"
        $Healthy = $true
        break
    } catch {
        # Ignore errors for now, service might still be starting
    }
    Start-Sleep -Seconds 5
    $Attempt++
}

if (-not $Healthy) {
    Write-WarningLog "AgentGate service did not become healthy after $($MaxAttempts * 5) seconds. Check logs in $LOG_DIR for details."
    Write-WarningLog "Tail of stderr.log: `n$(Get-Content (Join-Path $LOG_DIR 'agentgate_stderr.log') -Tail 20 | Out-String)"
}

if ($Mode -eq 'node' -and $MasterUrl -and $Healthy) {
    Write-Log "Attempting best-effort verification of node join to master..."
    try {
        Invoke-WebRequest -Uri "${MasterUrl}/health" -UseBasicParsing -ErrorAction Stop | Out-Null
        Write-Log "Master URL ($MasterUrl) is reachable. Node should attempt to join."
    } catch {
        Write-WarningLog "Master URL ($MasterUrl) is not reachable. Node may not be able to join the cluster. Error: $($_.Exception.Message)"
    }
}

# Final summary
Write-Host "`n--- AgentGate Installation Summary ---"
Write-Host "Version: $Version"
Write-Host "Mode: $Mode"
Write-Host "Node ID: $NodeId"
Write-Host "Master URL: $MasterUrl"
Write-Host "Node URL: $NodeUrl"
Write-Host "Port: $Port"
Write-Host "Config File: $ConfigFile"
Write-Host "Service Status:"
Get-Service -Name AgentGate | Format-List Status, StartType, DisplayName
Write-Host "`nNext steps:"
Write-Host "  - To check service logs: Get-Content `"$(Join-Path $LOG_DIR 'agentgate_stderr.log')`" -Tail 50 -Wait"
if ($Mode -eq 'node') {
    Write-Host "  - Ensure your master is running and configured correctly to accept this node."
}
Write-Host "  - If you specified an API key, ensure client requests include 'Authorization: Bearer <API_KEY>' header."
Write-Host "--- Installation Complete ---"