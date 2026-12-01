#![forbid(unsafe_code)]
mod decoder;
pub mod identity;
mod supervisor;
pub use decoder::JsonlDecoder;
pub use supervisor::{Config, Error, Request, Supervisor};
