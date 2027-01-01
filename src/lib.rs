#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
extern crate alloc;

#[cfg(feature = "std")]
extern crate std;

pub mod block_device;
pub mod c_port;
pub mod firmware;
mod format;
pub mod types;

#[cfg(feature = "std")]
pub use block_device::FileBlockDevice;
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub use block_device::MemoryBlockDevice;
pub use block_device::{BlockDevice, ReadOnly, SliceBlockDevice};
pub use types::{CError, Config, Error, Result};
