use super::ReadStorage;
use crate::{BlockDevice, Config, Error, Result};

/// Byte-addressed flash. Implementations must reject invalid addresses,
/// report short or failed I/O, and enforce erase-before-program rules.
pub trait FlashStorage: ReadStorage {
    fn program_at(&mut self, offset: usize, data: &[u8]) -> Result<()>;
    fn erase_at(&mut self, offset: usize, length: usize) -> Result<()>;
    /// Make preceding writes and erases durable, or report failure.
    fn sync(&mut self) -> Result<()>;
}

/// An exclusive, checked writable view of a byte-addressed flash partition.
pub struct FlashPartition<S> {
    storage: S,
    start: usize,
    config: Config,
    read_size: usize,
    program_size: usize,
}

impl<S: FlashStorage> FlashPartition<S> {
    /// Partition and logical-block boundaries must align to physical units.
    pub fn new(
        storage: S,
        start: usize,
        length: usize,
        block_size: usize,
        read_size: usize,
        program_size: usize,
        erase_size: usize,
    ) -> Result<Self> {
        if block_size == 0
            || read_size == 0
            || program_size == 0
            || erase_size == 0
            || length == 0
            || start % read_size != 0
            || start % program_size != 0
            || start % erase_size != 0
            || block_size % read_size != 0
            || block_size % program_size != 0
            || block_size % erase_size != 0
            || length % block_size != 0
            || start
                .checked_add(length)
                .is_none_or(|end| end > storage.capacity())
        {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            storage,
            start,
            config: Config {
                block_size,
                block_count: length / block_size,
            },
            read_size,
            program_size,
        })
    }

    pub fn into_inner(self) -> S {
        self.storage
    }

    fn address(&self, block: u32, off: usize, len: usize, alignment: usize) -> Result<usize> {
        if block as usize >= self.config.block_count
            || off
                .checked_add(len)
                .is_none_or(|end| end > self.config.block_size)
        {
            return Err(Error::OutOfBounds);
        }
        if off % alignment != 0 || len % alignment != 0 {
            return Err(Error::InvalidConfig);
        }
        (block as usize)
            .checked_mul(self.config.block_size)
            .and_then(|base| base.checked_add(off))
            .and_then(|relative| self.start.checked_add(relative))
            .ok_or(Error::OutOfBounds)
    }
}

impl<S: FlashStorage> BlockDevice for FlashPartition<S> {
    fn config(&self) -> Config {
        self.config
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
        self.storage
            .read_at(self.address(block, off, out.len(), self.read_size)?, out)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
        let address = self.address(block, off, data.len(), self.program_size)?;
        self.storage.program_at(address, data)
    }

    fn erase(&mut self, block: u32) -> Result<()> {
        let address = self.address(block, 0, self.config.block_size, self.program_size)?;
        self.storage.erase_at(address, self.config.block_size)
    }

    fn sync(&mut self) -> Result<()> {
        self.storage.sync()
    }
}
