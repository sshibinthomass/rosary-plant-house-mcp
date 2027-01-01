//! CLI entry point for `rosary-plant-house-mcp`.

use std::env;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::json;

use rosary_plant_house_mcp::api::{ExecutionGuard, RosaryApi};
use rosary_plant_house_mcp::config::{AuditLogger, Config};
use rosary_plant_house_mcp::error::{Error, Result};
use rosary_plant_house_mcp::firestore::FirestoreRestClient;
use rosary_plant_house_mcp::mcp::McpServer;
use rosary_plant_house_mcp::sandbox::{run_execute, run_search, ExecuteOptions};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("serve");

    match cmd {
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        "-V" | "--version" | "version" => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "print-config" => {
            print_mcp_config();
            Ok(())
        }
        "search" => cmd_search(&args[1..]),
        "exec" => cmd_exec(&args[1..]),
        "check" => cmd_check(),
        "serve" => cmd_serve(),
        other => Err(Error::Config(format!(
            "unknown command `{other}` (run with --help for usage)"
        ))),
    }
}

fn load_client(config: &Config) -> Result<Arc<FirestoreRestClient>> {
    let creds = config.require_credentials_path()?;
    let client =
        FirestoreRestClient::from_credentials_file(creds, config.project_id_override.as_deref())?;
    Ok(Arc::new(client))
}

fn cmd_serve() -> Result<()> {
    let config = Config::from_env()?;
    let client = load_client(&config)?;
    eprintln!(
        "{} v{} starting on stdio (project={}, writes_enabled={})",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        rosary_plant_house_mcp::firestore::FirestoreBackend::project_id(client.as_ref()),
        config.allow_writes
    );
    let server = McpServer::new(client, config);
    server.serve_stdio().map_err(Error::Io)
}

fn cmd_check() -> Result<()> {
    let config = Config::from_env()?;
    let client = load_client(&config)?;
    let guard = ExecutionGuard::new(
        config.allow_writes,
        true,
        config.max_backend_calls,
        config.max_writes_per_exec,
        AuditLogger::default(),
    );
    let api = RosaryApi::new(client, guard);
    let stats = api.stats()?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": true,
            "projectId": stats["projectId"],
            "writesEnabled": stats["writesEnabled"],
            "products": stats["products"],
            "orders": {
                "total": stats["orders"]["total"],
                "byStatus": stats["orders"]["byStatus"]
            },
            "limited": stats["limited"]
        }))?
    );
    Ok(())
}

fn cmd_search(args: &[String]) -> Result<()> {
    let config = Config::from_env()?;
    let mut query: Option<String> = None;
    let mut code: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--query" | "-q" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| Error::Config("--query requires a value".into()))?;
                query = Some(val.clone());
            }
            "--help" | "-h" => {
                println!("Usage: rosary-plant-house-mcp search [--query <text> | '<js code>']");
                return Ok(());
            }
            other => {
                if code.is_some() {
                    return Err(Error::Config(format!("unexpected argument: {other}")));
                }
                code = Some(other.to_string());
            }
        }
        i += 1;
    }

    let out = run_search(&config, code.as_deref(), query.as_deref())?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn cmd_exec(args: &[String]) -> Result<()> {
    let config = Config::from_env()?;
    let mut code: Option<String> = None;
    let mut file: Option<String> = None;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--file" | "-f" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| Error::Config("--file requires a path".into()))?;
                file = Some(path.clone());
            }
            "--help" | "-h" => {
                println!(
                    "Usage: rosary-plant-house-mcp exec ('<js code>' | --file <path>) [--dry-run]"
                );
                return Ok(());
            }
            other => {
                if code.is_some() {
                    return Err(Error::Config(format!("unexpected argument: {other}")));
                }
                code = Some(other.to_string());
            }
        }
        i += 1;
    }

    let script = match (code, file) {
        (Some(_), Some(_)) => {
            return Err(Error::Config(
                "pass either inline JS code or --file, not both".into(),
            ));
        }
        (Some(c), None) => c,
        (None, Some(path)) => std::fs::read_to_string(&path).map_err(|err| {
            Error::Config(format!(
                "failed to read script file '{path}': {}",
                err.kind()
            ))
        })?,
        (None, None) => {
            return Err(Error::Config(
                "exec requires inline JS code or --file <path>".into(),
            ));
        }
    };

    let client = load_client(&config)?;
    let audit = AuditLogger::new(config.audit_log_path.clone());
    let out = run_execute(
        client,
        &config,
        audit,
        &script,
        ExecuteOptions {
            dry_run,
            max_result_chars: None,
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn print_mcp_config() {
    let snippet = json!({
        "mcpServers": {
            "rosary-plant-house": {
                "command": "rosary-plant-house-mcp",
                "args": ["serve"],
                "env": {
                    "ROSARY_FIREBASE_CREDENTIALS": "/absolute/path/to/firebase-adminsdk-key.json",
                    "ROSARY_ALLOW_WRITES": "false",
                    "ROSARY_MAX_RESULT_CHARS": "24000",
                    "ROSARY_EXECUTE_TIMEOUT_MS": "30000",
                    "ROSARY_SANDBOX_MEMORY_MB": "64"
                }
            }
        }
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&snippet).unwrap_or_default()
    );
}

fn print_help() {
    println!(
        "{name} {version} — MCP 2.0 code-mode server for Rosary Plant House Firestore

USAGE:
  {name} [serve]                              Run MCP JSON-RPC 2.0 server over stdio (default)
  {name} check                                Verify credentials, connectivity, and counts
  {name} search --query <keywords>            Keyword search over the rosary API catalog
  {name} search '<js code>'                   Filter global `spec` inside QuickJS sandbox
  {name} exec '<js code>' [--dry-run]         Run JS against rosary.* inside QuickJS sandbox
  {name} exec --file <script.js> [--dry-run]  Run JS file against rosary.* inside sandbox
  {name} print-config                         Print MCP client JSON config snippet
  {name} --help | --version

ENVIRONMENT:
  ROSARY_FIREBASE_CREDENTIALS     Path to service-account JSON key (fallback: GOOGLE_APPLICATION_CREDENTIALS)
  ROSARY_FIREBASE_PROJECT_ID      Optional override for Firebase project ID
  ROSARY_ALLOW_WRITES             Set to 1 or true to enable writes (default: false / read-only)
  ROSARY_MAX_RESULT_CHARS         Max result JSON chars returned (default: 24000)
  ROSARY_EXECUTE_TIMEOUT_MS       QuickJS wall-clock timeout ms (default: 30000)
  ROSARY_SANDBOX_MEMORY_MB        QuickJS memory limit MB (default: 64)
  ROSARY_AUDIT_LOG                Optional JSONL file path for write audit entries (no PII/secrets)",
        name = env!("CARGO_PKG_NAME"),
        version = env!("CARGO_PKG_VERSION"),
    );
}
