//! Operation catalog exposed as `spec` inside the `search` tool.

use serde::Serialize;

/// Descriptor for a single `rosary.*` method exposed inside the `execute` sandbox.
#[derive(Debug, Clone, Serialize)]
pub struct OpSpec {
    /// Fully qualified method name (e.g. `rosary.setStock`).
    pub name: &'static str,
    /// Concise TypeScript-style signature.
    pub signature: &'static str,
    /// Human- and agent-readable summary of behavior.
    pub description: &'static str,
    /// Whether this operation mutates Firestore data (requires `ROSARY_ALLOW_WRITES=true`).
    pub write: bool,
    /// Brief description of accepted parameters.
    pub params: &'static str,
    /// Brief description of the returned value.
    pub returns: &'static str,
    /// Minimal JS usage example for `execute`.
    pub example: &'static str,
}

/// Complete catalog of every `rosary.*` operation available inside `execute`.
pub fn all_specs() -> &'static [OpSpec] {
    SPECS
}

/// Keyword search over operation names, signatures, and descriptions.
pub fn query_specs(query: &str) -> Vec<&'static OpSpec> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return SPECS.iter().collect();
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    SPECS
        .iter()
        .filter(|op| {
            let haystack = format!(
                "{} {} {} {} {}",
                op.name, op.signature, op.description, op.params, op.returns
            )
            .to_ascii_lowercase();
            terms.iter().all(|t| haystack.contains(t))
        })
        .collect()
}

const SPECS: &[OpSpec] = &[
    // --- Reads ---
    OpSpec {
        name: "rosary.stats",
        signature: "rosary.stats()",
        description: "Counts across products (total/inStock/outOfStock/hidden/lowStock), orders (total/byStatus/pendingRevenue), limited items, writesEnabled, and projectId.",
        write: false,
        params: "none",
        returns: "{ products, orders, limited, writesEnabled, projectId }",
        example: "return await rosary.stats();",
    },
    OpSpec {
        name: "rosary.products",
        signature: "rosary.products(opts?)",
        description: "List products with optional search, category, inStock, available filters, pagination, and field projection. Internal worker `name` is excluded unless includeInternalName=true.",
        write: false,
        params: "opts?: { search?, category?, inStock?, available?, limit=1000, offset=0, includeInternalName=false, fields?: string[] }",
        returns: "ProductSummary[] (or custom fields; ['*'] for all except internal name)",
        example: "return await rosary.products({ search: 'fern', inStock: true, limit: 20 });",
    },
    OpSpec {
        name: "rosary.product",
        signature: "rosary.product(id, opts?)",
        description: "Get full product document by numeric or string id, or null if not found. Excludes internal `name` unless includeInternalName=true.",
        write: false,
        params: "id: string | number, opts?: { includeInternalName=false }",
        returns: "Product | null",
        example: "return await rosary.product(42);",
    },
    OpSpec {
        name: "rosary.checkStock",
        signature: "rosary.checkStock(idOrSearch)",
        description: "Check stock status for an exact product id (single object) or search text (array of matches) including computed `sellable` flag.",
        write: false,
        params: "idOrSearch: string | number",
        returns: "StockSummary | StockSummary[]",
        example: "return await rosary.checkStock('monstera');",
    },
    OpSpec {
        name: "rosary.orders",
        signature: "rosary.orders(opts?)",
        description: "List orders newest first with customer PII masked by default (phone/whatsapp last 2 digits, address/pincode/userId removed).",
        write: false,
        params: "opts?: { status?, limit=100, offset=0, sinceDays?, includeCustomer=false, archived? }",
        returns: "Order[]",
        example: "return await rosary.orders({ status: 'pending', sinceDays: 7, limit: 20 });",
    },
    OpSpec {
        name: "rosary.order",
        signature: "rosary.order(id, opts?)",
        description: "Lookup a single order by Firestore doc id or human orderId (RPH-YYYYMMDD-XXXXXX). Customer PII masked unless includeCustomer=true.",
        write: false,
        params: "id: string, opts?: { includeCustomer=false }",
        returns: "Order | null",
        example: "return await rosary.order('RPH-20270101-ABC123');",
    },
    OpSpec {
        name: "rosary.limited",
        signature: "rosary.limited(opts?)",
        description: "List limited-edition plant listings.",
        write: false,
        params: "opts?: { available?, search?, limit=100, offset=0 }",
        returns: "LimitedItem[]",
        example: "return await rosary.limited({ available: true });",
    },
    OpSpec {
        name: "rosary.settings",
        signature: "rosary.settings()",
        description: "Read site configuration from settings/siteConfig (popup, promoCodesEnabled, showPlantDescription).",
        write: false,
        params: "none",
        returns: "SiteConfig | null",
        example: "return await rosary.settings();",
    },
    OpSpec {
        name: "rosary.promoCodes",
        signature: "rosary.promoCodes()",
        description: "List all promo codes from promoCodes collection.",
        write: false,
        params: "none",
        returns: "PromoCode[]",
        example: "return await rosary.promoCodes();",
    },
    OpSpec {
        name: "rosary.checkoutAttempts",
        signature: "rosary.checkoutAttempts(opts?)",
        description: "List recent checkout attempts newest first. Customer PII is ALWAYS masked.",
        write: false,
        params: "opts?: { limit=20, offset=0 }",
        returns: "MaskedCheckoutAttempt[]",
        example: "return await rosary.checkoutAttempts({ limit: 10 });",
    },
    // --- Writes ---
    OpSpec {
        name: "rosary.setStock",
        signature: "rosary.setStock(id, input)",
        description: "Update stock using site semantics: state available->('Available',true), low->('Low',true), out->('NA',false), or numeric quantity n->(n,n>0). `available` toggles live/hidden separately.",
        write: true,
        params: "id: string | number, input: { state?: 'available'|'low'|'out', quantity?: number, available?: boolean }",
        returns: "StockSummary (or { dryRun, wouldChange })",
        example: "return await rosary.setStock(42, { state: 'low' });",
    },
    OpSpec {
        name: "rosary.updateProduct",
        signature: "rosary.updateProduct(id, patch)",
        description: "Update allowlisted product fields. Rejects internal `name`, `id`, `qtyAvailable`, `inStock` (use setStock), and unknown fields. Validates prices >= 0.",
        write: true,
        params: "id: string | number, patch: allowlisted product fields",
        returns: "{ id, before, after } (or { dryRun, wouldChange })",
        example: "return await rosary.updateProduct(42, { price: 299, category: 'Indoor' });",
    },
    OpSpec {
        name: "rosary.createProduct",
        signature: "rosary.createProduct(data)",
        description: "Create product with next numeric id (conflict-retried up to 5 times), default available=true, createdAt/updatedAt server time. Use optional `internalName` instead of `name`.",
        write: true,
        params: "data: { title, price?, category?, internalName?, state?|qtyAvailable?, available?, ...allowlisted }",
        returns: "CreatedProductSummary (or { dryRun, wouldChange })",
        example: "return await rosary.createProduct({ title: 'Demo Fern', price: 199, state: 'available' });",
    },
    OpSpec {
        name: "rosary.deleteProduct",
        signature: "rosary.deleteProduct(id, { confirm: true })",
        description: "Delete a product document. Strictly requires `{ confirm: true }`.",
        write: true,
        params: "id: string | number, opts: { confirm: true }",
        returns: "{ id, title, deleted: true } (or { dryRun, wouldChange })",
        example: "return await rosary.deleteProduct(42, { confirm: true });",
    },
    OpSpec {
        name: "rosary.createOrder",
        signature: "rosary.createOrder(input)",
        description: "Create order reading prices/names/images from products server-side (rejects caller price). Checks sellability unless allowUnsellable=true. Generates RPH-YYYYMMDD-XXXXXX orderId and 20-char doc id. Optionally decrements numeric stock.",
        write: true,
        params: "input: { items:[{productId,quantity}], customer:{name,phone?,whatsapp?,address?,pincode?,district?,state?,userId?}, deliveryCharge?, manualDiscount?, promoCode?, discountAmount?, decrementStock=false, status='pending', allowUnsellable=false }",
        returns: "CreatedOrderSummary (or { dryRun, wouldChange })",
        example: "return await rosary.createOrder({ items: [{ productId: 42, quantity: 2 }], customer: { name: 'Test Buyer', phone: '9800000000' } });",
    },
    OpSpec {
        name: "rosary.updateOrderStatus",
        signature: "rosary.updateOrderStatus(id, status)",
        description: "Update order status by doc id or orderId. Allowed: pending, confirmed, shipped, delivered, cancelled.",
        write: true,
        params: "id: string, status: 'pending'|'confirmed'|'shipped'|'delivered'|'cancelled'",
        returns: "{ id, orderId, previousStatus, status } (or { dryRun, wouldChange })",
        example: "return await rosary.updateOrderStatus('RPH-20270101-ABC123', 'confirmed');",
    },
    OpSpec {
        name: "rosary.updateOrder",
        signature: "rosary.updateOrder(id, patch)",
        description: "Update allowlisted order fields (deliveryCharge, manualDiscount, archived, customer partial merge, adminNote/note). Recomputes totalAmount if pricing fields change.",
        write: true,
        params: "id: string, patch: { deliveryCharge?, manualDiscount?, archived?, customer?, adminNote?, note? }",
        returns: "{ id, orderId, changedFields, previousTotal, totalAmount }",
        example: "return await rosary.updateOrder('RPH-20270101-ABC123', { deliveryCharge: 60 });",
    },
    OpSpec {
        name: "rosary.updateOrderItems",
        signature: "rosary.updateOrderItems(id, items)",
        description: "Replace order items (prices read server-side from products) and recompute totals including existing promo discount.",
        write: true,
        params: "id: string, items: [{ productId, quantity }]",
        returns: "{ id, orderId, previousTotal, totalItems, originalAmount, discountAmount, totalAmount }",
        example: "return await rosary.updateOrderItems('RPH-20270101-ABC123', [{ productId: 42, quantity: 3 }]);",
    },
    OpSpec {
        name: "rosary.archiveOrder",
        signature: "rosary.archiveOrder(id)",
        description: "Archive an order (sets archived=true). Use updateOrder(id, { archived: false }) to unarchive.",
        write: true,
        params: "id: string",
        returns: "{ id, orderId, changedFields, previousTotal, totalAmount }",
        example: "return await rosary.archiveOrder('RPH-20270101-ABC123');",
    },
    OpSpec {
        name: "rosary.updateLimited",
        signature: "rosary.updateLimited(id, patch)",
        description: "Update allowlisted fields on a limited-edition item (available, price, title, etc.).",
        write: true,
        params: "id: string, patch: allowlisted limited fields",
        returns: "{ id, before, after }",
        example: "return await rosary.updateLimited('lim1', { available: false });",
    },
    OpSpec {
        name: "rosary.updateSettings",
        signature: "rosary.updateSettings(patch)",
        description: "Update allowlisted siteConfig keys: popup (partial merge), promoCodesEnabled, showPlantDescription.",
        write: true,
        params: "patch: { popup?, promoCodesEnabled?, showPlantDescription? }",
        returns: "{ changedFields }",
        example: "return await rosary.updateSettings({ showPlantDescription: true });",
    },
    OpSpec {
        name: "rosary.upsertPromoCode",
        signature: "rosary.upsertPromoCode(code, data)",
        description: "Create or update a promo code document at promoCodes/{CODE}.",
        write: true,
        params: "code: string, data: { type?, value?, active?, minOrder?, maxDiscount?, description?, expiresAt?, usageLimit? }",
        returns: "{ code, action, fields }",
        example: "return await rosary.upsertPromoCode('WELCOME10', { type: 'percent', value: 10, active: true });",
    },
    OpSpec {
        name: "rosary.deletePromoCode",
        signature: "rosary.deletePromoCode(code, { confirm: true })",
        description: "Delete a promo code. Strictly requires `{ confirm: true }`.",
        write: true,
        params: "code: string, opts: { confirm: true }",
        returns: "{ code, deleted: true }",
        example: "return await rosary.deletePromoCode('WELCOME10', { confirm: true });",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_matches_stock_operations() {
        let hits = query_specs("stock");
        assert!(hits.iter().any(|op| op.name == "rosary.checkStock"));
        assert!(hits.iter().any(|op| op.name == "rosary.setStock"));
    }

    #[test]
    fn query_empty_returns_all_specs() {
        assert_eq!(query_specs("").len(), all_specs().len());
        assert!(all_specs().len() >= 20);
    }
}
