#![doc = include_str!("../README.md")]
#![warn(missing_docs)]

mod api;
mod client;
mod error;

pub use bdk_core;
pub use client::{BdkWaterfallsClient, DEFAULT_BATCH_SIZE};
pub use error::Error;
pub use waterfalls_client;
