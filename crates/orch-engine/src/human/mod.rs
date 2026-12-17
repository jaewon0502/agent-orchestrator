//! The human socket: its wire format ([`wire`]), its server ([`server`]) and the confirm gate
//! between a request and its run ([`confirm`]).

pub mod confirm;
pub mod server;
pub mod wire;
