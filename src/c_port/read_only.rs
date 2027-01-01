use crate::{
    block_device::BlockDevice,
    types::{Config, Error, Result},
};

/// A borrowed device view that rejects program and erase operations.
///
/// This prevents writes through this view, not through other device handles or
/// interior mutability. Synchronization across filesystem instances remains
/// the caller's responsibility.
pub struct ReadOnly<'a, D: ?Sized> {
    device: &'a D,
}

impl<'a, D: BlockDevice + ?Sized> ReadOnly<'a, D> {
    pub fn new(device: &'a D) -> Self {
        Self { device }
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for ReadOnly<'_, D> {
    fn config(&self) -> Config {
        self.device.config()
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        self.device.read(block, off, out)
    }

    fn prog(&mut self, _block: u32, _off: usize, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn erase(&mut self, _block: u32) -> Result<()> {
        Err(Error::Unsupported)
    }
}
