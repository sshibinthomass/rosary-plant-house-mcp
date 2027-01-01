# Rosary Plant House MCP — design brief (MCP 2.0 code mode)

Build a production-quality Rust project in this directory: an MCP server
("plugin for AI agents") for Rosary Plant House's Firebase/Firestore, using
the **MCP 2.0 / code-mode** pattern (Cloudflare Code Mode / Anthropic code
execution with MCP): the agent does NOT get dozens of tools or raw data dumps.
It gets exactly two tools, writes JavaScript, the code runs in a sandbox
inside this binary against a typed `rosary` API, and only the value the code
returns (plus capped logs) comes back — only the necessary data.

## Hard rules

- NEVER read, print, copy or embed any credential. Do not open
  `~/workspace/.secrets/` or any `.env`. The service-account key is supplied
  at runtime via env var path only; Muse tests live afterwards.
- No secrets, customer data, or real order data in code, tests, fixtures,
  examples or README. Use obviously fake examples.
- `.gitignore` must cover: `target/`, `*.json` credential files
  (`*firebase-adminsdk*.json`, `service-account*.json`, `.env*` except
  `.env.example`), logs, editor files.
- Rust toolchain: `export PATH=$HOME/workspace/tools/rust/cargo/bin:$PATH`
  and `RUSTUP_HOME=$HOME/workspace/tools/rust/rustup
  CARGO_HOME=$HOME/workspace/tools/rust/cargo` before cargo commands.
- Finish with `cargo test` and `cargo build --release` passing, and
  `cargo clippy` clean or warnings explained. Report files + test results.

## Architecture

Single binary crate `rosary-plant-house-mcp` (edition 2021). Suggested deps
(pin current compatible versions, prefer rustls/no OpenSSL):
`serde`, `serde_json`, `ureq` (rustls, json), `rquickjs` (bundled QuickJS for
the JS sandbox), `rsa` + `sha2` + `base64ct` (RS256 JWT signing for Google
service-account OAuth), `chrono` or `time`, `thiserror`, `rand` or getrandom
for order IDs. Avoid async/tokio: MCP stdio loop and HTTP are synchronous.

Modules: `main.rs` (CLI), `mcp.rs` (JSON-RPC stdio), `spec.rs` (operation
catalog for search), `sandbox.rs` (QuickJS execute/search), `api.rs`
(rosary.* operations + validation), `firestore.rs` (REST client + Value
codec + OAuth token), `mask.rs` (PII masking), `config.rs` (env config).

Backend trait so tests use a FakeBackend (in-memory docs) and production uses
Firestore REST. All api.rs logic works against the trait.

### Firestore access (no official Rust Admin SDK)

- Service account JSON path from `ROSARY_FIREBASE_CREDENTIALS`, falling back
  to `GOOGLE_APPLICATION_CREDENTIALS`. Parse `project_id`, `client_email`,
  `private_key`, `token_uri` (default https://oauth2.googleapis.com/token).
- OAuth2 JWT bearer: RS256 JWT (iss=client_email, scope=
  `https://www.googleapis.com/auth/datastore`, aud=token_uri, exp=iat+3600),
  exchange for access token, cache until 60s before expiry. Never log token
  or key. Refuse credential files with group/other-readable permissions on
  Unix? Warn on stderr instead of refusing (usability), document chmod 600.
- REST: `https://firestore.googleapis.com/v1/projects/{project}/databases/(default)/documents`
  GET doc, list collection (pageSize/pageToken), PATCH with
  `updateMask.fieldPaths` + `currentDocument.exists=true`, POST create with
  `documentId`, DELETE, and `:runQuery` structured query for orderId lookup.
- Full Firestore Value codec: null, boolean, integer (string), double
  (incl. NaN/Infinity strings), string, timestamp (RFC3339 string),
  array, map, bytes/reference/geoPoint pass-through as tagged objects.
  Decode to plain JSON for the sandbox; encode plain JSON back, with
  integer-vs-double preserved sensibly (JSON integer -> integerValue).
- Errors: map HTTP status + Firestore error body to clean messages, never
  include Authorization header or credential contents.

### Config env vars

- `ROSARY_FIREBASE_CREDENTIALS` / `GOOGLE_APPLICATION_CREDENTIALS` (path)
- `ROSARY_FIREBASE_PROJECT_ID` (optional override; default from key file)
- `ROSARY_ALLOW_WRITES` (`1`/`true` enables write operations; default OFF =
  read-only server)
- `ROSARY_MAX_RESULT_CHARS` (default 24000)
- `ROSARY_EXECUTE_TIMEOUT_MS` (default 30000), `ROSARY_SANDBOX_MEMORY_MB`
  (default 64)
- `ROSARY_AUDIT_LOG` (optional path; append one JSON line per write op:
  timestamp, op, target id, dry_run — never payloads with customer PII,
  never secrets)

## MCP surface (stdio, JSON-RPC 2.0, newline-delimited)

Methods: `initialize` (negotiate protocolVersion: echo client's if in
{2024-11-05, 2025-03-26, 2025-06-18, 2025-11-25}, else 2025-06-18;
capabilities tools; serverInfo name/version; instructions explaining code
mode briefly), `notifications/initialized`, `ping`, `tools/list`,
`tools/call`. Unknown method -> -32601. Tool errors -> result with
`isError: true` and clean message (not protocol errors) for runtime failures.

Exactly two tools, with compact descriptions containing 1-2 tiny examples
(total tool surface should stay ~1k tokens):

1. `search` — input `{ code?: string, query?: string }`.
   - With `code`: run JS in sandbox with global `spec` = array of operation
     descriptors `{name, signature, description, write, params, returns,
     example}`; code is an async function body, `return` the filtered
     subset. Example:
     `return spec.filter(op => op.name.includes('stock'))`
   - With `query`: keyword match over name/description, return matches.
   - Returns only matching descriptors (capped).
2. `execute` — input `{ code: string, dry_run?: boolean,
   max_result_chars?: number }`. Code is an async JS function body with
   global `rosary` API + `console.log`. Bindings are synchronous but
   `await` works. Only the returned value + capped logs + list of mutations
   performed/planned come back. Result JSON truncated to max chars with a
   clear `truncated: true` marker (valid JSON wrapper:
   `{result, logs, mutations, truncated}`).

Sandbox security (critical): QuickJS context with ONLY `rosary`/`spec` and
`console` injected. No filesystem, network, env, process, timers that block,
no `eval` escape to host. Set memory limit, stack size, and interrupt
handler enforcing wall-clock deadline + operation budget. Fresh context per
call. Cap code size (64KB), log lines/chars, and number of backend calls per
execution (e.g. 200) and writes per execution (e.g. 50).

## The `rosary` API (inside execute)

All functions take/return plain JSON values. Throw JS errors with clean
messages on validation failure.

Reads:
- `rosary.stats()` -> {products:{total,inStock,outOfStock,hidden,lowStock},
  orders:{total,byStatus,pendingRevenue}, limited:{total,available},
  writesEnabled, projectId}
- `rosary.products(opts?)` opts {search, category, inStock, available,
  limit=1000, offset, includeInternalName=false, fields?} -> array.
  Default summary fields: id, title, commonName, category, price,
  salesPrice, qtyAvailable, inStock, available, size. `fields:["*"]` = all
  except internal `name` unless includeInternalName.
- `rosary.product(id)` -> full product or null (internal name excluded
  unless opts). Accept numeric or string id.
- `rosary.checkStock(idOrSearch)` -> {id,title,qtyAvailable,inStock,
  available, sellable} or array of matches for search text.
- `rosary.orders(opts?)` opts {status, limit=100, offset, sinceDays,
  includeCustomer=false, archived} -> newest first; customer masked by
  default (name kept, phone/whatsapp masked to last 2 digits, address
  removed) unless includeCustomer:true.
- `rosary.order(id)` -> by Firestore doc id OR human orderId
  (RPH-YYYYMMDD-XXXXXX lookup via query). Masking same rule via opts arg
  `rosary.order(id, {includeCustomer:true})`.
- `rosary.limited(opts?)`, `rosary.settings()`, `rosary.promoCodes()`,
  `rosary.checkoutAttempts(opts?)` (masked customer, limit default 20).

Writes (each checks writesEnabled; in dry_run, validate + record planned
mutation, return {dryRun:true, wouldChange:{...before/after summary}}):
- `rosary.setStock(id, {state, quantity, available})` state in
  available|low|out ; mapping to site semantics below. Also accept
  `{quantity: n}` alone. Returns updated stock summary.
- `rosary.updateProduct(id, patch)` allowlist only: title, commonName,
  category, price, salesPrice, originalPrice, description, size, sunlight,
  watering, transit, demand, placeAvailable, indoor, hanging, mother,
  combo, isRestocked, imageUrl, imageUrls, available. Reject `name`, `id`,
  `qtyAvailable`, `inStock` here (point to setStock), reject unknown fields.
  Validate prices >= 0 numbers.
- `rosary.createProduct(data)` -> assigns next numeric id (max existing
  numeric id + 1, create with precondition exists=false, retry on conflict
  up to 5), sets id field, defaults available=true, inStock per stock,
  createdAt/updatedAt server time (RFC3339 now). Internal `name` defaults
  to lowercase slug of title if not provided... but never required from
  agent; accept optional internalName.
- `rosary.deleteProduct(id, {confirm:true})` — confirm required.
- `rosary.createOrder({items:[{productId,quantity}], customer:{name,phone,
  whatsapp,address,pincode,district,state,userId?}, deliveryCharge?,
  manualDiscount?, promoCode?, discountAmount?, decrementStock=false,
  status="pending"})` — prices/names/images read from products server-side
  (never trust agent-supplied price; ignore/reject price in items),
  validate products exist + sellable (warn list if not sellable but still
  allow? No: throw listing unsellable ids unless `allowUnsellable:true`),
  compute totalItems, originalAmount, totalAmount =
  original - discount - manualDiscount + deliveryCharge (floor 0),
  generate orderId RPH-YYYYMMDD-XXXXXX (unbiased random), create doc,
  set orderUrl https://rosaryplanthouse.com/order/{docId} (patch after
  create or pre-generate doc id client-side — pre-generate 20-char
  Firestore-style id and create with documentId + exists=false).
  decrementStock: only for numeric qtyAvailable, floor 0, update inStock.
- `rosary.updateOrderStatus(id, status)` status in
  pending|confirmed|shipped|delivered|cancelled. Sets updatedAt. Return
  {id, orderId, previousStatus, status}.
- `rosary.updateOrder(id, patch)` allowlist: deliveryCharge,
  manualDiscount, archived, customer (partial merge), note? (adminNote).
  Recompute totalAmount when deliveryCharge/manualDiscount change if
  originalAmount known.
- `rosary.updateOrderItems(id, items)` recompute totals like site
  (prices from products), promo re-apply simple percentage/fixed if present.
- `rosary.archiveOrder(id)` / unarchive via updateOrder.
- `rosary.updateLimited(id, patch)` allowlist incl. available, price,
  title...; `rosary.updateSettings(patch)` allowlist top-level keys
  popup, promoCodesEnabled, showPlantDescription (popup partial merge).
- `rosary.upsertPromoCode(code, data)`, `rosary.deletePromoCode(code,
  {confirm:true})`.

Every write sets `updatedAt` where the collection uses it. Every write
returns a compact before/after summary, not the whole doc.

## Real data schema (verified live 2027-01-01, shapes only)

- `products/{numericId}` 313 docs: available bool (false=hidden/not live,
  62), category, combo, commonName, createdAt, demand, description, hanging,
  id string, imageUrl, imageUrls[], inStock bool, indoor, isRestocked,
  mother, name (INTERNAL worker name — never customer-facing, never
  overwrite via updateProduct), originalPrice, placeAvailable, price,
  qtyAvailable (number | "Available" | "Low" | "NA"), salesPrice, size,
  sunlight, title, transit, updatedAt, watering.
  Sellable on site = `available !== false && (qtyAvailable !== 'NA' ||
  inStock)`. setStock mapping: state available -> qtyAvailable="Available",
  inStock=true; low -> "Low", true; out -> "NA", false; quantity n ->
  qtyAvailable=n, inStock=n>0. `available` flag separate (live/hidden).
- `orders/{docId}` ~171 docs: orderId "RPH-...", orderUrl, items[]
  {productId,name,price,quantity,imageUrl}, totalAmount, totalItems,
  originalAmount?, promoCode?, discountAmount/Type/Value?, deliveryCharge?,
  manualDiscount?, customer{userId,name,phone,whatsapp,address,pincode,
  district,state}, status pending|confirmed|shipped|delivered|cancelled,
  archived?, createdAt, updatedAt.
- `limited/{id}` 3 docs: like products subset (available, commonName,
  imageUrl(s), price, size, sunlight, title, transit, watering...).
- `settings/siteConfig`: popup{...}, promoCodesEnabled,
  showPlantDescription. `promoCodes/{CODE}` (may be empty).
  `checkoutAttempts/{id}`: masked reads only. `counters/{id}` internal —
  do not expose. users/visitor collections — do NOT expose (privacy).

## CLI (same binary, for humans + testing)

- `rosary-plant-house-mcp` or `... serve` — MCP stdio server (default).
- `... check` — verify credentials + connectivity, print project id,
  writes enabled, product/order counts (no secrets/PII).
- `... search '<js code>'` / `... search --query stock`
- `... exec '<js code>' [--dry-run]` / `... exec --file script.js`
- `... print-config` — print MCP client JSON snippet (Claude Code /
  Antigravity / Cursor style) with env placeholders.
- `... --help`, `... --version`. Logs to stderr only; stdout is MCP/JSON.

## Repo files

- `README.md` — proper guide (Muse will polish): what/why code mode,
  architecture diagram (ascii), security model, install from source
  (rustup, cargo install --path .), create Firebase service-account key
  step-by-step (Firebase Console -> Project settings -> Service accounts ->
  Generate new private key; also Google Cloud IAM least-privilege option:
  custom role with datastore entities get/list/create/update/delete only,
  or roles/datastore.user; warn key = full DB access, chmod 600, never
  commit/share, rotate/revoke), env vars, MCP config snippets for Claude
  Code, Antigravity, Cursor, generic; usage examples (search + execute JS
  snippets for stock check, low-stock list, pending orders summary, set
  stock, create order, change status — each returning only necessary data),
  CLI usage, dry-run + writes gate explanation, troubleshooting
  (401/403, permission denied, key path), development + tests, license MIT.
- `types/rosary.d.ts` — TypeScript declarations of the rosary API + spec,
  for agents/editors (documentation artifact).
- `examples/` — a few .js execute snippets.
- `.env.example` (placeholders only), `LICENSE` (MIT, SHIBIN),
  `.gitignore`, `docs/design.md` (this file, keep).
- Tests: unit (value codec round-trip, masking, stock mapping, order total
  math, spec search, validation rejects name/unknown fields, writes gate,
  dry-run records mutation without backend write, sandbox has no fs/env/
  network globals, sandbox timeout/memory, result truncation) +
  integration-style tests against FakeBackend through the sandbox execute
  path and MCP tools/call handler (initialize/tools/list/search/execute).

Quality bar: no unwrap/panic on user input paths, clear error messages,
doc comments on public items, `cargo fmt` applied.
