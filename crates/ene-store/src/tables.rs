//! The core domain tables of the database: the paired devices ([`clients`]),
//! the companions themselves ([`companions`]), each companion's inbox
//! ([`inbox`]), whole JSON records with optimistic locking ([`records`]), the
//! master message log and each companion's continuous timeline over it
//! ([`timeline`]), the turns and their model inputs and responses
//! ([`turns`]), and the per-day model usage ([`usage`]).

pub mod clients;
pub mod companions;
pub mod inbox;
pub mod records;
pub mod timeline;
pub mod turns;
pub mod usage;
