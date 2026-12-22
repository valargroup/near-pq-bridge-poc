//! The off-chain half of the custody demo: Zcash transactions, the node client, the
//! signers and the coordinator.
pub mod approved;
pub mod chain;
pub mod explain;
pub mod http;
pub mod near;
pub mod node;
pub mod session;
pub mod zec;

/// Errors are messages for the person running the demo.
pub type Res<T> = Result<T, String>;

pub fn text(error: impl core::fmt::Debug) -> String {
    format!("{error:?}")
}
