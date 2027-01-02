//! WebSocket transports exposed by `ene-host` (Control WS today; future
//! real-time transports such as Voice WS live beside it).

pub mod control;

pub use control::control;
