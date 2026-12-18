//! Compatibility facade for existing users of the omniroute-rust library and binary.
pub use omniroute_core::{config, types};
pub use omniroute_providers as providers;
pub use omniroute_server as server;
pub use omniroute_storage as db;

pub mod error {
    pub use omniroute_core::error::*;
    pub use omniroute_server::error::AppError;
}
