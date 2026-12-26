//! The human socket: its wire format ([`wire`]), its server ([`server`]), the engine behind
//! it ([`handler`]) and the confirm gate between a request and its run ([`confirm`]).

pub mod confirm;
pub mod handler;
pub(crate) mod late;
pub mod server;
pub mod wire;
