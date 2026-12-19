//! `Ok` transfers ownership to the hub. Retrying can duplicate delivery.

pub mod link;
mod text;

pub use link::InterconnectLink;
