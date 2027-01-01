//! Environment-driven configuration and write audit logging.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use serde::Serialize;

use crate::error::{Error, Result};

/// Default maximum serialized result length in characters.
pub const DEFAULT_MAX_RESULT_CHARS: usize = 24_000;
/// Default QuickJS execution timeout in milliseconds.
pub const DEFAULT_EXECUTE_TIMEOUT_MS: u64 = 30_000;
/// Default QuickJS memory limit in megabytes.
pub const DEFAULT_SANDBOX_MEMORY_MB: usize = 64;
/// Maximum allowed JavaScript source size in bytes (64 KiB).
pub const MAX_CODE_BYTES: usize = 64 * 1024;
/// Default maximum backend operations per `execute` call.
pub const DEFAULT_MAX_BACKEND_CALLS: usize = 200;
/// Default maximum write operations per `execute` call.
pub const DEFAULT_MAX_WRITES_PER_EXEC: usize = 50;

/// Runtime configuration loaded from environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// Path to Firebase / Google Cloud service-account JSON key file.
    pub credentials_path: Option<PathBuf>,
    /// Optional project ID override (`ROSARY_FIREBASE_PROJECT_ID`).
    pub project_id_override: Option<String>,
    /// Whether mutating operations are permitted (`ROSARY_ALLOW_WRITES`).
    pub allow_writes: bool,
    /// Maximum characters in the returned JSON result field (`ROSARY_MAX_RESULT_CHARS`).
    pub max_result_chars: usize,
    /// Wall-clock timeout per `execute` / `search` call (`ROSARY_EXECUTE_TIMEOUT_MS`).
    pub execute_timeout_ms: u64,
    /// QuickJS memory limit in megabytes (`ROSARY_SANDBOX_MEMORY_MB`).
    pub sandbox_memory_mb: usize,
    /// Optional JSONL audit log path for write operations (`ROSARY_AUDIT_LOG`).
    pub audit_log_path: Option<PathBuf>,
    /// Maximum backend calls per execution.
    pub max_backend_calls: usize,
    /// Maximum write calls per execution.
    pub max_writes_per_exec: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            credentials_path: None,
            project_id_override: None,
            allow_writes: false,
            max_result_chars: DEFAULT_MAX_RESULT_CHARS,
            execute_timeout_ms: DEFAULT_EXECUTE_TIMEOUT_MS,
            sandbox_memory_mb: DEFAULT_SANDBOX_MEMORY_MB,
            audit_log_path: None,
            max_backend_calls: DEFAULT_MAX_BACKEND_CALLS,
            max_writes_per_exec: DEFAULT_MAX_WRITES_PER_EXEC,
        }
    }
}

impl Config {
    /// Load configuration from the current process environment.
    pub fn from_env() -> Result<Self> {
        let credentials_path = env_non_empty("ROSARY_FIREBASE_CREDENTIALS")
            .or_else(|| env_non_empty("GOOGLE_APPLICATION_CREDENTIALS"))
            .map(PathBuf::from);

        let project_id_override = env_non_empty("ROSARY_FIREBASE_PROJECT_ID");
        let allow_writes = parse_bool_env("ROSARY_ALLOW_WRITES", false)?;
        let max_result_chars =
            parse_usize_env("ROSARY_MAX_RESULT_CHARS", DEFAULT_MAX_RESULT_CHARS, 256)?;
        let execute_timeout_ms =
            parse_u64_env("ROSARY_EXECUTE_TIMEOUT_MS", DEFAULT_EXECUTE_TIMEOUT_MS, 100)?;
        let sandbox_memory_mb =
            parse_usize_env("ROSARY_SANDBOX_MEMORY_MB", DEFAULT_SANDBOX_MEMORY_MB, 4)?;
        let audit_log_path = env_non_empty("ROSARY_AUDIT_LOG").map(PathBuf::from);

        Ok(Self {
            credentials_path,
            project_id_override,
            allow_writes,
            max_result_chars,
            execute_timeout_ms,
            sandbox_memory_mb,
            audit_log_path,
            max_backend_calls: DEFAULT_MAX_BACKEND_CALLS,
            max_writes_per_exec: DEFAULT_MAX_WRITES_PER_EXEC,
        })
    }

    /// Require that a credentials path is configured and return it.
    pub fn require_credentials_path(&self) -> Result<&Path> {
        self.credentials_path.as_deref().ok_or_else(|| {
            Error::Config(
                "missing credentials path: set ROSARY_FIREBASE_CREDENTIALS or GOOGLE_APPLICATION_CREDENTIALS"
                    .to_string(),
            )
        })
    }
}

/// Structured audit record written as one JSON line per write operation.
///
/// Never contains customer PII, payloads, or secrets.
#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry<'a> {
    /// RFC3339 UTC timestamp.
    pub timestamp: String,
    /// Operation name (e.g. `setStock`, `createOrder`).
    pub op: &'a str,
    /// Target document or resource identifier.
    pub target: &'a str,
    /// Whether the operation ran in dry-run mode.
    pub dry_run: bool,
}

/// Thread-safe append-only JSONL audit logger for write operations.
#[derive(Clone, Default)]
pub struct AuditLogger {
    path: Option<Arc<PathBuf>>,
    lock: Arc<Mutex<()>>,
}

impl AuditLogger {
    /// Create a logger writing to `path` if `Some`, or a no-op logger if `None`.
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path: path.map(Arc::new),
            lock: Arc::new(Mutex::new(())),
        }
    }

    /// Append a single audit entry. Errors are logged to stderr and do not leak PII.
    pub fn record(&self, op: &str, target: &str, dry_run: bool) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let entry = AuditEntry {
            timestamp: Utc::now().to_rfc3339(),
            op,
            target,
            dry_run,
        };
        let Ok(mut line) = serde_json::to_string(&entry) else {
            return;
        };
        line.push('\n');

        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let open_result = OpenOptions::new().create(true).append(true).open(path);
        match open_result {
            Ok(mut file) => {
                if let Err(err) = file.write_all(line.as_bytes()) {
                    eprintln!("warning: failed to write audit log entry: {err}");
                }
            }
            Err(err) => {
                eprintln!("warning: failed to open audit log file: {err}");
            }
        }
    }
}

/// Warn on stderr if a credential file is readable/writable by group or others on Unix.
pub fn warn_if_insecure_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode();
            if mode & 0o077 != 0 {
                eprintln!(
                    "warning: credential file permissions are {:o} (group/other accessible); recommend `chmod 600`",
                    mode & 0o777
                );
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_bool_env(key: &str, default: bool) -> Result<bool> {
    match env_non_empty(key) {
        None => Ok(default),
        Some(val) => match val.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            _ => Err(Error::Config(format!(
                "invalid boolean for {key}: expected 1/true or 0/false"
            ))),
        },
    }
}

fn parse_usize_env(key: &str, default: usize, min: usize) -> Result<usize> {
    match env_non_empty(key) {
        None => Ok(default),
        Some(val) => {
            let n = val
                .parse::<usize>()
                .map_err(|_| Error::Config(format!("invalid integer for {key}")))?;
            if n < min {
                return Err(Error::Config(format!("{key} must be >= {min}")));
            }
            Ok(n)
        }
    }
}

fn parse_u64_env(key: &str, default: u64, min: u64) -> Result<u64> {
    match env_non_empty(key) {
        None => Ok(default),
        Some(val) => {
            let n = val
                .parse::<u64>()
                .map_err(|_| Error::Config(format!("invalid integer for {key}")))?;
            if n < min {
                return Err(Error::Config(format!("{key} must be >= {min}")));
            }
            Ok(n)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_read_only() {
        let cfg = Config::default();
        assert!(!cfg.allow_writes);
        assert_eq!(cfg.max_result_chars, 24_000);
        assert_eq!(cfg.execute_timeout_ms, 30_000);
        assert_eq!(cfg.sandbox_memory_mb, 64);
    }

    #[test]
    fn audit_logger_writes_jsonl_without_pii() {
        let tmp = std::env::temp_dir().join(format!(
            "rosary_audit_test_{}_{}.jsonl",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let logger = AuditLogger::new(Some(tmp.clone()));
        logger.record("setStock", "42", true);
        let content = std::fs::read_to_string(&tmp).expect("audit log should exist");
        let _ = std::fs::remove_file(&tmp);

        let v: serde_json::Value =
            serde_json::from_str(content.trim()).expect("valid JSONL audit entry");
        assert_eq!(v["op"], "setStock");
        assert_eq!(v["target"], "42");
        assert_eq!(v["dry_run"], true);
        assert!(v["timestamp"].is_string());
    }
}
