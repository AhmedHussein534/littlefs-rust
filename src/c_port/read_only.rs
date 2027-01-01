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
    block_count: Option<usize>,
}

impl<'a, D: BlockDevice + ?Sized> ReadOnly<'a, D> {
    pub fn new(device: &'a D) -> Self {
        Self {
            device,
            block_count: None,
        }
    }

    pub(crate) fn limited(device: &'a D, block_count: u32) -> Self {
        Self {
            device,
            block_count: Some(block_count as usize),
        }
    }
}

impl<D: BlockDevice + ?Sized> BlockDevice for ReadOnly<'_, D> {
    fn config(&self) -> Config {
        let mut cfg = self.device.config();
        if let Some(block_count) = self.block_count {
            cfg.block_count = block_count;
        }
        cfg
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        if self
            .block_count
            .is_some_and(|count| block as usize >= count)
        {
            return Err(Error::OutOfBounds);
        }
        self.device.read(block, off, out)
    }

    fn prog(&mut self, _block: u32, _off: usize, _data: &[u8]) -> Result<()> {
        Err(Error::Unsupported)
    }

    fn erase(&mut self, _block: u32) -> Result<()> {
        Err(Error::Unsupported)
    }
}
