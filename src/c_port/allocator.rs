// Derived from littlefs lfs.c's block allocator.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded littlefs lookahead allocation using caller-owned bitmap storage.

use super::{BlockIo, Cache, metadata::Directory};
use crate::{
    block_device::BlockDevice,
    types::{Error, Result},
};
use core::cmp::min;

/// Supplies fresh blocks to a file mutation.
///
/// Implementations must exclude every block still reachable from the mounted
/// filesystem. Failed mutations require abandoning the allocator transaction
/// and remounting before reuse.
pub trait BlockAllocator<D: BlockDevice> {
    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32>;

    /// Called only after the new metadata state has been fetched successfully.
    fn committed(&mut self) {}
}

impl<D, F> BlockAllocator<D> for F
where
    D: BlockDevice,
    F: FnMut() -> Result<u32>,
{
    fn allocate(
        &mut self,
        _io: &mut BlockIo<'_, D>,
        _rcache: &mut Cache<'_>,
        _directory: &Directory,
    ) -> Result<u32> {
        self()
    }
}

/// Visits every live block before lookahead allocation.
///
/// A filesystem-wide implementation must include metadata pairs, directory
/// tails, child directories, and every live CTZ chain. Omitting a reachable
/// block can cause allocation to erase live data. Visit each physical live
/// block exactly once; [`count_live_blocks`] relies on this contract.
pub trait BlockTraversal<D: BlockDevice> {
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()>;
}

/// Counts live physical blocks reported by a complete filesystem traversal.
///
/// The traversal must visit every live block exactly once, including metadata
/// pairs and all reachable file chains. This helper does not provide or infer
/// directory traversal.
pub fn count_live_blocks<D, T>(
    traversal: &mut T,
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    directory: &Directory,
) -> Result<u32>
where
    D: BlockDevice,
    T: BlockTraversal<D>,
{
    let mut count = 0u32;
    let block_count = io.device.config().block_count;
    traversal.traverse(io, rcache, directory, &mut |block| {
        if block as usize >= block_count {
            return Err(Error::Corrupt);
        }
        count = count.checked_add(1).ok_or(Error::NoSpace)?;
        Ok(())
    })?;
    Ok(count)
}

impl<D, F> BlockTraversal<D> for F
where
    D: BlockDevice,
    F: FnMut(
        &mut BlockIo<'_, D>,
        &mut Cache<'_>,
        &Directory,
        &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()>,
{
    fn traverse(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
        visit: &mut dyn FnMut(u32) -> Result<()>,
    ) -> Result<()> {
        self(io, rcache, directory, visit)
    }
}

/// Lookahead allocator connected to a caller's live-block traversal.
pub struct LookaheadAllocator<'a, 'bitmap, T> {
    lookahead: &'a mut Lookahead<'bitmap>,
    traversal: T,
}

impl<'a, 'bitmap, T> LookaheadAllocator<'a, 'bitmap, T> {
    pub fn new(lookahead: &'a mut Lookahead<'bitmap>, traversal: T) -> Self {
        Self {
            lookahead,
            traversal,
        }
    }
}

impl<D, T> BlockAllocator<D> for LookaheadAllocator<'_, '_, T>
where
    D: BlockDevice,
    T: BlockTraversal<D>,
{
    fn allocate(
        &mut self,
        io: &mut BlockIo<'_, D>,
        rcache: &mut Cache<'_>,
        directory: &Directory,
    ) -> Result<u32> {
        self.lookahead
            .allocate(|visit| self.traversal.traverse(io, rcache, directory, visit))
    }

    fn committed(&mut self) {
        self.lookahead.drop_window();
    }
}

pub struct Lookahead<'a> {
    bitmap: &'a mut [u8],
    block_count: u32,
    start: u32,
    size: u32,
    next: u32,
    checkpoint: u32,
}

impl<'a> Lookahead<'a> {
    pub fn new(block_count: u32, seed: u32, bitmap: &'a mut [u8]) -> Result<Self> {
        if block_count == 0 || bitmap.is_empty() || bitmap.len() > u32::MAX as usize / 8 {
            return Err(Error::InvalidConfig);
        }
        Ok(Self {
            bitmap,
            block_count,
            start: seed % block_count,
            size: 0,
            next: 0,
            checkpoint: block_count,
        })
    }

    /// Marks all allocations since the previous checkpoint as committed.
    pub fn checkpoint(&mut self) {
        self.checkpoint = self.block_count;
    }

    /// Discards the window; callers must first abandon in-flight allocations.
    pub fn drop_window(&mut self) {
        self.size = 0;
        self.next = 0;
        self.checkpoint();
    }

    /// Allocates a block using a traversal of all currently reachable blocks.
    ///
    /// `traverse` must call its visitor for every block that is in use, including
    /// pending orphans where applicable. A traversal error drops the lookahead
    /// window; the caller must abandon the current allocation transaction.
    pub fn allocate<F>(&mut self, mut traverse: F) -> Result<u32>
    where
        F: FnMut(&mut dyn FnMut(u32) -> Result<()>) -> Result<()>,
    {
        loop {
            while self.next < self.size {
                let bit = self.next;
                let free = self.bitmap[(bit / 8) as usize] & (1 << (bit % 8)) == 0;
                if free {
                    let block = ((self.start as u64 + bit as u64) % self.block_count as u64) as u32;
                    loop {
                        self.next += 1;
                        self.checkpoint -= 1;
                        if self.next >= self.size
                            || self.bitmap[(self.next / 8) as usize] & (1 << (self.next % 8)) == 0
                        {
                            return Ok(block);
                        }
                    }
                }
                self.next += 1;
                self.checkpoint -= 1;
            }

            if self.checkpoint == 0 {
                return Err(Error::NoSpace);
            }
            self.scan(&mut traverse)?;
        }
    }

    fn scan<F>(&mut self, traverse: &mut F) -> Result<()>
    where
        F: FnMut(&mut dyn FnMut(u32) -> Result<()>) -> Result<()>,
    {
        self.start = ((self.start as u64 + self.next as u64) % self.block_count as u64) as u32;
        self.next = 0;
        self.size = min((self.bitmap.len() * 8) as u32, self.checkpoint);
        self.bitmap.fill(0);
        let start = self.start;
        let count = self.block_count;
        let size = self.size;
        let bitmap = &mut self.bitmap;
        let result = traverse(&mut |block| {
            if block >= count {
                return Err(Error::Corrupt);
            }
            let off = if block >= start {
                block - start
            } else {
                count - start + block
            };
            if off < size {
                bitmap[(off / 8) as usize] |= 1 << (off % 8);
            }
            Ok(())
        });
        if let Err(error) = result {
            self.drop_window();
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{Geometry, metadata::Directory},
        types::Config,
    };

    fn traverse(used: &[u32], visit: &mut dyn FnMut(u32) -> Result<()>) -> Result<()> {
        for &block in used {
            visit(block)?;
        }
        Ok(())
    }

    #[test]
    fn rotates_windows_and_stops_before_reusing_allocations() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(11, 9, &mut bitmap).unwrap();
        let used = [0, 2, 9];
        for expected in [10, 1, 3, 4, 5, 6, 7, 8] {
            assert_eq!(
                lookahead.allocate(|visit| traverse(&used, visit)),
                Ok(expected)
            );
        }
        assert_eq!(
            lookahead.allocate(|visit| traverse(&used, visit)),
            Err(Error::NoSpace)
        );
        lookahead.checkpoint();
        let now_used = [0, 1, 2, 3, 4, 5, 6, 7, 9, 10];
        assert_eq!(
            lookahead.allocate(|visit| traverse(&now_used, visit)),
            Ok(8)
        );
    }

    #[test]
    fn traversal_failure_discards_partial_bitmap() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(8, 0, &mut bitmap).unwrap();
        assert_eq!(
            lookahead.allocate(|visit| {
                visit(0)?;
                Err(Error::Io)
            }),
            Err(Error::Io)
        );
        assert_eq!(lookahead.allocate(|visit| traverse(&[1], visit)), Ok(0));
    }

    #[test]
    fn rejects_invalid_traversal_blocks() {
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(8, 0, &mut bitmap).unwrap();
        assert_eq!(lookahead.allocate(|visit| visit(8)), Err(Error::Corrupt));
        assert_eq!(lookahead.allocate(|visit| traverse(&[0], visit)), Ok(1));
    }

    #[test]
    fn counts_exactly_the_live_blocks_reported_by_traversal() {
        let config = Config {
            block_size: 512,
            block_count: 8,
        };
        let mut device = MemoryBlockDevice::new_erased(config).unwrap();
        let mut cache_bytes = [0; 16];
        let mut cache = Cache::new(&mut cache_bytes);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 16,
                prog_size: 16,
                cache_size: 16,
            },
        )
        .unwrap();
        let directory = Directory {
            pair: [0, 1],
            revision: 0,
            offset: 0,
            etag: 0,
            count: 0,
            erased: false,
            split: false,
            tail: [u32::MAX; 2],
        };
        let used = [0, 1, 4, 7];
        let mut traversal = |_: &mut BlockIo<'_, MemoryBlockDevice>,
                             _: &mut Cache<'_>,
                             _: &Directory,
                             visit: &mut dyn FnMut(u32) -> Result<()>| {
            for &block in &used {
                visit(block)?;
            }
            Ok(())
        };
        assert_eq!(
            count_live_blocks(&mut traversal, &mut io, &mut cache, &directory),
            Ok(4)
        );
        let mut invalid =
            |_: &mut BlockIo<'_, MemoryBlockDevice>,
             _: &mut Cache<'_>,
             _: &Directory,
             visit: &mut dyn FnMut(u32) -> Result<()>| visit(8);
        assert_eq!(
            count_live_blocks(&mut invalid, &mut io, &mut cache, &directory),
            Err(Error::Corrupt)
        );
    }
}
