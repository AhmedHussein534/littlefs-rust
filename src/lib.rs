#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

pub mod block_device;
pub mod c_port;
mod format;
pub mod types;

#[cfg(feature = "std")]
pub use block_device::FileBlockDevice;
pub use block_device::{BlockDevice, MemoryBlockDevice};
pub use types::{Config, Error, Result};
