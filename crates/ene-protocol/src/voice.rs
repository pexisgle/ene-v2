//! The Voice WS (`/v1/ws/voice`) frames, per `docs/api.md` section 4: control
//! events as JSON text frames in the common
//! [`RawEnvelope`](crate::envelope::RawEnvelope) wrapper, and audio as binary
//! frames behind the fixed 24-byte [`VoiceBinaryHeader`].
//!
//! Only a presence with audio uses this socket; the header lets a client drop
//! the chunks of an interrupted utterance by comparing headers alone.

use crate::control::{ErrorPayload, HelloAuth};
use crate::envelope::{RawEnvelope, envelope_of, message_from_envelope};
use anyhow::ensure;
use ene_domain::expression::Expression;
use ene_domain::id::{ClientId, CompanionId, TurnId, UtteranceId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// The magic every voice binary frame starts with: `"EV"`.
pub const VOICE_MAGIC: [u8; 2] = *b"EV";

/// The fixed size of [`VoiceBinaryHeader`] on the wire.
pub const VOICE_HEADER_BYTES: usize = 24;

/// The payload format bit 0 of the header flags declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum VoiceFormat {
    /// Local default: 16 kHz input / 24 kHz output, mono.
    #[serde(rename = "pcm_s16le")]
    PcmS16Le,
    /// Low-bandwidth compressed frames for mobile and remote lines.
    #[serde(rename = "opus")]
    Opus,
}

impl VoiceFormat {
    /// The value of bit 0 of the header flags for this format.
    fn flag_bits(self) -> u16 {
        match self {
            Self::PcmS16Le => 0,
            Self::Opus => 1,
        }
    }
}

/// The fixed 24-byte header every Voice WS binary frame carries:
/// `magic (2) | flags (2, big-endian) | utterance_id (16, UUID bytes) |
/// segment_id (4, big-endian)`, then the whole rest of the frame as payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VoiceBinaryHeader {
    pub magic: [u8; 2],
    /// Bit 0 is the payload format: `0` = [`VoiceFormat::PcmS16Le`],
    /// `1` = [`VoiceFormat::Opus`]. The remaining bits are reserved.
    pub flags: u16,
    /// The utterance this chunk belongs to, as raw UUID bytes.
    pub utterance_id: [u8; 16],
    /// The segment inside the utterance; `0` on audio input.
    pub segment_id: u32,
}

impl VoiceBinaryHeader {
    /// A header for one chunk of `utterance_id`'s audio.
    pub fn new(format: VoiceFormat, utterance_id: [u8; 16], segment_id: u32) -> Self {
        Self {
            magic: VOICE_MAGIC,
            flags: format.flag_bits(),
            utterance_id,
            segment_id,
        }
    }

    /// A header for the utterance a JSON message names. The id must be a
    /// UUID string, as [`UtteranceId::new_uuid`] produces.
    pub fn from_utterance_id(
        format: VoiceFormat,
        utterance_id: &UtteranceId,
        segment_id: u32,
    ) -> anyhow::Result<Self> {
        let uuid = uuid::Uuid::parse_str(utterance_id.as_str())?;
        Ok(Self::new(format, *uuid.as_bytes(), segment_id))
    }

    /// The payload format bit 0 of `flags` declares.
    pub fn format(&self) -> VoiceFormat {
        if self.flags & 1 == 1 {
            VoiceFormat::Opus
        } else {
            VoiceFormat::PcmS16Le
        }
    }

    /// The utterance id as the string the JSON frames use.
    pub fn to_utterance_id(&self) -> UtteranceId {
        UtteranceId::from(
            uuid::Uuid::from_bytes(self.utterance_id)
                .hyphenated()
                .to_string(),
        )
    }

    /// The header followed by `payload`: one complete binary frame.
    pub fn encode(&self, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(VOICE_HEADER_BYTES + payload.len());
        frame.extend_from_slice(&self.magic);
        frame.extend_from_slice(&self.flags.to_be_bytes());
        frame.extend_from_slice(&self.utterance_id);
        frame.extend_from_slice(&self.segment_id.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    /// Splits one binary frame into its header and the remaining payload.
    pub fn decode(frame: &[u8]) -> anyhow::Result<(Self, &[u8])> {
        ensure!(
            frame.len() >= VOICE_HEADER_BYTES,
            "voice frame is {} bytes, shorter than the {VOICE_HEADER_BYTES}-byte header",
            frame.len()
        );
        ensure!(
            frame.starts_with(&VOICE_MAGIC),
            "voice frame magic is not `EV`"
        );
        let flags = u16::from_be_bytes([frame[2], frame[3]]);
        let mut utterance_id = [0_u8; 16];
        utterance_id.copy_from_slice(&frame[4..20]);
        let segment_id = u32::from_be_bytes([frame[20], frame[21], frame[22], frame[23]]);
        let header = Self {
            magic: VOICE_MAGIC,
            flags,
            utterance_id,
            segment_id,
        };
        Ok((header, &frame[VOICE_HEADER_BYTES..]))
    }
}

/// The first frame a presence sends on a Voice WS connection, tying it to
/// its Control WS session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceHelloPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<HelloAuth>,
    pub client_id: ClientId,
    pub session_id: String,
}

/// The host's answer to a voice `hello`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceWelcomePayload {
    pub session_id: String,
    pub supported_versions: Vec<u32>,
}

/// Opens an audio input utterance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceStartPayload {
    pub utterance_id: UtteranceId,
    pub sample_rate: u32,
    pub channels: u8,
    pub format: VoiceFormat,
    #[serde(default)]
    pub push_to_talk: bool,
}

/// Marks a break inside the utterance; the host transcribes what it has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoicePausePayload {
    pub utterance_id: UtteranceId,
}

/// Ends an input utterance (client), or marks a whole output utterance as
/// sent (host).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceEndPayload {
    pub utterance_id: UtteranceId,
}

/// One transcription result for an input utterance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceTranscriptPayload {
    pub utterance_id: UtteranceId,
    pub text: String,
    #[serde(default)]
    pub is_final: bool,
}

/// One body expression to fire while a voice segment plays, with the
/// position inside the segment's caption it synchronizes to
/// (`docs/api.md` section 4): `0.0` at the caption's start, `1.0` at its
/// end. Expressions tagged mid-sentence ride the same segment instead of
/// cutting the TTS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceExpression {
    #[serde(flatten)]
    pub expression: Expression,
    #[serde(default)]
    pub offset_ratio: f32,
}

/// The JSON frame sent just before a segment's binary chunks: the caption
/// and the body expressions that fire when the segment's PCM starts playing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceSegmentStartPayload {
    pub utterance_id: UtteranceId,
    pub segment_id: u32,
    pub companion_id: CompanionId,
    pub turn_id: TurnId,
    pub sample_rate: u32,
    pub format: VoiceFormat,
    pub caption: String,
    #[serde(default)]
    pub expressions: Vec<VoiceExpression>,
}

/// Marks one output segment as fully sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceSegmentEndPayload {
    pub utterance_id: UtteranceId,
    pub segment_id: u32,
}

/// Interrupts an output utterance: the client drops every queued and
/// incoming chunk whose header names this utterance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VoiceStopPayload {
    pub utterance_id: UtteranceId,
    pub companion_id: CompanionId,
}

/// Every frame a client can send on the Voice WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "payload")]
pub enum ClientVoiceMessage {
    #[serde(rename = "hello")]
    Hello(VoiceHelloPayload),
    #[serde(rename = "voice.start")]
    VoiceStart(VoiceStartPayload),
    #[serde(rename = "voice.pause")]
    VoicePause(VoicePausePayload),
    #[serde(rename = "voice.end")]
    VoiceEnd(VoiceEndPayload),
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "pong")]
    Pong,
}

impl ClientVoiceMessage {
    /// The full wire frame for this message.
    pub fn to_envelope(&self, id: Option<String>) -> anyhow::Result<RawEnvelope> {
        envelope_of(self, id)
    }

    /// Decodes a wire frame, rejecting unsupported versions with a typed
    /// [`EnvelopeError`](crate::envelope::EnvelopeError).
    pub fn from_envelope(env: RawEnvelope) -> anyhow::Result<Self> {
        message_from_envelope(env)
    }
}

/// Every frame the host can send on the Voice WS.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "payload")]
pub enum ServerVoiceMessage {
    #[serde(rename = "welcome")]
    Welcome(VoiceWelcomePayload),
    #[serde(rename = "error")]
    Error(ErrorPayload),
    #[serde(rename = "voice.transcript")]
    VoiceTranscript(VoiceTranscriptPayload),
    #[serde(rename = "voice.segment_start")]
    VoiceSegmentStart(VoiceSegmentStartPayload),
    #[serde(rename = "voice.segment_end")]
    VoiceSegmentEnd(VoiceSegmentEndPayload),
    #[serde(rename = "voice.end")]
    VoiceEnd(VoiceEndPayload),
    #[serde(rename = "voice.stop")]
    VoiceStop(VoiceStopPayload),
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "pong")]
    Pong,
}

impl ServerVoiceMessage {
    /// The full wire frame for this message.
    pub fn to_envelope(&self, id: Option<String>) -> anyhow::Result<RawEnvelope> {
        envelope_of(self, id)
    }

    /// Decodes a wire frame, rejecting unsupported versions with a typed
    /// [`EnvelopeError`](crate::envelope::EnvelopeError).
    pub fn from_envelope(env: RawEnvelope) -> anyhow::Result<Self> {
        message_from_envelope(env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ene_domain::expression::ExpressionKind;
    use serde_json::json;
    use std::collections::BTreeMap;

    #[test]
    fn the_header_round_trips_and_carries_the_format_bit() -> anyhow::Result<()> {
        let header = VoiceBinaryHeader::new(VoiceFormat::Opus, [7_u8; 16], 3);
        let frame = header.encode(b"audio");
        assert_eq!(frame.len(), VOICE_HEADER_BYTES + 5);
        assert_eq!(&frame[0..2], b"EV");
        assert_eq!(&frame[2..4], &1_u16.to_be_bytes());
        assert_eq!(&frame[4..20], &[7_u8; 16]);
        assert_eq!(&frame[20..24], &3_u32.to_be_bytes());

        let (decoded, payload) = VoiceBinaryHeader::decode(&frame)?;
        assert_eq!(decoded, header);
        assert_eq!(decoded.format(), VoiceFormat::Opus);
        assert_eq!(payload, b"audio");

        let pcm = VoiceBinaryHeader::new(VoiceFormat::PcmS16Le, [0_u8; 16], 0);
        assert_eq!(pcm.flags, 0);
        assert_eq!(pcm.format(), VoiceFormat::PcmS16Le);
        Ok(())
    }

    #[test]
    fn the_header_rejects_short_frames_and_bad_magic() {
        assert!(VoiceBinaryHeader::decode(b"EV").is_err());
        let mut frame = vec![0_u8; VOICE_HEADER_BYTES];
        frame[0] = b'X';
        assert!(VoiceBinaryHeader::decode(&frame).is_err());
    }

    #[test]
    fn the_utterance_id_converts_between_uuid_bytes_and_strings() -> anyhow::Result<()> {
        let id = UtteranceId::new_uuid();
        let header = VoiceBinaryHeader::from_utterance_id(VoiceFormat::PcmS16Le, &id, 0)?;
        assert_eq!(header.segment_id, 0, "audio input uses segment 0");
        assert_eq!(header.to_utterance_id(), id);
        assert!(
            VoiceBinaryHeader::from_utterance_id(
                VoiceFormat::PcmS16Le,
                &UtteranceId::from("not-a-uuid"),
                0
            )
            .is_err()
        );
        Ok(())
    }

    fn round_trip_client(message: &ClientVoiceMessage, kind: &str) -> anyhow::Result<()> {
        let envelope = message.to_envelope(Some("m".to_owned()))?;
        assert_eq!(envelope.kind, kind);
        let text = serde_json::to_string(&envelope)?;
        let parsed: RawEnvelope = serde_json::from_str(&text)?;
        assert_eq!(&ClientVoiceMessage::from_envelope(parsed)?, message);
        Ok(())
    }

    fn round_trip_server(message: &ServerVoiceMessage, kind: &str) -> anyhow::Result<()> {
        let envelope = message.to_envelope(None)?;
        assert_eq!(envelope.kind, kind);
        let text = serde_json::to_string(&envelope)?;
        let parsed: RawEnvelope = serde_json::from_str(&text)?;
        assert_eq!(&ServerVoiceMessage::from_envelope(parsed)?, message);
        Ok(())
    }

    #[test]
    fn client_voice_frames_round_trip() -> anyhow::Result<()> {
        round_trip_client(
            &ClientVoiceMessage::Hello(VoiceHelloPayload {
                auth: None,
                client_id: ClientId::from("desk-main-01"),
                session_id: "sess_1".to_owned(),
            }),
            "hello",
        )?;
        round_trip_client(
            &ClientVoiceMessage::VoiceStart(VoiceStartPayload {
                utterance_id: UtteranceId::from("utt_1"),
                sample_rate: 16_000,
                channels: 1,
                format: VoiceFormat::PcmS16Le,
                push_to_talk: false,
            }),
            "voice.start",
        )?;
        round_trip_client(
            &ClientVoiceMessage::VoicePause(VoicePausePayload {
                utterance_id: UtteranceId::from("utt_1"),
            }),
            "voice.pause",
        )?;
        round_trip_client(
            &ClientVoiceMessage::VoiceEnd(VoiceEndPayload {
                utterance_id: UtteranceId::from("utt_1"),
            }),
            "voice.end",
        )?;
        round_trip_client(&ClientVoiceMessage::Ping, "ping")?;
        round_trip_client(&ClientVoiceMessage::Pong, "pong")?;
        Ok(())
    }

    #[test]
    fn server_voice_frames_round_trip() -> anyhow::Result<()> {
        round_trip_server(
            &ServerVoiceMessage::Welcome(VoiceWelcomePayload {
                session_id: "sess_1".to_owned(),
                supported_versions: vec![1],
            }),
            "welcome",
        )?;
        round_trip_server(
            &ServerVoiceMessage::Error(ErrorPayload {
                reason: ene_domain::types::ErrorReason::Unavailable,
                message: "no stt".to_owned(),
                field: None,
                supported_versions: None,
            }),
            "error",
        )?;
        round_trip_server(
            &ServerVoiceMessage::VoiceTranscript(VoiceTranscriptPayload {
                utterance_id: UtteranceId::from("utt_1"),
                text: "hello".to_owned(),
                is_final: true,
            }),
            "voice.transcript",
        )?;
        round_trip_server(
            &ServerVoiceMessage::VoiceSegmentStart(segment_start_payload()),
            "voice.segment_start",
        )?;
        round_trip_server(
            &ServerVoiceMessage::VoiceSegmentEnd(VoiceSegmentEndPayload {
                utterance_id: UtteranceId::from("utt_9"),
                segment_id: 1,
            }),
            "voice.segment_end",
        )?;
        round_trip_server(
            &ServerVoiceMessage::VoiceEnd(VoiceEndPayload {
                utterance_id: UtteranceId::from("utt_9"),
            }),
            "voice.end",
        )?;
        round_trip_server(
            &ServerVoiceMessage::VoiceStop(VoiceStopPayload {
                utterance_id: UtteranceId::from("utt_9"),
                companion_id: CompanionId::from("ene"),
            }),
            "voice.stop",
        )?;
        round_trip_server(&ServerVoiceMessage::Ping, "ping")?;
        round_trip_server(&ServerVoiceMessage::Pong, "pong")?;
        Ok(())
    }

    fn segment_start_payload() -> VoiceSegmentStartPayload {
        VoiceSegmentStartPayload {
            utterance_id: UtteranceId::from("utt_9"),
            segment_id: 1,
            companion_id: CompanionId::from("ene"),
            turn_id: TurnId::from("turn_01J"),
            sample_rate: 24_000,
            format: VoiceFormat::PcmS16Le,
            caption: "えっ、本当！？".to_owned(),
            expressions: vec![VoiceExpression {
                expression: Expression {
                    kind: ExpressionKind::Expr,
                    name: "surprised".to_owned(),
                    params: BTreeMap::new(),
                },
                offset_ratio: 0.0,
            }],
        }
    }

    #[test]
    fn segment_start_matches_the_doc_shape() -> anyhow::Result<()> {
        let message = ServerVoiceMessage::VoiceSegmentStart(segment_start_payload());
        let envelope = message.to_envelope(None)?;
        assert_eq!(
            serde_json::to_value(&envelope)?,
            json!({
                "v": 1,
                "type": "voice.segment_start",
                "payload": {
                    "utterance_id": "utt_9",
                    "segment_id": 1,
                    "companion_id": "ene",
                    "turn_id": "turn_01J",
                    "sample_rate": 24000,
                    "format": "pcm_s16le",
                    "caption": "えっ、本当！？",
                    "expressions": [
                        { "kind": "expr", "name": "surprised", "params": {}, "offset_ratio": 0.0 }
                    ]
                }
            })
        );
        // An expression without `offset_ratio` still decodes, defaulting to 0.0.
        let mut value = serde_json::to_value(&envelope)?;
        value["payload"]["expressions"][0]
            .as_object_mut()
            .expect("expression is an object")
            .remove("offset_ratio");
        let decoded = ServerVoiceMessage::from_envelope(serde_json::from_value(value)?)?;
        let ServerVoiceMessage::VoiceSegmentStart(payload) = decoded else {
            panic!("expected voice.segment_start");
        };
        assert_eq!(payload.expressions[0].offset_ratio, 0.0);
        Ok(())
    }

    #[test]
    fn voice_start_declares_the_format_the_header_flags_carry() -> anyhow::Result<()> {
        let start = ClientVoiceMessage::VoiceStart(VoiceStartPayload {
            utterance_id: UtteranceId::new_uuid(),
            sample_rate: 16_000,
            channels: 1,
            format: VoiceFormat::Opus,
            push_to_talk: true,
        });
        let envelope = start.to_envelope(None)?;
        let payload = envelope.payload;
        assert_eq!(payload["format"], json!("opus"));
        let id = payload["utterance_id"]
            .as_str()
            .map_or_else(UtteranceId::new_uuid, UtteranceId::from);
        let header = VoiceBinaryHeader::from_utterance_id(VoiceFormat::Opus, &id, 0)?;
        assert_eq!(header.format(), VoiceFormat::Opus);
        Ok(())
    }
}
