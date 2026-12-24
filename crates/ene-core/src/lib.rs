//! The rules of a companion, without IO: what it is told, how its words are read,
//! and what it may do unasked. Nothing here knows the wire or an app.

#![forbid(unsafe_code)]

pub mod bundled_character;
pub mod call_markup;
mod clauses;
pub mod conversation;
pub mod digest;
pub mod event;
pub mod id;
mod json_reply;
pub mod memory;
pub mod mind;
pub mod net;
pub mod persona;
pub mod policy;
pub mod prompt;
pub mod reflection;
pub mod reply;
pub mod speech_guide;
pub mod text;
pub mod utterance;
