//! Stock WhatsApp adapters on the native profile gateway.
mod cloud;
mod common;
mod intake;
mod linked;
mod outbound;

pub use cloud::CLOUD_ADAPTER;
pub use linked::LINKED_ADAPTER;
#[cfg(feature = "test-support")]
pub use linked::fixture_linked_adapter;

#[cfg(test)]
mod tests;
