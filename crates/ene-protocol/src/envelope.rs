//! The common JSON envelope every Control WS and Voice WS text frame carries,
//! the protocol versions this crate speaks, and the typed decode error both
//! transports share.
//!
//! A frame is `{ "v", "type", "id"?, "seq"?, "payload" }`. The message enums
//! in [`crate::control`] and [`crate::voice`] derive serde with
//! `#[serde(tag = "type", content = "payload")]`, so their serialized form is
//! exactly the `type`/`payload` pair inside the envelope; [`envelope_of`] and
//! [`message_from_envelope`] wrap and unwrap that pair, which keeps the
//! dot-separated kind strings defined in exactly one place (the serde
//! renames).

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;

/// The protocol version this crate emits in every frame it builds.
pub const PROTOCOL_VERSION: u32 = 1;

/// Every protocol version this crate can decode.
pub const SUPPORTED_VERSIONS: &[u32] = &[1];

/// The largest one Control WS text frame, in bytes (1 MiB). A larger frame
/// is a protocol violation the host answers by closing with
/// [`CLOSE_MESSAGE_TOO_BIG`] (`docs/api.md` section 3-1, 上限と切断).
pub const MAX_CONTROL_FRAME_BYTES: usize = 1024 * 1024;

/// Close code: the frame was binary or otherwise unsupported data. Do not
/// reconnect automatically.
pub const CLOSE_UNSUPPORTED_DATA: u16 = 1003;
/// Close code: the frame exceeded [`MAX_CONTROL_FRAME_BYTES`]. Reconnect,
/// but do not resend the same frame.
pub const CLOSE_MESSAGE_TOO_BIG: u16 = 1009;
/// Close code: the host is restarting. Reconnect automatically.
pub const CLOSE_SERVICE_RESTART: u16 = 1012;
/// Close code: authentication failed. Do not reconnect; guide the person
/// through pairing.
pub const CLOSE_UNAUTHORIZED: u16 = 4001;
/// Close code: the token grants no permission for this. Do not reconnect;
/// guide the person through pairing.
pub const CLOSE_FORBIDDEN: u16 = 4003;
/// Close code: a newer connection of the same device replaced this one. Do
/// not reconnect.
pub const CLOSE_REPLACED: u16 = 4004;
/// Close code: the protocol version does not match. Do not reconnect; guide
/// the person to update.
pub const CLOSE_UNSUPPORTED_VERSION: u16 = 4006;
/// Close code: the first `hello` never arrived. Reconnect automatically.
pub const CLOSE_TIMEOUT: u16 = 4008;
/// Close code: the receiver fell behind and the resend buffer overflowed.
/// Reconnect and take the current state again.
pub const CLOSE_LAGGED: u16 = 4009;

/// One wire frame as it travels: the version, the dot-separated message type,
/// an optional correlation id, an optional host-assigned sequence number and
/// the type-specific payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RawEnvelope {
    pub v: u32,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(default)]
    pub payload: serde_json::Value,
}

/// The same envelope with the payload already decoded into its own type.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Envelope<T> {
    pub v: u32,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub payload: T,
}

impl<T> Envelope<T> {
    /// An envelope at [`PROTOCOL_VERSION`] with no correlation id or sequence.
    pub fn new(kind: &str, payload: T) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            kind: kind.to_owned(),
            id: None,
            seq: None,
            payload,
        }
    }

    /// The same envelope with the payload transformed, keeping the header.
    pub fn map<U>(self, transform: impl FnOnce(T) -> U) -> Envelope<U> {
        Envelope {
            v: self.v,
            kind: self.kind,
            id: self.id,
            seq: self.seq,
            payload: transform(self.payload),
        }
    }
}

impl RawEnvelope {
    /// Whether this crate can decode a frame at `self.v`.
    pub fn check_version(&self) -> Result<(), EnvelopeError> {
        if SUPPORTED_VERSIONS.contains(&self.v) {
            Ok(())
        } else {
            Err(EnvelopeError::UnsupportedVersion {
                found: self.v,
                supported: SUPPORTED_VERSIONS,
            })
        }
    }
}

/// Why a frame could not be turned into a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvelopeError {
    /// `v` is not in [`SUPPORTED_VERSIONS`]; the host answers with
    /// `reason: "unsupported_version"` and this list.
    UnsupportedVersion {
        found: u32,
        supported: &'static [u32],
    },
    /// The `type` named no variant, or the payload did not match the variant
    /// it named. serde's message says which.
    InvalidPayload { kind: String, message: String },
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedVersion { found, supported } => write!(
                f,
                "unsupported protocol version {found}; this host speaks {supported:?}"
            ),
            Self::InvalidPayload { kind, message } => {
                write!(f, "cannot decode `{kind}` frame: {message}")
            }
        }
    }
}

impl std::error::Error for EnvelopeError {}

/// Builds the raw wire frame for a message whose serde form is the
/// adjacently tagged `{ "type", "payload" }` pair.
pub(crate) fn envelope_of<T: Serialize>(
    message: &T,
    id: Option<String>,
    seq: Option<u64>,
) -> anyhow::Result<RawEnvelope> {
    let value = serde_json::to_value(message)?;
    let kind = value
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let payload = value
        .get("payload")
        .map_or(serde_json::Value::Null, Clone::clone);
    Ok(RawEnvelope {
        v: PROTOCOL_VERSION,
        kind,
        id,
        seq,
        payload,
    })
}

/// Decodes a raw wire frame back into a message whose serde form is the
/// adjacently tagged `{ "type", "payload" }` pair. A `null` payload is
/// omitted when rebuilding, so unit variants (`ping`, `pong`) round-trip.
pub(crate) fn message_from_envelope<T: DeserializeOwned>(env: RawEnvelope) -> anyhow::Result<T> {
    env.check_version()?;
    let RawEnvelope { kind, payload, .. } = env;
    let mut object = serde_json::Map::new();
    object.insert("type".to_owned(), serde_json::Value::String(kind.clone()));
    if !payload.is_null() {
        object.insert("payload".to_owned(), payload);
    }
    serde_json::from_value(serde_json::Value::Object(object)).map_err(|error| {
        anyhow::Error::new(EnvelopeError::InvalidPayload {
            kind,
            message: error.to_string(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_envelope_uses_the_type_key_and_skips_absent_fields() -> anyhow::Result<()> {
        let envelope = RawEnvelope {
            v: PROTOCOL_VERSION,
            kind: "turn.delta".to_owned(),
            id: None,
            seq: Some(42),
            payload: json!({ "text": "hi" }),
        };
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "turn.delta",
                "seq": 42,
                "payload": { "text": "hi" }
            })
        );
        let parsed: RawEnvelope = serde_json::from_value(json!({
            "v": 1,
            "type": "ping"
        }))?;
        assert_eq!(parsed.id, None);
        assert_eq!(parsed.seq, None);
        assert_eq!(parsed.payload, serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn only_supported_versions_pass_the_check() {
        let frame = |v: u32| RawEnvelope {
            v,
            kind: "ping".to_owned(),
            id: None,
            seq: None,
            payload: serde_json::Value::Null,
        };
        assert_eq!(frame(1).check_version(), Ok(()));
        assert_eq!(
            frame(2).check_version(),
            Err(EnvelopeError::UnsupportedVersion {
                found: 2,
                supported: &[1],
            })
        );
    }

    #[test]
    fn close_codes_and_frame_limit_match_the_doc_table() {
        // docs/api.md section 3-1 (上限と切断).
        assert_eq!(CLOSE_UNSUPPORTED_DATA, 1003);
        assert_eq!(CLOSE_MESSAGE_TOO_BIG, 1009);
        assert_eq!(CLOSE_SERVICE_RESTART, 1012);
        assert_eq!(CLOSE_UNAUTHORIZED, 4001);
        assert_eq!(CLOSE_FORBIDDEN, 4003);
        assert_eq!(CLOSE_REPLACED, 4004);
        assert_eq!(CLOSE_UNSUPPORTED_VERSION, 4006);
        assert_eq!(CLOSE_TIMEOUT, 4008);
        assert_eq!(CLOSE_LAGGED, 4009);
        assert_eq!(MAX_CONTROL_FRAME_BYTES, 1024 * 1024);
    }

    #[test]
    fn the_generic_envelope_keeps_its_header_when_mapped() {
        let envelope = Envelope::new("hello", 41_u32).map(|n| n + 1);
        assert_eq!(envelope.v, PROTOCOL_VERSION);
        assert_eq!(envelope.kind, "hello");
        assert_eq!(envelope.payload, 42);
        assert_eq!(envelope.id, None);
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
    #[serde(tag = "type", content = "payload")]
    enum Sample {
        #[serde(rename = "sample.ping")]
        Ping,
        #[serde(rename = "sample.text")]
        Text { text: String },
    }

    #[test]
    fn helpers_round_trip_unit_and_struct_variants() -> anyhow::Result<()> {
        for (message, kind) in [
            (Sample::Ping, "sample.ping"),
            (
                Sample::Text {
                    text: "hi".to_owned(),
                },
                "sample.text",
            ),
        ] {
            let envelope = envelope_of(&message, Some("m".to_owned()), Some(7))?;
            assert_eq!(envelope.kind, kind);
            assert_eq!(envelope.seq, Some(7));
            let decoded: Sample = message_from_envelope(envelope)?;
            assert_eq!(decoded, message);
        }
        Ok(())
    }

    #[test]
    fn helpers_reject_unknown_kinds_and_bad_payloads() -> anyhow::Result<()> {
        let unknown = RawEnvelope {
            v: 1,
            kind: "sample.nope".to_owned(),
            id: None,
            seq: None,
            payload: serde_json::Value::Null,
        };
        let error = message_from_envelope::<Sample>(unknown).unwrap_err();
        assert!(error.to_string().contains("unknown variant"));

        let bad_payload = RawEnvelope {
            v: 1,
            kind: "sample.text".to_owned(),
            id: None,
            seq: None,
            payload: json!({ "text": 3 }),
        };
        assert!(message_from_envelope::<Sample>(bad_payload).is_err());

        let bad_version = RawEnvelope {
            v: 99,
            kind: "sample.ping".to_owned(),
            id: None,
            seq: None,
            payload: serde_json::Value::Null,
        };
        let error = message_from_envelope::<Sample>(bad_version).unwrap_err();
        assert_eq!(
            error.downcast_ref::<EnvelopeError>(),
            Some(&EnvelopeError::UnsupportedVersion {
                found: 99,
                supported: &[1],
            })
        );
        Ok(())
    }
}
