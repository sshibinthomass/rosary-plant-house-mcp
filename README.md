# rosary-plant-house-mcp

An **MCP 2.0 code-mode** server (plugin for AI agents) for Rosary Plant House's Firebase/Firestore database, built in Rust with an embedded **QuickJS** sandbox.

Instead of registering dozens of individual MCP tools and dumping entire collections into the model's context window, this server exposes **exactly two tools**:

1. `search` — discover operations in the `rosary` API catalog via keywords or JS filtering over `spec`.
2. `execute` — run agent-authored JavaScript in a locked-down QuickJS sandbox against the typed `rosary.*` API and return **only** the computed value (plus capped logs and mutation summaries).

## Architecture

```text
+------------------+    stdio JSON-RPC 2.0     +-----------------------------+
|   AI Agent /     | <-----------------------> |  rosary-plant-house-mcp     |
|   MCP Client     |   tools: search, execute  |  (src/mcp.rs)               |
+------------------+                           +-------------+---------------+
                                                             |
                                                             v
                                               +-----------------------------+
                                               |  QuickJS Sandbox (fresh     |
                                               |  context per call)          |
                                               |  - mem/stack/time limits    |
                                               |  - no fs/net/env/process    |
                                               |  - ONLY rosary/spec/console |
                                               +-------------+---------------+
                                                             |
                                                             v
                                               +-----------------------------+
                                               |  rosary.* API (src/api.rs)  |
                                               |  - strict validation        |
                                               |  - PII masking (src/mask)   |
                                               |  - writes gate + dry_run    |
                                               |  - audit JSONL (no PII)     |
                                               +-------------+---------------+
                                                             |
                                     +-----------------------+----------------------+
                                     |                                              |
                                     v                                              v
                       +---------------------------+                  +---------------------------+
                       | FirestoreRestClient       |                  | FakeBackend               |
                       | (service-account RS256    |                  | (in-memory for tests)     |
                       |  OAuth2 JWT + REST v1)    |                  +---------------------------+
                       +---------------------------+
```

## Security Model

- **Sandboxed QuickJS**: Fresh `Runtime` and `Context` per call with configurable memory limit (`ROSARY_SANDBOX_MEMORY_MB`, default 64 MB), 512 KB stack limit, interrupt handler enforcing wall-clock timeout (`ROSARY_EXECUTE_TIMEOUT_MS`, default 30 s) and step budget, 64 KB code size cap, backend-call budget (200), write budget (50), and log caps (100 lines / 8000 chars). No `fs`, `fetch`, `process`, `require`, `Deno`, `os`, `std`, or `setTimeout` globals exist.
- **Read-only by default**: Writes fail unless `ROSARY_ALLOW_WRITES=1` or `true`.
- **Dry-run preview**: Pass `dry_run: true` to `execute` (or `--dry-run` in CLI) to validate inputs and return planned before/after changes without mutating Firestore. Dry-run works even on a read-only server.
- **PII masking**: Orders mask `phone`/`whatsapp` to the last 2 digits and strip `address`, `pincode`, and `userId` unless `includeCustomer: true` is explicitly passed. `checkoutAttempts` are **always** masked.
- **Internal data isolation**: Product internal worker `name` is excluded from reads unless `includeInternalName: true` and rejected on `updateProduct`. Internal `counters`, `users`, and visitor collections are never exposed.
- **Secret hygiene**: OAuth tokens, private keys, and `Authorization` headers are never logged or echoed in errors. Unix credential files readable by group/other emit a stderr warning recommending `chmod 600`.
- **Server-side pricing**: `createOrder` and `updateOrderItems` reject caller-supplied `price` fields and read prices/names/images directly from `products`.

## Install from Source

Requires Rust (1.87+ recommended) and a C compiler (`gcc`/`cc`) for compiling the bundled QuickJS engine.

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
git clone https://github.com/sshibinthomass/rosary-plant-house-mcp.git
cd rosary-plant-house-mcp
cargo install --path .
```

`cargo install` puts the binary in `~/.cargo/bin/rosary-plant-house-mcp`
(on Windows: `%USERPROFILE%\.cargo\bin\rosary-plant-house-mcp.exe` — use
that full path as the MCP `command` if it is not on your `PATH`).

Or build in release mode without installing:

```bash
cargo build --release
# Binary: ./target/release/rosary-plant-house-mcp
```

## Create a Firebase Service-Account Key

> **Warning:** A Firebase Admin service-account key grants broad access to your project's database. Restrict permissions with IAM whenever possible, keep the file at `chmod 600`, never commit or share it, and rotate/revoke it immediately if exposed.

### Option A: Firebase Console (quickest)

1. Open the [Firebase Console](https://console.firebase.google.com/) and select your project.
2. Go to **Project settings** -> **Service accounts**.
3. Click **Generate new private key** and confirm.
4. Save the JSON file outside any git repository and lock down permissions:

```bash
chmod 600 /secure/path/to/firebase-adminsdk-key.json
```

### Option B: Google Cloud IAM (least privilege, recommended)

1. Open **Google Cloud Console** -> **IAM & Admin** -> **Roles** and optionally create a custom role containing only the Firestore entity permissions needed:
   - `datastore.entities.get`
   - `datastore.entities.list`
   - `datastore.entities.create`
   - `datastore.entities.update`
   - `datastore.entities.delete`
   (Or use the built-in `roles/datastore.user` role.)
2. Go to **IAM & Admin** -> **Service Accounts** -> **Create Service Account**, attach that role, then create a JSON key under **Keys** -> **Add Key** -> **Create new key** -> **JSON**.
3. Run `chmod 600 /secure/path/to/service-account-key.json`.

### Verify the key

```bash
ROSARY_FIREBASE_CREDENTIALS=/secure/path/to/key.json rosary-plant-house-mcp check
```

This prints the project ID and product/order counts only — no secrets and
no customer data. Writes stay disabled until you set
`ROSARY_ALLOW_WRITES=true`.

## Environment Variables

See [`.env.example`](.env.example).

| Variable | Default | Description |
| --- | --- | --- |
| `ROSARY_FIREBASE_CREDENTIALS` | — | Path to service-account JSON key file |
| `GOOGLE_APPLICATION_CREDENTIALS` | — | Fallback path if `ROSARY_FIREBASE_CREDENTIALS` is unset |
| `ROSARY_FIREBASE_PROJECT_ID` | key's `project_id` | Optional Firebase project ID override |
| `ROSARY_ALLOW_WRITES` | `false` | Set to `1` or `true` to enable write operations |
| `ROSARY_MAX_RESULT_CHARS` | `24000` | Max serialized JSON chars for `result` (truncated cleanly with `truncated: true`) |
| `ROSARY_EXECUTE_TIMEOUT_MS` | `30000` | QuickJS wall-clock timeout in milliseconds |
| `ROSARY_SANDBOX_MEMORY_MB` | `64` | QuickJS memory limit in megabytes |
| `ROSARY_AUDIT_LOG` | — | Optional JSONL file path logging `{timestamp, op, target, dry_run}` per write (no PII/secrets) |
| `ROSARY_CA_BUNDLE` | — | Optional extra PEM CA bundle to trust (TLS-inspecting proxies). Standard `HTTPS_PROXY`/`ALL_PROXY` and `SSL_CERT_FILE` are honoured automatically |

## MCP Client Configuration

Run `rosary-plant-house-mcp print-config` to output a starter snippet. Replace the placeholder path with your local key file.

### Claude Code / Claude Desktop / Generic MCP

```json
{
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
}
```

Claude Code users can also register it from the CLI:

```bash
claude mcp add rosary-plant-house \
  -e ROSARY_FIREBASE_CREDENTIALS=/absolute/path/to/firebase-adminsdk-key.json \
  -e ROSARY_ALLOW_WRITES=false \
  -- rosary-plant-house-mcp serve
```

### Antigravity / Cursor

Add the same `rosary-plant-house` entry under `mcpServers` in your client's MCP configuration file (`~/.cursor/mcp.json` for Cursor, or your Antigravity MCP config). Enable writes only when intentionally running mutating tasks (`"ROSARY_ALLOW_WRITES": "true"`).

## API Surface (inside `execute`)

Use the `search` tool to get exact signatures/examples on demand — that is
the point of code mode — but for reference the `rosary` object provides:

| Area | Operations |
| --- | --- |
| Overview | `stats()` |
| Products / stock | `products(opts)`, `product(id)`, `checkStock(idOrSearch)`, `setStock(id, {state\|quantity, available})`, `updateProduct(id, patch)`, `createProduct(data)`, `deleteProduct(id, {confirm:true})` |
| Orders | `orders(opts)`, `order(id)`, `createOrder({...})`, `updateOrderStatus(id, status)`, `updateOrder(id, patch)`, `updateOrderItems(id, items)`, `archiveOrder(id)` |
| Limited plants | `limited(opts)`, `updateLimited(id, patch)` |
| Shop config | `settings()`, `updateSettings(patch)`, `promoCodes()`, `upsertPromoCode(code, data)`, `deletePromoCode(code, {confirm:true})` |
| Checkout | `checkoutAttempts(opts)` (always masked) |

Stock states map to the website semantics: `available` →
`qtyAvailable="Available"`, `low` → `"Low"`, `out` → `"NA"` +
`inStock=false`; or pass a numeric `quantity`. The `available` flag
(live/hidden on the site) is separate. Order statuses:
`pending | confirmed | shipped | delivered | cancelled`.

## Usage Examples

See [`types/rosary.d.ts`](types/rosary.d.ts) for full TypeScript definitions and [`examples/`](examples/) for runnable snippets.

### Discover APIs with `search`

```json
{ "query": "stock" }
```

```json
{ "code": "return spec.filter(op => op.write).map(op => op.name);" }
```

### Check stock for a plant

```js
return await rosary.checkStock("monstera");
```

### List low-stock live plants

```js
const live = await rosary.products({ available: true, inStock: true });
return live
  .filter((p) => p.qtyAvailable === "Low" || (typeof p.qtyAvailable === "number" && p.qtyAvailable > 0 && p.qtyAvailable <= 5))
  .map((p) => ({ id: p.id, title: p.title, qtyAvailable: p.qtyAvailable }));
```

### Summarize pending orders (masked customer PII)

```js
const pending = await rosary.orders({ status: "pending", archived: false, limit: 50 });
return {
  count: pending.length,
  revenue: pending.reduce((sum, o) => sum + (Number(o.totalAmount) || 0), 0),
  orders: pending.map((o) => ({ orderId: o.orderId, name: o.customer?.name, phone: o.customer?.phone, total: o.totalAmount })),
};
```

### Set stock (`dry_run: true` first)

```js
return await rosary.setStock(101, { state: "low" });
```

### Create an order (sample data, server-side pricing)

```js
return await rosary.createOrder({
  items: [{ productId: 101, quantity: 2 }],
  customer: {
    name: "Sample Customer",
    phone: "9800000000",
    address: "123 Example Street",
    district: "Sample District",
    state: "Sample State",
  },
  deliveryCharge: 60,
  decrementStock: true,
});
```

### Change order status

```js
return await rosary.updateOrderStatus("RPH-20270101-ABC123", "confirmed");
```

## CLI Usage

```bash
# Start MCP stdio server (default)
rosary-plant-house-mcp
rosary-plant-house-mcp serve

# Verify credentials, connectivity, and collection counts (no secrets/PII)
rosary-plant-house-mcp check

# Search operation catalog
rosary-plant-house-mcp search --query stock
rosary-plant-house-mcp search "return spec.filter(op => op.write).map(o => o.name)"

# Execute JS directly or from a file
rosary-plant-house-mcp exec "return await rosary.stats();"
rosary-plant-house-mcp exec --file examples/low-stock.js
rosary-plant-house-mcp exec --file examples/set-stock.js --dry-run

# Print MCP config snippet
rosary-plant-house-mcp print-config
```

Logs are written to **stderr** only; **stdout** is reserved strictly for MCP JSON-RPC frames or JSON command output.

## Troubleshooting

- **`missing credentials path`**: Set `ROSARY_FIREBASE_CREDENTIALS` (or `GOOGLE_APPLICATION_CREDENTIALS`) to the absolute path of your service-account JSON file.
- **HTTP 401 / OAuth errors**: Verify the system clock is accurate (RS256 JWTs require current `iat`/`exp`) and the key has not been revoked in Google Cloud Console.
- **HTTP 403 `PERMISSION_DENIED`**: Ensure the service account has Firestore read (and write, if needed) permissions (`roles/datastore.user` or the custom role above) and that the `project_id` matches the target database.
- **`writes are disabled`**: The server starts read-only by default. Set `ROSARY_ALLOW_WRITES=true` when you intend to mutate data, and consider testing with `dry_run: true` first.
- **Credential permissions warning on Unix**: Run `chmod 600 /path/to/key.json`.
- **TLS / proxy errors (`transport error`)**: The client honours
  `HTTPS_PROXY`/`ALL_PROXY` and the native CA store (`SSL_CERT_FILE`).
  Behind a TLS-inspecting proxy, point `ROSARY_CA_BUNDLE` at your
  organisation's PEM CA bundle. Certificate verification is never disabled.
- **Key leaked or no longer needed**: Google Cloud Console → IAM & Admin →
  Service Accounts → your account → Keys → delete the key, then generate a
  fresh one and update `ROSARY_FIREBASE_CREDENTIALS`. Deleting a key takes
  effect immediately and does not affect other keys.

## Development & Tests

```bash
cargo fmt --check
cargo clippy --all-targets
cargo test
cargo build --release
```

All unit and integration tests run offline against an in-memory `FakeBackend` with synthetic data—no credentials or network access required.

## License

MIT — Copyright (c) 2027 SHIBIN. See [`LICENSE`](LICENSE).
