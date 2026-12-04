use anyhow::Result;
use hmac::{Hmac, KeyInit, Mac};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Identifies a value independent of JSON key order.
pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value)?)))
}

/// Keys a request fingerprint under a secret the client never receives.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> Result<[u8; 32]> {
    Ok(Hmac::<Sha256>::new_from_slice(key)?
        .chain_update(message)
        .finalize()
        .into_bytes()
        .into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hmac_sha256_matches_the_rfc_4231_vectors() -> Result<()> {
        assert_eq!(
            hex::encode(hmac_sha256(b"Jefe", b"what do ya want for nothing?")?),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        Ok(())
    }

    #[test]
    fn fingerprint_ignores_key_order() -> Result<()> {
        assert_eq!(
            fingerprint(&json!({"a": 1, "b": {"c": 2, "d": 3}}))?,
            fingerprint(&json!({"b": {"d": 3, "c": 2}, "a": 1}))?
        );
        Ok(())
    }
}
