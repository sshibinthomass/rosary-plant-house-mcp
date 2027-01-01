//! Typed `rosary.*` business operations, validation, stock semantics, and mutation tracking.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::config::AuditLogger;
use crate::error::{Error, Result};
use crate::firestore::{DocFields, FirestoreBackend, StoredDoc};
use crate::mask::{mask_checkout_attempt, mask_order, sanitize_product};

const ORDER_URL_BASE: &str = "https://rosaryplanthouse.com/order/";
const VALID_ORDER_STATUSES: &[&str] =
    &["pending", "confirmed", "shipped", "delivered", "cancelled"];
const DEFAULT_PRODUCT_FIELDS: &[&str] = &[
    "id",
    "title",
    "commonName",
    "category",
    "price",
    "salesPrice",
    "qtyAvailable",
    "inStock",
    "available",
    "size",
];
const UPDATE_PRODUCT_ALLOWLIST: &[&str] = &[
    "title",
    "commonName",
    "category",
    "price",
    "salesPrice",
    "originalPrice",
    "description",
    "size",
    "sunlight",
    "watering",
    "transit",
    "demand",
    "placeAvailable",
    "indoor",
    "hanging",
    "mother",
    "combo",
    "isRestocked",
    "imageUrl",
    "imageUrls",
    "available",
];
const UPDATE_LIMITED_ALLOWLIST: &[&str] = &[
    "title",
    "commonName",
    "category",
    "price",
    "salesPrice",
    "originalPrice",
    "description",
    "size",
    "sunlight",
    "watering",
    "transit",
    "demand",
    "placeAvailable",
    "indoor",
    "hanging",
    "mother",
    "combo",
    "isRestocked",
    "imageUrl",
    "imageUrls",
    "available",
    "qtyAvailable",
    "inStock",
];
const PROMO_ALLOWLIST: &[&str] = &[
    "type",
    "value",
    "active",
    "minOrder",
    "maxDiscount",
    "description",
    "expiresAt",
    "usageLimit",
];
const CUSTOMER_ALLOWLIST: &[&str] = &[
    "userId", "name", "phone", "whatsapp", "address", "pincode", "district", "state",
];
const PRICE_FIELDS: &[&str] = &["price", "salesPrice", "originalPrice"];
const CREATE_PRODUCT_MAX_RETRIES: usize = 5;

/// Record of a mutation performed or planned (in dry-run mode) during execution.
#[derive(Debug, Clone, Serialize)]
pub struct MutationRecord {
    /// Operation name (e.g. `setStock`).
    pub op: String,
    /// Target document path or identifier.
    pub target: String,
    /// Whether this mutation was only simulated (`dry_run: true`).
    pub dry_run: bool,
    /// Compact summary of what changed or would change.
    pub summary: Value,
}

#[derive(Debug, Default)]
struct ExecCounters {
    backend_calls: usize,
    writes: usize,
    mutations: Vec<MutationRecord>,
}

/// Per-execution state shared across bindings inside a single sandbox invocation.
#[derive(Clone)]
pub struct ExecutionGuard {
    /// Whether write operations are enabled server-wide.
    pub writes_enabled: bool,
    /// Whether writes are simulated without touching the backend.
    pub dry_run: bool,
    /// Maximum backend operations allowed in this execution.
    pub max_backend_calls: usize,
    /// Maximum write operations allowed in this execution.
    pub max_writes: usize,
    counters: Arc<Mutex<ExecCounters>>,
    audit: AuditLogger,
}

impl ExecutionGuard {
    /// Create a new per-execution guard.
    pub fn new(
        writes_enabled: bool,
        dry_run: bool,
        max_backend_calls: usize,
        max_writes: usize,
        audit: AuditLogger,
    ) -> Self {
        Self {
            writes_enabled,
            dry_run,
            max_backend_calls,
            max_writes,
            counters: Arc::new(Mutex::new(ExecCounters::default())),
            audit,
        }
    }

    fn count_backend_call(&self) -> Result<()> {
        let mut c = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if c.backend_calls >= self.max_backend_calls {
            return Err(Error::LimitExceeded(format!(
                "backend call budget exceeded ({})",
                self.max_backend_calls
            )));
        }
        c.backend_calls += 1;
        Ok(())
    }

    fn ensure_write_allowed(&self) -> Result<()> {
        // Dry-run previews are always allowed: they validate and record the
        // planned mutation without touching the backend, even on a
        // read-only server.
        if !self.writes_enabled && !self.dry_run {
            return Err(Error::WritesDisabled);
        }
        let mut c = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if c.writes >= self.max_writes {
            return Err(Error::LimitExceeded(format!(
                "write budget exceeded ({})",
                self.max_writes
            )));
        }
        c.writes += 1;
        Ok(())
    }

    fn record_mutation(&self, op: &str, target: &str, summary: Value) {
        self.audit.record(op, target, self.dry_run);
        let mut c = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        c.mutations.push(MutationRecord {
            op: op.to_string(),
            target: target.to_string(),
            dry_run: self.dry_run,
            summary,
        });
    }

    /// Snapshot all recorded mutations for this execution.
    pub fn mutations(&self) -> Vec<MutationRecord> {
        let c = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        c.mutations.clone()
    }
}

/// High-level `rosary.*` operations executed against any [`FirestoreBackend`].
pub struct RosaryApi<B: FirestoreBackend + ?Sized> {
    backend: Arc<B>,
    guard: ExecutionGuard,
}

impl<B: FirestoreBackend + ?Sized> Clone for RosaryApi<B> {
    fn clone(&self) -> Self {
        Self {
            backend: Arc::clone(&self.backend),
            guard: self.guard.clone(),
        }
    }
}

impl<B: FirestoreBackend + ?Sized> RosaryApi<B> {
    /// Construct a new API handle backed by `backend` with the provided execution guard.
    pub fn new(backend: Arc<B>, guard: ExecutionGuard) -> Self {
        Self { backend, guard }
    }

    /// Return mutations performed or planned during this execution.
    pub fn mutations(&self) -> Vec<MutationRecord> {
        self.guard.mutations()
    }

    /// Return the backend project ID.
    pub fn project_id(&self) -> &str {
        self.backend.project_id()
    }

    // -----------------------------------------------------------------------
    // Backend wrappers with call-budget accounting
    // -----------------------------------------------------------------------

    fn get_doc(&self, collection: &str, id: &str) -> Result<Option<DocFields>> {
        self.guard.count_backend_call()?;
        self.backend.get_doc(collection, id)
    }

    fn list_collection(&self, collection: &str) -> Result<Vec<StoredDoc>> {
        self.guard.count_backend_call()?;
        self.backend.list_collection(collection)
    }

    fn create_doc(&self, collection: &str, id: &str, fields: &DocFields) -> Result<()> {
        self.guard.count_backend_call()?;
        self.backend.create_doc(collection, id, fields)
    }

    fn update_doc(
        &self,
        collection: &str,
        id: &str,
        fields: &DocFields,
        field_paths: &[String],
    ) -> Result<()> {
        self.guard.count_backend_call()?;
        self.backend.update_doc(collection, id, fields, field_paths)
    }

    fn delete_doc(&self, collection: &str, id: &str) -> Result<()> {
        self.guard.count_backend_call()?;
        self.backend.delete_doc(collection, id)
    }

    fn query_eq(
        &self,
        collection: &str,
        field: &str,
        value: &Value,
        limit: usize,
    ) -> Result<Vec<StoredDoc>> {
        self.guard.count_backend_call()?;
        self.backend.query_eq(collection, field, value, limit)
    }

    // -----------------------------------------------------------------------
    // Read operations
    // -----------------------------------------------------------------------

    /// Aggregate high-level counts across products, orders, and limited collections.
    pub fn stats(&self) -> Result<Value> {
        let products = self.list_collection("products")?;
        let orders = self.list_collection("orders")?;
        let limited = self.list_collection("limited")?;

        let mut p_in_stock = 0usize;
        let mut p_out = 0usize;
        let mut p_hidden = 0usize;
        let mut p_low = 0usize;
        for doc in &products {
            if is_available(&doc.fields) {
                if is_in_stock(&doc.fields) {
                    p_in_stock += 1;
                } else {
                    p_out += 1;
                }
                if is_low_stock(&doc.fields) {
                    p_low += 1;
                }
            } else {
                p_hidden += 1;
                if is_in_stock(&doc.fields) {
                    p_in_stock += 1;
                } else {
                    p_out += 1;
                }
            }
        }

        let mut by_status: BTreeMap<String, usize> = BTreeMap::new();
        let mut pending_revenue = 0.0f64;
        for doc in &orders {
            let status = doc
                .fields
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            *by_status.entry(status.clone()).or_insert(0) += 1;
            let archived = doc
                .fields
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if status == "pending" && !archived {
                pending_revenue += doc
                    .fields
                    .get("totalAmount")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
            }
        }

        let limited_available = limited.iter().filter(|d| is_available(&d.fields)).count();

        Ok(json!({
            "products": {
                "total": products.len(),
                "inStock": p_in_stock,
                "outOfStock": p_out,
                "hidden": p_hidden,
                "lowStock": p_low
            },
            "orders": {
                "total": orders.len(),
                "byStatus": by_status,
                "pendingRevenue": round_currency(pending_revenue)
            },
            "limited": {
                "total": limited.len(),
                "available": limited_available
            },
            "writesEnabled": self.guard.writes_enabled,
            "projectId": self.backend.project_id()
        }))
    }

    /// List products with optional filtering, pagination, and field projection.
    pub fn products(&self, opts: Option<&Value>) -> Result<Value> {
        let opts_map = opts_as_map(opts)?;
        let search = opt_string(opts_map, "search")?.map(|s| s.to_ascii_lowercase());
        let category = opt_string(opts_map, "category")?.map(|s| s.to_ascii_lowercase());
        let in_stock_filter = opt_bool(opts_map, "inStock")?;
        let available_filter = opt_bool(opts_map, "available")?;
        let limit = opt_usize(opts_map, "limit")?.unwrap_or(1000);
        let offset = opt_usize(opts_map, "offset")?.unwrap_or(0);
        let include_internal_name = opt_bool(opts_map, "includeInternalName")?.unwrap_or(false);
        let fields_opt = opt_string_vec(opts_map, "fields")?;

        let mut docs = self.list_collection("products")?;
        sort_docs_by_id(&mut docs);

        let mut results = Vec::new();
        for doc in docs {
            if let Some(ref cat) = category {
                let doc_cat = doc
                    .fields
                    .get("category")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if doc_cat != *cat {
                    continue;
                }
            }
            if let Some(want) = in_stock_filter {
                if is_in_stock(&doc.fields) != want {
                    continue;
                }
            }
            if let Some(want) = available_filter {
                if is_available(&doc.fields) != want {
                    continue;
                }
            }
            if let Some(ref q) = search {
                if !product_matches(&doc, q, include_internal_name) {
                    continue;
                }
            }

            let mut full = doc.fields;
            full.entry("id".to_string())
                .or_insert_with(|| Value::String(doc.id.clone()));
            let sanitized = sanitize_product(&Value::Object(full), include_internal_name);
            let projected = project_product(sanitized, fields_opt.as_deref());
            results.push(projected);
        }

        let sliced: Vec<Value> = results.into_iter().skip(offset).take(limit).collect();
        Ok(Value::Array(sliced))
    }

    /// Fetch a single product by numeric or string ID, or `null` if not found.
    pub fn product(&self, id: &Value, opts: Option<&Value>) -> Result<Value> {
        let id_str = parse_id(id, "product id")?;
        let opts_map = opts_as_map(opts)?;
        let include_internal_name = opt_bool(opts_map, "includeInternalName")?.unwrap_or(false);

        let Some(mut fields) = self.get_doc("products", &id_str)? else {
            return Ok(Value::Null);
        };
        fields
            .entry("id".to_string())
            .or_insert_with(|| Value::String(id_str));
        Ok(sanitize_product(
            &Value::Object(fields),
            include_internal_name,
        ))
    }

    /// Check stock for an exact product ID (single object) or search text (array of matches).
    pub fn check_stock(&self, id_or_search: &Value) -> Result<Value> {
        let raw = parse_id(id_or_search, "idOrSearch")?;
        if let Some(fields) = self.get_doc("products", &raw)? {
            return Ok(stock_summary(&raw, &fields));
        }

        let needle = raw.to_ascii_lowercase();
        let mut docs = self.list_collection("products")?;
        sort_docs_by_id(&mut docs);
        let matches: Vec<Value> = docs
            .into_iter()
            .filter(|doc| product_matches(doc, &needle, false))
            .map(|doc| stock_summary(&doc.id, &doc.fields))
            .collect();
        Ok(Value::Array(matches))
    }

    /// List orders newest first with customer PII masked by default.
    pub fn orders(&self, opts: Option<&Value>) -> Result<Value> {
        let opts_map = opts_as_map(opts)?;
        let status_filter = opt_string(opts_map, "status")?.map(|s| s.to_ascii_lowercase());
        let limit = opt_usize(opts_map, "limit")?.unwrap_or(100);
        let offset = opt_usize(opts_map, "offset")?.unwrap_or(0);
        let since_days = opt_f64(opts_map, "sinceDays")?;
        let include_customer = opt_bool(opts_map, "includeCustomer")?.unwrap_or(false);
        let archived_filter = opt_bool(opts_map, "archived")?;

        let cutoff = since_days.map(|days| {
            let secs = (days.max(0.0) * 86_400.0) as i64;
            Utc::now() - Duration::seconds(secs)
        });

        let mut docs = self.list_collection("orders")?;
        docs.sort_by_key(|a| std::cmp::Reverse(order_sort_key(a)));

        let mut results = Vec::new();
        for doc in docs {
            if let Some(ref want_status) = status_filter {
                let s = doc
                    .fields
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if s != *want_status {
                    continue;
                }
            }
            if let Some(want_archived) = archived_filter {
                let is_arch = doc
                    .fields
                    .get("archived")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_arch != want_archived {
                    continue;
                }
            }
            if let Some(cutoff_dt) = cutoff {
                match parse_doc_timestamp(doc.fields.get("createdAt")) {
                    Some(dt) if dt >= cutoff_dt => {}
                    _ => continue,
                }
            }
            let mut full = doc.fields;
            full.insert("id".to_string(), Value::String(doc.id));
            results.push(mask_order(&Value::Object(full), include_customer));
        }

        let sliced: Vec<Value> = results.into_iter().skip(offset).take(limit).collect();
        Ok(Value::Array(sliced))
    }

    /// Fetch an order by Firestore doc ID or human `orderId` (`RPH-...`).
    pub fn order(&self, id: &Value, opts: Option<&Value>) -> Result<Value> {
        let id_str = parse_id(id, "order id")?;
        let opts_map = opts_as_map(opts)?;
        let include_customer = opt_bool(opts_map, "includeCustomer")?.unwrap_or(false);

        let Some(doc) = self.resolve_order(&id_str)? else {
            return Ok(Value::Null);
        };
        let mut full = doc.fields;
        full.insert("id".to_string(), Value::String(doc.id));
        Ok(mask_order(&Value::Object(full), include_customer))
    }

    /// List limited-edition plant listings.
    pub fn limited(&self, opts: Option<&Value>) -> Result<Value> {
        let opts_map = opts_as_map(opts)?;
        let available_filter = opt_bool(opts_map, "available")?;
        let search = opt_string(opts_map, "search")?.map(|s| s.to_ascii_lowercase());
        let limit = opt_usize(opts_map, "limit")?.unwrap_or(100);
        let offset = opt_usize(opts_map, "offset")?.unwrap_or(0);

        let mut docs = self.list_collection("limited")?;
        sort_docs_by_id(&mut docs);

        let mut results = Vec::new();
        for doc in docs {
            if let Some(want) = available_filter {
                if is_available(&doc.fields) != want {
                    continue;
                }
            }
            if let Some(ref q) = search {
                if !product_matches(&doc, q, false) {
                    continue;
                }
            }
            let mut full = doc.fields;
            full.entry("id".to_string())
                .or_insert_with(|| Value::String(doc.id));
            results.push(Value::Object(full));
        }

        let sliced: Vec<Value> = results.into_iter().skip(offset).take(limit).collect();
        Ok(Value::Array(sliced))
    }

    /// Read `settings/siteConfig`.
    pub fn settings(&self) -> Result<Value> {
        match self.get_doc("settings", "siteConfig")? {
            Some(fields) => Ok(Value::Object(fields)),
            None => Ok(Value::Null),
        }
    }

    /// List all promo codes from `promoCodes`.
    pub fn promo_codes(&self) -> Result<Value> {
        let mut docs = self.list_collection("promoCodes")?;
        docs.sort_by(|a, b| a.id.cmp(&b.id));
        let arr: Vec<Value> = docs
            .into_iter()
            .map(|mut doc| {
                doc.fields
                    .entry("code".to_string())
                    .or_insert_with(|| Value::String(doc.id));
                Value::Object(doc.fields)
            })
            .collect();
        Ok(Value::Array(arr))
    }

    /// List checkout attempts with customer PII always masked.
    pub fn checkout_attempts(&self, opts: Option<&Value>) -> Result<Value> {
        let opts_map = opts_as_map(opts)?;
        let limit = opt_usize(opts_map, "limit")?.unwrap_or(20);
        let offset = opt_usize(opts_map, "offset")?.unwrap_or(0);

        let mut docs = self.list_collection("checkoutAttempts")?;
        docs.sort_by_key(|a| std::cmp::Reverse(order_sort_key(a)));

        let sliced: Vec<Value> = docs
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|mut doc| {
                doc.fields.insert("id".to_string(), Value::String(doc.id));
                mask_checkout_attempt(&Value::Object(doc.fields))
            })
            .collect();
        Ok(Value::Array(sliced))
    }

    // -----------------------------------------------------------------------
    // Write operations
    // -----------------------------------------------------------------------

    /// Update product stock using site semantics (`state`: `available|low|out`, or `quantity`, and/or `available`).
    pub fn set_stock(&self, id: &Value, input: &Value) -> Result<Value> {
        let id_str = parse_id(id, "product id")?;
        let map = expect_object(input, "setStock options")?;

        let state = opt_string(Some(map), "state")?.map(|s| s.to_ascii_lowercase());
        let qty = map.get("quantity");
        let available = opt_bool(Some(map), "available")?;

        if state.is_some() && qty.is_some() {
            return Err(Error::Validation(
                "specify either `state` or `quantity`, not both".to_string(),
            ));
        }
        if state.is_none() && qty.is_none() && available.is_none() {
            return Err(Error::Validation(
                "setStock requires at least one of `state`, `quantity`, or `available`".to_string(),
            ));
        }

        // Check writes gate before mutating.
        self.guard.ensure_write_allowed()?;

        let existing = self
            .get_doc("products", &id_str)?
            .ok_or_else(|| Error::Validation(format!("product not found: {id_str}")))?;

        let now = Utc::now().to_rfc3339();
        let mut patch = DocFields::new();
        let mut paths = Vec::new();
        let mut after_preview = existing.clone();

        if let Some(ref st) = state {
            let (qval, in_stock) = map_stock_state(st)?;
            patch.insert("qtyAvailable".to_string(), qval.clone());
            patch.insert("inStock".to_string(), Value::Bool(in_stock));
            paths.push("qtyAvailable".to_string());
            paths.push("inStock".to_string());
            after_preview.insert("qtyAvailable".to_string(), qval);
            after_preview.insert("inStock".to_string(), Value::Bool(in_stock));
        } else if let Some(qv) = qty {
            let n = parse_non_negative_quantity(qv)?;
            let qval = json!(n);
            let in_stock = n > 0;
            patch.insert("qtyAvailable".to_string(), qval.clone());
            patch.insert("inStock".to_string(), Value::Bool(in_stock));
            paths.push("qtyAvailable".to_string());
            paths.push("inStock".to_string());
            after_preview.insert("qtyAvailable".to_string(), qval);
            after_preview.insert("inStock".to_string(), Value::Bool(in_stock));
        }

        if let Some(avail) = available {
            patch.insert("available".to_string(), Value::Bool(avail));
            paths.push("available".to_string());
            after_preview.insert("available".to_string(), Value::Bool(avail));
        }

        patch.insert("updatedAt".to_string(), Value::String(now.clone()));
        paths.push("updatedAt".to_string());
        after_preview.insert("updatedAt".to_string(), Value::String(now));

        let before_summary = stock_summary(&id_str, &existing);
        let after_summary = stock_summary(&id_str, &after_preview);
        let mutation_summary = json!({ "before": before_summary, "after": after_summary });

        self.guard.record_mutation(
            "setStock",
            &format!("products/{id_str}"),
            mutation_summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({
                "dryRun": true,
                "wouldChange": mutation_summary
            }));
        }

        self.update_doc("products", &id_str, &patch, &paths)?;
        Ok(after_summary)
    }

    /// Update allowed product metadata fields (rejects `name`, `id`, `qtyAvailable`, `inStock`, and unknown keys).
    pub fn update_product(&self, id: &Value, patch_val: &Value) -> Result<Value> {
        let id_str = parse_id(id, "product id")?;
        let map = expect_object(patch_val, "updateProduct patch")?;
        if map.is_empty() {
            return Err(Error::Validation(
                "updateProduct patch cannot be empty".to_string(),
            ));
        }

        for (k, v) in map {
            match k.as_str() {
                "name" => {
                    return Err(Error::Validation(
                        "field `name` is the internal worker name and cannot be modified via updateProduct"
                            .to_string(),
                    ));
                }
                "id" => {
                    return Err(Error::Validation(
                        "field `id` cannot be modified via updateProduct".to_string(),
                    ));
                }
                "qtyAvailable" | "inStock" => {
                    return Err(Error::Validation(format!(
                        "field `{k}` must be changed via rosary.setStock(id, ...)"
                    )));
                }
                other if !UPDATE_PRODUCT_ALLOWLIST.contains(&other) => {
                    return Err(Error::Validation(format!(
                        "unknown or disallowed product field: `{other}`"
                    )));
                }
                _ => {}
            }
            if PRICE_FIELDS.contains(&k.as_str()) {
                validate_price(k, v)?;
            }
        }

        self.guard.ensure_write_allowed()?;

        let existing = self
            .get_doc("products", &id_str)?
            .ok_or_else(|| Error::Validation(format!("product not found: {id_str}")))?;

        let now = Utc::now().to_rfc3339();
        let mut patch = map.clone();
        let mut paths: Vec<String> = map.keys().cloned().collect();
        patch.insert("updatedAt".to_string(), Value::String(now));
        paths.push("updatedAt".to_string());

        let mut before = Map::new();
        let mut after = Map::new();
        for k in map.keys() {
            before.insert(k.clone(), existing.get(k).cloned().unwrap_or(Value::Null));
            after.insert(k.clone(), map.get(k).cloned().unwrap_or(Value::Null));
        }
        let summary = json!({ "id": id_str, "before": before, "after": after });

        self.guard.record_mutation(
            "updateProduct",
            &format!("products/{id_str}"),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.update_doc("products", &id_str, &patch, &paths)?;
        Ok(summary)
    }

    /// Create a new product with the next numeric ID and `exists=false` conflict retry.
    pub fn create_product(&self, data: &Value) -> Result<Value> {
        let map = expect_object(data, "createProduct data")?;
        let title = map
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Validation("createProduct requires non-empty `title`".into()))?
            .to_string();

        for (k, v) in map {
            match k.as_str() {
                "id" => {
                    return Err(Error::Validation(
                        "createProduct assigns numeric `id` automatically; do not pass `id`"
                            .to_string(),
                    ));
                }
                "name" => {
                    return Err(Error::Validation(
                        "use `internalName` instead of `name` in createProduct".to_string(),
                    ));
                }
                "internalName" | "qtyAvailable" | "inStock" | "state" => {}
                other if !UPDATE_PRODUCT_ALLOWLIST.contains(&other) => {
                    return Err(Error::Validation(format!(
                        "unknown or disallowed field in createProduct: `{other}`"
                    )));
                }
                _ => {}
            }
            if PRICE_FIELDS.contains(&k.as_str()) {
                validate_price(k, v)?;
            }
        }

        let internal_name = map
            .get("internalName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| slugify(&title));

        let (qty_val, in_stock_val) = if let Some(st) = opt_string(Some(map), "state")? {
            let (q, ins) = map_stock_state(&st.to_ascii_lowercase())?;
            (q, ins)
        } else if let Some(qv) = map.get("qtyAvailable") {
            match qv {
                Value::Number(_) => {
                    let n = parse_non_negative_quantity(qv)?;
                    let ins = map.get("inStock").and_then(Value::as_bool).unwrap_or(n > 0);
                    (json!(n), ins)
                }
                Value::String(s) => {
                    let lower = s.trim().to_ascii_lowercase();
                    let (q, ins) = match lower.as_str() {
                        "available" => (Value::String("Available".to_string()), true),
                        "low" => (Value::String("Low".to_string()), true),
                        "na" | "out" => (Value::String("NA".to_string()), false),
                        _ => {
                            return Err(Error::Validation(format!(
                                "invalid qtyAvailable string `{s}`; expected Available, Low, or NA"
                            )));
                        }
                    };
                    (
                        q,
                        map.get("inStock").and_then(Value::as_bool).unwrap_or(ins),
                    )
                }
                _ => {
                    return Err(Error::Validation(
                        "qtyAvailable must be a number or Available/Low/NA".to_string(),
                    ));
                }
            }
        } else {
            let ins = map.get("inStock").and_then(Value::as_bool).unwrap_or(true);
            (
                Value::String(if ins { "Available" } else { "NA" }.to_string()),
                ins,
            )
        };

        let available = map
            .get("available")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        self.guard.ensure_write_allowed()?;

        let mut base_doc = DocFields::new();
        for (k, v) in map {
            if matches!(
                k.as_str(),
                "internalName" | "state" | "qtyAvailable" | "inStock"
            ) {
                continue;
            }
            base_doc.insert(k.clone(), v.clone());
        }
        let now = Utc::now().to_rfc3339();
        base_doc.insert("title".to_string(), Value::String(title.clone()));
        base_doc.insert("name".to_string(), Value::String(internal_name));
        base_doc.insert("available".to_string(), Value::Bool(available));
        base_doc.insert("qtyAvailable".to_string(), qty_val.clone());
        base_doc.insert("inStock".to_string(), Value::Bool(in_stock_val));
        base_doc.insert("createdAt".to_string(), Value::String(now.clone()));
        base_doc.insert("updatedAt".to_string(), Value::String(now));

        for attempt in 0..CREATE_PRODUCT_MAX_RETRIES {
            let docs = self.list_collection("products")?;
            let max_id = docs
                .iter()
                .filter_map(|d| d.id.parse::<u64>().ok())
                .max()
                .unwrap_or(0);
            let next_id = (max_id + 1).to_string();

            let mut doc = base_doc.clone();
            doc.insert("id".to_string(), Value::String(next_id.clone()));

            let summary = json!({
                "id": next_id,
                "title": title,
                "available": available,
                "qtyAvailable": qty_val,
                "inStock": in_stock_val,
                "price": doc.get("price").cloned().unwrap_or(Value::Null)
            });

            if self.guard.dry_run {
                self.guard.record_mutation(
                    "createProduct",
                    &format!("products/{next_id}"),
                    summary.clone(),
                );
                return Ok(json!({ "dryRun": true, "wouldChange": summary }));
            }

            match self.create_doc("products", &next_id, &doc) {
                Ok(()) => {
                    self.guard.record_mutation(
                        "createProduct",
                        &format!("products/{next_id}"),
                        summary.clone(),
                    );
                    return Ok(summary);
                }
                Err(Error::AlreadyExists { .. }) if attempt + 1 < CREATE_PRODUCT_MAX_RETRIES => {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }

        Err(Error::Firestore(
            "failed to allocate unique numeric product id after retries".to_string(),
        ))
    }

    /// Delete a product document. Requires `{ confirm: true }`.
    pub fn delete_product(&self, id: &Value, opts: Option<&Value>) -> Result<Value> {
        let id_str = parse_id(id, "product id")?;
        require_confirm(opts, "deleteProduct")?;
        self.guard.ensure_write_allowed()?;

        let existing = self
            .get_doc("products", &id_str)?
            .ok_or_else(|| Error::Validation(format!("product not found: {id_str}")))?;

        let summary = json!({
            "id": id_str,
            "title": existing.get("title").cloned().unwrap_or(Value::Null),
            "deleted": true
        });
        self.guard.record_mutation(
            "deleteProduct",
            &format!("products/{id_str}"),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.delete_doc("products", &id_str)?;
        Ok(summary)
    }

    /// Create an order reading item prices, names, and images server-side from `products`.
    pub fn create_order(&self, input: &Value) -> Result<Value> {
        let map = expect_object(input, "createOrder input")?;

        let items_val = map
            .get("items")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .ok_or_else(|| Error::Validation("createOrder requires non-empty `items`".into()))?;

        let customer_val = map
            .get("customer")
            .and_then(Value::as_object)
            .ok_or_else(|| Error::Validation("createOrder requires `customer` object".into()))?;
        for k in customer_val.keys() {
            if !CUSTOMER_ALLOWLIST.contains(&k.as_str()) {
                return Err(Error::Validation(format!("unknown customer field: `{k}`")));
            }
        }
        let customer_name = customer_val
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Validation("customer.name is required".into()))?;
        let _ = customer_name;

        let delivery_charge = opt_non_neg_f64(Some(map), "deliveryCharge")?.unwrap_or(0.0);
        let manual_discount = opt_non_neg_f64(Some(map), "manualDiscount")?.unwrap_or(0.0);
        let explicit_discount = opt_non_neg_f64(Some(map), "discountAmount")?;
        let promo_code = opt_string(Some(map), "promoCode")?.map(|s| s.to_ascii_uppercase());
        let decrement_stock = opt_bool(Some(map), "decrementStock")?.unwrap_or(false);
        let allow_unsellable = opt_bool(Some(map), "allowUnsellable")?.unwrap_or(false);
        let status = opt_string(Some(map), "status")?
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "pending".to_string());
        validate_order_status(&status)?;

        self.guard.ensure_write_allowed()?;

        // Resolve items server-side from products collection.
        let (order_items, total_items, original_amount, unsellable_ids, qty_by_product) =
            self.resolve_order_items(items_val)?;

        if !unsellable_ids.is_empty() && !allow_unsellable {
            return Err(Error::Validation(format!(
                "unsellable products cannot be ordered (pass allowUnsellable: true to override): {}",
                unsellable_ids.join(", ")
            )));
        }

        // Compute promo discount.
        let (discount_amount, discount_type, discount_value) = if let Some(d) = explicit_discount {
            (d, None, None)
        } else if let Some(ref code) = promo_code {
            self.compute_promo_discount(code, original_amount)?
        } else {
            (0.0, None, None)
        };

        let total_amount = round_currency(
            (original_amount - discount_amount - manual_discount + delivery_charge).max(0.0),
        );

        let doc_id = generate_firestore_id()?;
        let order_id = generate_order_id()?;
        let order_url = format!("{ORDER_URL_BASE}{doc_id}");
        let now = Utc::now().to_rfc3339();

        let mut doc = DocFields::new();
        doc.insert("orderId".to_string(), Value::String(order_id.clone()));
        doc.insert("orderUrl".to_string(), Value::String(order_url.clone()));
        doc.insert("items".to_string(), Value::Array(order_items));
        doc.insert("totalItems".to_string(), json!(total_items));
        doc.insert(
            "originalAmount".to_string(),
            json!(round_currency(original_amount)),
        );
        doc.insert(
            "discountAmount".to_string(),
            json!(round_currency(discount_amount)),
        );
        if let Some(ref code) = promo_code {
            doc.insert("promoCode".to_string(), Value::String(code.clone()));
        }
        if let Some(dt) = discount_type {
            doc.insert("discountType".to_string(), Value::String(dt));
        }
        if let Some(dv) = discount_value {
            doc.insert("discountValue".to_string(), json!(dv));
        }
        doc.insert(
            "deliveryCharge".to_string(),
            json!(round_currency(delivery_charge)),
        );
        doc.insert(
            "manualDiscount".to_string(),
            json!(round_currency(manual_discount)),
        );
        doc.insert("totalAmount".to_string(), json!(total_amount));
        doc.insert("customer".to_string(), Value::Object(customer_val.clone()));
        doc.insert("status".to_string(), Value::String(status.clone()));
        doc.insert("archived".to_string(), Value::Bool(false));
        doc.insert("createdAt".to_string(), Value::String(now.clone()));
        doc.insert("updatedAt".to_string(), Value::String(now.clone()));

        // Plan optional stock decrements for numeric qtyAvailable products.
        let mut stock_updates = Vec::new();
        if decrement_stock {
            for (pid, ordered_qty) in &qty_by_product {
                if let Some(pdoc) = self.get_doc("products", pid)? {
                    if let Some(curr_num) = pdoc.get("qtyAvailable").and_then(Value::as_i64) {
                        let new_qty = (curr_num - (*ordered_qty as i64)).max(0);
                        stock_updates.push((pid.clone(), curr_num, new_qty));
                    }
                }
            }
        }

        let planned_decrements: Vec<Value> = stock_updates
            .iter()
            .map(|(pid, before, after)| json!({ "productId": pid, "before": before, "after": after }))
            .collect();

        let summary = json!({
            "id": doc_id,
            "orderId": order_id,
            "orderUrl": order_url,
            "status": status,
            "totalItems": total_items,
            "originalAmount": round_currency(original_amount),
            "discountAmount": round_currency(discount_amount),
            "manualDiscount": round_currency(manual_discount),
            "deliveryCharge": round_currency(delivery_charge),
            "totalAmount": total_amount,
            "stockDecrements": planned_decrements
        });

        self.guard
            .record_mutation("createOrder", &format!("orders/{doc_id}"), summary.clone());

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.create_doc("orders", &doc_id, &doc)?;

        for (pid, _, new_qty) in stock_updates {
            let mut sp = DocFields::new();
            sp.insert("qtyAvailable".to_string(), json!(new_qty));
            sp.insert("inStock".to_string(), Value::Bool(new_qty > 0));
            sp.insert("updatedAt".to_string(), Value::String(now.clone()));
            let paths = vec![
                "qtyAvailable".to_string(),
                "inStock".to_string(),
                "updatedAt".to_string(),
            ];
            self.update_doc("products", &pid, &sp, &paths)?;
        }

        Ok(summary)
    }

    /// Update an order's status (`pending|confirmed|shipped|delivered|cancelled`).
    pub fn update_order_status(&self, id: &Value, status_val: &Value) -> Result<Value> {
        let id_str = parse_id(id, "order id")?;
        let status = status_val
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .ok_or_else(|| Error::Validation("status must be a string".into()))?;
        validate_order_status(&status)?;

        self.guard.ensure_write_allowed()?;

        let doc = self
            .resolve_order(&id_str)?
            .ok_or_else(|| Error::Validation(format!("order not found: {id_str}")))?;
        let prev = doc
            .fields
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let order_id = doc
            .fields
            .get("orderId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let summary = json!({
            "id": doc.id,
            "orderId": order_id,
            "previousStatus": prev,
            "status": status
        });

        self.guard.record_mutation(
            "updateOrderStatus",
            &format!("orders/{}", doc.id),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        let now = Utc::now().to_rfc3339();
        let mut patch = DocFields::new();
        patch.insert("status".to_string(), Value::String(status));
        patch.insert("updatedAt".to_string(), Value::String(now));
        self.update_doc(
            "orders",
            &doc.id,
            &patch,
            &["status".to_string(), "updatedAt".to_string()],
        )?;
        Ok(summary)
    }

    /// Update allowlisted order fields (`deliveryCharge`, `manualDiscount`, `archived`, `customer`, `adminNote`/`note`).
    pub fn update_order(&self, id: &Value, patch_val: &Value) -> Result<Value> {
        let id_str = parse_id(id, "order id")?;
        let map = expect_object(patch_val, "updateOrder patch")?;
        if map.is_empty() {
            return Err(Error::Validation(
                "updateOrder patch cannot be empty".into(),
            ));
        }

        for k in map.keys() {
            if !matches!(
                k.as_str(),
                "deliveryCharge"
                    | "manualDiscount"
                    | "archived"
                    | "customer"
                    | "adminNote"
                    | "note"
            ) {
                return Err(Error::Validation(format!(
                    "disallowed or unknown order field: `{k}`"
                )));
            }
        }
        if let Some(v) = map.get("deliveryCharge") {
            validate_price("deliveryCharge", v)?;
        }
        if let Some(v) = map.get("manualDiscount") {
            validate_price("manualDiscount", v)?;
        }
        if let Some(c) = map.get("customer") {
            let cmap = c
                .as_object()
                .ok_or_else(|| Error::Validation("customer must be an object".into()))?;
            for ck in cmap.keys() {
                if !CUSTOMER_ALLOWLIST.contains(&ck.as_str()) {
                    return Err(Error::Validation(format!("unknown customer field: `{ck}`")));
                }
            }
        }

        self.guard.ensure_write_allowed()?;

        let doc = self
            .resolve_order(&id_str)?
            .ok_or_else(|| Error::Validation(format!("order not found: {id_str}")))?;

        let mut patch = DocFields::new();
        let mut paths = Vec::new();
        let mut changed = Vec::new();

        for (k, v) in map {
            match k.as_str() {
                "deliveryCharge" | "manualDiscount" | "archived" | "adminNote" => {
                    patch.insert(k.clone(), v.clone());
                    paths.push(k.clone());
                    changed.push(k.clone());
                }
                "note" => {
                    patch.insert("adminNote".to_string(), v.clone());
                    if !paths.contains(&"adminNote".to_string()) {
                        paths.push("adminNote".to_string());
                    }
                    changed.push("adminNote".to_string());
                }
                "customer" => {
                    let cmap = v.as_object().expect("validated object");
                    let mut nested = Map::new();
                    for (ck, cv) in cmap {
                        nested.insert(ck.clone(), cv.clone());
                        paths.push(format!("customer.{ck}"));
                        changed.push(format!("customer.{ck}"));
                    }
                    patch.insert("customer".to_string(), Value::Object(nested));
                }
                _ => {}
            }
        }

        // Recompute totalAmount if deliveryCharge or manualDiscount changed and originalAmount is known.
        let mut new_total = None;
        if map.contains_key("deliveryCharge") || map.contains_key("manualDiscount") {
            if let Some(orig) = doc.fields.get("originalAmount").and_then(Value::as_f64) {
                let disc = doc
                    .fields
                    .get("discountAmount")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let manual = map
                    .get("manualDiscount")
                    .and_then(Value::as_f64)
                    .or_else(|| doc.fields.get("manualDiscount").and_then(Value::as_f64))
                    .unwrap_or(0.0);
                let delivery = map
                    .get("deliveryCharge")
                    .and_then(Value::as_f64)
                    .or_else(|| doc.fields.get("deliveryCharge").and_then(Value::as_f64))
                    .unwrap_or(0.0);
                let tot = round_currency((orig - disc - manual + delivery).max(0.0));
                patch.insert("totalAmount".to_string(), json!(tot));
                paths.push("totalAmount".to_string());
                new_total = Some(tot);
            }
        }

        let now = Utc::now().to_rfc3339();
        patch.insert("updatedAt".to_string(), Value::String(now));
        paths.push("updatedAt".to_string());

        let summary = json!({
            "id": doc.id,
            "orderId": doc.fields.get("orderId").cloned().unwrap_or(Value::Null),
            "changedFields": changed,
            "previousTotal": doc.fields.get("totalAmount").cloned().unwrap_or(Value::Null),
            "totalAmount": new_total.map(|t| json!(t)).unwrap_or_else(|| doc.fields.get("totalAmount").cloned().unwrap_or(Value::Null))
        });

        self.guard.record_mutation(
            "updateOrder",
            &format!("orders/{}", doc.id),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.update_doc("orders", &doc.id, &patch, &paths)?;
        Ok(summary)
    }

    /// Replace order items, reading product prices server-side and recomputing totals.
    pub fn update_order_items(&self, id: &Value, items_val: &Value) -> Result<Value> {
        let id_str = parse_id(id, "order id")?;
        let items_arr = items_val
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(|| Error::Validation("updateOrderItems requires non-empty array".into()))?;

        self.guard.ensure_write_allowed()?;

        let doc = self
            .resolve_order(&id_str)?
            .ok_or_else(|| Error::Validation(format!("order not found: {id_str}")))?;

        let (order_items, total_items, original_amount, _unsellable, _qty) =
            self.resolve_order_items(items_arr)?;

        // Re-apply promo discount if present.
        let discount_amount = if let (Some(dt), Some(dv)) = (
            doc.fields.get("discountType").and_then(Value::as_str),
            doc.fields.get("discountValue").and_then(Value::as_f64),
        ) {
            apply_discount(dt, dv, original_amount, None)
        } else if let Some(code) = doc.fields.get("promoCode").and_then(Value::as_str) {
            self.compute_promo_discount(code, original_amount)?.0
        } else {
            doc.fields
                .get("discountAmount")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };

        let manual = doc
            .fields
            .get("manualDiscount")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let delivery = doc
            .fields
            .get("deliveryCharge")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let total_amount =
            round_currency((original_amount - discount_amount - manual + delivery).max(0.0));

        let summary = json!({
            "id": doc.id,
            "orderId": doc.fields.get("orderId").cloned().unwrap_or(Value::Null),
            "previousTotal": doc.fields.get("totalAmount").cloned().unwrap_or(Value::Null),
            "totalItems": total_items,
            "originalAmount": round_currency(original_amount),
            "discountAmount": round_currency(discount_amount),
            "totalAmount": total_amount
        });

        self.guard.record_mutation(
            "updateOrderItems",
            &format!("orders/{}", doc.id),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        let now = Utc::now().to_rfc3339();
        let mut patch = DocFields::new();
        patch.insert("items".to_string(), Value::Array(order_items));
        patch.insert("totalItems".to_string(), json!(total_items));
        patch.insert(
            "originalAmount".to_string(),
            json!(round_currency(original_amount)),
        );
        patch.insert(
            "discountAmount".to_string(),
            json!(round_currency(discount_amount)),
        );
        patch.insert("totalAmount".to_string(), json!(total_amount));
        patch.insert("updatedAt".to_string(), Value::String(now));

        let paths = vec![
            "items".to_string(),
            "totalItems".to_string(),
            "originalAmount".to_string(),
            "discountAmount".to_string(),
            "totalAmount".to_string(),
            "updatedAt".to_string(),
        ];
        self.update_doc("orders", &doc.id, &patch, &paths)?;
        Ok(summary)
    }

    /// Archive (or unarchive) an order.
    pub fn archive_order(&self, id: &Value) -> Result<Value> {
        self.update_order(id, &json!({ "archived": true }))
    }

    /// Update allowlisted fields on a `limited` document.
    pub fn update_limited(&self, id: &Value, patch_val: &Value) -> Result<Value> {
        let id_str = parse_id(id, "limited id")?;
        let map = expect_object(patch_val, "updateLimited patch")?;
        if map.is_empty() {
            return Err(Error::Validation(
                "updateLimited patch cannot be empty".into(),
            ));
        }

        for (k, v) in map {
            if !UPDATE_LIMITED_ALLOWLIST.contains(&k.as_str()) {
                return Err(Error::Validation(format!(
                    "disallowed or unknown limited field: `{k}`"
                )));
            }
            if PRICE_FIELDS.contains(&k.as_str()) {
                validate_price(k, v)?;
            }
        }

        self.guard.ensure_write_allowed()?;

        let existing = self
            .get_doc("limited", &id_str)?
            .ok_or_else(|| Error::Validation(format!("limited item not found: {id_str}")))?;

        let now = Utc::now().to_rfc3339();
        let mut patch = map.clone();
        let mut paths: Vec<String> = map.keys().cloned().collect();
        patch.insert("updatedAt".to_string(), Value::String(now));
        paths.push("updatedAt".to_string());

        let mut before = Map::new();
        let mut after = Map::new();
        for k in map.keys() {
            before.insert(k.clone(), existing.get(k).cloned().unwrap_or(Value::Null));
            after.insert(k.clone(), map.get(k).cloned().unwrap_or(Value::Null));
        }
        let summary = json!({ "id": id_str, "before": before, "after": after });

        self.guard.record_mutation(
            "updateLimited",
            &format!("limited/{id_str}"),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.update_doc("limited", &id_str, &patch, &paths)?;
        Ok(summary)
    }

    /// Update allowlisted `settings/siteConfig` keys (`popup` partial merge, `promoCodesEnabled`, `showPlantDescription`).
    pub fn update_settings(&self, patch_val: &Value) -> Result<Value> {
        let map = expect_object(patch_val, "updateSettings patch")?;
        if map.is_empty() {
            return Err(Error::Validation(
                "updateSettings patch cannot be empty".into(),
            ));
        }

        for k in map.keys() {
            if !matches!(
                k.as_str(),
                "popup" | "promoCodesEnabled" | "showPlantDescription"
            ) {
                return Err(Error::Validation(format!(
                    "disallowed or unknown settings key: `{k}`"
                )));
            }
        }
        if let Some(p) = map.get("popup") {
            if !p.is_object() {
                return Err(Error::Validation("settings.popup must be an object".into()));
            }
        }

        self.guard.ensure_write_allowed()?;

        let mut patch = DocFields::new();
        let mut paths = Vec::new();
        let mut changed = Vec::new();

        for (k, v) in map {
            if k == "popup" {
                let pmap = v.as_object().expect("validated object");
                let mut nested = Map::new();
                for (pk, pv) in pmap {
                    nested.insert(pk.clone(), pv.clone());
                    paths.push(format!("popup.{pk}"));
                    changed.push(format!("popup.{pk}"));
                }
                patch.insert("popup".to_string(), Value::Object(nested));
            } else {
                patch.insert(k.clone(), v.clone());
                paths.push(k.clone());
                changed.push(k.clone());
            }
        }

        let summary = json!({ "changedFields": changed });
        self.guard
            .record_mutation("updateSettings", "settings/siteConfig", summary.clone());

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        if self.get_doc("settings", "siteConfig")?.is_some() {
            self.update_doc("settings", "siteConfig", &patch, &paths)?;
        } else {
            self.create_doc("settings", "siteConfig", &patch)?;
        }
        Ok(summary)
    }

    /// Create or update a promo code in `promoCodes/{CODE}`.
    pub fn upsert_promo_code(&self, code_val: &Value, data_val: &Value) -> Result<Value> {
        let code = normalize_promo_code(code_val)?;
        let map = expect_object(data_val, "upsertPromoCode data")?;
        if map.is_empty() {
            return Err(Error::Validation(
                "upsertPromoCode data cannot be empty".into(),
            ));
        }

        for (k, v) in map {
            if !PROMO_ALLOWLIST.contains(&k.as_str()) {
                return Err(Error::Validation(format!(
                    "disallowed or unknown promo code field: `{k}`"
                )));
            }
            if matches!(k.as_str(), "value" | "minOrder" | "maxDiscount") {
                validate_price(k, v)?;
            }
        }

        self.guard.ensure_write_allowed()?;

        let existing = self.get_doc("promoCodes", &code)?;
        let now = Utc::now().to_rfc3339();
        let is_new = existing.is_none();

        let summary = json!({
            "code": code,
            "action": if is_new { "create" } else { "update" },
            "fields": map.keys().collect::<Vec<_>>()
        });
        self.guard.record_mutation(
            "upsertPromoCode",
            &format!("promoCodes/{code}"),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        if is_new {
            let mut doc = map.clone();
            doc.insert("code".to_string(), Value::String(code.clone()));
            doc.insert("createdAt".to_string(), Value::String(now.clone()));
            doc.insert("updatedAt".to_string(), Value::String(now));
            self.create_doc("promoCodes", &code, &doc)?;
        } else {
            let mut patch = map.clone();
            let mut paths: Vec<String> = map.keys().cloned().collect();
            patch.insert("code".to_string(), Value::String(code.clone()));
            paths.push("code".to_string());
            patch.insert("updatedAt".to_string(), Value::String(now));
            paths.push("updatedAt".to_string());
            self.update_doc("promoCodes", &code, &patch, &paths)?;
        }
        Ok(summary)
    }

    /// Delete a promo code. Requires `{ confirm: true }`.
    pub fn delete_promo_code(&self, code_val: &Value, opts: Option<&Value>) -> Result<Value> {
        let code = normalize_promo_code(code_val)?;
        require_confirm(opts, "deletePromoCode")?;
        self.guard.ensure_write_allowed()?;

        let _existing = self
            .get_doc("promoCodes", &code)?
            .ok_or_else(|| Error::Validation(format!("promo code not found: {code}")))?;

        let summary = json!({ "code": code, "deleted": true });
        self.guard.record_mutation(
            "deletePromoCode",
            &format!("promoCodes/{code}"),
            summary.clone(),
        );

        if self.guard.dry_run {
            return Ok(json!({ "dryRun": true, "wouldChange": summary }));
        }

        self.delete_doc("promoCodes", &code)?;
        Ok(summary)
    }

    // -----------------------------------------------------------------------
    // Internal helpers
    // -----------------------------------------------------------------------

    fn resolve_order(&self, id_or_order_id: &str) -> Result<Option<StoredDoc>> {
        if let Some(fields) = self.get_doc("orders", id_or_order_id)? {
            return Ok(Some(StoredDoc {
                id: id_or_order_id.to_string(),
                fields,
            }));
        }
        let matches = self.query_eq(
            "orders",
            "orderId",
            &Value::String(id_or_order_id.to_string()),
            1,
        )?;
        Ok(matches.into_iter().next())
    }

    #[allow(clippy::type_complexity)]
    fn resolve_order_items(
        &self,
        items_val: &[Value],
    ) -> Result<(Vec<Value>, u64, f64, Vec<String>, HashMap<String, u64>)> {
        let mut order_items = Vec::new();
        let mut total_items = 0u64;
        let mut original_amount = 0.0f64;
        let mut unsellable_ids = Vec::new();
        let mut qty_by_product: HashMap<String, u64> = HashMap::new();

        for item in items_val {
            let obj = item
                .as_object()
                .ok_or_else(|| Error::Validation("each order item must be an object".into()))?;
            if obj.contains_key("price") {
                return Err(Error::Validation(
                    "order item `price` is not accepted; prices are read server-side from products"
                        .to_string(),
                ));
            }
            let pid_val = obj
                .get("productId")
                .ok_or_else(|| Error::Validation("order item missing `productId`".into()))?;
            let pid = parse_id(pid_val, "productId")?;
            let qty_val = obj
                .get("quantity")
                .ok_or_else(|| Error::Validation("order item missing `quantity`".into()))?;
            let qty = parse_positive_quantity(qty_val)?;

            let pdoc = self
                .get_doc("products", &pid)?
                .ok_or_else(|| Error::Validation(format!("product not found: {pid}")))?;

            if !is_sellable(&pdoc) && !unsellable_ids.contains(&pid) {
                unsellable_ids.push(pid.clone());
            }

            let price = effective_price(&pdoc)?;
            let name = pdoc
                .get("title")
                .and_then(Value::as_str)
                .or_else(|| pdoc.get("commonName").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let image_url = pdoc
                .get("imageUrl")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();

            total_items += qty;
            original_amount += price * (qty as f64);
            *qty_by_product.entry(pid.clone()).or_insert(0) += qty;

            order_items.push(json!({
                "productId": pid,
                "name": name,
                "price": round_currency(price),
                "quantity": qty,
                "imageUrl": image_url
            }));
        }

        Ok((
            order_items,
            total_items,
            round_currency(original_amount),
            unsellable_ids,
            qty_by_product,
        ))
    }

    fn compute_promo_discount(
        &self,
        code: &str,
        original_amount: f64,
    ) -> Result<(f64, Option<String>, Option<f64>)> {
        let upper = code.trim().to_ascii_uppercase();
        let Some(promo) = self.get_doc("promoCodes", &upper)? else {
            return Err(Error::Validation(format!("promo code not found: {upper}")));
        };
        if promo.get("active").and_then(Value::as_bool) == Some(false) {
            return Err(Error::Validation(format!(
                "promo code is inactive: {upper}"
            )));
        }
        let dtype = promo
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("fixed")
            .to_ascii_lowercase();
        let dval = promo.get("value").and_then(Value::as_f64).unwrap_or(0.0);
        let max_disc = promo.get("maxDiscount").and_then(Value::as_f64);
        let disc = apply_discount(&dtype, dval, original_amount, max_disc);
        Ok((disc, Some(dtype), Some(dval)))
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit tested)
// ---------------------------------------------------------------------------

/// Compute whether a product is sellable according to Rosary Plant House site semantics.
///
/// `available !== false` AND in stock (where `"NA"` requires `inStock === true`,
/// numeric `0` with `inStock === false` is out of stock, and `"Available"` / `"Low"`
/// are sellable).
pub fn is_sellable(fields: &DocFields) -> bool {
    if !is_available(fields) {
        return false;
    }
    match fields.get("qtyAvailable") {
        Some(Value::String(s)) if s.eq_ignore_ascii_case("NA") => fields
            .get("inStock")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        Some(Value::Number(n)) => {
            n.as_f64().unwrap_or(0.0) > 0.0
                || fields
                    .get("inStock")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
        }
        Some(Value::String(_)) => true,
        _ => fields
            .get("inStock")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Returns `true` unless `available` is explicitly `false`.
pub fn is_available(fields: &DocFields) -> bool {
    fields.get("available").and_then(Value::as_bool) != Some(false)
}

/// Returns `true` if `inStock` is `true` (or derived from positive stock if missing).
pub fn is_in_stock(fields: &DocFields) -> bool {
    if let Some(b) = fields.get("inStock").and_then(Value::as_bool) {
        return b;
    }
    match fields.get("qtyAvailable") {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) > 0.0,
        Some(Value::String(s)) => !s.eq_ignore_ascii_case("NA"),
        _ => false,
    }
}

/// Returns `true` if stock is explicitly `"Low"` or a positive integer `<= 5`.
pub fn is_low_stock(fields: &DocFields) -> bool {
    match fields.get("qtyAvailable") {
        Some(Value::String(s)) => s.eq_ignore_ascii_case("Low"),
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(0.0);
            v > 0.0 && v <= 5.0
        }
        _ => false,
    }
}

/// Map a stock state keyword (`available|low|out`) to `(qtyAvailable, inStock)`.
pub fn map_stock_state(state: &str) -> Result<(Value, bool)> {
    match state {
        "available" => Ok((Value::String("Available".to_string()), true)),
        "low" => Ok((Value::String("Low".to_string()), true)),
        "out" => Ok((Value::String("NA".to_string()), false)),
        other => Err(Error::Validation(format!(
            "invalid stock state `{other}`; expected one of: available, low, out"
        ))),
    }
}

/// Compute discounted amount for percentage or fixed promo codes.
pub fn apply_discount(
    discount_type: &str,
    value: f64,
    original_amount: f64,
    max_discount: Option<f64>,
) -> f64 {
    let raw = match discount_type {
        "percent" | "percentage" => original_amount * (value.max(0.0) / 100.0),
        _ => value.max(0.0),
    };
    let capped = match max_discount {
        Some(m) if m >= 0.0 => raw.min(m),
        _ => raw,
    };
    round_currency(capped.min(original_amount).max(0.0))
}

/// Round a floating-point currency amount to 2 decimal places.
pub fn round_currency(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn effective_price(fields: &DocFields) -> Result<f64> {
    if let Some(sp) = fields.get("salesPrice").and_then(Value::as_f64) {
        if sp.is_finite() && sp > 0.0 {
            return Ok(sp);
        }
    }
    if let Some(p) = fields.get("price").and_then(Value::as_f64) {
        if p.is_finite() && p >= 0.0 {
            return Ok(p);
        }
    }
    Err(Error::Validation(
        "product has no valid numeric price".to_string(),
    ))
}

fn stock_summary(id: &str, fields: &DocFields) -> Value {
    json!({
        "id": id,
        "title": fields.get("title").cloned().unwrap_or(Value::Null),
        "qtyAvailable": fields.get("qtyAvailable").cloned().unwrap_or(Value::Null),
        "inStock": is_in_stock(fields),
        "available": is_available(fields),
        "sellable": is_sellable(fields)
    })
}

fn project_product(doc: Value, fields_opt: Option<&[String]>) -> Value {
    let Some(obj) = doc.as_object() else {
        return doc;
    };
    match fields_opt {
        Some(list) if list.iter().any(|f| f == "*") => Value::Object(obj.clone()),
        Some(list) => {
            let mut out = Map::new();
            for key in list {
                if let Some(v) = obj.get(key) {
                    out.insert(key.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        None => {
            let mut out = Map::new();
            for &key in DEFAULT_PRODUCT_FIELDS {
                if let Some(v) = obj.get(key) {
                    out.insert(key.to_string(), v.clone());
                }
            }
            Value::Object(out)
        }
    }
}

fn product_matches(doc: &StoredDoc, lower_query: &str, include_internal_name: bool) -> bool {
    if doc.id.to_ascii_lowercase().contains(lower_query) {
        return true;
    }
    let keys: &[&str] = if include_internal_name {
        &["title", "commonName", "category", "id", "name"]
    } else {
        &["title", "commonName", "category", "id"]
    };
    for &k in keys {
        if let Some(s) = doc.fields.get(k).and_then(Value::as_str) {
            if s.to_ascii_lowercase().contains(lower_query) {
                return true;
            }
        }
    }
    false
}

fn sort_docs_by_id(docs: &mut [StoredDoc]) {
    docs.sort_by(|a, b| match (a.id.parse::<u64>(), b.id.parse::<u64>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => a.id.cmp(&b.id),
    });
}

fn order_sort_key(doc: &StoredDoc) -> (i64, String) {
    let ts = parse_doc_timestamp(doc.fields.get("createdAt"))
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(i64::MIN);
    let oid = doc
        .fields
        .get("orderId")
        .and_then(Value::as_str)
        .unwrap_or(&doc.id)
        .to_string();
    (ts, oid)
}

fn parse_doc_timestamp(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let s = v?.as_str()?;
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_id(val: &Value, label: &str) -> Result<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(Error::Validation(format!("{label} cannot be empty")));
            }
            if trimmed.contains('/') {
                return Err(Error::Validation(format!("{label} cannot contain `/`")));
            }
            Ok(trimmed.to_string())
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.to_string())
            } else if let Some(u) = n.as_u64() {
                Ok(u.to_string())
            } else {
                Err(Error::Validation(format!(
                    "{label} must be a string or integer"
                )))
            }
        }
        _ => Err(Error::Validation(format!(
            "{label} must be a string or integer"
        ))),
    }
}

fn opts_as_map(opts: Option<&Value>) -> Result<Option<&Map<String, Value>>> {
    match opts {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(m)) => Ok(Some(m)),
        Some(_) => Err(Error::Validation("options must be an object".into())),
    }
}

fn expect_object<'a>(val: &'a Value, label: &str) -> Result<&'a Map<String, Value>> {
    val.as_object()
        .ok_or_else(|| Error::Validation(format!("{label} must be an object")))
}

fn opt_string(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<String>> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim().to_string())),
        Some(_) => Err(Error::Validation(format!("`{key}` must be a string"))),
    }
}

fn opt_bool(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<bool>> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(Error::Validation(format!("`{key}` must be a boolean"))),
    }
}

fn opt_usize(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<usize>> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(|u| Some(u as usize))
            .ok_or_else(|| Error::Validation(format!("`{key}` must be a non-negative integer"))),
        Some(_) => Err(Error::Validation(format!(
            "`{key}` must be a non-negative integer"
        ))),
    }
}

fn opt_f64(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<f64>> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let f = n
                .as_f64()
                .ok_or_else(|| Error::Validation(format!("`{key}` must be a finite number")))?;
            if !f.is_finite() {
                return Err(Error::Validation(format!("`{key}` must be finite")));
            }
            Ok(Some(f))
        }
        Some(_) => Err(Error::Validation(format!("`{key}` must be a number"))),
    }
}

fn opt_non_neg_f64(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<f64>> {
    match opt_f64(map, key)? {
        None => Ok(None),
        Some(f) if f < 0.0 => Err(Error::Validation(format!("`{key}` must be >= 0"))),
        Some(f) => Ok(Some(f)),
    }
}

fn opt_string_vec(map: Option<&Map<String, Value>>, key: &str) -> Result<Option<Vec<String>>> {
    match map.and_then(|m| m.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| Error::Validation(format!("`{key}` entries must be strings")))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(Error::Validation(format!(
            "`{key}` must be an array of strings"
        ))),
    }
}

fn validate_price(field: &str, value: &Value) -> Result<()> {
    let n = value
        .as_f64()
        .ok_or_else(|| Error::Validation(format!("`{field}` must be a number >= 0")))?;
    if !n.is_finite() || n < 0.0 {
        return Err(Error::Validation(format!(
            "`{field}` must be a finite number >= 0"
        )));
    }
    Ok(())
}

fn parse_non_negative_quantity(val: &Value) -> Result<u64> {
    let n = val
        .as_u64()
        .ok_or_else(|| Error::Validation("quantity must be a non-negative integer".into()))?;
    Ok(n)
}

fn parse_positive_quantity(val: &Value) -> Result<u64> {
    let n = val
        .as_u64()
        .filter(|&q| q > 0)
        .ok_or_else(|| Error::Validation("quantity must be a positive integer".into()))?;
    Ok(n)
}

fn validate_order_status(status: &str) -> Result<()> {
    if VALID_ORDER_STATUSES.contains(&status) {
        Ok(())
    } else {
        Err(Error::Validation(format!(
            "invalid order status `{status}`; expected one of: {}",
            VALID_ORDER_STATUSES.join(", ")
        )))
    }
}

fn require_confirm(opts: Option<&Value>, op: &str) -> Result<()> {
    let confirmed = opts_as_map(opts)?
        .and_then(|m| m.get("confirm"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !confirmed {
        return Err(Error::Validation(format!(
            "{op} requires {{ confirm: true }}"
        )));
    }
    Ok(())
}

fn normalize_promo_code(val: &Value) -> Result<String> {
    let raw = val
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Validation("promo code must be a non-empty string".into()))?;
    let upper = raw.to_ascii_uppercase();
    if !upper
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(Error::Validation(
            "promo code may only contain A-Z, 0-9, `_`, and `-`".into(),
        ));
    }
    Ok(upper)
}

fn slugify(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in input.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

/// Unbiased random selection using rejection sampling from OS CSPRNG.
fn random_from_alphabet(alphabet: &[u8], len: usize) -> Result<String> {
    let n = alphabet.len();
    let limit = (256 / n) * n; // rejection threshold eliminates modulo bias
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 32];
    while out.len() < len {
        getrandom::getrandom(&mut buf)
            .map_err(|e| Error::Firestore(format!("CSPRNG failure: {e}")))?;
        for &b in &buf {
            if (b as usize) < limit {
                out.push(alphabet[(b as usize) % n] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Generate a human order ID of the form `RPH-YYYYMMDD-XXXXXX` with unbiased randomness.
pub fn generate_order_id() -> Result<String> {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let date = Utc::now().format("%Y%m%d");
    let suffix = random_from_alphabet(ALPHABET, 6)?;
    Ok(format!("RPH-{date}-{suffix}"))
}

/// Generate a 20-character Firestore-style document ID with unbiased randomness.
pub fn generate_firestore_id() -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    random_from_alphabet(ALPHABET, 20)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firestore::FakeBackend;

    #[test]
    fn stock_state_mapping_matches_site_semantics() {
        assert_eq!(
            map_stock_state("available").unwrap(),
            (json!("Available"), true)
        );
        assert_eq!(map_stock_state("low").unwrap(), (json!("Low"), true));
        assert_eq!(map_stock_state("out").unwrap(), (json!("NA"), false));
        assert!(map_stock_state("bogus").is_err());
    }

    #[test]
    fn sellable_semantics_handle_all_qty_forms() {
        let mut f = DocFields::new();
        f.insert("available".into(), json!(true));
        f.insert("qtyAvailable".into(), json!("Available"));
        f.insert("inStock".into(), json!(true));
        assert!(is_sellable(&f));

        f.insert("available".into(), json!(false));
        assert!(!is_sellable(&f));

        f.insert("available".into(), json!(true));
        f.insert("qtyAvailable".into(), json!("NA"));
        f.insert("inStock".into(), json!(false));
        assert!(!is_sellable(&f));

        f.insert("qtyAvailable".into(), json!(0));
        f.insert("inStock".into(), json!(false));
        assert!(!is_sellable(&f));

        f.insert("qtyAvailable".into(), json!(3));
        f.insert("inStock".into(), json!(true));
        assert!(is_sellable(&f));
    }

    #[test]
    fn order_discount_math_caps_cleanly() {
        assert_eq!(apply_discount("percent", 10.0, 500.0, None), 50.0);
        assert_eq!(apply_discount("percent", 50.0, 500.0, Some(100.0)), 100.0);
        assert_eq!(apply_discount("fixed", 999.0, 200.0, None), 200.0);
    }

    #[test]
    fn writes_gate_blocks_mutations_when_disabled() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        fb.seed_json(
            "products",
            "1",
            json!({ "id": "1", "title": "Sample Fern", "qtyAvailable": "Available", "inStock": true, "available": true }),
        );
        let api = RosaryApi::new(
            Arc::clone(&fb),
            ExecutionGuard::new(false, false, 200, 50, AuditLogger::default()),
        );
        let err = api
            .set_stock(&json!("1"), &json!({ "state": "out" }))
            .unwrap_err();
        assert!(matches!(err, Error::WritesDisabled));
        assert_eq!(fb.counts().1, 0);
    }

    #[test]
    fn dry_run_records_mutation_without_writing_backend() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        fb.seed_json(
            "products",
            "1",
            json!({ "id": "1", "title": "Sample Fern", "qtyAvailable": "Available", "inStock": true, "available": true }),
        );
        let api = RosaryApi::new(
            Arc::clone(&fb),
            ExecutionGuard::new(true, true, 200, 50, AuditLogger::default()),
        );
        let res = api
            .set_stock(&json!("1"), &json!({ "state": "low" }))
            .unwrap();
        assert_eq!(res["dryRun"], true);
        assert_eq!(fb.counts().1, 0);
        assert_eq!(api.mutations().len(), 1);
        assert_eq!(
            fb.snapshot_doc("products", "1").unwrap()["qtyAvailable"],
            "Available"
        );
    }

    #[test]
    fn update_product_rejects_name_stock_and_unknown_fields() {
        let fb = Arc::new(FakeBackend::new("fake-proj"));
        fb.seed_json(
            "products",
            "1",
            json!({ "id": "1", "title": "Sample Fern", "name": "internal-slug", "price": 100 }),
        );
        let api = RosaryApi::new(
            Arc::clone(&fb),
            ExecutionGuard::new(true, false, 200, 50, AuditLogger::default()),
        );
        assert!(api
            .update_product(&json!("1"), &json!({ "name": "bad" }))
            .is_err());
        assert!(api
            .update_product(&json!("1"), &json!({ "id": "2" }))
            .is_err());
        assert!(api
            .update_product(&json!("1"), &json!({ "qtyAvailable": 5 }))
            .is_err());
        assert!(api
            .update_product(&json!("1"), &json!({ "inStock": false }))
            .is_err());
        assert!(api
            .update_product(&json!("1"), &json!({ "bogus": true }))
            .is_err());
        assert!(api
            .update_product(&json!("1"), &json!({ "price": -5 }))
            .is_err());
    }

    #[test]
    fn generated_ids_have_expected_format() {
        let oid = generate_order_id().unwrap();
        assert!(oid.starts_with("RPH-"));
        assert_eq!(oid.len(), 19);
        let did = generate_firestore_id().unwrap();
        assert_eq!(did.len(), 20);
        assert!(did.bytes().all(|b| b.is_ascii_alphanumeric()));
    }
}
