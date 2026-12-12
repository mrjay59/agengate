#!/bin/bash
set -euo pipefail

# Default values
MODE="node"
NODE_ID=$(hostname)
MASTER_URL=""
NODE_URL=""
PORT=8780
VERSION="latest"
API_KEY=""
DRY_RUN=false
INSTALL_DIR="/usr/local/bin"
CONFIG_DIR="/root/.config"
SYSTEMD_DIR="/etc/systemd/system"

# Function to display usage
usage() {
  echo "Usage: $0 [--mode=node|master|standalone] [--node-id=<id>] [--master-url=<url>] [--node-url=<url>] [--port=<port>] [--version=<tag>] [--api-key=<key>] [--dry-run]"
  exit 1
}

# Parse arguments
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --mode=*)       MODE="${1#*=}" ;;
    --node-id=*)    NODE_ID="${1#*=}" ;;
    --master-url=*) MASTER_URL="${1#*=}" ;;
    --node-url=*)   NODE_URL="${1#*=}" ;;
    --port=*)       PORT="${1#*=}" ;;
    --version=*)    VERSION="${1#*=}" ;;
    --api-key=*)    API_KEY="${1#*=}" ;;
    --dry-run)      DRY_RUN=true ;;
    *) usage ;;
  esac
  shift
done

# Dry-run: skip root check and network calls
if [[ "$DRY_RUN" == "true" ]]; then
  echo "--- AgentGate Install Script (DRY RUN) ---"
  echo "Mode: $MODE"
  echo "Node ID: $NODE_ID"
  echo "Master URL: $MASTER_URL"
  echo "Node URL: $NODE_URL"
  echo "Port: $PORT"
  echo "Version: $VERSION"
  echo "Dry Run: $DRY_RUN"
  echo ""
  echo "Plan:"
  echo "  1. Detect architecture"
  echo "  2. Fetch release info from GitHub API"
  echo "  3. Download agentgate-linux-\${ARCH}.zip and SHA256SUMS.txt"
  echo "  4. Verify checksum"
  echo "  5. Extract binary to $INSTALL_DIR/agentgate"
  echo "  6. Backup existing config to \$CONFIG_DIR/agentgate.toml.bak.\$(date +%Y%m%d%H%M%S)"
  echo "  7. Update [cluster] and [server] sections in \$CONFIG_DIR/agentgate.toml (preserve other sections)"
  echo "  8. Install/configure systemd service"
  echo "  9. Start service and verify health endpoint"
  exit 0
fi

# Root check
if [[ "$EUID" -ne 0 ]]; then
  echo "Error: Please run as root or with sudo."
  exit 1
fi

echo "--- AgentGate Install Script ---"
echo "Mode: $MODE"
echo "Node ID: $NODE_ID"
echo "Master URL: $MASTER_URL"
echo "Node URL: $NODE_URL"
echo "Port: $PORT"
echo "Version: $VERSION"
echo "Dry Run: $DRY_RUN"

# Validate master-url for node mode
if [[ "$MODE" == "node" && -z "$MASTER_URL" ]]; then
  echo "Error: --master-url is required for 'node' mode."
  exit 1
fi

# Detect architecture
ARCH=$(uname -m)
case "$ARCH" in
  x86_64) ARCH="x86_64" ;;
  aarch64) ARCH="aarch64" ;;
  *) echo "Error: Unsupported architecture $ARCH." ; exit 1 ;;
esac
echo "Detected architecture: $ARCH"

# Determine download URL
GITHUB_API="https://api.github.com/repos/mrjay59/agengate/releases"
if [[ "$VERSION" == "latest" ]]; then
  DOWNLOAD_URL=$(curl -sL "$GITHUB_API/latest" | grep "browser_download_url" | grep "agentgate-linux-${ARCH}.zip" | cut -d : -f 2,3 | tr -d \" | sed 's/,//')
  SHA_URL=$(curl -sL "$GITHUB_API/latest" | grep "browser_download_url" | grep "SHA256SUMS.txt" | cut -d : -f 2,3 | tr -d \" | sed 's/,//')
else
  DOWNLOAD_URL=$(curl -sL "$GITHUB_API/tags/v${VERSION}" | grep "browser_download_url" | grep "agentgate-linux-${ARCH}.zip" | cut -d : -f 2,3 | tr -d \" | sed 's/,//')
  SHA_URL=$(curl -sL "$GITHUB_API/tags/v${VERSION}" | grep "browser_download_url" | grep "SHA256SUMS.txt" | cut -d : -f 2,3 | tr -d \" | sed 's/,//')
fi

if [ -z "$DOWNLOAD_URL" ]; then
  echo "Error: Could not find download URL for agentgate-linux-${ARCH}.zip version ${VERSION}."
  exit 1
fi
if [ -z "$SHA_URL" ]; then
  echo "Error: Could not find SHA256SUMS.txt for version ${VERSION}."
  exit 1
fi

echo "Downloading AgentGate from: $DOWNLOAD_URL"
echo "Downloading SHA256SUMS.txt from: $SHA_URL"

# Create temp dir
TEMP_DIR=$(mktemp -d)
echo "Using temporary directory: $TEMP_DIR"

# Download files
curl -sL "$DOWNLOAD_URL" -o "$TEMP_DIR/agentgate-linux-${ARCH}.zip"
curl -sL "$SHA_URL" -o "$TEMP_DIR/SHA256SUMS.txt"

# Verify checksum - run from TEMP_DIR
if ! (cd "$TEMP_DIR" && grep "agentgate-linux-${ARCH}.zip" SHA256SUMS.txt | sha256sum -c --status); then
  echo "Error: Checksum verification failed!"
  rm -rf "$TEMP_DIR"
  exit 1
fi
echo "Checksum verified."

# Unzip and install
unzip -o "$TEMP_DIR/agentgate.zip" -d "$TEMP_DIR"

# Backup existing binary and config (cp, not mv)
if [ -f "$INSTALL_DIR/agentgate" ]; then
  echo "Backing up existing agentgate binary to $INSTALL_DIR/agentgate.bak.$(date +%Y%m%d%H%M%S)"
  cp "$INSTALL_DIR/agentgate" "$INSTALL_DIR/agentgate.bak.$(date +%Y%m%d%H%M%S)"
fi
if [ -f "${CONFIG_DIR}/agentgate.toml" ]; then
  echo "Backing up existing config to ${CONFIG_DIR}/agentgate.toml.bak.$(date +%Y%m%d%H%M%S)"
  cp "${CONFIG_DIR}/agentgate.toml" "${CONFIG_DIR}/agentgate.toml.bak.$(date +%Y%m%d%H%M%S)"
fi

# Binary is at root of zip, not in subfolder
mv "$TEMP_DIR/agentgate" "$INSTALL_DIR/agentgate"
chmod +x "$INSTALL_DIR/agentgate"
echo "AgentGate installed to $INSTALL_DIR/agentgate"

# Configuration management
CONFIG_FILE="${CONFIG_DIR}/agentgate.toml"
echo "Managing configuration file: $CONFIG_FILE"

mkdir -p "$CONFIG_DIR"

# Prepare config content for [cluster] section
# Escape API key for TOML (escape backslash and double-quote)
escape_toml() {
  local s="$1"
  s="${s//\\/\\\\}"
  s="${s//\"/\\\"}"
  echo "$s"
}

CLUSTER_CONFIG_CONTENT="[cluster]
mode = \"$MODE\"
node_id = \"$NODE_ID\"
allow_binary_update = true
"

if [[ "$MODE" == "node" ]]; then
  if [[ -z "$NODE_URL" ]]; then
    if command -v tailscale &> /dev/null; then
      TS_IP=$(tailscale ip -4 | head -n 1)
      if [[ -n "$TS_IP" ]]; then
        NODE_URL="http://${TS_IP}:${PORT}"
        echo "Detected Tailscale IP for NODE_URL: $NODE_URL"
      else
        LAN_IP=$(hostname -I | awk '{print $1}')
        NODE_URL="http://${LAN_IP}:${PORT}"
        echo "Warning: Tailscale CLI found, but no IP detected. Using primary LAN IP for NODE_URL: $NODE_URL"
      fi
    else
      LAN_IP=$(hostname -I | awk '{print $1}')
      NODE_URL="http://${LAN_IP}:${PORT}"
      echo "Warning: Tailscale CLI not found. Using primary LAN IP for NODE_URL: $NODE_URL"
    fi
  fi
  CLUSTER_CONFIG_CONTENT+="master_url = \"$MASTER_URL\"
node_url = \"$NODE_URL\"
"
elif [[ "$MODE" == "master" ]]; then
  # FIX-CLUSTER-MASTER: these keys belong under [cluster.master]
  # (MasterConfig schema), NOT directly under [cluster].
  MASTER_CONFIG_CONTENT="[cluster.master]
can_execute = false
self_node_id = \"${NODE_ID}-master\"
"
fi

SERVER_CONFIG_CONTENT="[server]
host = \"0.0.0.0\"
port = $PORT
"
if [[ -n "$API_KEY" ]]; then
  ESCAPED_KEY=$(escape_toml "$API_KEY")
  SERVER_CONFIG_CONTENT+="api_keys = [\"$ESCAPED_KEY\"]
"
else
  echo "Warning: Binding to 0.0.0.0 without API keys. Consider setting --api-key for security."
fi

# Write or update config using Python stdlib only (no tomli_w/toml dependency)
python3 -c "
import sys
import re

config_path = sys.argv[1]
cluster_content = sys.argv[2]
server_content = sys.argv[3]

# Read existing config
try:
    with open(config_path, 'r') as f:
        lines = f.readlines()
except FileNotFoundError:
    lines = []

# Helper: replace or insert a section
def upsert_section(lines, section_name, new_content):
    # Find section start
    in_section = False
    section_start = -1
    section_end = -1
    for i, line in enumerate(lines):
        stripped = line.strip()
        if stripped == f'[{section_name}]':
            in_section = True
            section_start = i
        elif in_section and stripped.startswith('[') and stripped != f'[{section_name}]':
            section_end = i
            break
    if in_section and section_end == -1:
        section_end = len(lines)

    if section_start != -1:
        # Replace existing section
        new_lines = lines[:section_start] + new_content.splitlines(keepends=True) + lines[section_end:]
    else:
        # Insert new section at end
        new_lines = lines + ['\n'] + new_content.splitlines(keepends=True)
    return new_lines

# Update [server] and [cluster] sections
lines = upsert_section(lines, 'server', server_content)
lines = upsert_section(lines, 'cluster', cluster_content)
master_content = sys.argv[4] if len(sys.argv) > 4 else ''
if master_content.strip():
    lines = upsert_section(lines, 'cluster.master', master_content)

# Write back
with open(config_path, 'w') as f:
    f.writelines(lines)
" "$CONFIG_FILE" "$CLUSTER_CONFIG_CONTENT" "$SERVER_CONFIG_CONTENT" "${MASTER_CONFIG_CONTENT:-}"

echo "Configuration updated."

# Systemd service
SERVICE_FILE="${SYSTEMD_DIR}/agentgate.service"
cat > "$SERVICE_FILE" <<EOF
[Unit]
Description=AgentGate Daemon
After=network.target

[Service]
Type=simple
ExecStart=$INSTALL_DIR/agentgate --config $CONFIG_FILE serve --host 0.0.0.0 --port $PORT
Restart=always
RestartSec=5
StandardOutput=journal
StandardError=journal

[Install]
WantedBy=multi-user.target
EOF

echo "Systemd service installed to $SERVICE_FILE"

# Reload systemd, enable and start
systemctl daemon-reload
systemctl enable agentgate

# Guard: check if service is running before stopping
if systemctl is-active --quiet agentgate; then
  systemctl stop agentgate
fi
systemctl start agentgate

# Health check with -fs (fail silently), retry like the service may need a few seconds
healthy=false
for attempt in 1 2 3 4 5 6; do
  if curl -fs "http://127.0.0.1:${PORT}/health" > /dev/null; then
    echo "AgentGate service is healthy!"
    healthy=true
    break
  fi
  echo "Waiting for service... ($attempt/6)"
  sleep 5
done
if [[ "$healthy" != "true" ]]; then
  echo "Warning: Health check failed after 30s. Check logs with: journalctl -u agentgate -f"
fi
if [[ "$MODE" == "node" && -n "$MASTER_URL" ]]; then
  curl -fs "${MASTER_URL}/internal/cluster/nodes" 2>/dev/null | grep -q "$NODE_ID" \
    && echo "Node appears to have joined master." \
    || echo "Warning: Could not verify node join to master yet (join loop retries every ~10s). Check master logs."
fi

# Cleanup
rm -rf "$TEMP_DIR"

echo ""
echo "--- Installation Complete ---"
echo "Version: $VERSION"
echo "Mode: $MODE"
echo "Node ID: $NODE_ID"
echo "Master URL: $MASTER_URL"
echo "Node URL: $NODE_URL"
echo "Port: $PORT"
echo "Config File: $CONFIG_FILE"
echo "Service: systemctl status agentgate"