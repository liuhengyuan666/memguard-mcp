use crate::engine::projection::canonicalize_phase;
use crate::engine::state_manager::{AdrError, StateManager};
use crate::models::{AdrStatus, RuntimeEvent, TaskStatus};
use crate::search::index::{SearchIndex, SearchItem};
use crate::search::scorer::truncate;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

// ── JSON-RPC 2.0 Types ────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

// ── MCP Server ────────────────────────────────────────────────────────────

/// MCP-compliant JSON-RPC 2.0 server that reads from stdin and writes
/// responses to stdout.  All business logic is delegated to `StateManager`.
pub struct McpServer {
    state_manager: Arc<StateManager>,
    session: Mutex<SessionState>,
}

/// Per-MCP-session bootstrap state.
///
/// `initialize` only records what the client told us; the filesystem is not
/// touched until the first `tools/call` (see `ensure_bootstrapped`).  This
/// prevents hosts that merely connect/list tools from creating `memory/` or
/// `.memguard/` in an unresolved directory.
#[derive(Default)]
struct SessionState {
    /// Workspace root supplied by the MCP client via `workspaceFolders` /
    /// `rootUri` during `initialize`.
    workspace_root: Option<PathBuf>,
    /// Umbrella directory detected when the resolved workspace is a
    /// multi-repo workspace (no `.git` at root, child git repos beneath).
    umbrella_root: Option<PathBuf>,
    /// True once the state manager has loaded a project root.
    bootstrapped: bool,
}

impl McpServer {
    pub fn new(state_manager: Arc<StateManager>) -> Self {
        Self {
            state_manager,
            session: Mutex::new(SessionState::default()),
        }
    }

    /// Run the server loop: read JSON-RPC lines from stdin, dispatch, write
    /// responses to stdout.  Runs until stdin is closed.
    pub async fn run(&self, project_root: &str) -> Result<()> {
        let stdin = tokio::io::stdin();
        let reader = BufReader::new(stdin);
        let mut lines = reader.lines();

        let mut stdout = tokio::io::stdout();
        eprintln!(
            "[memguard] MCP server starting for project: {}",
            project_root
        );

        // Project state is loaded lazily on the first `tools/call` (see
        // `handle_tools_call`).  Waiting for that call lets the server resolve
        // the target root from an explicit `project_root` argument,
        // `MEMGUARD_PROJECT_ROOT`, the MCP initialize workspace root, the
        // startup root, or upward discovery — never the home directory or a
        // multi-repo umbrella directory.
        eprintln!("[memguard] Waiting for MCP initialize handshake...");

        // TODO(Robustness): Current stdio transport assumes strict JSON-Lines (newline delimited).
        // If the MCP client sends LSP-style headers (e.g., Content-Length: \r\n\r\n),
        // this lines() iterator will fail. Upgrade to a length-prefixed buffer reader if needed.
        while let Some(line) = lines
            .next_line()
            .await
            .context("stdin read error")?
        {
            let line = line.trim().to_string();
            if line.is_empty() {
                continue;
            }

            let req: JsonRpcRequest = match serde_json::from_str(&line) {
                Ok(r) => r,
                Err(e) => {
                    // Filter out non-JSON transport headers (LSP-style, HTTP-style).
                    if line.starts_with("Content-Length:")
                        || line.starts_with("Content-Type:")
                        || line.trim().is_empty()
                    {
                        continue; // silently skip transport headers
                    }
                    let err_resp = JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: None,
                        result: None,
                        error: Some(JsonRpcError {
                            code: -32700,
                            message: format!("Parse error: {}", e),
                            data: None,
                        }),
                    };
                    let json = serde_json::to_string(&err_resp)?;
                    stdout.write_all(json.as_bytes()).await?;
                    stdout.write_all(b"\n").await?;
                    stdout.flush().await?;
                    continue;
                }
            };

            // Handle notifications (no id field).
            if req.id.is_none() {
                if req.method == "notifications/initialized" {
                    eprintln!("[memguard] MCP handshake complete.");
                }
                // Notifications get no response.
                continue;
            }

            let response = self.dispatch(&req.method, req.params).await;

            let resp = match response {
                Ok(result) => JsonRpcResponse {
                    jsonrpc: "2.0",
                    id: req.id,
                    result: Some(result),
                    error: None,
                },
                Err(e) => {
                    eprintln!(
                        "[memguard] Error handling '{}': {}",
                        req.method, e
                    );
                    JsonRpcResponse {
                        jsonrpc: "2.0",
                        id: req.id,
                        result: None,
                        error: Some(match e {
                            McpError::MethodNotFound(m) => JsonRpcError {
                                code: -32601,
                                message: m,
                                data: None,
                            },
                            McpError::InvalidParams(m) => JsonRpcError {
                                code: -32602,
                                message: m,
                                data: None,
                            },
                            McpError::Internal(m) => JsonRpcError {
                                code: -32603,
                                message: m,
                                data: None,
                            },
                        }),
                    }
                }
            };

            let json = serde_json::to_string(&resp)?;
            stdout.write_all(json.as_bytes()).await?;
            stdout.write_all(b"\n").await?;
            stdout.flush().await?;
        }

        eprintln!("[memguard] stdin closed, flushing state before shutdown...");
        if let Err(e) = self.state_manager.flush_now().await {
            eprintln!("[memguard] ERROR during shutdown flush: {}", e);
        }
        eprintln!("[memguard] shutting down.");
        Ok(())
    }

    /// Route a method name to the correct handler.
    async fn dispatch(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, McpError> {
        match method {
            "initialize" => self.handle_initialize(params).await,
            "ping" => Ok(serde_json::json!({})),
            "tools/list" => self.handle_tools_list().await,
            "tools/call" => self.handle_tools_call(params).await,
            _ => Err(McpError::MethodNotFound(format!(
                "Unknown method: {}",
                method
            ))),
        }
    }

    // ── MCP Protocol Handlers ─────────────────────────────────────────

    /// MCP initialize handshake.
    ///
    /// Records the workspace root (if supplied) and negotiates the protocol
    /// version.  **Does not touch the filesystem**: bootstrapping is deferred
    /// to the first `tools/call` (`ensure_bootstrapped`).  This makes the
    /// handshake safe on hosts that connect or list tools without a resolved
    /// project root, and avoids creating `memory/` in the wrong directory.
    async fn handle_initialize(
        &self,
        params: Option<Value>,
    ) -> Result<Value, McpError> {
        let mut workspace_root: Option<PathBuf> = None;
        let mut requested_protocol: Option<String> = None;

        if let Some(p) = params {
            requested_protocol = p
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let maybe_uri = p
                .get("workspaceFolders")
                .and_then(|wf| wf.as_array())
                .and_then(|arr| arr.first())
                .and_then(|folder| folder.get("uri"))
                .and_then(|uri| uri.as_str())
                .or_else(|| p.get("rootUri").and_then(|uri| uri.as_str()));

            if let Some(uri) = maybe_uri {
                let candidate = parse_workspace_uri(uri);
                let resolved = candidate.canonicalize().unwrap_or_else(|e| {
                    eprintln!(
                        "[memguard] WARNING: cannot canonicalize workspace path '{}': {} — using raw path",
                        candidate.display(),
                        e
                    );
                    candidate.clone()
                });
                if resolved.is_dir() {
                    workspace_root = Some(resolved);
                } else {
                    eprintln!(
                        "[memguard] WARNING: workspace path from client is not a directory: {} — ignoring",
                        resolved.display()
                    );
                }
            }
        }

        {
            let mut session = self.session.lock().await;
            session.workspace_root = workspace_root.clone();
            session.umbrella_root = None;
            session.bootstrapped = false;
        }

        if let Some(root) = &workspace_root {
            eprintln!(
                "[memguard] MCP initialize: recorded workspace root {} (bootstrap deferred until first tool call)",
                root.display()
            );
        } else {
            eprintln!(
                "[memguard] MCP initialize: no usable workspaceFolders/rootUri; project root will be resolved from MEMGUARD_PROJECT_ROOT or startup CWD on first tool call"
            );
        }

        let protocol_version =
            negotiate_protocol_version(requested_protocol.as_deref());
        Ok(serde_json::json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "memguard-mcp",
                "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": "MemGuard project-memory MCP server. Load the memguard skill (SOP) and call runtime_bootstrap at session start; use runtime_query_memory before architectural decisions and runtime_commit_event after decisions, task changes, or traps. Never edit memory/*.md directly. In multi-repo umbrella workspaces (no .git at the workspace root), pass project_root with the absolute path of the target repository on every tool call. MemGuard stores project memory under memory/ and .memguard/ in the selected repository and coexists with your host's native memory features."
        }))
    }

    /// Resolve the project root and load state on first tool use.
    ///
    /// Root precedence (v0.6.2):
    /// 1. explicit `project_root` tool argument
    /// 2. `MEMGUARD_PROJECT_ROOT` environment override (trimmed, non-empty)
    /// 3. workspace root supplied by the MCP client during `initialize`
    ///    (never the home directory; detected as multi-repo umbrella when it
    ///    has no `.git` but contains child git repos)
    /// 4. startup root if it contains a project marker or is an umbrella
    ///    directory (never the home directory)
    /// 5. nearest ancestor of the startup root containing a project marker,
    ///    stopping before home and before any umbrella directory
    ///
    /// In multi-repo umbrella mode nothing is written to disk; the session
    /// records the umbrella root and requires an explicit `project_root` per
    /// repository for mutating calls.
    async fn ensure_bootstrapped(
        &self,
        explicit_root: Option<PathBuf>,
    ) -> Result<(), McpError> {
        {
            let session = self.session.lock().await;
            if session.bootstrapped && explicit_root.is_none() {
                return Ok(());
            }
        }

        let resolution = self.resolve_current_target(explicit_root).await?;
        match resolution {
            RootResolution::SingleProject(target) => {
                self.ensure_target_loaded(target).await?;
                Ok(())
            }
            RootResolution::MultiRepoUmbrella { umbrella_root, .. } => {
                let mut session = self.session.lock().await;
                session.umbrella_root = Some(umbrella_root);
                // bootstrapped stays false: nothing was loaded or written.
                Ok(())
            }
        }
    }

    /// Resolve the target root from the current session/startup context.
    /// Returns either a single project root or a multi-repo umbrella.
    async fn resolve_current_target(
        &self,
        explicit_root: Option<PathBuf>,
    ) -> Result<RootResolution, McpError> {
        let current = self.state_manager.project_root.read().await.clone();
        let workspace_root = {
            let session = self.session.lock().await;
            session.workspace_root.clone()
        };
        let env_override = std::env::var("MEMGUARD_PROJECT_ROOT").ok();
        resolve_target_with_env(
            explicit_root.as_deref(),
            env_override.as_deref(),
            workspace_root.as_deref(),
            &current,
            home_dir().as_deref(),
        )
    }

    /// Load the target repository exactly once.
    ///
    /// - `!bootstrapped && target == current` → `bootstrap()`
    /// - `target != current` (bootstrapped or not) → `switch_project(target)`
    /// - `bootstrapped && target == current` → no-op
    ///
    /// On success marks the session bootstrapped.
    async fn ensure_target_loaded(&self, target: PathBuf) -> Result<(), McpError> {
        let mut session = self.session.lock().await;
        let current = self.state_manager.project_root.read().await.clone();

        if target != current {
            eprintln!(
                "[memguard] Switching project root: {} -> {}",
                display_path(&current),
                display_path(&target)
            );
            self.state_manager
                .switch_project(target.clone())
                .await
                .map_err(|e| {
                    McpError::Internal(format!(
                        "Failed to initialize project root '{}': {}",
                        display_path(&target),
                        e
                    ))
                })?;
        } else if !session.bootstrapped {
            eprintln!(
                "[memguard] Bootstrapping project root: {}",
                display_path(&target)
            );
            self.state_manager.bootstrap().await.map_err(|e| {
                McpError::Internal(format!(
                    "Failed to initialize project root '{}': {}",
                    display_path(&target),
                    e
                ))
            })?;
        }

        session.bootstrapped = true;
        Ok(())
    }

    /// Return the tool list per MCP specification.
    async fn handle_tools_list(&self) -> Result<Value, McpError> {
        Ok(serde_json::json!({
            "tools": [
                {
                    "name": "runtime_bootstrap",
                    "description": "Start session or recover from context loss. Reads memory/*.md, rebuilds cache, returns compressed runtime summary. Optionally accepts project_root to switch to a different project directory.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "project_root": {
                                "type": "string",
                                "description": "Optional absolute path to the project root directory. In a multi-repo umbrella workspace, pass the absolute path of the target repository to avoid writing into sibling repos or the umbrella folder."
                            },
                            "create_if_missing": {
                                "type": "boolean",
                                "default": true,
                                "description": "When false, only inspect an already-initialized repository memory/ without creating directories or files (read-only greenfield check)."
                            }
                        }
                    }
                },
                {
                    "name": "runtime_commit_event",
                    "description": "Unified state change entrypoint. Commit a task update, ADR, trap, or phase change to runtime state.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "event_type": {
                                "type": "string",
                                "enum": ["TaskCreated", "TaskUpdated", "AdrCommitted", "TrapRecorded", "PhaseChanged"],
                                "description": "Type of runtime event"
                            },
                            "payload": {
                                "type": "object",
                                "description": "Event payload matching the event_type schema"
                            },
                            "project_root": {
                                "type": "string",
                                "description": "Optional absolute path to the target repository root. Required in a multi-repo umbrella workspace; prevents writing to the wrong repository."
                            }
                        },
                        "required": ["event_type", "payload"]
                    }
                },
                {
                    "name": "runtime_query_memory",
                    "description": "Keyword + fuzzy search over decisions and traps. Call before writing core code to check history.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query_intent": {
                                "type": "string",
                                "description": "Natural language description of what you're looking for"
                            },
                            "limit": {
                                "type": "integer",
                                "default": 3,
                                "description": "Max number of results"
                            },
                            "include_stale": {
                                "type": "boolean",
                                "default": false,
                                "description": "Include superseded/deprecated/rejected ADRs in search results"
                            },
                            "project_root": {
                                "type": "string",
                                "description": "Optional absolute path to the target repository root. Read-only: when the repo has no memory/ yet, returns an empty result set without creating any files."
                            }
                        },
                        "required": ["query_intent"]
                    }
                },
                {
                    "name": "runtime_task_lookup",
                    "description": "Look up a task by ID to determine its status, location (active/done/archived), and whether it has been superseded. Call before creating or updating a task.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "task_id": {
                                "type": "string",
                                "description": "Task ID to look up, e.g. TASK-011"
                            },
                            "project_root": {
                                "type": "string",
                                "description": "Optional absolute path to the target repository root. Read-only: when the repo has no memory/ yet, returns found=false without creating any files."
                            }
                        },
                        "required": ["task_id"]
                    }
                }
            ]
        }))
    }

    /// Route tools/call to the appropriate tool implementation.
    async fn handle_tools_call(
        &self,
        params: Option<Value>,
    ) -> Result<Value, McpError> {
        let params = params
            .ok_or_else(|| McpError::InvalidParams("Missing params".into()))?;

        let tool_name = params["name"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("Missing tool name".into()))?;

        let arguments = params.get("arguments").cloned().unwrap_or(Value::Null);

        if !matches!(
            tool_name,
            "runtime_bootstrap"
                | "runtime_commit_event"
                | "runtime_query_memory"
                | "runtime_task_lookup"
        ) {
            return Err(McpError::MethodNotFound(format!(
                "Unknown tool: {}",
                tool_name
            )));
        }

        // All four tools accept an optional `project_root` so a single server
        // process can serve multiple repositories inside an umbrella workspace.
        let explicit_root: Option<PathBuf> = arguments
            .get("project_root")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let current_root = self.state_manager.project_root.read().await.clone();
        let is_bootstrapped = self.session.lock().await.bootstrapped;

        let target: PathBuf;
        if is_bootstrapped {
            // Already loaded: only an explicit root (or the active root)
            // applies.  Re-resolving workspace/env here would defeat switching.
            target = if let Some(root) = explicit_root.as_deref() {
                canonical_dir(root, "project_root argument")?
            } else {
                current_root.clone()
            };
        } else {
            let resolution =
                self.resolve_current_target(explicit_root.clone()).await?;
            match resolution {
                RootResolution::SingleProject(p) => target = p,
                RootResolution::MultiRepoUmbrella {
                    umbrella_root,
                    repos,
                } => {
                    {
                        let mut session = self.session.lock().await;
                        session.umbrella_root = Some(umbrella_root.clone());
                        // bootstrapped stays false — no disk writes yet.
                    }
                    return Self::multi_repo_umbrella_response(
                        tool_name,
                        &umbrella_root,
                        &repos,
                    );
                }
            }
        }

        // Read-only greenfield protection: do not create memory/ or .memguard/
        // for read-only calls against a repository that has not been
        // initialized yet.
        let memory_exists = target.join("memory").exists();
        let create_if_missing_false = arguments
            .get("create_if_missing")
            .and_then(|v| v.as_bool())
            == Some(false);
        let read_only_call = matches!(
            tool_name,
            "runtime_query_memory" | "runtime_task_lookup"
        ) || (tool_name == "runtime_bootstrap" && create_if_missing_false);

        if read_only_call
            && !memory_exists
            && (!is_bootstrapped || target != current_root)
        {
            return self
                .greenfield_readonly_response(tool_name, &target, &arguments)
                .await;
        }

        // Single load/switch point — eliminates the double `switch_project`.
        self.ensure_target_loaded(target).await?;

        match tool_name {
            "runtime_bootstrap" => self.tool_runtime_bootstrap(arguments).await,
            "runtime_commit_event" => {
                self.tool_runtime_commit_event(arguments).await
            }
            "runtime_query_memory" => {
                self.tool_runtime_query_memory(arguments).await
            }
            "runtime_task_lookup" => {
                self.tool_runtime_task_lookup(arguments).await
            }
            other => Err(McpError::MethodNotFound(format!(
                "Unknown tool: {}",
                other
            ))),
        }
    }

    /// Response for umbrella directories when no explicit `project_root` was
    /// supplied.  Never creates directories or files.
    fn multi_repo_umbrella_response(
        tool_name: &str,
        umbrella_root: &Path,
        repos: &[DiscoveredRepo],
    ) -> Result<Value, McpError> {
        if tool_name == "runtime_bootstrap" {
            let payload = serde_json::json!({
                "workspace_mode": "multi_repo",
                "umbrella_root": display_path(umbrella_root),
                "active_project_root": null,
                "discovered_repos": repos,
                "memguard_version": env!("CARGO_PKG_VERSION"),
                "schema_version": "1",
                "guidance": "Multi-repo umbrella directory detected (no .git at root). Never store memory in the umbrella folder. Call runtime_bootstrap({\"project_root\": \"<repo_path>\"}) for each repository relevant to the current task."
            });
            Ok(serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
                }]
            }))
        } else {
            let payload = serde_json::json!({
                "error": "multi_repo_target_required",
                "workspace_mode": "multi_repo",
                "umbrella_root": display_path(umbrella_root),
                "discovered_repos": repos,
                "hint": "Multi-repo umbrella workspace: pass project_root with the absolute path of the target repository (see discovered_repos[].path). Never target the umbrella folder directly."
            });
            Ok(serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
                }],
                "isError": true
            }))
        }
    }

    /// Read-only response for an uninitialized repository: returns an empty
    /// result without calling bootstrap/switch_project (no disk writes).
    async fn greenfield_readonly_response(
        &self,
        tool_name: &str,
        target: &Path,
        arguments: &Value,
    ) -> Result<Value, McpError> {
        let workspace_mode = if self.session.lock().await.umbrella_root.is_some() {
            "multi_repo"
        } else {
            "single_repo"
        };

        let payload = match tool_name {
            "runtime_bootstrap" => serde_json::json!({
                "memory_initialized": false,
                "project_root": display_path(target),
                "workspace_mode": workspace_mode,
                "adr_count": 0,
                "trap_count": 0,
                "active_tasks": [],
                "memguard_version": env!("CARGO_PKG_VERSION"),
                "schema_version": "1"
            }),
            "runtime_query_memory" => {
                let query = arguments["query_intent"]
                    .as_str()
                    .ok_or_else(|| {
                        McpError::InvalidParams("Missing query_intent".into())
                    })?
                    .to_lowercase();
                serde_json::json!({
                    "query": query,
                    "results": [],
                    "total": 0,
                    "memory_initialized": false,
                    "project_root": display_path(target),
                })
            }
            "runtime_task_lookup" => {
                let task_id = arguments["task_id"]
                    .as_str()
                    .ok_or_else(|| {
                        McpError::InvalidParams("Missing task_id".into())
                    })?
                    .to_string();
                serde_json::json!({
                    "found": false,
                    "id": task_id,
                    "message": "Memory not initialized for this repository yet",
                    "memory_initialized": false,
                    "project_root": display_path(target),
                })
            }
            _ => unreachable!("read-only greenfield guard only covers read tools"),
        };

        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&payload).unwrap_or_default()
            }]
        }))
    }

    // ── Tool Implementations ──────────────────────────────────────────

    /// runtime_bootstrap: return compressed runtime summary.
    ///
    /// If `project_root` is provided in `args`, switches the active project
    /// context before returning the summary.  This allows a single memguard
    /// process to serve multiple projects.
    async fn tool_runtime_bootstrap(
        &self,
        args: Value,
    ) -> Result<Value, McpError> {
        // Optional project switch.  Only switch when the requested root
        // differs from the active root: `handle_tools_call` has already
        // loaded/switched to the resolved target, avoiding a double switch.
        if let Some(root_str) = args.get("project_root").and_then(|v| v.as_str()) {
            let trimmed = root_str.trim();
            if !trimmed.is_empty() {
                let new_root =
                    canonical_dir(Path::new(trimmed), "project_root argument")?;
                let current_root =
                    self.state_manager.project_root.read().await.clone();
                if new_root != current_root {
                    eprintln!(
                        "[memguard] runtime_bootstrap switching to project: {}",
                        display_path(&new_root)
                    );
                    self.state_manager
                        .switch_project(new_root)
                        .await
                        .map_err(|e| {
                            McpError::Internal(format!(
                                "Project switch failed: {}",
                                e
                            ))
                        })?;
                }
            }
        }

        let project_root = self.state_manager.project_root.read().await.clone();
        let (workspace_mode, umbrella_root) = {
            let session = self.session.lock().await;
            match &session.umbrella_root {
                Some(u) => ("multi_repo", Some(display_path(u))),
                None => ("single_repo", None),
            }
        };

        let state = self.state_manager.state.read().await;
        let decisions = self.state_manager.decisions.read().await;
        let traps = self.state_manager.traps.read().await;

        let adr_count = decisions.len();
        let trap_count = traps.len();

        let latest_adr = decisions
            .iter()
            .rev()
            .find(|a| matches!(a.status, AdrStatus::Accepted | AdrStatus::Proposed))
            .map(|a| {
                serde_json::json!({
                    "id": a.id,
                    "title": a.title,
                    "status": a.status,
                })
            });

        let tasks: Vec<Value> = state
            .active_tasks
            .iter()
            .filter(|t| {
                !matches!(
                    t.status,
                    TaskStatus::Done | TaskStatus::Superseded | TaskStatus::Cancelled
                )
            })
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "description": t.description,
                    "status": format!("{:?}", t.status),
                })
            })
            .collect();

        // Order: decisions & constraints first, tasks last.
        // This prevents the bootstrap output from biasing toward
        // task-management over architectural continuity.
        let health = self.state_manager.memory_health().await;
        let mut summary = serde_json::json!({
            "current_phase": state.current_phase,
            "constraints": state.constraints,
            "latest_adr": latest_adr,
            "adr_count": adr_count,
            "trap_count": trap_count,
            "memory_health": health,
            "active_tasks": tasks,
            "project_root": display_path(&project_root),
            "memory_initialized": true,
            "workspace_mode": workspace_mode,
            "memguard_version": env!("CARGO_PKG_VERSION"),
            "schema_version": "1",
        });
        if let Some(u) = umbrella_root {
            summary["umbrella_root"] = Value::String(u);
        }
        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&summary).unwrap_or_default()
            }]
        }))
    }

    /// runtime_commit_event: deserialize and apply a RuntimeEvent.
    async fn tool_runtime_commit_event(
        &self,
        args: Value,
    ) -> Result<Value, McpError> {
        let event_type = args["event_type"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("Missing event_type".into()))?;

        let payload = args
            .get("payload")
            .ok_or_else(|| McpError::InvalidParams("Missing payload".into()))?;

        let event = match parse_event(event_type, payload) {
            Ok(e) => e,
            Err(e) => {
                let (required_fields, example) = match event_type {
                    "TaskUpdated" => (
                        vec!["task_id", "new_status"],
                        serde_json::json!({
                            "task_id": "TASK-001",
                            "new_status": "Done"
                        }),
                    ),
                    "TaskCreated" => (
                        vec!["id", "description"],
                        serde_json::json!({
                            "id": "TASK-001",
                            "description": "Short task description"
                        }),
                    ),
                    "AdrCommitted" => (
                        vec!["id", "title", "status", "context", "decision", "tags"],
                        serde_json::json!({
                            "id": "ADR-001",
                            "title": "Decision title",
                            "status": "Proposed",
                            "context": "Background context",
                            "decision": "What was decided",
                            "tags": ["architecture"]
                        }),
                    ),
                    "TrapRecorded" => (
                        vec!["error_signature", "solution"],
                        serde_json::json!({
                            "error_signature": "Error message pattern",
                            "solution": "How to fix it",
                            "context": "When it happened",
                            "root_cause": "Why it happened",
                            "prevention": "How to avoid it"
                        }),
                    ),
                    "PhaseChanged" => (
                        vec!["new_phase"],
                        serde_json::json!({
                            "new_phase": "explore"
                        }),
                    ),
                    _ => (vec![], serde_json::json!({})),
                };

                let error_json = serde_json::json!({
                    "error": "Invalid payload",
                    "event_type": event_type,
                    "required_fields": required_fields,
                    "example": example,
                    "original_error": e.to_string()
                });

                return Ok(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string_pretty(&error_json).unwrap_or_default()
                    }],
                    "isError": true
                }));
            }
        };

        match self.state_manager.apply_event(event).await {
            Ok(()) => {
                let active_root =
                    self.state_manager.project_root.read().await.clone();
                Ok(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": format!(
                            "Event successfully committed to runtime state (project_root: {}).",
                            display_path(&active_root)
                        )
                    }]
                }))
            }
            Err(ref e) if e.to_string().starts_with("[CONFLICT]") => {
                let conflict_json = if let Some(adr_err) = e.downcast_ref::<AdrError>() {
                    match adr_err {
                        AdrError::InvalidTransition { id, current_status, valid_next } => {
                            let valid_strs: Vec<String> = valid_next
                                .iter()
                                .map(|s| format!("{}", s))
                                .collect();
                            serde_json::json!({
                                "error": "invalid_transition",
                                "adr_id": id,
                                "reason": "terminal_state",
                                "current_status": format!("{}", current_status),
                                "valid_next": valid_strs,
                                "suggestion": format!("ADR {} is in terminal state {} and cannot transition further.", id, current_status)
                            })
                        }
                    }
                } else {
                    serde_json::json!({
                        "error": "conflict",
                        "message": e.to_string()
                    })
                };
                Ok(serde_json::json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&conflict_json).unwrap_or_default()
                    }],
                    "isError": true
                }))
            }
            Err(e) => Err(McpError::Internal(format!("State update failed: {}", e))),
        }
    }

    /// runtime_query_memory: keyword search over ADRs and Traps.
    async fn tool_runtime_query_memory(
        &self,
        args: Value,
    ) -> Result<Value, McpError> {
        let query = args["query_intent"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("Missing query_intent".into()))?
            .to_lowercase();

        let limit = args["limit"]
            .as_u64()
            .unwrap_or(3)
            .clamp(1, 20) as usize;

        let include_stale = args["include_stale"].as_bool().unwrap_or(false);

        let decisions = self.state_manager.decisions.read().await;
        let traps = self.state_manager.traps.read().await;

        let index = SearchIndex::build(&decisions, &traps);
        let search_results = index.search(&query, limit, include_stale);

        let items: Vec<Value> = search_results
            .into_iter()
            .map(|result| match result.item {
                SearchItem::Adr(adr) => serde_json::json!({
                    "type": "ADR",
                    "id": adr.id,
                    "title": adr.title,
                    "status": adr.status,
                    "summary": truncate(&adr.decision, 200),
                    "tags": adr.tags,
                }),
                SearchItem::Trap(trap) => serde_json::json!({
                    "type": "Trap",
                    "signature": trap.error_signature,
                    "solution": trap.solution,
                    "root_cause": trap.root_cause,
                    "prevention": trap.prevention,
                }),
            })
            .collect();

        let active_root = self.state_manager.project_root.read().await.clone();
        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&serde_json::json!({
                    "query": query,
                    "results": items,
                    "total": items.len(),
                    "project_root": display_path(&active_root),
                    "memory_initialized": true,
                })).unwrap_or_default()
            }]
        }))
    }

    /// runtime_task_lookup: query a task by ID across active, done, and archived sources.
    async fn tool_runtime_task_lookup(
        &self,
        args: Value,
    ) -> Result<Value, McpError> {
        let task_id = args["task_id"]
            .as_str()
            .ok_or_else(|| McpError::InvalidParams("Missing task_id".into()))?
            .to_string();

        let active_root = self.state_manager.project_root.read().await.clone();
        let index = self.state_manager.task_index.read().await;
        let result = if let Some(entry) = index.get(&task_id) {
            serde_json::json!({
                "found": true,
                "id": entry.id,
                "status": format!("{:?}", entry.status),
                "description": entry.description,
                "location": format!("{:?}", entry.location),
                "archived_date": entry.archived_date,
                "superseded_by": entry.superseded_by,
                "project_root": display_path(&active_root),
                "memory_initialized": true,
            })
        } else {
            serde_json::json!({
                "found": false,
                "id": task_id,
                "message": "Task has never been created",
                "project_root": display_path(&active_root),
                "memory_initialized": true,
            })
        };

        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&result).unwrap_or_default()
            }]
        }))
    }
}

// ── Event Parsing ─────────────────────────────────────────────────────────

/// Parse an event_type + payload JSON into a RuntimeEvent.
fn parse_event(event_type: &str, payload: &Value) -> Result<RuntimeEvent, McpError> {
    match event_type {
        "TaskUpdated" => {
            let task_id = payload["task_id"]
                .as_str()
                .ok_or_else(|| McpError::InvalidParams("Missing task_id".into()))?
                .to_string();
            let status_str = payload["new_status"]
                .as_str()
                .ok_or_else(|| {
                    McpError::InvalidParams("Missing new_status".into())
                })?;
            let new_status = match status_str {
                "Todo" => TaskStatus::Todo,
                "InProgress" => TaskStatus::InProgress,
                "Done" => TaskStatus::Done,
                "Blocked" => TaskStatus::Blocked,
                "Superseded" => TaskStatus::Superseded,
                "Cancelled" => TaskStatus::Cancelled,
                other => {
                    return Err(McpError::InvalidParams(format!(
                        "Invalid task status: {} (expected Todo|InProgress|Blocked|Done|Superseded|Cancelled)",
                        other
                    )));
                }
            };
            let superseded_by = payload.get("superseded_by")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok());
            Ok(RuntimeEvent::TaskUpdated {
                task_id,
                new_status,
                superseded_by,
            })
        }
        "AdrCommitted" => {
            let adr: crate::models::ADR =
                serde_json::from_value(payload.clone()).map_err(|e| {
                    McpError::InvalidParams(format!(
                        "Invalid ADR payload: {}",
                        e
                    ))
                })?;
            Ok(RuntimeEvent::AdrCommitted(adr))
        }
        "TrapRecorded" => {
            let trap: crate::models::Trap =
                serde_json::from_value(payload.clone()).map_err(|e| {
                    McpError::InvalidParams(format!(
                        "Invalid Trap payload: {}",
                        e
                    ))
                })?;
            Ok(RuntimeEvent::TrapRecorded(trap))
        }
        "PhaseChanged" => {
            let phase = payload["new_phase"]
                .as_str()
                .or_else(|| payload.as_str())
                .ok_or_else(|| {
                    McpError::InvalidParams("Missing new_phase".into())
                })?;
            Ok(RuntimeEvent::PhaseChanged(canonicalize_phase(phase)))
        }
        "TaskCreated" => {
            let payload: crate::models::TaskCreatePayload =
                serde_json::from_value(payload.clone()).map_err(|e| {
                    McpError::InvalidParams(format!(
                        "Invalid Task payload: {}",
                        e
                    ))
                })?;
            Ok(RuntimeEvent::TaskCreated(crate::models::Task {
            id: payload.id,
            description: payload.description,
            status: crate::models::TaskStatus::Todo,
            superseded_by: None,
        }))
        }
        other => Err(McpError::InvalidParams(format!(
            "Unknown event_type: {}",
            other
        ))),
    }
}

// ── Workspace root / protocol helpers ─────────────────────────────────────

/// MCP protocol versions this server can speak.  The client's requested
/// version is echoed when supported; otherwise we fall back to the latest
/// version supported by the server (per MCP version negotiation rules).
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];

const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => {
            SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|s| **s == v)
                .copied()
                .unwrap_or(LATEST_PROTOCOL_VERSION)
        }
        _ => LATEST_PROTOCOL_VERSION,
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode `%XX` escapes (UTF-8 bytes) in a file URI path.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) =
                (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
            {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Convert an MCP workspace URI (usually `file:///...`) or raw path into a
/// local path.  Handles percent-encoding, POSIX leading slash, Windows
/// drive-letter paths (`/C:/...` → `C:/...`), `file://localhost/...`, and
/// UNC-style `file://server/share`.
fn parse_workspace_uri(uri: &str) -> PathBuf {
    let path_part = if let Some(rest) = uri.strip_prefix("file://") {
        if let Some(after_localhost) = rest.strip_prefix("localhost/") {
            format!("/{}", after_localhost)
        } else if rest.starts_with('/') {
            rest.to_string()
        } else {
            let bytes = rest.as_bytes();
            let looks_like_drive = bytes.len() >= 2
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':';
            if looks_like_drive {
                rest.to_string()
            } else {
                format!("//{}", rest) // UNC share: file://server/share
            }
        }
    } else {
        uri.to_string()
    };

    let decoded = percent_decode(&path_part);

    // Windows drive path arrived as `/C:/...` — drop the leading slash.
    let normalized = if decoded.len() >= 4 && decoded.starts_with('/') {
        let b = decoded.as_bytes();
        if b[1].is_ascii_alphabetic()
            && b[2] == b':'
            && (b[3] == b'/' || b[3] == b'\\')
        {
            decoded[1..].to_string()
        } else {
            decoded
        }
    } else {
        decoded
    };

    PathBuf::from(normalized)
}

/// Human-readable path without Windows verbatim prefixes (`\\?\` /
/// `\\?\UNC\`) so agents and configs see ordinary paths.
fn display_path(path: &Path) -> String {
    let s = path.display().to_string();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s
    }
}

fn canonical_dir(path: &Path, label: &str) -> Result<PathBuf, McpError> {
    let canonical = path.canonicalize().map_err(|e| {
        McpError::InvalidParams(format!(
            "Invalid {} '{}': {}",
            label,
            path.display(),
            e
        ))
    })?;
    if !canonical.is_dir() {
        return Err(McpError::InvalidParams(format!(
            "{} '{}' is not a directory",
            label,
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Markers that identify a directory as a project root.  Used only for the
/// low-trust CWD/upward-discovery fallback; client-supplied workspace roots
/// and explicit overrides are trusted after validating the directory exists.
///
/// A bare `.kilo/` directory is intentionally NOT a marker: Kilo Code also
/// uses `~/.kilo/` for global skills, so counting it could turn a user's home
/// directory into a false project root.
fn has_project_marker(dir: &Path) -> bool {
    dir.join(".git").exists()
        || dir.join(".memguard").exists()
        || dir.join("memory/context.md").exists()
        || dir.join("memory/decisions.md").exists()
        || dir.join(".kilo/kilo.jsonc").exists()
        || dir.join("kilo.jsonc").exists()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("HOME").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

/// A child git repository found inside a multi-repo umbrella directory.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct DiscoveredRepo {
    name: String,
    path: String,
    has_memory: bool,
    has_knowledge: bool,
}

const IGNORED_CHILD_DIRS: &[&str] = &[
    "node_modules",
    "target",
    "dist",
    "build",
    "__pycache__",
    "venv",
];

/// Scan the direct children (depth 1) of `dir` for git repositories.
/// Hidden entries (`.`-prefixed) and common build directories are skipped.
/// `child/.git` may be either a directory (normal repo) or a file
/// (worktree / submodule).
fn discover_child_git_repos(dir: &Path) -> Vec<DiscoveredRepo> {
    let mut repos = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return repos;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if !child.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        if IGNORED_CHILD_DIRS.contains(&name.as_str()) {
            continue;
        }
        if !child.join(".git").exists() {
            continue;
        }
        let canon = child.canonicalize().unwrap_or(child);
        let has_memory = canon.join("memory/context.md").exists()
            || canon.join("memory/decisions.md").exists();
        let has_knowledge = canon.join("knowledge").is_dir();
        repos.push(DiscoveredRepo {
            name,
            path: display_path(&canon),
            has_memory,
            has_knowledge,
        });
    }
    repos.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    repos
}

/// True when `dir` has no `.git` itself but contains child git repos.
fn is_umbrella_dir(dir: &Path) -> bool {
    !dir.join(".git").exists() && !discover_child_git_repos(dir).is_empty()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RootResolution {
    SingleProject(PathBuf),
    MultiRepoUmbrella {
        umbrella_root: PathBuf,
        repos: Vec<DiscoveredRepo>,
    },
}

/// Pure root resolution helper (no process-env reads) so unit tests can
/// exercise precedence without mutating or racing on the environment.
///
/// Order:
/// 1. explicit `project_root`
/// 2. `MEMGUARD_PROJECT_ROOT` (trimmed, non-empty)
/// 3. MCP workspace root (skip `$HOME`; umbrella detection)
/// 4. startup root (skip `$HOME`; umbrella detection; project markers)
/// 5. upward discovery (stops before `$HOME` and umbrella directories)
fn resolve_target_with_env(
    explicit_root: Option<&Path>,
    env_override: Option<&str>,
    workspace_root: Option<&Path>,
    current: &Path,
    home: Option<&Path>,
) -> Result<RootResolution, McpError> {
    // 1) Explicit project_root tool argument.
    if let Some(root) = explicit_root {
        return Ok(RootResolution::SingleProject(canonical_dir(
            root,
            "project_root argument",
        )?));
    }

    // 2) MEMGUARD_PROJECT_ROOT environment override.
    if let Some(raw) = env_override {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(RootResolution::SingleProject(canonical_dir(
                Path::new(trimmed),
                "MEMGUARD_PROJECT_ROOT",
            )?));
        }
    }

    // 3) MCP initialize workspace root.
    if let Some(root) = workspace_root {
        if is_home_dir_with(root, home) {
            eprintln!(
                "[memguard] WARNING: ignoring MCP workspace root because it is the home directory: {}",
                root.display()
            );
        } else {
            let canon = canonical_dir(root, "MCP workspace root")?;
            if is_umbrella_dir(&canon) {
                let repos = discover_child_git_repos(&canon);
                return Ok(RootResolution::MultiRepoUmbrella {
                    umbrella_root: canon,
                    repos,
                });
            }
            return Ok(RootResolution::SingleProject(canon));
        }
    }

    // 4) Startup root (initial CWD / project_root passed to StateManager).
    if !is_home_dir_with(current, home) {
        if is_umbrella_dir(current) {
            let canon = canonical_dir(current, "startup root")?;
            let repos = discover_child_git_repos(&canon);
            return Ok(RootResolution::MultiRepoUmbrella {
                umbrella_root: canon,
                repos,
            });
        }
        if has_project_marker(current) {
            return Ok(RootResolution::SingleProject(canonical_dir(
                current,
                "startup root",
            )?));
        }
    }

    // 5) Upward discovery from the startup root.
    if let Some(found) = discover_project_root_with(current, home) {
        return Ok(RootResolution::SingleProject(canonical_dir(
            &found,
            "discovered project root",
        )?));
    }

    // 6) Refuse rather than writing into an unknown directory.
    Err(McpError::Internal(format!(
        "Cannot determine project root from '{}': no .git, memory/context.md, .memguard/, .kilo/kilo.jsonc or kilo.jsonc found (home directory is never treated as a project root; multi-repo umbrella directories require an explicit project_root). Set MEMGUARD_PROJECT_ROOT, pass project_root to the tool call, or open a project folder in your IDE.",
        current.display()
    )))
}

fn is_home_dir_with(dir: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    dir == home
}

#[allow(dead_code)]
fn is_home_dir(dir: &Path) -> bool {
    is_home_dir_with(dir, home_dir().as_deref())
}

/// Walk upward from `start` to find the nearest directory containing a
/// project marker.  The user's home directory and its ancestors (including
/// the filesystem root) are never candidates: a stray `~/memory` from an old
/// experiment must not turn global MCP hosts (whose CWD is often `$HOME`)
/// into bogus project roots.
///
/// The walk also stops immediately at a multi-repo umbrella directory (no
/// `.git` at that level, child git repos beneath) so a new un-initialized
/// subdirectory cannot attach to stale `.memguard/` / `memory/` files in the
/// umbrella parent.
fn discover_project_root_with(
    start: &Path,
    home: Option<&Path>,
) -> Option<PathBuf> {
    let home = home.map(|h| h.canonicalize().unwrap_or_else(|_| h.to_path_buf()));
    let start_canon = start.canonicalize().unwrap_or_else(|_| start.to_path_buf());

    for dir in start_canon.ancestors() {
        if dir.parent().is_none() {
            break; // filesystem root
        }
        let dir_canon = dir.to_path_buf();
        if let Some(home) = &home {
            if dir_canon == *home || home.starts_with(&dir_canon) {
                break; // stop before home (or any ancestor of home)
            }
        }
        if is_umbrella_dir(&dir_canon) {
            break; // never attach to umbrella parent memory
        }
        if has_project_marker(&dir_canon) {
            return Some(dir_canon);
        }
    }
    None
}

#[allow(dead_code)]
fn discover_project_root(start: &Path) -> Option<PathBuf> {
    discover_project_root_with(start, home_dir().as_deref())
}

// ── Error Type ────────────────────────────────────────────────────────────

#[derive(Debug)]
enum McpError {
    MethodNotFound(String),
    InvalidParams(String),
    Internal(String),
}

impl std::fmt::Display for McpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            McpError::MethodNotFound(m) => write!(f, "Method not found: {}", m),
            McpError::InvalidParams(m) => write!(f, "Invalid params: {}", m),
            McpError::Internal(m) => write!(f, "Internal error: {}", m),
        }
    }
}

impl std::error::Error for McpError {}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_event_task_updated() {
        let payload = serde_json::json!({
            "task_id": "TASK-000",
            "new_status": "Done"
        });
        let event = parse_event("TaskUpdated", &payload).unwrap();
        assert!(matches!(
            event,
            RuntimeEvent::TaskUpdated { .. }
        ));
    }

    #[test]
    fn test_parse_event_invalid_status() {
        let payload = serde_json::json!({
            "task_id": "TASK-000",
            "new_status": "InvalidStatus"
        });
        let result = parse_event("TaskUpdated", &payload);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_event_unknown_type() {
        let payload = serde_json::json!({});
        let result = parse_event("UnknownEvent", &payload);
        assert!(result.is_err());
    }

    // ── P1-D: stale ADR filtering tests ─────────────────────────────────────

    use crate::models::{ADR, Task, TaskStatus, Trap};

    /// Helper: extract the "results" array from tool_runtime_query_memory output.
    fn extract_results(resp: &serde_json::Value) -> Vec<serde_json::Value> {
        let text = resp["content"][0]["text"].as_str().unwrap_or("[]");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        parsed["results"].as_array().cloned().unwrap_or_default()
    }

    #[tokio::test]
    async fn test_query_memory_filters_stale_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        // Inject a superseded ADR that would match "auth" and an unrelated active ADR.
        {
            let mut decisions = server.state_manager.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "auth module".into(),
                status: AdrStatus::Superseded,
                context: "legacy".into(),
                decision: "old".into(),
                tags: vec!["security".into()],
            });
            decisions.push(ADR {
                id: "ADR-002".into(),
                title: "database migration".into(),
                status: AdrStatus::Accepted,
                context: "sql".into(),
                decision: "use postgres".into(),
                tags: vec!["db".into()],
            });
        }

        let args = serde_json::json!({"query_intent": "auth"});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 0, "superseded ADR should be filtered by default");
    }

    #[tokio::test]
    async fn test_query_memory_include_stale() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        {
            let mut decisions = server.state_manager.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "auth module".into(),
                status: AdrStatus::Accepted,
                context: "legacy".into(),
                decision: "old".into(),
                tags: vec!["security".into()],
            });
            decisions.push(ADR {
                id: "ADR-002".into(),
                title: "auth module".into(),
                status: AdrStatus::Superseded,
                context: "legacy".into(),
                decision: "old".into(),
                tags: vec!["security".into()],
            });
        }

        let args = serde_json::json!({"query_intent": "auth", "include_stale": true});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 2, "both ADRs should be returned");
        assert_eq!(results[0]["id"], "ADR-001", "active ADR should rank higher");
        assert_eq!(results[1]["id"], "ADR-002", "stale ADR should be penalized");
    }

    #[tokio::test]
    async fn test_query_memory_traps_unaffected() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        {
            let mut decisions = server.state_manager.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "auth module".into(),
                status: AdrStatus::Superseded,
                context: "legacy".into(),
                decision: "old".into(),
                tags: vec!["security".into()],
            });
        }
        {
            let mut traps = server.state_manager.traps.write().await;
            traps.push(Trap {
                error_signature: "auth failure".into(),
                context: "legacy".into(),
                solution: "retry".into(),
                root_cause: String::new(),
                prevention: String::new(),
            });
        }

        let args = serde_json::json!({"query_intent": "auth"});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 1, "only trap should be returned");
        assert_eq!(results[0]["type"], "Trap", "traps must not be affected by ADR stale filter");
    }

    #[tokio::test]
    async fn test_query_memory_filters_non_accepted_adrs() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        {
            let mut decisions = server.state_manager.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "auth module".into(),
                status: AdrStatus::Superseded,
                context: "legacy".into(),
                decision: "old".into(),
                tags: vec!["security".into()],
            });
        }

        let args = serde_json::json!({"query_intent": "auth"});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 0, "superseded ADR should be filtered by default");
    }

    #[tokio::test]
    async fn test_query_memory_trap_boost() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        {
            let mut decisions = server.state_manager.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "database".into(),
                status: AdrStatus::Accepted,
                context: "sql".into(),
                decision: "postgres".into(),
                tags: vec!["db".into()],
            });
        }
        {
            let mut traps = server.state_manager.traps.write().await;
            traps.push(Trap {
                error_signature: "database".into(),
                context: "legacy".into(),
                solution: "retry".into(),
                root_cause: "network".into(),
                prevention: "timeout".into(),
            });
        }

        let args = serde_json::json!({"query_intent": "database"});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 2, "both ADR and Trap should be returned");
        assert_eq!(results[0]["type"], "Trap", "Trap should rank higher due to boosted weights");
        assert_eq!(results[1]["type"], "ADR", "ADR should rank lower");
    }

    #[tokio::test]
    async fn test_query_memory_trap_enriched() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        {
            let mut traps = server.state_manager.traps.write().await;
            traps.push(Trap {
                error_signature: "auth failure".into(),
                context: "legacy".into(),
                solution: "retry".into(),
                root_cause: "token expired".into(),
                prevention: "refresh token".into(),
            });
        }

        let args = serde_json::json!({"query_intent": "auth"});
        let resp = server.tool_runtime_query_memory(args).await.unwrap();
        let results = extract_results(&resp);

        assert_eq!(results.len(), 1, "trap should be returned");
        assert_eq!(results[0]["type"], "Trap");
        assert_eq!(results[0]["root_cause"], "token expired", "Trap result should include root_cause");
        assert_eq!(results[0]["prevention"], "refresh token", "Trap result should include prevention");
    }

    #[tokio::test]
    async fn test_latest_adr_prefers_active() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());

        // Inject ADR-001 active, then ADR-002 superseded.
        // If latest_adr used decisions.last(), it would return ADR-002.
        {
            let mut decisions = sm.decisions.write().await;
            decisions.push(ADR {
                id: "ADR-001".into(),
                title: "Active Choice".into(),
                status: AdrStatus::Accepted,
                context: "ctx".into(),
                decision: "dec".into(),
                tags: vec!["a".into()],
            });
            decisions.push(ADR {
                id: "ADR-002".into(),
                title: "Superseded Choice".into(),
                status: AdrStatus::Superseded,
                context: "old".into(),
                decision: "old dec".into(),
                tags: vec![],
            });
        }

        let server = McpServer::new(Arc::new(sm));
        let args = serde_json::json!({});
        let resp = server.tool_runtime_bootstrap(args).await.unwrap();
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();

        let latest = parsed["latest_adr"].as_object().expect("latest_adr should exist");
        assert_eq!(latest["id"], "ADR-001", "latest_adr should be active, not last in Vec");
        assert_eq!(latest["status"], "Accepted");
    }

    #[test]
    fn test_parse_event_task_created() {
        let payload = serde_json::json!({
            "id": "TASK-011",
            "description": "New task"
        });
        let event = parse_event("TaskCreated", &payload).unwrap();
        assert!(matches!(event, RuntimeEvent::TaskCreated(_)));
        if let RuntimeEvent::TaskCreated(task) = event {
            assert_eq!(task.id, "TASK-011");
            assert_eq!(task.description, "New task");
        }
    }

    #[test]
    fn test_parse_event_task_created_with_status_ignored() {
        let payload = serde_json::json!({
            "id": "TASK-012",
            "description": "Task with status",
            "status": "InProgress"
        });
        let event = parse_event("TaskCreated", &payload).unwrap();
        if let RuntimeEvent::TaskCreated(task) = event {
            assert_eq!(task.id, "TASK-012");
            assert!(
                matches!(task.status, crate::models::TaskStatus::Todo),
                "status should be forced to Todo, got {:?}",
                task.status
            );
        }
    }

    #[tokio::test]
    async fn test_bootstrap_filters_done_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());

        {
            let mut state = sm.state.write().await;
            state.active_tasks = vec![
                Task {
            id: "TASK-001".into(),
            description: "Todo task".into(),
            status: TaskStatus::Todo,
            superseded_by: None,
        },
                Task {
            id: "TASK-002".into(),
            description: "InProgress task".into(),
            status: TaskStatus::InProgress,
            superseded_by: None,
        },
                Task {
            id: "TASK-003".into(),
            description: "Done task".into(),
            status: TaskStatus::Done,
            superseded_by: None,
        },
                Task {
            id: "TASK-004".into(),
            description: "Blocked task".into(),
            status: TaskStatus::Blocked,
            superseded_by: None,
        },
            ];
        }

        let server = McpServer::new(Arc::new(sm));
        let args = serde_json::json!({});
        let resp = server.tool_runtime_bootstrap(args).await.unwrap();
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();

        let tasks = parsed["active_tasks"].as_array().expect("active_tasks should be an array");
        assert_eq!(tasks.len(), 3, "Done task should be filtered out");

        for task in tasks {
            let status = task["status"].as_str().unwrap_or("");
            assert_ne!(status, "Done", "Done tasks must not appear in bootstrap output");
        }
    }

    // ── Kilo / cross-host bootstrap hardening tests ─────────────────────

    fn file_uri_for(path: &std::path::Path) -> String {
        let s = path.to_string_lossy().replace('\\', "/");
        if s.starts_with('/') {
            format!("file://{}", s)
        } else {
            format!("file:///{}", s)
        }
    }

    #[test]
    fn test_parse_workspace_uri_variants() {
        assert_eq!(
            parse_workspace_uri("file:///home/user/my%20proj"),
            PathBuf::from("/home/user/my proj")
        );
        assert_eq!(
            parse_workspace_uri("file://localhost/home/user/proj"),
            PathBuf::from("/home/user/proj")
        );
        assert_eq!(
            parse_workspace_uri("file:///C:/Users/a%20b/proj"),
            PathBuf::from("C:/Users/a b/proj")
        );
        assert_eq!(
            parse_workspace_uri("file:///tmp/%E4%B8%AD%E6%96%87"),
            PathBuf::from("/tmp/中文")
        );
        assert_eq!(
            parse_workspace_uri("file://server/share/proj"),
            PathBuf::from("//server/share/proj")
        );
    }

    #[test]
    fn test_negotiate_protocol_version() {
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(Some("2025-11-25")), "2025-11-25");
        assert_eq!(negotiate_protocol_version(Some("2099-01-01")), "2025-11-25");
        assert_eq!(negotiate_protocol_version(None), "2025-11-25");
    }

    #[tokio::test]
    async fn test_ping_returns_empty_object() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));
        let result = server.dispatch("ping", None).await.unwrap();
        assert_eq!(result, serde_json::json!({}));
    }

    #[tokio::test]
    async fn test_initialize_and_list_tools_do_not_touch_disk() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        let resp = server
            .handle_initialize(Some(serde_json::json!({
                "protocolVersion": "2025-06-18",
                "rootUri": file_uri_for(dir.path())
            })))
            .await
            .unwrap();
        assert_eq!(resp["protocolVersion"], "2025-06-18");
        assert_eq!(
            resp["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(resp["instructions"]
            .as_str()
            .unwrap_or("")
            .contains("runtime_bootstrap"));

        let _ = server.handle_tools_list().await.unwrap();
        // A bare flush (e.g. shutdown before any tool call) must also be a no-op.
        server.state_manager.flush_now().await.unwrap();

        assert!(!dir.path().join("memory").exists());
        assert!(!dir.path().join(".memguard").exists());
    }

    #[tokio::test]
    async fn test_first_tool_call_bootstraps_and_reports_project_root() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        server
            .handle_initialize(Some(serde_json::json!({
                "rootUri": file_uri_for(dir.path())
            })))
            .await
            .unwrap();

        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {}
            })))
            .await
            .unwrap();
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();

        let project_root = server.state_manager.project_root.read().await.clone();
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&project_root)
        );
        let expected_root = dir.path().canonicalize().unwrap();
        assert_eq!(project_root, expected_root);
        assert!(dir.path().join("memory/context.md").exists());
        assert!(dir.path().join(".memguard").exists());
    }

    #[tokio::test]
    async fn test_ensure_rejects_unmarked_root_without_side_effects() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        let err = server.ensure_bootstrapped(None).await.unwrap_err();
        assert!(
            err.to_string().contains("Cannot determine project root"),
            "unexpected error: {}",
            err
        );
        assert!(!dir.path().join("memory").exists());
        assert!(!dir.path().join(".memguard").exists());
    }

    #[tokio::test]
    async fn test_ensure_discovers_upward_project_root() {
        let tmp = tempfile::tempdir().unwrap();
        let proj = tmp.path().join("proj");
        let sub = proj.join("src").join("app");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(proj.join(".git")).unwrap();

        let sm = StateManager::new(sub.clone());
        let server = McpServer::new(Arc::new(sm));

        server.ensure_bootstrapped(None).await.unwrap();

        let active_root = server.state_manager.project_root.read().await.clone();
        assert_eq!(active_root, proj.canonicalize().unwrap());
        assert!(proj.join("memory/context.md").exists());
        assert!(!sub.join("memory").exists());
        assert!(!sub.join(".memguard").exists());
    }

    #[tokio::test]
    async fn test_commit_event_error_hints_match_schema() {
        let dir = tempfile::tempdir().unwrap();
        let sm = StateManager::new(dir.path().to_path_buf());
        let server = McpServer::new(Arc::new(sm));

        let resp = server
            .tool_runtime_commit_event(serde_json::json!({
                "event_type": "TaskCreated",
                "payload": {}
            }))
            .await
            .unwrap();
        assert_eq!(resp["isError"], true);
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed["required_fields"],
            serde_json::json!(["id", "description"])
        );

        let resp = server
            .tool_runtime_commit_event(serde_json::json!({
                "event_type": "AdrCommitted",
                "payload": {}
            }))
            .await
            .unwrap();
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            parsed["required_fields"],
            serde_json::json!(["id", "title", "status", "context", "decision", "tags"])
        );
    }

    // ── v0.6.2: root resolution + multi-repo umbrella tests ─────────────

    fn parse_tool_json(resp: &serde_json::Value) -> serde_json::Value {
        let text = resp["content"][0]["text"].as_str().unwrap_or("{}");
        serde_json::from_str(text).unwrap_or_default()
    }

    struct UmbrellaFixture {
        _tmp: tempfile::TempDir,
        umbrella: PathBuf,
        repo_a: PathBuf,
        repo_b: PathBuf,
    }

    fn make_umbrella_fixture() -> UmbrellaFixture {
        let tmp = tempfile::tempdir().unwrap();
        let umbrella = tmp.path().join("work");
        let repo_a = umbrella.join("repo_a");
        let repo_b = umbrella.join("repo_b");

        std::fs::create_dir_all(repo_a.join(".git")).unwrap();
        std::fs::create_dir_all(repo_a.join("memory")).unwrap();
        std::fs::write(
            repo_a.join("memory/context.md"),
            "# Current Phase\n\n# Active Tasks\n\n# Constraints\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo_a.join("knowledge")).unwrap();

        std::fs::create_dir_all(repo_b.join(".git")).unwrap();

        // Decoys that discovery must ignore.
        std::fs::create_dir_all(umbrella.join(".hidden_repo/.git")).unwrap();
        std::fs::create_dir_all(umbrella.join("node_modules/pkg/.git")).unwrap();
        std::fs::create_dir_all(umbrella.join("target/debug/.git")).unwrap();

        UmbrellaFixture {
            _tmp: tmp,
            umbrella,
            repo_a,
            repo_b,
        }
    }

    async fn umbrella_server(f: &UmbrellaFixture) -> McpServer {
        let sm = Arc::new(StateManager::new(f.umbrella.clone()));
        let server = McpServer::new(sm);
        server
            .handle_initialize(Some(serde_json::json!({
                "protocolVersion": "2025-11-25",
                "rootUri": file_uri_for(&f.umbrella)
            })))
            .await
            .unwrap();
        server
    }

    #[test]
    fn test_resolution_env_override_beats_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let env_dir = tmp.path().join("env_proj");
        let ws_dir = tmp.path().join("ws_proj");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::create_dir_all(&ws_dir).unwrap();

        let raw_env = format!("  {}  ", env_dir.display());
        let resolution = resolve_target_with_env(
            None,
            Some(&raw_env),
            Some(&ws_dir),
            tmp.path(),
            None,
        )
        .unwrap();
        match resolution {
            RootResolution::SingleProject(p) => {
                assert_eq!(p, env_dir.canonicalize().unwrap());
            }
            other => panic!("expected SingleProject, got {:?}", other),
        }

        // Whitespace-only env override is ignored → workspace root wins.
        let resolution = resolve_target_with_env(
            None,
            Some("   "),
            Some(&ws_dir),
            tmp.path(),
            None,
        )
        .unwrap();
        match resolution {
            RootResolution::SingleProject(p) => {
                assert_eq!(p, ws_dir.canonicalize().unwrap());
            }
            other => panic!("expected SingleProject, got {:?}", other),
        }
    }

    #[test]
    fn test_resolution_explicit_root_beats_env_override() {
        let tmp = tempfile::tempdir().unwrap();
        let explicit = tmp.path().join("explicit");
        let env_dir = tmp.path().join("env_proj");
        std::fs::create_dir_all(&explicit).unwrap();
        std::fs::create_dir_all(&env_dir).unwrap();

        let resolution = resolve_target_with_env(
            Some(&explicit),
            Some(env_dir.to_string_lossy().as_ref()),
            None,
            tmp.path(),
            None,
        )
        .unwrap();
        match resolution {
            RootResolution::SingleProject(p) => {
                assert_eq!(p, explicit.canonicalize().unwrap());
            }
            other => panic!("expected SingleProject, got {:?}", other),
        }
    }

    #[test]
    fn test_home_directory_guard_for_cwd_and_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();

        assert!(is_home_dir_with(&home, Some(&home)));
        assert!(resolve_target_with_env(
            None,
            None,
            Some(&home),
            &home,
            Some(&home)
        )
        .is_err());
        assert!(!home.join("memory").exists());
        assert!(!home.join(".memguard").exists());

        // Workspace = $HOME must be ignored; startup CWD with marker wins.
        let proj = tmp.path().join("proj");
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        let resolution = resolve_target_with_env(
            None,
            None,
            Some(&home),
            &proj,
            Some(&home),
        )
        .unwrap();
        match resolution {
            RootResolution::SingleProject(p) => {
                assert_eq!(p, proj.canonicalize().unwrap());
            }
            other => panic!("expected SingleProject, got {:?}", other),
        }

        // CWD = $HOME must be skipped; valid workspace root wins.
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let resolution = resolve_target_with_env(
            None,
            None,
            Some(&ws),
            &home,
            Some(&home),
        )
        .unwrap();
        match resolution {
            RootResolution::SingleProject(p) => {
                assert_eq!(p, ws.canonicalize().unwrap());
            }
            other => panic!("expected SingleProject, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_multi_repo_umbrella_no_writes_and_targeted_bootstrap() {
        let f = make_umbrella_fixture();
        let server = umbrella_server(&f).await;
        let umbrella_canon = f.umbrella.canonicalize().unwrap();
        let repo_a_canon = f.repo_a.canonicalize().unwrap();
        let repo_b_canon = f.repo_b.canonicalize().unwrap();

        // 1) runtime_bootstrap({}) → multi_repo summary, zero disk writes.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {}
            })))
            .await
            .unwrap();
        assert!(
            resp.get("isError").is_none(),
            "umbrella bootstrap must not be an error: {:?}",
            resp
        );
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["workspace_mode"], "multi_repo");
        assert_eq!(
            parsed["umbrella_root"].as_str().unwrap_or(""),
            display_path(&umbrella_canon)
        );
        assert!(parsed["active_project_root"].is_null());
        let repos = parsed["discovered_repos"].as_array().unwrap();
        let names: Vec<&str> = repos
            .iter()
            .map(|r| r["name"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(names, vec!["repo_a", "repo_b"]);
        assert_eq!(repos[0]["has_memory"], true);
        assert_eq!(repos[0]["has_knowledge"], true);
        assert_eq!(repos[1]["has_memory"], false);
        assert_eq!(repos[1]["has_knowledge"], false);
        assert!(!f.umbrella.join("memory").exists());
        assert!(!f.umbrella.join(".memguard").exists());
        assert!(!f.repo_a.join(".memguard").exists());
        assert!(!f.repo_b.join("memory").exists());
        assert!(!f.repo_b.join(".memguard").exists());
        assert!(!server.session.lock().await.bootstrapped);

        // 2) runtime_commit_event without project_root → structured error, no writes.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_commit_event",
                "arguments": {
                    "event_type": "TaskCreated",
                    "payload": {"id": "TASK-001", "description": "should not write"}
                }
            })))
            .await
            .unwrap();
        assert_eq!(resp["isError"], true);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["error"], "multi_repo_target_required");
        assert_eq!(parsed["workspace_mode"], "multi_repo");
        assert_eq!(
            parsed["umbrella_root"].as_str().unwrap_or(""),
            display_path(&umbrella_canon)
        );
        assert!(parsed["discovered_repos"].as_array().is_some());
        assert!(parsed["hint"].is_string());
        assert!(!f.umbrella.join("memory").exists());
        assert!(!f.umbrella.join(".memguard").exists());
        assert!(!f.repo_a.join(".memguard").exists());
        assert!(!f.repo_b.join("memory").exists());

        // 3) runtime_bootstrap({"project_root": repo_a}) initializes only repo_a.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {"project_root": f.repo_a.display().to_string()}
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["memory_initialized"], true);
        assert_eq!(parsed["workspace_mode"], "multi_repo");
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_a_canon)
        );
        assert!(f.repo_a.join(".memguard").exists());
        assert!(!f.repo_b.join("memory").exists());
        assert!(!f.repo_b.join(".memguard").exists());
        assert!(!f.umbrella.join("memory").exists());

        // 4) runtime_query_memory on uninitialized repo_b → memory_initialized=false, no writes.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_query_memory",
                "arguments": {
                    "project_root": f.repo_b.display().to_string(),
                    "query_intent": "database"
                }
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["memory_initialized"], false);
        assert_eq!(parsed["total"], 0);
        assert_eq!(parsed["results"], serde_json::json!([]));
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_b_canon)
        );
        assert!(!f.repo_b.join("memory").exists());
        assert!(!f.repo_b.join(".memguard").exists());

        // 5) runtime_task_lookup on uninitialized repo_b → no writes.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_task_lookup",
                "arguments": {
                    "project_root": f.repo_b.display().to_string(),
                    "task_id": "TASK-001"
                }
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["found"], false);
        assert_eq!(parsed["memory_initialized"], false);
        assert_eq!(
            parsed["message"],
            "Memory not initialized for this repository yet"
        );
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_b_canon)
        );
        assert!(!f.repo_b.join("memory").exists());
        assert!(!f.repo_b.join(".memguard").exists());

        // 6) runtime_bootstrap(create_if_missing=false) on uninitialized repo_b → empty summary, no writes.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {
                    "project_root": f.repo_b.display().to_string(),
                    "create_if_missing": false
                }
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["memory_initialized"], false);
        assert_eq!(parsed["adr_count"], 0);
        assert_eq!(parsed["trap_count"], 0);
        assert_eq!(parsed["active_tasks"], serde_json::json!([]));
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_b_canon)
        );
        assert!(!f.repo_b.join("memory").exists());
        assert!(!f.repo_b.join(".memguard").exists());

        // Active root stayed repo_a throughout read-only repo_b checks.
        assert_eq!(
            *server.state_manager.project_root.read().await,
            repo_a_canon
        );
    }

    #[tokio::test]
    async fn test_upward_discovery_stops_at_umbrella_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let umbrella = tmp.path().join("work");
        // Stale markers on the umbrella parent must never be attached.
        std::fs::create_dir_all(umbrella.join(".memguard")).unwrap();
        std::fs::create_dir_all(umbrella.join("memory")).unwrap();
        std::fs::write(umbrella.join("memory/context.md"), "stale").unwrap();

        // Sibling git repo makes `umbrella` an umbrella directory.
        let sibling = umbrella.join("sibling");
        std::fs::create_dir_all(sibling.join(".git")).unwrap();

        // New, un-initialized project nested under the umbrella.
        let newproj = umbrella.join("newproj");
        let sub = newproj.join("src");
        std::fs::create_dir_all(&sub).unwrap();

        assert!(is_umbrella_dir(&umbrella));
        assert_eq!(discover_project_root(&sub), None);

        let sm = StateManager::new(sub.clone());
        let server = McpServer::new(Arc::new(sm));
        let err = server.ensure_bootstrapped(None).await.unwrap_err();
        assert!(
            err.to_string().contains("Cannot determine project root"),
            "unexpected error: {}",
            err
        );
        assert!(!newproj.join("memory").exists());
        assert!(!newproj.join(".memguard").exists());
        assert!(!sub.join("memory").exists());
        assert!(!sub.join(".memguard").exists());
    }

    #[tokio::test]
    async fn test_explicit_project_root_switches_between_repos_without_crosstalk() {
        let f = make_umbrella_fixture();
        let server = umbrella_server(&f).await;
        let repo_a = f.repo_a.display().to_string();
        let repo_b = f.repo_b.display().to_string();
        let repo_a_canon = f.repo_a.canonicalize().unwrap();
        let repo_b_canon = f.repo_b.canonicalize().unwrap();

        // Bootstrap repo_a and commit an ADR.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {"project_root": repo_a}
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        assert_eq!(
            parse_tool_json(&resp)["project_root"].as_str().unwrap_or(""),
            display_path(&repo_a_canon)
        );

        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_commit_event",
                "arguments": {
                    "project_root": repo_a,
                    "event_type": "AdrCommitted",
                    "payload": {
                        "id": "ADR-001",
                        "title": "Use SQLite for local cache",
                        "status": "Accepted",
                        "context": "need embedded cache",
                        "decision": "adopt sqlite",
                        "tags": ["database"]
                    }
                }
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "commit failed: {:?}", resp);
        let commit_text = resp["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            commit_text.contains("Event successfully committed to runtime state (project_root:"),
            "commit text should include project_root: {}",
            commit_text
        );

        // Query repo_a sees the ADR.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_query_memory",
                "arguments": {"project_root": repo_a, "query_intent": "sqlite"}
            })))
            .await
            .unwrap();
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["total"], 1, "repo_a should recall its ADR: {}", parsed);
        assert_eq!(parsed["memory_initialized"], true);
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_a_canon)
        );

        // Bootstrap repo_b (switches, flushing repo_a to disk).
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_bootstrap",
                "arguments": {"project_root": repo_b}
            })))
            .await
            .unwrap();
        assert!(resp.get("isError").is_none(), "{:?}", resp);
        let parsed = parse_tool_json(&resp);
        assert_eq!(parsed["memory_initialized"], true);
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_b_canon)
        );

        // Query repo_b does not see repo_a's ADR.
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_query_memory",
                "arguments": {"project_root": repo_b, "query_intent": "sqlite"}
            })))
            .await
            .unwrap();
        let parsed = parse_tool_json(&resp);
        assert_eq!(
            parsed["total"], 0,
            "repo_b must not see repo_a memory: {}",
            parsed
        );
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_b_canon)
        );

        // Switching back to repo_a still recalls ADR-001 (persisted on switch).
        let resp = server
            .handle_tools_call(Some(serde_json::json!({
                "name": "runtime_query_memory",
                "arguments": {"project_root": repo_a, "query_intent": "sqlite"}
            })))
            .await
            .unwrap();
        let parsed = parse_tool_json(&resp);
        assert_eq!(
            parsed["total"], 1,
            "repo_a ADR should persist and be recalled: {}",
            parsed
        );
        assert_eq!(
            parsed["project_root"].as_str().unwrap_or(""),
            display_path(&repo_a_canon)
        );
        assert_eq!(*server.state_manager.project_root.read().await, repo_a_canon);

        // Raw disk check: repo_b memory must stay clean.
        let b_decisions =
            std::fs::read_to_string(f.repo_b.join("memory/decisions.md")).unwrap_or_default();
        assert!(
            !b_decisions.contains("SQLite"),
            "repo_b memory was contaminated: {}",
            b_decisions
        );
        let a_decisions =
            std::fs::read_to_string(f.repo_a.join("memory/decisions.md")).unwrap_or_default();
        assert!(
            a_decisions.contains("SQLite"),
            "repo_a decisions.md missing ADR: {}",
            a_decisions
        );
    }
}
