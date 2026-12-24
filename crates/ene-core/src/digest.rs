//! One digest for equal values.

use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Identifies a value independent of JSON key order.
pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value)?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fingerprint_ignores_key_order() -> Result<()> {
        assert_eq!(
            fingerprint(&json!({"a": 1, "b": {"c": 2, "d": 3}}))?,
            fingerprint(&json!({"b": {"d": 3, "c": 2}, "a": 1}))?
        );
        Ok(())
    }
}
