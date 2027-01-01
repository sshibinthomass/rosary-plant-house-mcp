//! Sandboxed QuickJS runtime for MCP 2.0 code-mode `search` and `execute` tools.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::function::Func;
use rquickjs::{CatchResultExt, CaughtError, Context, Promise, Runtime};
use serde::Serialize;
use serde_json::{json, Value};

use crate::api::{ExecutionGuard, MutationRecord, RosaryApi};
use crate::config::{AuditLogger, Config, MAX_CODE_BYTES};
use crate::error::{Error, Result};
use crate::firestore::FirestoreBackend;
use crate::spec::{all_specs, query_specs};

const MAX_STACK_BYTES: usize = 512 * 1024;
const MAX_INTERRUPT_STEPS: u64 = 5_000_000;
const MAX_LOG_LINES: usize = 100;
const MAX_LOG_CHARS: usize = 8_000;

/// Output envelope returned from `execute` (and `search`).
#[derive(Debug, Clone, Serialize)]
pub struct SandboxOutput {
    /// Returned value (or truncated string preview when `truncated` is `true`).
    pub result: Value,
    /// Captured `console.*` log lines (capped).
    pub logs: Vec<String>,
    /// Mutations performed or planned (in `dry_run` mode).
    pub mutations: Vec<MutationRecord>,
    /// `true` if `result` exceeded `max_result_chars` and was truncated.
    pub truncated: bool,
}

#[derive(Default)]
struct LogBuffer {
    lines: Vec<String>,
    total_chars: usize,
    capped: bool,
}

impl LogBuffer {
    fn push(&mut self, level: &str, msg: &str) {
        if self.lines.len() >= MAX_LOG_LINES || self.total_chars >= MAX_LOG_CHARS {
            if !self.capped {
                self.capped = true;
                self.lines.push("[logs truncated]".to_string());
            }
            return;
        }
        let line = if level == "log" {
            msg.to_string()
        } else {
            format!("[{level}] {msg}")
        };
        let remaining = MAX_LOG_CHARS.saturating_sub(self.total_chars);
        let clipped = truncate_str_chars(&line, remaining);
        self.total_chars += clipped.chars().count();
        self.lines.push(clipped);
    }

    fn into_vec(self) -> Vec<String> {
        self.lines
    }
}

/// Options for a single `execute` call.
#[derive(Debug, Clone, Default)]
pub struct ExecuteOptions {
    /// Simulate writes without mutating Firestore.
    pub dry_run: bool,
    /// Optional per-call override for max serialized result chars (cannot exceed server cap? allows smaller or up to 2x cap capped at 200k).
    pub max_result_chars: Option<usize>,
}

/// Run the `search` tool using either JS `code` (with global `spec`) or keyword `query`.
pub fn run_search(
    config: &Config,
    code: Option<&str>,
    query: Option<&str>,
) -> Result<SandboxOutput> {
    let max_chars = config.max_result_chars;

    if let Some(js) = code.map(str::trim).filter(|s| !s.is_empty()) {
        validate_code_size(js)?;
        let specs_json = serde_json::to_string(all_specs())?;
        let logs = Arc::new(Mutex::new(LogBuffer::default()));
        let rt = new_sandbox_runtime(config)?;
        let ctx = Context::full(&rt)
            .map_err(|e| Error::Sandbox(format!("failed to create QuickJS context: {e}")))?;

        let deadline = Instant::now() + Duration::from_millis(config.execute_timeout_ms);
        let timed_out = Arc::new(AtomicBool::new(false));
        let step_budget_hit = Arc::new(AtomicBool::new(false));
        install_interrupt_handler(
            &rt,
            deadline,
            Arc::clone(&timed_out),
            Arc::clone(&step_budget_hit),
        );

        let eval_result: Result<Value> = ctx.with(|ctx| {
            inject_console(&ctx, Arc::clone(&logs))?;
            let bootstrap = format!(
                r#"(() => {{
                    const data = JSON.parse({specs_literal});
                    for (const item of data) Object.freeze(item);
                    Object.freeze(data);
                    Object.defineProperty(globalThis, 'spec', {{
                        value: data, writable: false, enumerable: true, configurable: false
                    }});
                }})();"#,
                specs_literal = serde_json::to_string(&specs_json)?
            );
            ctx.eval::<(), _>(bootstrap.as_str())
                .catch(&ctx)
                .map_err(|e| map_caught_error("bootstrap", e))?;

            eval_async_body(&ctx, js, &timed_out, &step_budget_hit)
        });

        let captured_logs = logs.lock().unwrap_or_else(|e| e.into_inner()).lines.clone();
        let val = eval_result?;
        Ok(build_output(val, captured_logs, Vec::new(), max_chars))
    } else {
        let q = query.unwrap_or("");
        let hits = query_specs(q);
        let val = serde_json::to_value(hits)?;
        Ok(build_output(val, Vec::new(), Vec::new(), max_chars))
    }
}

/// Run agent-supplied JavaScript inside a fresh QuickJS sandbox against `rosary.*`.
pub fn run_execute<B: FirestoreBackend + ?Sized + 'static>(
    backend: Arc<B>,
    config: &Config,
    audit: AuditLogger,
    code: &str,
    opts: ExecuteOptions,
) -> Result<SandboxOutput> {
    validate_code_size(code)?;
    let max_chars = match opts.max_result_chars {
        Some(n) if n > 0 => n.min(config.max_result_chars.max(256)),
        _ => config.max_result_chars,
    };

    let guard = ExecutionGuard::new(
        config.allow_writes,
        opts.dry_run,
        config.max_backend_calls,
        config.max_writes_per_exec,
        audit,
    );
    let api = RosaryApi::new(backend, guard);
    let logs = Arc::new(Mutex::new(LogBuffer::default()));

    let rt = new_sandbox_runtime(config)?;
    let ctx = Context::full(&rt)
        .map_err(|e| Error::Sandbox(format!("failed to create QuickJS context: {e}")))?;

    let deadline = Instant::now() + Duration::from_millis(config.execute_timeout_ms);
    let timed_out = Arc::new(AtomicBool::new(false));
    let step_budget_hit = Arc::new(AtomicBool::new(false));
    install_interrupt_handler(
        &rt,
        deadline,
        Arc::clone(&timed_out),
        Arc::clone(&step_budget_hit),
    );

    let api_for_js = api.clone();
    let eval_result: Result<Value> = ctx.with(|ctx| {
        inject_console(&ctx, Arc::clone(&logs))?;

        let globals = ctx.globals();
        let dispatch = Func::from(move |method: String, args_json: String| -> String {
            dispatch_rosary_call(&api_for_js, &method, &args_json)
        });
        globals
            .set("__rosary_dispatch", dispatch)
            .map_err(|e| Error::Sandbox(format!("failed to bind dispatcher: {e}")))?;

        ctx.eval::<(), _>(ROSARY_BOOTSTRAP_JS)
            .catch(&ctx)
            .map_err(|e| map_caught_error("bootstrap", e))?;

        eval_async_body(&ctx, code, &timed_out, &step_budget_hit)
    });

    let mutations = api.mutations();
    let captured_logs = match Arc::try_unwrap(logs) {
        Ok(mutex) => mutex
            .into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_vec(),
        Err(arc) => arc.lock().unwrap_or_else(|e| e.into_inner()).lines.clone(),
    };

    let val = eval_result?;
    Ok(build_output(val, captured_logs, mutations, max_chars))
}

fn new_sandbox_runtime(config: &Config) -> Result<Runtime> {
    let rt = Runtime::new()
        .map_err(|e| Error::Sandbox(format!("failed to initialize QuickJS runtime: {e}")))?;
    let mem_bytes = config.sandbox_memory_mb.saturating_mul(1024 * 1024);
    rt.set_memory_limit(mem_bytes);
    rt.set_max_stack_size(MAX_STACK_BYTES);
    Ok(rt)
}

fn install_interrupt_handler(
    rt: &Runtime,
    deadline: Instant,
    timed_out: Arc<AtomicBool>,
    step_budget_hit: Arc<AtomicBool>,
) {
    let steps = Arc::new(AtomicU64::new(0));
    rt.set_interrupt_handler(Some(Box::new(move || {
        let count = steps.fetch_add(1, Ordering::Relaxed) + 1;
        if count > MAX_INTERRUPT_STEPS {
            step_budget_hit.store(true, Ordering::Relaxed);
            return true;
        }
        if Instant::now() >= deadline {
            timed_out.store(true, Ordering::Relaxed);
            return true;
        }
        false
    })));
}

fn inject_console<'js>(ctx: &rquickjs::Ctx<'js>, logs: Arc<Mutex<LogBuffer>>) -> Result<()> {
    let globals = ctx.globals();
    let log_fn = Func::from(move |level: String, msg: String| {
        let mut buf = logs.lock().unwrap_or_else(|e| e.into_inner());
        buf.push(&level, &msg);
    });
    globals
        .set("__rosary_log", log_fn)
        .map_err(|e| Error::Sandbox(format!("failed to bind logger: {e}")))?;
    ctx.eval::<(), _>(CONSOLE_BOOTSTRAP_JS)
        .catch(ctx)
        .map_err(|e| map_caught_error("console bootstrap", e))?;
    Ok(())
}

fn eval_async_body<'js>(
    ctx: &rquickjs::Ctx<'js>,
    code: &str,
    timed_out: &AtomicBool,
    step_budget_hit: &AtomicBool,
) -> Result<Value> {
    let wrapped = format!(
        r#"globalThis.__rosary_done = false;
globalThis.__rosary_ok = false;
globalThis.__rosary_out = "null";
globalThis.__rosary_err = "";
(async () => {{
{code}
}})().then(
  (v) => {{
    try {{
      globalThis.__rosary_out = (v === undefined) ? "null" : JSON.stringify(v);
      globalThis.__rosary_ok = true;
    }} catch (e) {{
      globalThis.__rosary_err = "return value is not JSON-serializable: " + String(e);
      globalThis.__rosary_ok = false;
    }}
    globalThis.__rosary_done = true;
  }},
  (e) => {{
    globalThis.__rosary_err = (e && e.message) ? String(e.message) : String(e);
    globalThis.__rosary_ok = false;
    globalThis.__rosary_done = true;
  }}
);"#
    );

    let promise: Promise<'js> = ctx.eval(wrapped.as_str()).catch(ctx).map_err(|err| {
        check_interrupt_or_error(
            timed_out,
            step_budget_hit,
            map_caught_error("JavaScript", err),
        )
    })?;

    if let Err(err) = promise.finish::<()>().catch(ctx) {
        return Err(check_interrupt_or_error(
            timed_out,
            step_budget_hit,
            map_caught_error("JavaScript", err),
        ));
    }

    if let Some(err) = check_interrupt(timed_out, step_budget_hit) {
        return Err(err);
    }

    let globals = ctx.globals();
    let done: bool = globals.get("__rosary_done").unwrap_or(false);
    if !done {
        return Err(Error::Sandbox(
            "execution did not settle (unresolved promise)".to_string(),
        ));
    }

    let ok: bool = globals.get("__rosary_ok").unwrap_or(false);
    if !ok {
        let msg: String = globals
            .get("__rosary_err")
            .unwrap_or_else(|_| "unknown JavaScript error".to_string());
        return Err(Error::Sandbox(msg));
    }

    let out_json: String = globals
        .get("__rosary_out")
        .unwrap_or_else(|_| "null".to_string());
    let val: Value = serde_json::from_str(&out_json)
        .map_err(|e| Error::Sandbox(format!("failed to decode script return JSON: {e}")))?;
    Ok(val)
}

fn dispatch_rosary_call<B: FirestoreBackend + ?Sized>(
    api: &RosaryApi<B>,
    method: &str,
    args_json: &str,
) -> String {
    let args: Vec<Value> = match serde_json::from_str(args_json) {
        Ok(Value::Array(arr)) => arr,
        Ok(_) => Vec::new(),
        Err(e) => {
            return json!({ "ok": false, "error": format!("invalid arguments JSON: {e}") })
                .to_string();
        }
    };

    let arg0 = args.first();
    let arg1 = args.get(1);

    let res: Result<Value> = match method {
        "stats" => api.stats(),
        "products" => api.products(arg0),
        "product" => match arg0 {
            Some(id) => api.product(id, arg1),
            None => Err(Error::Validation("product(id) requires an id".into())),
        },
        "checkStock" => match arg0 {
            Some(q) => api.check_stock(q),
            None => Err(Error::Validation(
                "checkStock(idOrSearch) requires an argument".into(),
            )),
        },
        "orders" => api.orders(arg0),
        "order" => match arg0 {
            Some(id) => api.order(id, arg1),
            None => Err(Error::Validation("order(id) requires an id".into())),
        },
        "limited" => api.limited(arg0),
        "settings" => api.settings(),
        "promoCodes" => api.promo_codes(),
        "checkoutAttempts" => api.checkout_attempts(arg0),
        "setStock" => match (arg0, arg1) {
            (Some(id), Some(input)) => api.set_stock(id, input),
            _ => Err(Error::Validation(
                "setStock(id, input) requires id and input object".into(),
            )),
        },
        "updateProduct" => match (arg0, arg1) {
            (Some(id), Some(patch)) => api.update_product(id, patch),
            _ => Err(Error::Validation(
                "updateProduct(id, patch) requires id and patch object".into(),
            )),
        },
        "createProduct" => match arg0 {
            Some(data) => api.create_product(data),
            None => Err(Error::Validation(
                "createProduct(data) requires data object".into(),
            )),
        },
        "deleteProduct" => match arg0 {
            Some(id) => api.delete_product(id, arg1),
            None => Err(Error::Validation(
                "deleteProduct(id, { confirm: true }) requires id".into(),
            )),
        },
        "createOrder" => match arg0 {
            Some(input) => api.create_order(input),
            None => Err(Error::Validation(
                "createOrder(input) requires input object".into(),
            )),
        },
        "updateOrderStatus" => match (arg0, arg1) {
            (Some(id), Some(status)) => api.update_order_status(id, status),
            _ => Err(Error::Validation(
                "updateOrderStatus(id, status) requires id and status".into(),
            )),
        },
        "updateOrder" => match (arg0, arg1) {
            (Some(id), Some(patch)) => api.update_order(id, patch),
            _ => Err(Error::Validation(
                "updateOrder(id, patch) requires id and patch object".into(),
            )),
        },
        "updateOrderItems" => match (arg0, arg1) {
            (Some(id), Some(items)) => api.update_order_items(id, items),
            _ => Err(Error::Validation(
                "updateOrderItems(id, items) requires id and items array".into(),
            )),
        },
        "archiveOrder" => match arg0 {
            Some(id) => api.archive_order(id),
            None => Err(Error::Validation("archiveOrder(id) requires id".into())),
        },
        "updateLimited" => match (arg0, arg1) {
            (Some(id), Some(patch)) => api.update_limited(id, patch),
            _ => Err(Error::Validation(
                "updateLimited(id, patch) requires id and patch object".into(),
            )),
        },
        "updateSettings" => match arg0 {
            Some(patch) => api.update_settings(patch),
            None => Err(Error::Validation(
                "updateSettings(patch) requires patch object".into(),
            )),
        },
        "upsertPromoCode" => match (arg0, arg1) {
            (Some(code), Some(data)) => api.upsert_promo_code(code, data),
            _ => Err(Error::Validation(
                "upsertPromoCode(code, data) requires code and data object".into(),
            )),
        },
        "deletePromoCode" => match arg0 {
            Some(code) => api.delete_promo_code(code, arg1),
            None => Err(Error::Validation(
                "deletePromoCode(code, { confirm: true }) requires code".into(),
            )),
        },
        other => Err(Error::Validation(format!("unknown rosary method: {other}"))),
    };

    match res {
        Ok(val) => json!({ "ok": true, "value": val }).to_string(),
        Err(err) => json!({ "ok": false, "error": err.to_string() }).to_string(),
    }
}

fn build_output(
    result: Value,
    logs: Vec<String>,
    mutations: Vec<MutationRecord>,
    max_chars: usize,
) -> SandboxOutput {
    let serialized = serde_json::to_string(&result).unwrap_or_else(|_| "null".to_string());
    if serialized.chars().count() > max_chars {
        let preview = truncate_str_chars(&serialized, max_chars);
        SandboxOutput {
            result: Value::String(format!(
                "{preview}... [truncated from {} chars]",
                serialized.chars().count()
            )),
            logs,
            mutations,
            truncated: true,
        }
    } else {
        SandboxOutput {
            result,
            logs,
            mutations,
            truncated: false,
        }
    }
}

fn validate_code_size(code: &str) -> Result<()> {
    if code.len() > MAX_CODE_BYTES {
        return Err(Error::Validation(format!(
            "code exceeds maximum allowed size of {} bytes",
            MAX_CODE_BYTES
        )));
    }
    Ok(())
}

fn check_interrupt(timed_out: &AtomicBool, step_budget_hit: &AtomicBool) -> Option<Error> {
    if timed_out.load(Ordering::Relaxed) {
        Some(Error::LimitExceeded("execution timed out".to_string()))
    } else if step_budget_hit.load(Ordering::Relaxed) {
        Some(Error::LimitExceeded(
            "JavaScript step budget exceeded".to_string(),
        ))
    } else {
        None
    }
}

fn check_interrupt_or_error(
    timed_out: &AtomicBool,
    step_budget_hit: &AtomicBool,
    fallback: Error,
) -> Error {
    check_interrupt(timed_out, step_budget_hit).unwrap_or(fallback)
}

fn map_caught_error(stage: &str, err: CaughtError<'_>) -> Error {
    match err {
        CaughtError::Exception(ex) => {
            let msg = ex.message().unwrap_or_else(|| format!("{ex:?}"));
            if msg.contains("interrupted") {
                Error::LimitExceeded("execution interrupted (timeout or step limit)".to_string())
            } else {
                Error::Sandbox(format!("{stage} error: {msg}"))
            }
        }
        CaughtError::Value(v) => Error::Sandbox(format!("{stage} threw: {v:?}")),
        CaughtError::Error(e) => Error::Sandbox(format!("{stage} error: {e}")),
    }
}

fn truncate_str_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

const CONSOLE_BOOTSTRAP_JS: &str = r#"(() => {
  const sink = globalThis.__rosary_log;
  delete globalThis.__rosary_log;
  const formatArg = (a) => {
    if (typeof a === 'string') return a;
    if (a === undefined) return 'undefined';
    try { return JSON.stringify(a); } catch (_) { return String(a); }
  };
  const emit = (level, args) => {
    sink(level, Array.prototype.map.call(args, formatArg).join(' '));
  };
  const c = Object.freeze({
    log: (...args) => emit('log', args),
    info: (...args) => emit('info', args),
    warn: (...args) => emit('warn', args),
    error: (...args) => emit('error', args),
  });
  Object.defineProperty(globalThis, 'console', {
    value: c, writable: false, enumerable: true, configurable: false
  });
})();"#;

const ROSARY_BOOTSTRAP_JS: &str = r#"(() => {
  const dispatch = globalThis.__rosary_dispatch;
  delete globalThis.__rosary_dispatch;
  const call = (method, args) => {
    const raw = dispatch(method, JSON.stringify(args));
    const env = JSON.parse(raw);
    if (!env.ok) throw new Error(env.error || ('rosary.' + method + ' failed'));
    return env.value;
  };
  const methods = [
    'stats', 'products', 'product', 'checkStock', 'orders', 'order',
    'limited', 'settings', 'promoCodes', 'checkoutAttempts',
    'setStock', 'updateProduct', 'createProduct', 'deleteProduct',
    'createOrder', 'updateOrderStatus', 'updateOrder', 'updateOrderItems',
    'archiveOrder', 'updateLimited', 'updateSettings',
    'upsertPromoCode', 'deletePromoCode'
  ];
  const api = {};
  for (const m of methods) {
    api[m] = (...args) => call(m, args);
  }
  Object.freeze(api);
  Object.defineProperty(globalThis, 'rosary', {
    value: api, writable: false, enumerable: true, configurable: false
  });
})();"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firestore::FakeBackend;

    fn test_config() -> Config {
        Config {
            allow_writes: false,
            execute_timeout_ms: 500,
            sandbox_memory_mb: 16,
            max_result_chars: 24_000,
            ..Config::default()
        }
    }

    #[test]
    fn sandbox_has_no_fs_env_network_globals() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        let out = run_execute(
            fb,
            &test_config(),
            AuditLogger::default(),
            r#"return {
                process: typeof process,
                require: typeof require,
                fetch: typeof fetch,
                fs: typeof fs,
                Deno: typeof Deno,
                os: typeof os,
                std: typeof std,
                setTimeout: typeof setTimeout
            };"#,
            ExecuteOptions::default(),
        )
        .unwrap();
        for k in [
            "process",
            "require",
            "fetch",
            "fs",
            "Deno",
            "os",
            "std",
            "setTimeout",
        ] {
            assert_eq!(out.result[k], "undefined", "global {k} must not exist");
        }
    }

    #[test]
    fn sandbox_enforces_timeout_on_infinite_loop() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        let mut cfg = test_config();
        cfg.execute_timeout_ms = 150;
        let err = run_execute(
            fb,
            &cfg,
            AuditLogger::default(),
            "while (true) {} return 1;",
            ExecuteOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::LimitExceeded(_)), "got {err:?}");
    }

    #[test]
    fn sandbox_enforces_memory_limit() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        let mut cfg = test_config();
        cfg.sandbox_memory_mb = 8;
        let err = run_execute(
            fb,
            &cfg,
            AuditLogger::default(),
            "const a = []; while (true) { a.push('x'.repeat(100000)); }",
            ExecuteOptions::default(),
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::Sandbox(_) | Error::LimitExceeded(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn sandbox_truncates_large_results_with_valid_json() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        let mut cfg = test_config();
        cfg.max_result_chars = 120;
        let out = run_execute(
            fb,
            &cfg,
            AuditLogger::default(),
            "return 'a'.repeat(500);",
            ExecuteOptions::default(),
        )
        .unwrap();
        assert!(out.truncated);
        assert!(out.result.is_string());
    }

    #[test]
    fn sandbox_rejects_oversized_code() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        let big = format!("return '{}';", "a".repeat(MAX_CODE_BYTES + 10));
        let err = run_execute(
            fb,
            &test_config(),
            AuditLogger::default(),
            &big,
            ExecuteOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Validation(_)));
    }

    #[test]
    fn search_supports_query_and_js_filter() {
        let cfg = test_config();
        let q = run_search(&cfg, None, Some("order")).unwrap();
        assert!(q.result.as_array().unwrap().len() >= 3);

        let js = run_search(
            &cfg,
            Some("return spec.filter(op => op.name.toLowerCase().includes('stock')).map(o => o.name);"),
            None,
        )
        .unwrap();
        let arr = js.result.as_array().unwrap();
        assert!(arr.iter().any(|v| v == "rosary.setStock"));
    }
}
