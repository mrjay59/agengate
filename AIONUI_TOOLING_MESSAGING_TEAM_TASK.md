# AionUI Tooling: Messaging, Cron, Team & Agents

> Referensi cepat untuk CLI `aioncore` (via `aionui-config` skill) dan built-in skills.

---

## 1. Cross-Session Messaging (`session-message` skill)

**Gunakan saat:** User menyebut `@@` conversation lain, atau explicit minta kirim pesan ke conversation lain.

| Command | Deskripsi |
|---------|-----------|
| `session list` | Cari conversation target (filter: `q`, `project_id`, `limit`, `cursor`) |
| `session send-message` | Kirim pesan ke **satu** conversation (`to: conv_id`) |
| `session capabilities` | Schema lengkap (enum, error codes, field tables) |

### Format kirim pesan
```bash
"$AIONUI_HELPER_BIN" session send-message <<'JSON'
{
  "to": "conv_01a1...",
  "message": "Pesan yang dikirim"
}
JSON
```

### Balas pesan yang diterima
Pesan datang dengan header:
```
[[AION_SESSION_MESSAGE]]
from: Nama Conv	conv_01a1...
workspace: same
reply_to: conv_01a1...
[[/AION_SESSION_MESSAGE]]
```
Balas dengan `send-message` ke `reply_to`.

### Aturan penting
- **Jangan** pakai jika conversation bagian dari **team** → pakai `team send-message` (via `aionui-config`)
- `queued` = terkirim, lawan sibuk, akan dilihat nanti — **bukan** artinya sudah dibaca
- Rate limited → **stop**, jangan retry

---

## 2. Scheduled Tasks / Cron

### A. Per-Conversation (`config cron current`) — Skill `cron`
Max **1 task per conversation**.

| Command | Deskripsi |
|---------|-----------|
| `config cron current list` | Cek task existing |
| `config cron current create` | Buat task baru |
| `config cron current update` | Update task (butuh `job_id`) |

### B. Global / Multi-Conversation (`config cron jobs`) — Via `aionui-config`
Bisa multiple tasks, butuh `conversation_id` & `created_by`.

| Command | Deskripsi |
|---------|-----------|
| `config cron jobs list` | Semua cron jobs |
| `config cron jobs get` | Detail satu job |
| `config cron jobs create` | Buat job baru |
| `config cron jobs update` | Update job |
| `config cron jobs delete` | Hapus job |
| `config cron jobs run` | Jalankan segera |
| `config cron jobs skill get/save/delete` | Skill content per job |

### Payload Create (keduanya sama)
```json
{
  "name": "Daily Summary",
  "schedule": "0 9 * * *",
  "schedule_description": "Every day at 9:00 AM",
  "message": "Review today's conversation context and produce a concise end-of-day summary."
}
```

### Cron Expression
Format: `minute hour day-of-month month day-of-week`
- `0 9 * * MON-FRI` = Weekdays 09:00
- `0 0 1 * *` = Tiap tanggal 1 jam 00:00
- **Standar 5-field**, tidak support Quartz extensions (`L`, `W`, `#`, `?`)

### Contoh Create (per-conversation)
```bash
"$AIONUI_HELPER_BIN" config cron current create <<'JSON'
{
  "name": "Weekly Report",
  "schedule": "0 9 * * MON",
  "schedule_description": "Every Monday at 9:00 AM",
  "message": "Search for this week's commits and produce a concise weekly report."
}
JSON
```

---

## 3. Agents / Team Members (`config agents`)

### Built-in Agent Catalog
| Agent ID | Nama | Fungsi |
|----------|------|--------|
| `conversation-creator` | Conversation Creator | Spawn conversation baru |
| `cron-task` | Cron Task Runner | Eksekusi scheduled task |
| `team-member` | Team Member | Member dalam team multi-agent |
| `summarizer` | Summarizer | Ringkasan percakapan/dokumen |
| `web-search` | Web Search | Cari web |
| `deep-research` | Deep Research | Riset mendalam multi-step |
| `code-analyzer` | Code Analyzer | Analisis kode |
| `code-generator` | Code Generator | Generate kode |
| `file-manager` | File Manager | Operasi file |
| `web-browser` | Web Browser | Browse & scrape |

### Commands
| Command | Deskripsi |
|---------|-----------|
| `config agents list` | Lihat catalog + custom agents |
| `config agents enable` | Enable/disable agent (`agent_id`, `enabled`) |
| `config agents overrides get/set` | Override config per agent |
| `config agents custom create/update/delete/try-connect` | Custom agent (external CLI) |

---

## 4. Teams (`config teams`)

> Tersedia di aioncore, belum terlihat di `config capabilities` tapi functional.

| Command | Deskripsi |
|---------|-----------|
| `config teams list` | Lihat semua team & member |
| `config teams create` | Buat team dengan multiple agent members |
| `config teams get` | Detail team |
| `config teams update` | Update team |
| `config teams delete` | Hapus team |
| `config teams add-member` | Tambah member ke team |
| `config teams remove-member` | Hapus member dari team |

### Karakteristik Team
- Member berbagi **context** (conversation history)
- Komunikasi antar member: `team send-message` (bukan `session-message`)
- Setiap member = agent (bisa `team-member`, `code-analyzer`, dll)
- Cocok untuk: multi-agent workflow, code review pipeline, research team

---

## 5. Skills Auto-Inject (Built-in)

| Skill | Deskripsi | File SKILL.md |
|-------|-----------|---------------|
| `aionui-config` | Full config CLI (assistants, skills, MCP, providers, agents, cron, teams, settings) | `builtin-skills/auto-inject/aionui-config/SKILL.md` |
| `session-message` | Cross-conversation messaging | `builtin-skills/auto-inject/session-message/SKILL.md` |
| `cron` | Scheduled task per conversation | `builtin-skills/auto-inject/cron/SKILL.md` |
| `conversation-create` | Create new conversation | `builtin-skills/auto-inject/conversation-create/SKILL.md` |
| `officecli` | Office docs (.docx, .xlsx, .pptx) | `builtin-skills/auto-inject/officecli/SKILL.md` |
| `skill-creator` | Guide buat skill baru | `builtin-skills/auto-inject/skill-creator/SKILL.md` |

---

## 6. Quick Reference: CLI Patterns

### Semua config commands pakai stdin JSON
```bash
# Benar
"$AIONUI_HELPER_BIN" config assistants create <<'JSON'
{"name": "My Assistant", "description": "..."}
JSON

# Salah - jangan pakai flags untuk business fields
"$AIONUI_HELPER_BIN" config assistants create --name "My Assistant"
```

### Selectors
- `assistant_id: "current"` → resolve via `AIONUI_CONVERSATION_ID`
- `conversation_id: "current"` → resolve via `AIONUI_CONVERSATION_ID`
- `user_id: "current"` → resolve via `AIONUI_USER_ID`

### Read before write
```bash
# 1. Read current state
"$AIONUI_HELPER_BIN" config mcp servers list

# 2. Tell user what will change
# 3. Write
# 4. Read back to confirm
```

### Secrets handling
- Provider `api_key`, MCP `headers`/`env`, agent `env` → **auto-redacted** di output
- Jangan pernah print raw key di chat/log/memory
- Display: `sk-...last4` atau `[REDACTED]`

---

## 7. Common Workflows

### Setup MCP Server (stdio)
```bash
"$AIONUI_HELPER_BIN" config mcp servers create <<'JSON'
{
  "name": "vps-mcp",
  "transport": {
    "type": "stdio",
    "command": "python",
    "args": ["E:\\AionUi\\mcp-servers\\vps-mcp\\mcp_server.py"],
    "env": {}
  }
}
JSON
```

### Test MCP Connection
```bash
"$AIONUI_HELPER_BIN" config mcp test-connection <<'JSON'
{"name": "vps-mcp", "transport": {...}}
JSON
```

### Enable MCP Server
```bash
"$AIONUI_HELPER_BIN" config mcp servers toggle <<'JSON'
{"server_id": "mcp_01a2...", "enabled": true}
JSON
```

### Create Assistant + Rule (2 langkah)
```bash
# 1. Create metadata
"$AIONUI_HELPER_BIN" config assistants create <<'JSON'
{"name": "VPS Manager", "description": "Manage VPS nodes", "agent_id": "team-member", "prompts": ["List all nodes", "Check node status"], "enabled_skills": ["aionui-config"]}
JSON

# 2. Write system prompt (rule)
"$AIONUI_HELPER_BIN" config assistants rule write <<'JSON'
{"assistant_id": "current", "locale": "en-US", "content": "# Role\nYou are a VPS manager...\n\n# Tools\nUse vps-mcp tools: list_nodes, check_status, run_command..."}
JSON
```

---

## 8. File Locations

| Path | Deskripsi |
|------|-----------|
| `C:\Users\mrjay59\AppData\Local\Programs\AionUi\resources\bundled-aioncore\win32-x64\aioncore.exe` | Bundled CLI binary |
| `C:\Users\mrjay59\AppData\Roaming\AionUi\aionui\builtin-skills\auto-inject\` | Built-in skills |
| `E:\AionUi\mcp-servers\vps-mcp\` | Custom MCP server (nodes.json, mcp_server.py) |
| `$AIONUI_HELPER_BIN` | Env var → aioncore.exe (injected at runtime) |

---

## 9. Troubleshooting Commands (`aionui-troubleshooting` skill)

| Command | Deskripsi |
|---------|-----------|
| `diagnose overview` | Snapshot health: providers, MCP, cron, conversations |
| `diagnose conversations` | List conversations + stuck/error state |
| `diagnose conversation <id>` | Runtime state, recent errors, stuck hint |
| `diagnose providers` | Model health per provider |
| `diagnose mcp` | MCP server status, tools count |
| `diagnose crons` | Failing jobs, next_run_at, last_error |
| `diagnose teams` | Team members + conversation state |
| `diagnose logs --conv <id>` | Backend logs untuk conversation |
| `diagnose logs --errors` | Error logs global |

---

*Generated: 2026-11-25 | AionUI bundled aioncore CLI reference*