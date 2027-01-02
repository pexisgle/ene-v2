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
use utoipa::ToSchema;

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

/// One documented Control WS close code (`docs/api.md` section 3-1, 上限と切断),
/// as a typed value instead of a bare `u16`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
pub enum ControlCloseCode {
    /// The frame was binary or otherwise unsupported data.
    UnsupportedData,
    /// The frame exceeded [`MAX_CONTROL_FRAME_BYTES`].
    MessageTooBig,
    /// The host could not read the state this connection starts from.
    StateUnavailable,
    /// The host is restarting.
    ServiceRestart,
    /// Authentication failed.
    Unauthorized,
    /// The token grants no permission for this.
    Forbidden,
    /// A newer connection of the same device replaced this one.
    Replaced,
    /// The protocol version does not match.
    UnsupportedVersion,
    /// The first `hello` never arrived.
    Timeout,
    /// The receiver fell behind and the resend buffer overflowed.
    Lagged,
}

impl ControlCloseCode {
    /// The numeric close code sent on the wire.
    pub const fn code(self) -> u16 {
        match self {
            Self::UnsupportedData => CLOSE_UNSUPPORTED_DATA,
            Self::MessageTooBig => CLOSE_MESSAGE_TOO_BIG,
            Self::StateUnavailable => CLOSE_STATE_UNAVAILABLE,
            Self::ServiceRestart => CLOSE_SERVICE_RESTART,
            Self::Unauthorized => CLOSE_UNAUTHORIZED,
            Self::Forbidden => CLOSE_FORBIDDEN,
            Self::Replaced => CLOSE_REPLACED,
            Self::UnsupportedVersion => CLOSE_UNSUPPORTED_VERSION,
            Self::Timeout => CLOSE_TIMEOUT,
            Self::Lagged => CLOSE_LAGGED,
        }
    }

    /// The close code a numeric code names, when it is one of the documented
    /// ones.
    pub const fn from_code(code: u16) -> Option<Self> {
        match code {
            CLOSE_UNSUPPORTED_DATA => Some(Self::UnsupportedData),
            CLOSE_MESSAGE_TOO_BIG => Some(Self::MessageTooBig),
            CLOSE_STATE_UNAVAILABLE => Some(Self::StateUnavailable),
            CLOSE_SERVICE_RESTART => Some(Self::ServiceRestart),
            CLOSE_UNAUTHORIZED => Some(Self::Unauthorized),
            CLOSE_FORBIDDEN => Some(Self::Forbidden),
            CLOSE_REPLACED => Some(Self::Replaced),
            CLOSE_UNSUPPORTED_VERSION => Some(Self::UnsupportedVersion),
            CLOSE_TIMEOUT => Some(Self::Timeout),
            CLOSE_LAGGED => Some(Self::Lagged),
            _ => None,
        }
    }

    /// Whether a client should reconnect automatically after this close
    /// (`docs/api.md` section 3-1).
    pub const fn should_reconnect(self) -> bool {
        match self {
            Self::MessageTooBig
            | Self::StateUnavailable
            | Self::ServiceRestart
            | Self::Timeout
            | Self::Lagged => true,
            Self::UnsupportedData
            | Self::Unauthorized
            | Self::Forbidden
            | Self::Replaced
            | Self::UnsupportedVersion => false,
        }
    }
}

/// One row of [`ALL_CLOSE_CODES`]: a documented close code with its name,
/// whether a client reconnects, and what it means.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CloseCodeSpec {
    pub code: ControlCloseCode,
    pub name: &'static str,
    pub reconnect: bool,
    pub description: &'static str,
}

/// Every documented Control WS close code, for generating client documentation
/// and AsyncAPI bindings from one table.
pub const ALL_CLOSE_CODES: &[CloseCodeSpec] = &[
    CloseCodeSpec {
        code: ControlCloseCode::UnsupportedData,
        name: "UnsupportedData",
        reconnect: false,
        description: "The frame was binary or otherwise unsupported data. Do not reconnect.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::MessageTooBig,
        name: "MessageTooBig",
        reconnect: true,
        description: "The frame exceeded the size limit. Reconnect, but do not resend the same frame.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::StateUnavailable,
        name: "StateUnavailable",
        reconnect: true,
        description: "The host could not read the state this connection starts from. Reconnect.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::ServiceRestart,
        name: "ServiceRestart",
        reconnect: true,
        description: "The host is restarting. Reconnect.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::Unauthorized,
        name: "Unauthorized",
        reconnect: false,
        description: "Authentication failed. Do not reconnect; guide the person through pairing.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::Forbidden,
        name: "Forbidden",
        reconnect: false,
        description: "The token grants no permission for this. Do not reconnect; guide the person through pairing.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::Replaced,
        name: "Replaced",
        reconnect: false,
        description: "A newer connection of the same device replaced this one. Do not reconnect.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::UnsupportedVersion,
        name: "UnsupportedVersion",
        reconnect: false,
        description: "The protocol version does not match. Do not reconnect; guide the person to update.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::Timeout,
        name: "Timeout",
        reconnect: true,
        description: "The first `hello` never arrived. Reconnect.",
    },
    CloseCodeSpec {
        code: ControlCloseCode::Lagged,
        name: "Lagged",
        reconnect: true,
        description: "The receiver fell behind and the resend buffer overflowed. Reconnect and take the current state again.",
    },
];

/// One wire frame as it travels: the version, the dot-separated message type,
/// an optional correlation id and the type-specific payload.
///
/// There is no host sequence number: a connection starts from the snapshot it
/// is sent, and nothing before it is replayed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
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

    #[test]
    fn close_codes_cover_the_documented_table() -> anyhow::Result<()> {
        assert_eq!(ALL_CLOSE_CODES.len(), 10);
        for spec in ALL_CLOSE_CODES {
            assert_eq!(
                ControlCloseCode::from_code(spec.code.code()),
                Some(spec.code),
                "{} round-trips through its numeric code",
                spec.name
            );
            assert_eq!(
                spec.code.should_reconnect(),
                spec.reconnect,
                "{} reconnect column",
                spec.name
            );
            // The serde form is the variant name, and it round-trips.
            let value = serde_json::to_value(spec.code)?;
            assert_eq!(value, serde_json::json!(spec.name));
            assert_eq!(
                serde_json::from_value::<ControlCloseCode>(value)?,
                spec.code
            );
        }
        assert_eq!(ControlCloseCode::from_code(4000), None);

        // The reconnect column of `docs/api.md` section 3-1.
        for (code, reconnect) in [
            (ControlCloseCode::MessageTooBig, true),
            (ControlCloseCode::StateUnavailable, true),
            (ControlCloseCode::ServiceRestart, true),
            (ControlCloseCode::Timeout, true),
            (ControlCloseCode::Lagged, true),
            (ControlCloseCode::UnsupportedData, false),
            (ControlCloseCode::Unauthorized, false),
            (ControlCloseCode::Forbidden, false),
            (ControlCloseCode::Replaced, false),
            (ControlCloseCode::UnsupportedVersion, false),
        ] {
            assert_eq!(code.should_reconnect(), reconnect, "{code:?}");
        }
        Ok(())
    }
}
