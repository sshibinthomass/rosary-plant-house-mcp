//! End-to-end integration tests through FakeBackend, QuickJS sandbox, and MCP JSON-RPC handler.

use std::sync::Arc;

use serde_json::{json, Value};

use rosary_plant_house_mcp::config::{AuditLogger, Config};
use rosary_plant_house_mcp::firestore::FakeBackend;
use rosary_plant_house_mcp::mcp::McpServer;
use rosary_plant_house_mcp::sandbox::{run_execute, ExecuteOptions};

fn seeded_backend() -> Arc<FakeBackend> {
    let fb = Arc::new(FakeBackend::new("fake-rosary-project"));
    fb.seed_json(
        "products",
        "101",
        json!({
            "id": "101",
            "title": "Sample Monstera",
            "commonName": "Swiss Cheese Vine",
            "category": "Indoor",
            "name": "internal-monstera-worker",
            "price": 250,
            "salesPrice": 200,
            "qtyAvailable": 10,
            "inStock": true,
            "available": true,
            "size": "Medium",
            "imageUrl": "https://example.com/101.jpg"
        }),
    );
    fb.seed_json(
        "products",
        "102",
        json!({
            "id": "102",
            "title": "Sample Fern",
            "category": "Hanging",
            "name": "internal-fern-worker",
            "price": 150,
            "qtyAvailable": "Low",
            "inStock": true,
            "available": true
        }),
    );
    fb.seed_json(
        "products",
        "103",
        json!({
            "id": "103",
            "title": "Hidden Out Plant",
            "category": "Outdoor",
            "price": 300,
            "qtyAvailable": "NA",
            "inStock": false,
            "available": false
        }),
    );
    fb.seed_json(
        "orders",
        "docOrder1",
        json!({
            "orderId": "RPH-20270101-AAAAAA",
            "items": [{ "productId": "101", "name": "Sample Monstera", "price": 200, "quantity": 1, "imageUrl": "" }],
            "totalItems": 1,
            "originalAmount": 200,
            "discountAmount": 0,
            "deliveryCharge": 50,
            "manualDiscount": 0,
            "totalAmount": 250,
            "customer": {
                "userId": "uid-fake-1",
                "name": "Test Buyer One",
                "phone": "9800000011",
                "whatsapp": "9800000011",
                "address": "123 Sample Lane",
                "pincode": "600001",
                "district": "Sample District",
                "state": "Sample State"
            },
            "status": "pending",
            "archived": false,
            "createdAt": "2027-01-01T10:00:00Z"
        }),
    );
    fb.seed_json(
        "limited",
        "lim1",
        json!({ "id": "lim1", "title": "Limited Sample Orchid", "price": 900, "available": true }),
    );
    fb.seed_json(
        "settings",
        "siteConfig",
        json!({
            "popup": { "enabled": false, "title": "Welcome" },
            "promoCodesEnabled": true,
            "showPlantDescription": true
        }),
    );
    fb.seed_json(
        "promoCodes",
        "DEMO10",
        json!({ "code": "DEMO10", "type": "percent", "value": 10, "active": true }),
    );
    fb.seed_json(
        "checkoutAttempts",
        "ca1",
        json!({
            "customer": {
                "name": "Attempt User",
                "phone": "9800000088",
                "address": "999 Private Road"
            },
            "phone": "9800000088",
            "createdAt": "2027-01-01T11:00:00Z"
        }),
    );
    fb
}

fn read_write_config(allow_writes: bool) -> Config {
    Config {
        allow_writes,
        execute_timeout_ms: 5_000,
        sandbox_memory_mb: 32,
        max_result_chars: 16_000,
        ..Config::default()
    }
}

#[test]
fn mcp_initialize_negotiates_version_and_lists_two_tools() {
    let server = McpServer::new(seeded_backend(), read_write_config(false));

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": { "protocolVersion": "2025-11-25" }
    });
    let init_resp: Value =
        serde_json::from_str(&server.handle_message(&init_req.to_string()).unwrap()).unwrap();
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");

    let fallback_req = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "initialize",
        "params": { "protocolVersion": "1999-01-01" }
    });
    let fallback_resp: Value =
        serde_json::from_str(&server.handle_message(&fallback_req.to_string()).unwrap()).unwrap();
    assert_eq!(fallback_resp["result"]["protocolVersion"], "2025-06-18");

    // Notification returns None.
    assert!(server
        .handle_message(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
        .is_none());

    // Ping responds with empty object.
    let ping: Value = serde_json::from_str(
        &server
            .handle_message(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(ping["result"], json!({}));

    // Unknown method returns -32601.
    let unknown: Value = serde_json::from_str(
        &server
            .handle_message(r#"{"jsonrpc":"2.0","id":4,"method":"no/such"}"#)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(unknown["error"]["code"], -32601);

    // tools/list returns EXACTLY two tools: search and execute.
    let list_resp: Value = serde_json::from_str(
        &server
            .handle_message(r#"{"jsonrpc":"2.0","id":5,"method":"tools/list"}"#)
            .unwrap(),
    )
    .unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["search", "execute"]);
}

#[test]
fn mcp_search_and_execute_reads_mask_pii_and_internal_name() {
    let server = McpServer::new(seeded_backend(), read_write_config(false));

    let search_req = json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": { "code": "return spec.filter(op => op.name.includes('Order')).map(o => o.name);" }
        }
    });
    let search_resp: Value =
        serde_json::from_str(&server.handle_message(&search_req.to_string()).unwrap()).unwrap();
    assert_eq!(search_resp["result"]["isError"], false);
    let search_text = search_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap();
    let search_body: Value = serde_json::from_str(search_text).unwrap();
    assert!(search_body["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "rosary.createOrder"));

    let exec_req = json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": "execute",
            "arguments": {
                "code": r#"
                    console.log('checking store');
                    const stats = await rosary.stats();
                    const p = await rosary.product(101);
                    const ord = await rosary.order('RPH-20270101-AAAAAA');
                    const cas = await rosary.checkoutAttempts();
                    return {
                        totalProducts: stats.products.total,
                        lowStock: stats.products.lowStock,
                        pendingRevenue: stats.orders.pendingRevenue,
                        productHasInternalName: ('name' in p),
                        orderPhone: ord.customer.phone,
                        orderHasAddress: ('address' in ord.customer),
                        caPhone: cas[0].customer.phone,
                        caHasAddress: ('address' in cas[0].customer),
                    };
                "#
            }
        }
    });
    let exec_resp: Value =
        serde_json::from_str(&server.handle_message(&exec_req.to_string()).unwrap()).unwrap();
    assert_eq!(exec_resp["result"]["isError"], false);
    let body: Value =
        serde_json::from_str(exec_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["truncated"], false);
    assert_eq!(body["logs"], json!(["checking store"]));
    assert_eq!(body["result"]["totalProducts"], 3);
    assert_eq!(body["result"]["lowStock"], 1);
    assert_eq!(body["result"]["pendingRevenue"], 250.0);
    assert_eq!(body["result"]["productHasInternalName"], false);
    assert_eq!(body["result"]["orderPhone"], "********11");
    assert_eq!(body["result"]["orderHasAddress"], false);
    assert_eq!(body["result"]["caPhone"], "********88");
    assert_eq!(body["result"]["caHasAddress"], false);
}

#[test]
fn execute_full_write_lifecycle_with_validation_and_totals() {
    let fb = seeded_backend();
    let cfg = read_write_config(true);

    // Create product -> gets id 104.
    let created = run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.createProduct({ title: 'New Pothos Demo', price: 180, state: 'available' });"#,
        ExecuteOptions::default(),
    )
    .unwrap();
    assert_eq!(created.result["id"], "104");
    assert_eq!(
        fb.snapshot_doc("products", "104").unwrap()["name"],
        "new-pothos-demo"
    );

    // Reject caller-supplied price in createOrder.
    let bad_order = run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.createOrder({
            items: [{ productId: 101, quantity: 1, price: 1 }],
            customer: { name: 'Bad Price Test' }
        });"#,
        ExecuteOptions::default(),
    );
    assert!(bad_order.is_err());

    // Reject unsellable product unless allowUnsellable=true.
    let unsellable = run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.createOrder({
            items: [{ productId: 103, quantity: 1 }],
            customer: { name: 'Unsellable Test' }
        });"#,
        ExecuteOptions::default(),
    );
    assert!(unsellable.is_err());

    // Create order with promo code DEMO10 + decrementStock on product 101 (salesPrice=200).
    let order = run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.createOrder({
            items: [{ productId: 101, quantity: 2 }],
            customer: { name: 'Demo Buyer', phone: '9800000022' },
            promoCode: 'DEMO10',
            deliveryCharge: 60,
            manualDiscount: 10,
            decrementStock: true
        });"#,
        ExecuteOptions::default(),
    )
    .unwrap();
    // originalAmount = 2 * 200 = 400; 10% promo = 40; manual = 10; delivery = 60 -> 410.
    assert_eq!(order.result["originalAmount"], 400.0);
    assert_eq!(order.result["discountAmount"], 40.0);
    assert_eq!(order.result["totalAmount"], 410.0);
    assert_eq!(
        fb.snapshot_doc("products", "101").unwrap()["qtyAvailable"],
        8
    );

    // Update order status by human orderId, then update order deliveryCharge and items.
    let oid = order.result["orderId"].as_str().unwrap().to_string();
    let updated = run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        &format!(
            r#"
            const st = await rosary.updateOrderStatus('{oid}', 'confirmed');
            const ch = await rosary.updateOrder('{oid}', {{ deliveryCharge: 100, note: 'Fragile' }});
            const it = await rosary.updateOrderItems('{oid}', [{{ productId: 101, quantity: 3 }}]);
            const ar = await rosary.archiveOrder('{oid}');
            return {{ st, ch, it, ar }};
            "#
        ),
        ExecuteOptions::default(),
    )
    .unwrap();
    assert_eq!(updated.result["st"]["previousStatus"], "pending");
    assert_eq!(updated.result["st"]["status"], "confirmed");
    assert_eq!(updated.result["ch"]["totalAmount"], 450.0);
    // 3 * 200 = 600; 10% promo = 60; manual = 10; delivery = 100 -> 630.
    assert_eq!(updated.result["it"]["totalAmount"], 630.0);

    // Settings partial popup merge preserves existing title.
    run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.updateSettings({ popup: { enabled: true } });"#,
        ExecuteOptions::default(),
    )
    .unwrap();
    let settings = fb.snapshot_doc("settings", "siteConfig").unwrap();
    assert_eq!(settings["popup"]["enabled"], true);
    assert_eq!(settings["popup"]["title"], "Welcome");

    // Delete requires confirm: true.
    assert!(run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.deleteProduct(104, {});"#,
        ExecuteOptions::default(),
    )
    .is_err());

    run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"return await rosary.deleteProduct(104, { confirm: true });"#,
        ExecuteOptions::default(),
    )
    .unwrap();
    assert!(fb.snapshot_doc("products", "104").is_none());

    // Promo upsert & delete.
    run_execute(
        Arc::clone(&fb),
        &cfg,
        AuditLogger::default(),
        r#"
            await rosary.upsertPromoCode('SAVE50', { type: 'fixed', value: 50, active: true });
            return await rosary.deletePromoCode('SAVE50', { confirm: true });
        "#,
        ExecuteOptions::default(),
    )
    .unwrap();
    assert!(fb.snapshot_doc("promoCodes", "SAVE50").is_none());
}

#[test]
fn mcp_read_only_write_attempt_returns_tool_is_error() {
    let server = McpServer::new(seeded_backend(), read_write_config(false));
    let req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": {
            "name": "execute",
            "arguments": { "code": "return await rosary.setStock(101, { state: 'out' });" }
        }
    });
    let resp: Value =
        serde_json::from_str(&server.handle_message(&req.to_string()).unwrap()).unwrap();
    assert_eq!(resp["result"]["isError"], true);
    let msg = resp["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("writes are disabled"), "got: {msg}");
}
