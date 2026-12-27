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

        // Bootstrap is deferred to `handle_initialize()` —the MCP client
        // sends its workspace root in the initialize request, which is the
        // authoritative project path.  Starting with CWD avoids heuristic
        // guesswork that could find the wrong project.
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
            "instructions": "MemGuard project-memory MCP server. Load the memguard skill (SOP) and call runtime_bootstrap at session start; use runtime_query_memory before architectural decisions and runtime_commit_event after decisions, task changes, or traps. Never edit memory/*.md directly."
        }))
    }

    /// Resolve the project root and load state on first tool use.
    ///
    /// Root precedence:
    /// 1. explicit `project_root` argument on `runtime_bootstrap`
    /// 2. workspace root supplied by the MCP client during `initialize`
    /// 3. `MEMGUARD_PROJECT_ROOT` environment override
    /// 4. startup root/cwd if it contains a project marker
    /// 5. nearest ancestor of the startup root containing a project marker
    ///
    /// If none of these yields a directory with a project marker, the call
    /// fails instead of creating `memory/` in an unrelated directory.
    async fn ensure_bootstrapped(
        &self,
        explicit_root: Option<PathBuf>,
    ) -> Result<(), McpError> {
        let mut session = self.session.lock().await;
        if session.bootstrapped {
            return Ok(());
        }

        let current = self.state_manager.project_root.read().await.clone();
        let env_override = std::env::var("MEMGUARD_PROJECT_ROOT")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);

        let target = if let Some(root) = explicit_root {
            canonical_dir(&root, "project_root argument")?
        } else if let Some(root) = session.workspace_root.clone() {
            canonical_dir(&root, "MCP workspace root")?
        } else if env_override {
            canonical_dir(&current, "MEMGUARD_PROJECT_ROOT")?
        } else if !is_home_dir(&current) && has_project_marker(&current) {
            canonical_dir(&current, "startup root")?
        } else if let Some(found) = discover_project_root(&current) {
            canonical_dir(&found, "discovered project root")?
        } else {
            return Err(McpError::Internal(format!(
                "Cannot determine project root from '{}': no .git, memory/context.md, .memguard/, .kilo/kilo.jsonc or kilo.jsonc found (home directory is never treated as a project root). Set MEMGUARD_PROJECT_ROOT, pass project_root to runtime_bootstrap, or open the project folder in your IDE.",
                current.display()
            )));
        };

        eprintln!(
            "[memguard] Resolving project root: {} (startup root was {})",
            target.display(),
            current.display()
        );

        let result = if target != current {
            self.state_manager.switch_project(target.clone()).await
        } else {
            self.state_manager.bootstrap().await
        };
        result.map_err(|e| {
            McpError::Internal(format!(
                "Failed to initialize project root '{}': {}",
                target.display(),
                e
            ))
        })?;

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
                                "description": "Optional absolute path to the project root directory. If provided, memguard will switch to this project's memory context."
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

        // A `runtime_bootstrap` call may carry an explicit project_root to
        // correct a bad default root; honor it during lazy bootstrap too.
        let explicit_root = if tool_name == "runtime_bootstrap" {
            arguments
                .get("project_root")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
        } else {
            None
        };
        self.ensure_bootstrapped(explicit_root).await?;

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
        // Optional project switch.
        if let Some(root_str) = args.get("project_root").and_then(|v| v.as_str()) {
            let new_root = PathBuf::from(root_str)
                .canonicalize()
                .map_err(|e| {
                    McpError::InvalidParams(format!(
                        "Invalid project_root path '{}': {}",
                        root_str, e
                    ))
                })?;
            eprintln!(
                "[memguard] runtime_bootstrap switching to project: {}",
                new_root.display()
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

        let project_root = self.state_manager.project_root.read().await.clone();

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
        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&serde_json::json!({
                    "current_phase": state.current_phase,
                    "constraints": state.constraints,
                    "latest_adr": latest_adr,
                    "adr_count": adr_count,
                    "trap_count": trap_count,
                    "memory_health": health,
                    "active_tasks": tasks,
                    "project_root": display_path(&project_root),
                    "memguard_version": env!("CARGO_PKG_VERSION"),
                    "schema_version": "1",
                })).unwrap_or_default()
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
            Ok(()) => Ok(serde_json::json!({
                "content": [{
                    "type": "text",
                    "text": "Event successfully committed to runtime state."
                }]
            })),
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

        Ok(serde_json::json!({
            "content": [{
                "type": "text",
                "text": serde_json::to_string_pretty(&serde_json::json!({
                    "query": query,
                    "results": items,
                    "total": items.len(),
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
            })
        } else {
            serde_json::json!({
                "found": false,
                "id": task_id,
                "message": "Task has never been created",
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
/// version is echoed when supported; otherwise we fall back to the oldest
/// (most widely supported) version.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18"];

fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) if SUPPORTED_PROTOCOL_VERSIONS.contains(&v) => {
            SUPPORTED_PROTOCOL_VERSIONS
                .iter()
                .find(|s| **s == v)
                .copied()
                .unwrap_or("2024-11-05")
        }
        _ => "2024-11-05",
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

fn is_home_dir(dir: &Path) -> bool {
    let Some(home) = home_dir() else {
        return false;
    };
    let home = home.canonicalize().unwrap_or(home);
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    dir == home
}

/// Walk upward from `start` to find the nearest directory containing a
/// project marker.  The user's home directory and its ancestors (including
/// the filesystem root) are never candidates: a stray `~/memory` from an old
/// experiment must not turn global MCP hosts (whose CWD is often `$HOME`)
/// into bogus project roots.
fn discover_project_root(start: &Path) -> Option<PathBuf> {
    let home = home_dir().and_then(|h| h.canonicalize().ok());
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
        if has_project_marker(dir) {
            return Some(dir_canon);
        }
    }
    None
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
        assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(Some("2099-01-01")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(None), "2024-11-05");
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
}
