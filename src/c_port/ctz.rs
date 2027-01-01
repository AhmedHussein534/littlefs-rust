// Derived from littlefs lfs.c's CTZ file index operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded CTZ file-chain lookup and traversal.

use super::{BlockIo, Cache};
use crate::{
    block_device::BlockDevice,
    format::{LFS_NULL, npw2},
    types::{Error, Result},
};

fn index(block_size: usize, off: &mut u32) -> Result<u32> {
    let block_size = u32::try_from(block_size).map_err(|_| Error::InvalidConfig)?;
    if block_size < 128 {
        return Err(Error::InvalidConfig);
    }
    let payload = block_size
        .checked_sub(8)
        .filter(|&n| n > 0)
        .ok_or(Error::InvalidConfig)?;
    let size = *off;
    let mut i = size / payload;
    if i == 0 {
        return Ok(0);
    }
    let adjustment = 4 * ((i - 1).count_ones() + 2);
    i = size.checked_sub(adjustment).ok_or(Error::Corrupt)? / payload;
    *off = size
        .checked_sub(payload * i)
        .and_then(|value| value.checked_sub(4 * i.count_ones()))
        .ok_or(Error::Corrupt)?;
    Ok(i)
}

/// Resolves a logical position to a physical block and block offset.
pub fn find<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: Option<&Cache<'_>>,
    rcache: &mut Cache<'_>,
    mut head: u32,
    size: u32,
    mut pos: u32,
) -> Result<(u32, usize)> {
    if size == 0 {
        return Ok((LFS_NULL, 0));
    }
    if pos >= size {
        return Err(Error::OutOfBounds);
    }
    let block_size = io.device.config().block_size;
    let mut current = index(block_size, &mut (size - 1))?;
    let target = index(block_size, &mut pos)?;
    while current > target {
        let skip = core::cmp::min(npw2(current - target + 1) - 1, current.trailing_zeros());
        let mut pointer = [0; 4];
        io.read(pcache, rcache, 4, head, (4 * skip) as usize, &mut pointer)?;
        head = u32::from_le_bytes(pointer);
        current -= 1 << skip;
    }
    if head as usize >= io.device.config().block_count {
        return Err(Error::Corrupt);
    }
    Ok((head, pos as usize))
}

/// Writes a new CTZ-backed file's data blocks without heap allocation.
///
/// `allocate` must return distinct blocks that do not contain live data. This
/// function erases each block. The caller should expose the returned head and
/// size in metadata only after this succeeds. On an I/O error, discard both
/// caches and abandon the allocation transaction before retrying.
pub fn write_new<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    data: &[u8],
    mut allocate: impl FnMut() -> Result<u32>,
) -> Result<(u32, u32)> {
    let mut allocate_block = |_: &mut BlockIo<'_, D>, _: &mut Cache<'_>| allocate();
    write_new_inner(
        io,
        pcache,
        rcache,
        data.len(),
        |io, pcache, rcache, block, block_off, data_off, len| {
            io.prog(
                pcache,
                rcache,
                false,
                block,
                block_off,
                &data[data_off..data_off + len],
            )
        },
        &mut allocate_block,
    )
}

/// Writes CTZ data from a caller-provided source using bounded scratch.
///
/// `read_data` must fill the requested slice or return an error. Its `offset`
/// is relative to the new file contents. The scratch buffer must be non-empty
/// for a non-empty file.
pub fn write_new_from<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    size: usize,
    scratch: &mut [u8],
    mut read_data: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
    mut allocate: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>) -> Result<u32>,
) -> Result<(u32, u32)> {
    if size > 0 && scratch.is_empty() {
        return Err(Error::InvalidConfig);
    }
    write_new_inner(
        io,
        pcache,
        rcache,
        size,
        |io, pcache, rcache, block, block_off, data_off, len| {
            let mut copied = 0;
            while copied < len {
                let count = core::cmp::min(scratch.len(), len - copied);
                read_data(io, rcache, data_off + copied, &mut scratch[..count])?;
                io.prog(
                    pcache,
                    rcache,
                    false,
                    block,
                    block_off + copied,
                    &scratch[..count],
                )?;
                copied += count;
            }
            Ok(())
        },
        &mut allocate,
    )
}

fn write_new_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    data_len: usize,
    mut write_data: impl FnMut(
        &mut BlockIo<'_, D>,
        &mut Cache<'_>,
        &mut Cache<'_>,
        u32,
        usize,
        usize,
        usize,
    ) -> Result<()>,
    allocate: &mut impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>) -> Result<u32>,
) -> Result<(u32, u32)> {
    io.check_cache(pcache)?;
    io.check_cache(rcache)?;
    if pcache.block.is_some() {
        return Err(Error::InvalidConfig);
    }
    if data_len == 0 {
        return Ok((LFS_NULL, 0));
    }
    if io.device.config().block_size < 128 {
        return Err(Error::InvalidConfig);
    }
    let size = u32::try_from(data_len).map_err(|_| Error::NoSpace)?;

    let block_size = io.device.config().block_size;
    let mut head = LFS_NULL;
    let mut logical_size = 0usize;
    let mut data_off = 0usize;
    let mut index = 0usize;
    while data_off < data_len {
        let block = allocate(io, rcache)?;
        if block as usize >= io.device.config().block_count {
            return Err(Error::Corrupt);
        }
        io.erase(block)?;

        if index > 0 {
            let skips = index.trailing_zeros() as usize + 1;
            for skip in 0..skips {
                let target_index = index.checked_sub(1usize << skip).ok_or(Error::Corrupt)?;
                let target_pos = block_start(target_index, block_size)?;
                let (target, _) = find(
                    io,
                    None,
                    rcache,
                    head,
                    u32::try_from(logical_size).map_err(|_| Error::NoSpace)?,
                    target_pos,
                )?;
                io.prog(
                    pcache,
                    rcache,
                    false,
                    block,
                    skip * 4,
                    &target.to_le_bytes(),
                )?;
            }
        }

        let start = data_start(index)?;
        let capacity = block_size.checked_sub(start).ok_or(Error::InvalidConfig)?;
        let chunk_len = core::cmp::min(capacity, data_len - data_off);
        write_data(io, pcache, rcache, block, start, data_off, chunk_len)?;
        data_off += chunk_len;
        logical_size = logical_size.checked_add(chunk_len).ok_or(Error::NoSpace)?;
        io.sync(pcache, rcache, false)?;
        head = block;
        index = index.checked_add(1).ok_or(Error::NoSpace)?;
    }

    if data_off != data_len || logical_size != data_len {
        return Err(Error::Corrupt);
    }
    Ok((head, size))
}

fn data_start(index: usize) -> Result<usize> {
    if index == 0 {
        Ok(0)
    } else {
        (index.trailing_zeros() as usize + 1)
            .checked_mul(4)
            .ok_or(Error::NoSpace)
    }
}

fn block_start(index: usize, block_size: usize) -> Result<u32> {
    let mut start = 0usize;
    for block in 0..index {
        let capacity = block_size
            .checked_sub(data_start(block)?)
            .ok_or(Error::InvalidConfig)?;
        start = start.checked_add(capacity).ok_or(Error::NoSpace)?;
    }
    u32::try_from(start).map_err(|_| Error::NoSpace)
}

/// Visits the physical blocks of a CTZ chain in littlefs traversal order.
pub fn traverse<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: Option<&Cache<'_>>,
    rcache: &mut Cache<'_>,
    mut head: u32,
    size: u32,
    mut visit: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    if size == 0 {
        return Ok(());
    }
    let mut current = index(io.device.config().block_size, &mut (size - 1))?;
    loop {
        if head as usize >= io.device.config().block_count {
            return Err(Error::Corrupt);
        }
        visit(head)?;
        if current == 0 {
            return Ok(());
        }

        let count = 2 - (current & 1);
        let mut pointers = [0; 8];
        io.read(
            pcache,
            rcache,
            (4 * count) as usize,
            head,
            0,
            &mut pointers[..(4 * count) as usize],
        )?;
        if count == 2 {
            let first = u32::from_le_bytes(pointers[..4].try_into().unwrap());
            if first as usize >= io.device.config().block_count {
                return Err(Error::Corrupt);
            }
            visit(first)?;
        }
        let start = (4 * (count - 1)) as usize;
        head = u32::from_le_bytes(pointers[start..start + 4].try_into().unwrap());
        current -= count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{block_device::MemoryBlockDevice, types::Config};

    fn geometry() -> super::super::Geometry {
        super::super::Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 128,
        }
    }

    #[test]
    fn writes_and_reads_ctz_data_with_skip_pointers() {
        let cfg = Config {
            block_size: 256,
            block_count: 16,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let data: alloc::vec::Vec<u8> = (0..800).map(|byte| byte as u8).collect();
        let mut next = 1;

        let (head, size) = write_new(&mut io, &mut pcache, &mut rcache, &data, || {
            let block = next;
            next += 1;
            Ok(block)
        })
        .unwrap();
        assert_eq!((head, size), (4, 800));
        assert_eq!(next, 5);

        let mut pointers = [0; 8];
        io.read(None, &mut rcache, 8, 3, 0, &mut pointers).unwrap();
        assert_eq!(u32::from_le_bytes(pointers[..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(pointers[4..].try_into().unwrap()), 1);

        let mut actual = alloc::vec![0; size as usize];
        let mut pos = 0usize;
        while pos < actual.len() {
            let (block, off) = find(&mut io, None, &mut rcache, head, size, pos as u32).unwrap();
            let len = core::cmp::min(actual.len() - pos, cfg.block_size - off);
            io.read(
                None,
                &mut rcache,
                len,
                block,
                off,
                &mut actual[pos..pos + len],
            )
            .unwrap();
            pos += len;
        }
        assert_eq!(actual, data);
    }

    #[test]
    fn allocates_ctz_blocks_incrementally_without_block_list_scratch() {
        let cfg = Config {
            block_size: 256,
            block_count: 16,
        };
        let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, geometry()).unwrap();
        let mut next = 1;
        let mut allocations = 0;

        assert_eq!(
            write_new(&mut io, &mut pcache, &mut rcache, &[0x5a; 300], || {
                let block = next;
                next += 1;
                allocations += 1;
                Ok(block)
            }),
            Ok((2, 300))
        );
        assert_eq!(allocations, 2);
    }
}
