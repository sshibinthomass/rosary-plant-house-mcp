//! PII masking helpers for order and checkout-attempt records.

use serde_json::{Map, Value};

/// Mask a phone or WhatsApp number, keeping only the last 2 digits.
///
/// Strings with 2 or fewer characters are fully replaced with `*`.
/// Non-digit characters before the last 2 digits are hidden behind `*`.
pub fn mask_phone(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let digits: Vec<char> = trimmed.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() <= 2 {
        return "*".repeat(trimmed.chars().count().max(2));
    }
    let keep = &digits[digits.len() - 2..];
    let masked_len = digits.len() - 2;
    let mut out = String::with_capacity(masked_len + 2);
    for _ in 0..masked_len {
        out.push('*');
    }
    for c in keep {
        out.push(*c);
    }
    out
}

/// Mask an email address if present in checkout attempts.
pub fn mask_email(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some((local, domain)) = trimmed.split_once('@') {
        let first = local.chars().next().unwrap_or('*');
        format!("{first}***@{domain}")
    } else if trimmed.is_empty() {
        String::new()
    } else {
        "***".to_string()
    }
}

/// Return a masked copy of a `customer` object.
///
/// Keeps `name`, `district`, and `state`; masks `phone` and `whatsapp` to their
/// last 2 digits (and `email` if present); removes `address`, `pincode`, and `userId`.
pub fn mask_customer(customer: &Value) -> Value {
    let Some(obj) = customer.as_object() else {
        return customer.clone();
    };
    let mut out = Map::new();
    for (k, v) in obj {
        match k.as_str() {
            "address" | "pincode" | "userId" => continue,
            "phone" | "whatsapp" => {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), Value::String(mask_phone(s)));
                } else if v.is_number() {
                    out.insert(k.clone(), Value::String(mask_phone(&v.to_string())));
                }
            }
            "email" => {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), Value::String(mask_email(s)));
                }
            }
            "name" | "district" | "state" => {
                out.insert(k.clone(), v.clone());
            }
            _ => {
                // Avoid leaking unexpected customer PII fields when masked.
            }
        }
    }
    Value::Object(out)
}

/// Mask customer PII on an order document unless `include_customer` is `true`.
pub fn mask_order(doc: &Value, include_customer: bool) -> Value {
    if include_customer {
        return doc.clone();
    }
    let Some(obj) = doc.as_object() else {
        return doc.clone();
    };
    let mut out = obj.clone();
    if let Some(customer) = out.get("customer").cloned() {
        out.insert("customer".to_string(), mask_customer(&customer));
    }
    Value::Object(out)
}

/// Mask customer PII on a checkout attempt document (always masked).
pub fn mask_checkout_attempt(doc: &Value) -> Value {
    let Some(obj) = doc.as_object() else {
        return doc.clone();
    };
    let mut out = obj.clone();
    if let Some(customer) = out.get("customer").cloned() {
        out.insert("customer".to_string(), mask_customer(&customer));
    }
    for key in ["phone", "whatsapp"] {
        if let Some(s) = out.get(key).and_then(Value::as_str) {
            out.insert(key.to_string(), Value::String(mask_phone(s)));
        }
    }
    if let Some(s) = out.get("email").and_then(Value::as_str) {
        out.insert("email".to_string(), Value::String(mask_email(s)));
    }
    out.remove("address");
    out.remove("pincode");
    out.remove("userId");
    Value::Object(out)
}

/// Strip internal `name` field from a product document unless `include_internal_name` is `true`.
pub fn sanitize_product(doc: &Value, include_internal_name: bool) -> Value {
    if include_internal_name {
        return doc.clone();
    }
    let Some(obj) = doc.as_object() else {
        return doc.clone();
    };
    let mut out = obj.clone();
    out.remove("name");
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn phone_masking_keeps_last_two_digits() {
        assert_eq!(mask_phone("9800001234"), "********34");
        assert_eq!(mask_phone("+91 98000-01234"), "**********34");
        assert_eq!(mask_phone("42"), "**");
        assert_eq!(mask_phone(""), "");
    }

    #[test]
    fn customer_masking_removes_address_and_pincode() {
        let order = json!({
            "id": "abc",
            "orderId": "RPH-20270101-AAAAAA",
            "customer": {
                "userId": "uid-fake",
                "name": "Test Buyer",
                "phone": "9800000042",
                "whatsapp": "+91 9800000042",
                "address": "123 Sample Road",
                "pincode": "600001",
                "district": "Sample District",
                "state": "Sample State",
                "extraSecret": "hidden"
            }
        });
        let masked = mask_order(&order, false);
        let c = masked["customer"].as_object().unwrap();
        assert_eq!(c["name"], "Test Buyer");
        assert_eq!(c["phone"], "********42");
        assert_eq!(c["whatsapp"], "**********42");
        assert_eq!(c["district"], "Sample District");
        assert_eq!(c["state"], "Sample State");
        assert!(!c.contains_key("address"));
        assert!(!c.contains_key("pincode"));
        assert!(!c.contains_key("userId"));
        assert!(!c.contains_key("extraSecret"));

        let unmasked = mask_order(&order, true);
        assert_eq!(unmasked["customer"]["address"], "123 Sample Road");
    }

    #[test]
    fn checkout_attempt_always_masks_top_level_and_nested() {
        let doc = json!({
            "id": "ca1",
            "phone": "9800000099",
            "address": "123 Hidden St",
            "customer": {
                "name": "Test User",
                "phone": "9800000099",
                "address": "123 Hidden St"
            }
        });
        let masked = mask_checkout_attempt(&doc);
        assert_eq!(masked["phone"], "********99");
        assert!(masked.get("address").is_none());
        assert_eq!(masked["customer"]["phone"], "********99");
        assert!(masked["customer"].get("address").is_none());
    }
}
