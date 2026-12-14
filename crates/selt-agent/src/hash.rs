//! Deterministic JSON canonicalization and SHA-256 diagnostic hashing.

use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Serialize a JSON value deterministically with lexicographically sorted object keys.
pub fn stable_json(value: &Value) -> String {
    let mut out = String::new();
    write_stable_json(value, &mut out);
    out
}

fn write_stable_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            }
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_stable_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            for (i, (k, v)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(encoded_key) = serde_json::to_string(k) {
                    out.push_str(&encoded_key);
                }
                out.push(':');
                write_stable_json(v, out);
            }
            out.push('}');
        }
    }
}

/// Compute lowercase hex SHA-256 digest of raw bytes.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Hash a JSON value deterministically using canonical key ordering.
pub fn hash_diagnostic(value: &Value) -> String {
    sha256_hex(stable_json(value).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stable_json_ignores_object_insertion_order() {
        let a = json!({ "b": 1, "a": { "d": [3, 2], "c": true } });
        let b = json!({ "a": { "c": true, "d": [3, 2] }, "b": 1 });
        assert_eq!(stable_json(&a), r#"{"a":{"c":true,"d":[3,2]},"b":1}"#);
        assert_eq!(hash_diagnostic(&a), hash_diagnostic(&b));
    }
}
