//! Newline-delimited JSON-RPC 2.0 MCP stdio server exposing exactly two tools: `search` and `execute`.

use std::io::{BufRead, Write};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::{AuditLogger, Config};
use crate::firestore::FirestoreBackend;
use crate::sandbox::{run_execute, run_search, ExecuteOptions};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

const SERVER_INSTRUCTIONS: &str = "MCP 2.0 code-mode server for Rosary Plant House Firestore. \
Use `search` to discover operations in the `rosary` API, then use `execute` to run JavaScript \
in a sandboxed QuickJS runtime against `rosary.*` and return only the data you need. \
Writes are gated by ROSARY_ALLOW_WRITES and support dry_run: true.";

/// MCP JSON-RPC 2.0 server backed by a [`FirestoreBackend`].
pub struct McpServer<B: FirestoreBackend + ?Sized> {
    backend: Arc<B>,
    config: Config,
    audit: AuditLogger,
}

impl<B: FirestoreBackend + ?Sized + 'static> McpServer<B> {
    /// Construct a new MCP server.
    pub fn new(backend: Arc<B>, config: Config) -> Self {
        let audit = AuditLogger::new(config.audit_log_path.clone());
        Self {
            backend,
            config,
            audit,
        }
    }

    /// Run the synchronous stdio loop until EOF. Logs go to stderr only.
    pub fn serve_stdio(&self) -> std::io::Result<()> {
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = stdin.lock();
        let mut writer = stdout.lock();
        let mut line = String::new();

        loop {
            line.clear();
            let bytes = reader.read_line(&mut line)?;
            if bytes == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(resp) = self.handle_message(trimmed) {
                writer.write_all(resp.as_bytes())?;
                writer.write_all(b"\n")?;
                writer.flush()?;
            }
        }
        Ok(())
    }

    /// Handle a single JSON-RPC 2.0 message line. Returns `None` for notifications.
    pub fn handle_message(&self, line: &str) -> Option<String> {
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => {
                return Some(
                    json_rpc_error(Value::Null, -32700, "Parse error: invalid JSON").to_string(),
                );
            }
        };

        let Some(obj) = msg.as_object() else {
            return Some(
                json_rpc_error(Value::Null, -32600, "Invalid Request: expected JSON object")
                    .to_string(),
            );
        };

        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            let id = obj.get("id").cloned().unwrap_or(Value::Null);
            return Some(
                json_rpc_error(id, -32600, "Invalid Request: jsonrpc must be '2.0'").to_string(),
            );
        }

        let method = match obj.get("method").and_then(Value::as_str) {
            Some(m) => m,
            None => {
                let id = obj.get("id").cloned().unwrap_or(Value::Null);
                return Some(
                    json_rpc_error(id, -32600, "Invalid Request: missing method").to_string(),
                );
            }
        };

        let id = obj.get("id").cloned();
        let params = obj.get("params");

        // Notifications carry no `id` and expect no response.
        if id.is_none() || method == "notifications/initialized" {
            return None;
        }
        let req_id = id.unwrap_or(Value::Null);

        let response = match method {
            "initialize" => self.handle_initialize(req_id, params),
            "ping" => json_rpc_result(req_id, json!({})),
            "tools/list" => self.handle_tools_list(req_id),
            "tools/call" => self.handle_tools_call(req_id, params),
            _ => json_rpc_error(req_id, -32601, &format!("Method not found: {method}")),
        };

        Some(response.to_string())
    }

    fn handle_initialize(&self, id: Value, params: Option<&Value>) -> Value {
        let requested = params
            .and_then(|p| p.get("protocolVersion"))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL_VERSION);
        let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
            requested
        } else {
            DEFAULT_PROTOCOL_VERSION
        };

        json_rpc_result(
            id,
            json!({
                "protocolVersion": negotiated,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": env!("CARGO_PKG_NAME"),
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": SERVER_INSTRUCTIONS
            }),
        )
    }

    fn handle_tools_list(&self, id: Value) -> Value {
        let tools = json!([
            {
                "name": "search",
                "description": "Search the `rosary` API operation catalog before calling execute. Pass either `query` (keywords) or `code` (async JS body filtering global `spec`). Example: `return spec.filter(op => op.name.includes('stock'))`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "Async JS function body filtering global `spec` array of {name,signature,description,write,params,returns,example}."
                        },
                        "query": {
                            "type": "string",
                            "description": "Space-separated keyword filter over operation names and descriptions."
                        }
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "execute",
                "description": "Run JavaScript (async function body) in a sandboxed QuickJS runtime with global `rosary` API and `console.log`. Returns `{result,logs,mutations,truncated}`. Examples: `return await rosary.stats();` or `return (await rosary.orders({status:'pending'})).map(o => ({orderId:o.orderId,total:o.totalAmount}));`.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "code": {
                            "type": "string",
                            "description": "Async JS function body using `rosary.*` methods and returning only the needed JSON value."
                        },
                        "dry_run": {
                            "type": "boolean",
                            "description": "Simulate write operations without modifying Firestore and return planned changes."
                        },
                        "max_result_chars": {
                            "type": "integer",
                            "description": "Optional character cap for the returned `result` JSON (bounded by server max)."
                        }
                    },
                    "required": ["code"],
                    "additionalProperties": false
                }
            }
        ]);

        json_rpc_result(id, json!({ "tools": tools }))
    }

    fn handle_tools_call(&self, id: Value, params: Option<&Value>) -> Value {
        let Some(p) = params.and_then(Value::as_object) else {
            return json_rpc_error(id, -32602, "Invalid params: expected object");
        };
        let Some(name) = p.get("name").and_then(Value::as_str) else {
            return json_rpc_error(id, -32602, "Invalid params: missing tool name");
        };
        let args = p.get("arguments").and_then(Value::as_object);

        match name {
            "search" => {
                let code = args.and_then(|a| a.get("code")).and_then(Value::as_str);
                let query = args.and_then(|a| a.get("query")).and_then(Value::as_str);
                match run_search(&self.config, code, query) {
                    Ok(out) => tool_ok(id, serde_json::to_value(out).unwrap_or(Value::Null)),
                    Err(err) => tool_error(id, &err.to_string()),
                }
            }
            "execute" => {
                let Some(code) = args.and_then(|a| a.get("code")).and_then(Value::as_str) else {
                    return json_rpc_error(
                        id,
                        -32602,
                        "Invalid params: execute requires string `code`",
                    );
                };
                let dry_run = args
                    .and_then(|a| a.get("dry_run"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let max_result_chars = args
                    .and_then(|a| a.get("max_result_chars"))
                    .and_then(Value::as_u64)
                    .map(|n| n as usize);

                let opts = ExecuteOptions {
                    dry_run,
                    max_result_chars,
                };
                match run_execute(
                    Arc::clone(&self.backend),
                    &self.config,
                    self.audit.clone(),
                    code,
                    opts,
                ) {
                    Ok(out) => tool_ok(id, serde_json::to_value(out).unwrap_or(Value::Null)),
                    Err(err) => tool_error(id, &err.to_string()),
                }
            }
            other => json_rpc_error(id, -32602, &format!("Unknown tool: {other}")),
        }
    }
}

fn json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_ok(id: Value, payload: Value) -> Value {
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
    json_rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }),
    )
}

fn tool_error(id: Value, message: &str) -> Value {
    json_rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true
        }),
    )
}
