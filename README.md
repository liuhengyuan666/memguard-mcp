# MemGuard MCP — High-Performance Agent Memory Runtime

[![npm](https://img.shields.io/npm/v/@henry_lhy/memguard-mcp?color=orange)](https://www.npmjs.com/package/@henry_lhy/memguard-mcp)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/language-Rust-black.svg?logo=rust)](https://www.rust-lang.org/)

> **The Muscle for MemGuard v4.**
> A Git-Native, thread-safe Model Context Protocol (MCP) server written in Rust.

`MemGuard MCP` is the capability engine behind the MemGuard v4 architecture. It manages the physical reading, concurrent writing, validation guarding, and semantic indexing of your agent's memory trees. V4 introduces full lifecycle management: automatic archival of completed tasks, ADR state machine with 5 statuses, a Validation Framework, and an inverted search index. V0.5.0 adds TaskIndex for O(1) task lookup, `runtime_task_lookup` tool, and Bootstrap Health metrics.

⚠️ **Crucial Requirement:** This is the execution runtime. To govern *when* and *how* the agent calls these tools, you **must** install the companion behavioral contract: [memguard Core Specification](https://github.com/liuhengyuan666/memguard).

---

## 🚀 Core Capabilities

- **Thread-Safe Concurrency (`RwLock`)**: Prevents data race conditions or state file corruption when multi-agent swarms or parallel reasoning paths access the project simultaneously.
- **500ms Write Debouncing**: Groups aggressive, high-frequency agent thought logs into atomic file writes, mitigating disk I/O chokepoints.
- **Phase Canonicalization**: Normalizes Chinese (`执行模式`), verbose English (`planning`), and legacy phase strings to SOP-canonical short identifiers (`explore`, `plan`, `implement`, `verify`, `complete`), ensuring agent mode-switching logic is never broken by non-standard phase names.
- **ADR-Driven Continuity**: Bootstrap output surfaces `adr_count` and `trap_count` signals, ordering architectural decisions and constraints before task lists so agents prioritize project continuity over task management.
- **Task Lifecycle Management**: 6 statuses (`Todo` → `InProgress` → `Blocked` → `Done`/`Superseded`/`Cancelled`) with terminal auto-archive to `tasks_archive.md` (Completed/Superseded/Cancelled sections).
- **ADR State Machine**: 5 statuses (`Proposed` → `Accepted` → `Superseded`/`Archived`, `Rejected` → `Proposed`) with transition validation.
- **Validation Framework**: Pre-mutation validation via `ValidatorRegistry` with 7 concrete validators (duplicate task ID, empty ID, ADR conflict, rejected repeat, invalid transition, task terminal transition, superseded-by required).
- **TaskIndex & Task Lookup (v0.5.0)**: O(1) task ID lookup across active, done, and archived tasks via `runtime_task_lookup`. Eliminates ambiguous "Task not found" errors.
- **Bootstrap Health (v0.5.0)**: `runtime_bootstrap` returns `memory_health` snapshot (ADR/task/trap counts) so agents gauge project maturity at a glance.
- **Inverted Search Index**: O(1) term-based pre-filtering for `query_memory` with behavioral parity to the legacy brute-force scorer.
- **Manual Cleanup CLI**: `memguard cleanup --dry-run` scans memory for hygiene issues (stale ADRs, done tasks, duplicates) with backup + interactive confirmation.

---

## 📦 Installation & Setup

### Build From Source (Recommended for latest changes / local use)

Requires **Rust stable 1.85+** (the crate uses the 2024 edition; check with `rustc --version`).

```bash
git clone https://github.com/liuhengyuan666/memguard-mcp.git
cd memguard-mcp
cargo test            # optional but recommended
cargo build --release
```

The optimized binary is:

- Windows: `target/release/memguard-mcp.exe`
- macOS / Linux: `target/release/memguard-mcp`

Point your MCP host at the absolute path of that binary (see the Kilo Code
example below). The binary is self-contained — no Node.js is required when you
launch it directly.

If you also want the companion Agent SOP, install the
[memguard skill](https://github.com/liuhengyuan666/memguard) (`memguard/SKILL.md`
+ `references/` + `diagnostics/`).

### From npm

```bash
npm install -g @henry_lhy/memguard-mcp
```

The npm package downloads a prebuilt release binary; for the newest fixes
(including the v0.6.1 bootstrap hardening) build from source or wait for a
release tag.

---

## 🔌 Protocol Tool Specifications

Once mounted via JSON-RPC over Stdio, `memguard-mcp` exposes 4 atomic capabilities to your LLM/Agent environment:

| Tool | Function | Key Parameters |
|---|---|---|
| `runtime_bootstrap` | Reads `memory/*.md`, rebuilds cache, returns summary with phase, constraints, `adr_count`/`trap_count`, latest ADR, active tasks, and the resolved `project_root` | `project_root` (optional) |
| `runtime_commit_event` | Unified state change entrypoint: TaskCreated / TaskUpdated / AdrCommitted / TrapRecorded / PhaseChanged (phase names are auto-canonicalized) | `event_type` + `payload` |
| `runtime_query_memory` | Keyword search over decisions and traps | `query_intent` (required), `limit` (optional, default 3) |
| `runtime_task_lookup` | Look up a task by ID across active, done, and archived sources (v0.5.0) | `task_id` (required) |

> Agent **should not** call these tools directly — the Skill layer (SKILL.md) tells the Agent *when* to invoke them. See the companion [memguard Skill](https://github.com/liuhengyuan666/memguard) for the SOP.

---

## ⚙️ Mounting into MCP Hosts

### Kilo Code (VS Code) — project-level, locally built binary

Project config: `<project>/.kilo/kilo.jsonc` (merge if the file already exists).
Replace `<ABS_PATH_TO_MEMGUARD_MCP>` with the path to your cloned repo (forward
slashes or escaped backslashes in JSON on Windows).

```jsonc
{
  "mcp": {
    "memguard": {
      "type": "local",
      "command": ["<ABS_PATH_TO_MEMGUARD_MCP>/target/release/memguard-mcp.exe"],
      "enabled": true,
      "timeout": 120000
    }
  }
}
```

- macOS/Linux: the binary has no `.exe` suffix.
- Prefer `npx`? On Windows use
  `["cmd", "/c", "npx", "-y", "@henry_lhy/memguard-mcp"]`.
- Kilo uses `environment` (not `env`) for extra env vars. Example explicit root
  override: `"environment": { "MEMGUARD_PROJECT_ROOT": "<ABS_PROJECT_PATH>" }`.
- Kilo Code's default tool-approval flow is used when no `permission` block is
  configured; click **Approve Always** or configure `permission` rules with
  `memguard_runtime_*` keys.
- Install the companion skill in `.kilo/skills/memguard/` (or via
  `skills.urls`) and add the `AGENTS.md` anchor — see the memguard repo's
  `adapters/kilo/README.md` for the full walkthrough.

Project-root resolution (v0.6.1+): explicit `project_root` tool arg → MCP
client workspace root (`workspaceFolders` / `rootUri`) → `MEMGUARD_PROJECT_ROOT`
→ startup CWD with project markers (`.git`, `memory/`, `.memguard/`,
`.kilo/kilo.jsonc`, `kilo.jsonc`) → upward discovery from CWD. The user's home
directory is never treated as a project root. If no root can be determined,
tools return a clear error instead of creating `memory/` in an arbitrary
directory.

### OpenCode Configuration (`opencode.json`)

```json
{
  "mcp": {
    "memguard": {
      "type": "local",
      "command": ["npx", "-y", "@henry_lhy/memguard-mcp"],
      "enabled": true
    }
  }
}
```

### Claude Desktop Configuration

```json
{
  "mcpServers": {
    "memguard": {
      "command": "npx",
      "args": ["-y", "@henry_lhy/memguard-mcp"]
    }
  }
}
```

---

## 🔄 Runtime Behavior (v0.6.1)

- `initialize` is **side-effect free**: it records the client workspace root and
  negotiates the protocol version (`2024-11-05` / `2025-03-26` / `2025-06-18`),
  but does not create `memory/` or `.memguard/`.
- Bootstrapping happens lazily on the first `tools/call`. `tools/list` and
  `ping` never write to disk, and shutdown flushes are no-ops until a project
  root has been loaded.
- `runtime_bootstrap` returns `project_root` so agents can verify they are
  writing to the right workspace.
- Malformed `TaskCreated` / `AdrCommitted` payloads return structured
  `required_fields` hints matching the actual schema.

---

## ❓ Troubleshooting

### Agent says `Skill "memguard" not found`

You installed the MCP runtime (`memguard-mcp`) but **not** the Skill (the Agent
SOP). The Skill is a separate behavioral contract that tells the Agent WHEN and
HOW to call the MCP tools.

Add this to your project's `opencode.json` alongside the `mcp` entry:

```json
{
  "skills": {
    "urls": [
      "https://raw.githubusercontent.com/liuhengyuan666/memguard/main"
    ]
  }
}
```

Then restart OpenCode. See the [memguard Skill
repository](https://github.com/liuhengyuan666/memguard) for complete installation
instructions.

### MCP returns `MCP error -32602: Missing new_status`

The Agent is calling `memguard_runtime_commit_event` without the Skill's SOP
guidance. Without the Skill, the Agent guesses payload field names and often
gets them wrong.

**Fix**: Install the Skill (above), then restart the session. With the Skill
installed, the Agent follows the SOP and uses correct payload fields:
- `TaskUpdated`: use `task_id` + `new_status` (values: `Todo` | `InProgress` | `Blocked` | `Done` | `Superseded` | `Cancelled`)
- `AdrCommitted`: include all 6 fields (`id`, `title`, `status`, `context`, `decision`, `tags`). `status` accepts `Proposed`, `Accepted`, `Superseded`, `Rejected`, `Archived` (legacy `"active"` maps to `Accepted` for backward compatibility)

### MCP returns `MCP error -32602: Invalid ADR payload`

Same root cause: Agent without Skill guidance. The `AdrCommitted` event requires
a complete ADR object with all fields: `{ id, title, status, context, decision, tags }`.

Install the Skill to provide the Agent with correct payload schemas.

### Quick Verification Checklist

- [ ] `opencode.json` has `mcp.memguard` entry (MCP runtime)
- [ ] `opencode.json` has `skills.urls` pointing to memguard repo (Agent SOP)
- [ ] Restarted OpenCode after configuration changes
- [ ] Agent called `memguard_runtime_bootstrap` successfully at session start

---

## 📐 Memory Layout

```text
[Project Root]
├── memory/                        # Source of Truth (Human Readable, Git Committed)
│   ├── context.md                 # Active phase, goals, current tasks, and constraints
│   ├── decisions.md               # Active ADRs (Accepted / Proposed)
│   ├── traps.md                   # Error signatures, context, and solutions
│   ├── tasks_archive.md           # Historical completed tasks (auto-generated)
│   └── decisions_archive.md       # Historical stale ADRs (auto-generated)
│
└── .memguard/                     # Runtime Cache (Machine Readable, add to .gitignore)
    ├── runtime_state.json         # Serialized state graph for concurrent validation
    ├── search_index.json          # Inverted keyword index for instant retrieval
    └── backups/                   # Manual cleanup snapshots (YYYYMMDD-HHMMSS/)
        ├── context.md
        ├── decisions.md
        ├── runtime_state.json
        ├── search_index.json
        └── manifest.json
```

---

## 📐 Internal State Flow

```text
  [Agent Input] ──► [SOP Verification] ──► [MCP Tool Call]
                                                 │
                                                 ▼
  [Git MD Docs] ◄── [500ms Debounce] ◄── [Rust RwLock Engine] ──► [.memguard/ Cache]
```

---

## 📚 Architecture Reference

- [architecture.md](architecture.md) — Full architecture design document
- [blueprint.md](blueprint.md) — Original design blueprint
- [MCP Development & Debugging Whitepaper](MCP（Model%20Context%20Protocol）开发与调试白皮书.md)

---

## ⚖️ License

Licensed under the MIT License. Brand identity and commercial distribution controls apply — see the [memguard specification](https://github.com/liuhengyuan666/memguard) for full terms.
