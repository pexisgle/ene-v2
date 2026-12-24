//! The host's end-to-end tests, one file per subject.
//!
//! A story here runs over several modules - the actor, the chat turn, the
//! models, the devices, the voice - so it belongs to no single one of them and
//! cannot live beside what it drives. Each file tells one such story: what is
//! set up, what a person or a caller does, and what they then see.

mod answers;
mod approvals;
mod benchmarks;
mod companions;
mod connections;
mod devices;
mod engines;
mod failures;
mod floor;
mod history;
mod leaked_calls;
mod listening;
mod memory;
mod models;
mod quick_replies;
mod schedules;
mod sentences;
mod speaking;
mod spoken_input;
mod work;
