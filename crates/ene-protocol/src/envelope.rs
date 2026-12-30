//! The common JSON envelope every Control WS text frame carries, the protocol
//! versions this crate speaks, and the typed decode error that transport
//! shares.
//!
//! A frame is `{ "v", "type", "id"?, "payload" }`. The message enum
//! in [`crate::control`] derives serde with
//! `#[serde(tag = "type", content = "payload")]`, so their serialized form is
//! exactly the `type`/`payload` pair inside the envelope; [`envelope_of`] and
//! [`message_from_envelope`] wrap and unwrap that pair, which keeps the
//! dot-separated kind strings defined in exactly one place (the serde
//! renames).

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
/// Close code: the host could not read the state this connection starts from.
/// Reconnect automatically.
pub const CLOSE_STATE_UNAVAILABLE: u16 = 1011;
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
/// an optional correlation id and the type-specific payload.
///
/// There is no host sequence number: a connection starts from the snapshot it
/// is sent, and nothing before it is replayed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RawEnvelope {
    pub v: u32,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub payload: serde_json::Value,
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

    fn raw(v: u32, kind: &str, payload: serde_json::Value) -> RawEnvelope {
        RawEnvelope {
            v,
            kind: kind.to_owned(),
            id: None,
            payload,
        }
    }

    #[test]
    fn a_frame_writes_its_type_key_and_omits_absent_parts() -> anyhow::Result<()> {
        let frame = RawEnvelope {
            id: Some("m".to_owned()),
            ..raw(1, "turn.delta", json!({ "text": "hi" }))
        };
        assert_eq!(
            serde_json::to_value(&frame)?,
            json!({ "v": 1, "type": "turn.delta", "id": "m", "payload": { "text": "hi" } })
        );
        let parsed: RawEnvelope = serde_json::from_value(json!({ "v": 1, "type": "ping" }))?;
        assert_eq!(parsed.id, None);
        assert_eq!(parsed.payload, serde_json::Value::Null);
        Ok(())
    }

    #[test]
    fn only_supported_versions_pass_the_check() {
        assert_eq!(
            raw(1, "ping", serde_json::Value::Null).check_version(),
            Ok(())
        );
        assert_eq!(
            raw(2, "ping", serde_json::Value::Null).check_version(),
            Err(EnvelopeError::UnsupportedVersion {
                found: 2,
                supported: &[1],
            })
        );
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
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
            let envelope = envelope_of(&message, Some("m".to_owned()))?;
            assert_eq!(envelope.kind, kind);
            assert_eq!(envelope.id.as_deref(), Some("m"));
            let decoded: Sample = message_from_envelope(envelope)?;
            assert_eq!(decoded, message, "{kind}");
        }
        Ok(())
    }

    #[test]
    fn helpers_reject_an_unknown_kind_a_bad_payload_and_a_bad_version() {
        for (frame, why) in [
            (
                raw(1, "sample.nope", serde_json::Value::Null),
                "unknown type",
            ),
            (raw(1, "sample.text", json!({ "text": 3 })), "bad payload"),
        ] {
            assert!(message_from_envelope::<Sample>(frame).is_err(), "{why}");
        }
        let error =
            message_from_envelope::<Sample>(raw(99, "sample.ping", serde_json::Value::Null))
                .unwrap_err();
        assert_eq!(
            error.downcast_ref::<EnvelopeError>(),
            Some(&EnvelopeError::UnsupportedVersion {
                found: 99,
                supported: &[1],
            })
        );
    }
}
