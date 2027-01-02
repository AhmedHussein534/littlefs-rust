// Derived from littlefs lfs.c's CTZ file index operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded CTZ file-chain lookup and traversal.

use super::{
    BlockIo, Cache,
    allocator::{BlockAllocator, Lookahead, RegisteredTraversalScratch, allocate_registered},
    metadata::Directory,
    open_files::{FileId, Registry},
};
use crate::{
    block_device::BlockDevice,
    format::{LFS_NULL, npw2},
    types::{Error, Result},
};

pub(super) fn index(block_size: usize, off: &mut u32) -> Result<u32> {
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

/// Prepare one reserved block as a copy-on-write extension of a flushed chain.
///
/// The block must have been freshly allocated and reserved for `file` using a
/// filesystem-wide allocator. The source chain must be fully flushed and
/// remain live. An empty source uses `LFS_NULL` and size zero. The returned
/// offset is where the caller may append data in the new block; its program
/// cache may contain unflushed data or pointers. The reservation must remain
/// held until verified publication, and no metadata is changed here.
///
/// This guarded primitive does not authorize mounted writes or retry bad
/// blocks. Any error after erasing begins poisons the registry; remount and
/// recover before reusing its allocations.
pub fn extend_registered<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    size: u32,
    block: u32,
) -> Result<usize> {
    let geometry = io.device.config();
    if registry.block_count() as usize != geometry.block_count || geometry.block_size < 128 {
        return Err(Error::InvalidConfig);
    }
    if !registry.is_reserved(file, block)? {
        return Err(Error::Unsupported);
    }
    if (size == 0 && head != LFS_NULL)
        || (size != 0 && (head as usize >= geometry.block_count || head == block))
    {
        return Err(Error::Invalid);
    }
    io.check_cache(rcache)?;
    let result = {
        let pcache = registry.cache_mut(file)?;
        io.check_cache(pcache)?;
        if pcache.block.is_some() {
            return Err(Error::Unsupported);
        }
        prepare_extension(io, pcache, rcache, head, size, block).map_err(|error| match error {
            WriteFailure::Source(error) | WriteFailure::Target(error) => error,
        })
    };
    if result.is_err() {
        registry.poison();
    }
    result
}

fn prepare_extension<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    head: u32,
    size: u32,
    block: u32,
) -> core::result::Result<usize, WriteFailure> {
    let block_size = io.device.config().block_size;
    let (last_index, end) = if size == 0 {
        (0, 0)
    } else {
        let mut off = size - 1;
        let index = index(block_size, &mut off).map_err(WriteFailure::Source)?;
        let end = off
            .checked_add(1)
            .ok_or(WriteFailure::Source(Error::Corrupt))? as usize;
        if end > block_size {
            return Err(WriteFailure::Source(Error::Corrupt));
        }
        (index, end)
    };
    pcache.zero();
    io.erase_validate(rcache, block)
        .map_err(WriteFailure::Target)?;
    if size == 0 {
        return Ok(0);
    }
    if end != block_size {
        for off in 0..end {
            let mut byte = [0];
            io.read(None, rcache, end - off, head, off, &mut byte)
                .map_err(WriteFailure::Source)?;
            io.prog(pcache, rcache, true, block, off, &byte)
                .map_err(WriteFailure::Target)?;
        }
        return Ok(end);
    }
    let next_index = last_index
        .checked_add(1)
        .ok_or(WriteFailure::Source(Error::Corrupt))?;
    let skips = next_index.trailing_zeros() as usize + 1;
    if skips.checked_mul(4).is_none_or(|n| n > block_size) {
        return Err(WriteFailure::Source(Error::Corrupt));
    }
    let mut next = head;
    for skip in 0..skips {
        io.prog(pcache, rcache, true, block, 4 * skip, &next.to_le_bytes())
            .map_err(WriteFailure::Target)?;
        if skip + 1 != skips {
            let mut pointer = [0; 4];
            io.read(None, rcache, 4, next, 4 * skip, &mut pointer)
                .map_err(WriteFailure::Source)?;
            next = u32::from_le_bytes(pointer);
            if next as usize >= io.device.config().block_count {
                return Err(WriteFailure::Source(Error::Corrupt));
            }
        }
    }
    Ok(4 * skips)
}

/// Copy-on-write append into one freshly allocated CTZ block.
///
/// `allocate` must return a fresh unreserved block, excluding all
/// filesystem and registry live blocks. After destination corruption it is
/// called with the bad block; returning another block promises the allocator
/// will not reuse any earlier allocations. This function reserves each result.
/// All reservations, including bad blocks, remain held until publication. Source blocks must be fully flushed.
/// The result is the new head, size and number of appended bytes. Data is
/// flushed and validated, but not device-synced or published. Repeated calls
/// can append more than one block. Any unrecoverable error other than
/// `NoSpace` poisons the registry.
/// This primitive does not authorize mounted writes. On a device larger than
/// the filesystem, use the bounded view returned by `Mounted::unmount_bounded`.
/// `block_cycles` governs metadata relocation, not CTZ data allocation; this
/// primitive neither implements nor authorizes metadata wear-leveling.
pub fn append_registered<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    size: u32,
    data: &[u8],
    mut allocate: impl FnMut(
        &mut BlockIo<'_, D>,
        &mut Cache<'_>,
        &mut Registry<'_, '_>,
        FileId,
        Option<u32>,
    ) -> Result<u32>,
) -> Result<(u32, u32, usize)> {
    append_registered_inner(
        io,
        rcache,
        registry,
        file,
        head,
        size,
        data,
        false,
        true,
        &mut allocate,
    )
}

/// Append one copy-on-write CTZ block using the mounted registry allocator.
///
/// All filesystem and in-flight blocks must be represented by the supplied
/// registry and traversal scratch. The source must be flushed and remain live.
/// Allocation reserves each candidate, including corrupt blocks, and retries
/// corrupt erase or program failures. The output is flushed and validated,
/// but not device-synced or published. Keep the lookahead checkpoint and all
/// reservations until verified metadata publication. On failure abandon the
/// transaction and recover before reusing the registry or lookahead.
pub fn append_registered_with_lookahead<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    size: u32,
    data: &[u8],
    directory: &Directory,
    disk_version: u32,
    lookahead: &mut Lookahead<'_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(u32, u32, usize)> {
    append_registered_inner(
        io,
        rcache,
        registry,
        file,
        head,
        size,
        data,
        true,
        true,
        &mut |io, rcache, registry, file, _bad| {
            allocate_registered::<N, D>(
                io,
                rcache,
                directory,
                disk_version,
                lookahead,
                registry,
                file,
                scratch,
            )
        },
    )
}

/// [`append_registered_with_lookahead`] without the final flush, so the new
/// head block stays open in the file's cache.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn append_buffered<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    size: u32,
    data: &[u8],
    directory: &Directory,
    disk_version: u32,
    lookahead: &mut Lookahead<'_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<(u32, u32, usize)> {
    append_registered_inner(
        io,
        rcache,
        registry,
        file,
        head,
        size,
        data,
        true,
        false,
        &mut |io, rcache, registry, file, _bad| {
            allocate_registered::<N, D>(
                io,
                rcache,
                directory,
                disk_version,
                lookahead,
                registry,
                file,
                scratch,
            )
        },
    )
}

fn append_registered_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    size: u32,
    data: &[u8],
    already_reserved: bool,
    flush: bool,
    allocate: &mut impl FnMut(
        &mut BlockIo<'_, D>,
        &mut Cache<'_>,
        &mut Registry<'_, '_>,
        FileId,
        Option<u32>,
    ) -> Result<u32>,
) -> Result<(u32, u32, usize)> {
    let geometry = io.device.config();
    if registry.block_count() as usize != geometry.block_count || geometry.block_size < 128 {
        return Err(Error::InvalidConfig);
    }
    if (size == 0 && head != LFS_NULL) || (size != 0 && head as usize >= geometry.block_count) {
        return Err(Error::Invalid);
    }
    io.check_cache(rcache)?;
    {
        let pcache = registry.cache_mut(file)?;
        io.check_cache(pcache)?;
        if pcache.block.is_some() {
            return Err(Error::Unsupported);
        }
    }
    if data.is_empty() {
        return Ok((head, size, 0));
    }
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    registry.set_append_progress(None);
    #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
    let mut progress = None;
    let result = (|| {
        let mut bad = None;
        for _ in 0..geometry.block_count {
            let block = allocate(io, rcache, registry, file, bad)?;
            if block == head {
                return Err(Error::Unsupported);
            }
            if already_reserved {
                if !registry.is_reserved(file, block)? {
                    return Err(Error::Unsupported);
                }
            } else {
                registry.reserve(file, block)?;
            }
            #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
            {
                progress = None;
            }
            let attempt = {
                let pcache = registry.cache_mut(file)?;
                let outcome = (|| {
                    let off = prepare_extension(io, pcache, rcache, head, size, block)?;
                    let count = core::cmp::min(data.len(), geometry.block_size - off);
                    if count == 0 {
                        return Err(WriteFailure::Source(Error::Corrupt));
                    }
                    let new_size = size
                        .checked_add(
                            u32::try_from(count)
                                .map_err(|_| WriteFailure::Source(Error::NoSpace))?,
                        )
                        .ok_or(WriteFailure::Source(Error::NoSpace))?;
                    if let Err(error) = io.prog(pcache, rcache, true, block, off, &data[..count]) {
                        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
                        if error != Error::Corrupt && pcache.block == Some(block) {
                            let end = pcache.off.saturating_add(pcache.size);
                            progress = Some(super::open_files::AppendProgress::Data(
                                end.saturating_sub(off).saturating_sub(1) as u32,
                            ));
                        }
                        return Err(WriteFailure::Target(error));
                    }
                    if flush {
                        io.flush(pcache, rcache, true)
                            .map_err(WriteFailure::Target)?;
                    }
                    Ok((block, new_size, count))
                })();
                #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
                if outcome.is_err() && size == 0 && pcache.block.is_none() {
                    progress = Some(super::open_files::AppendProgress::BeforeData);
                }
                outcome
            };
            match attempt {
                Ok(value) => return Ok(value),
                Err(WriteFailure::Target(Error::Corrupt)) => {
                    registry.cache_mut(file)?.zero();
                    rcache.drop_contents();
                    bad = Some(block);
                }
                Err(WriteFailure::Source(error) | WriteFailure::Target(error)) => {
                    return Err(error);
                }
            }
        }
        Err(Error::Corrupt)
    })();
    if let Err(error) = &result {
        #[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
        registry.set_append_progress(progress);
        // A full disk is found before anything uncertain is written.
        if *error != Error::NoSpace {
            registry.poison();
        }
    }
    result
}

/// Bytes used in the head block of a non-empty chain of `size` bytes.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn tail_end(block_size: usize, size: u32) -> Result<usize> {
    let mut off = size.checked_sub(1).ok_or(Error::Invalid)?;
    index(block_size, &mut off)?;
    Ok(off as usize + 1)
}

/// Continue programming the head block still open in the file's cache. A
/// `Corrupt` block leaves the registry usable so the caller can relocate it.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn append_open<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    head: u32,
    off: usize,
    data: &[u8],
) -> Result<()> {
    registry.set_append_progress(None);
    let pcache = registry.cache_mut(file)?;
    let result = io.prog(pcache, rcache, true, head, off, data);
    if let Err(error) = &result {
        if *error != Error::Corrupt {
            let progress = (pcache.block == Some(head)).then(|| {
                let end = pcache.off.saturating_add(pcache.size);
                super::open_files::AppendProgress::Data(
                    end.saturating_sub(off).saturating_sub(1) as u32
                )
            });
            registry.set_append_progress(progress);
            registry.poison();
        }
    }
    result
}

/// Move a head block's saved contents to a fresh block, leaving it open.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn relocate_open<const N: usize, D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rcache: &mut Cache<'_>,
    registry: &mut Registry<'_, '_>,
    file: FileId,
    data: &[u8],
    directory: &Directory,
    disk_version: u32,
    lookahead: &mut Lookahead<'_>,
    scratch: &mut RegisteredTraversalScratch<'_>,
) -> Result<u32> {
    for _ in 0..io.device.config().block_count {
        let block = allocate_registered::<N, D>(
            io,
            rcache,
            directory,
            disk_version,
            lookahead,
            registry,
            file,
            scratch,
        )?;
        let pcache = registry.cache_mut(file)?;
        let result = io
            .erase_validate(rcache, block)
            .and_then(|()| io.prog(pcache, rcache, true, block, 0, data));
        match result {
            Ok(()) => return Ok(block),
            Err(Error::Corrupt) => {
                pcache.zero();
                rcache.drop_contents();
            }
            Err(error) => {
                registry.poison();
                return Err(error);
            }
        }
    }
    Err(Error::Corrupt)
}

/// Append to `output` the chain's blocks, newest first, for as long as
/// `unpublished` holds. Published blocks only point to older published ones.
#[cfg(any(feature = "std", not(feature = "no-alloc"), test))]
pub(super) fn unpublished_blocks<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &Cache<'_>,
    rcache: &mut Cache<'_>,
    mut head: u32,
    size: u32,
    mut unpublished: impl FnMut(u32) -> Result<bool>,
    output: &mut alloc::vec::Vec<u32>,
) -> Result<()> {
    let Some(mut last) = size.checked_sub(1) else {
        return Ok(());
    };
    let mut remaining = index(io.device.config().block_size, &mut last)?;
    while unpublished(head)? {
        output.try_reserve(1).map_err(|_| Error::NoMemory)?;
        output.push(head);
        if remaining == 0 {
            break;
        }
        remaining -= 1;
        let mut pointer = [0; 4];
        io.read(Some(pcache), rcache, 4, head, 0, &mut pointer)?;
        head = u32::from_le_bytes(pointer);
    }
    Ok(())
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
    let mut allocate_block = |_: &mut BlockIo<'_, D>, _: &mut Cache<'_>, bad: Option<u32>| {
        if bad.is_some() {
            Ok(None)
        } else {
            allocate().map(Some)
        }
    };
    write_new_inner(
        io,
        pcache,
        rcache,
        data.len(),
        |io, pcache, rcache, block, block_off, data_off, len| {
            io.prog(
                pcache,
                rcache,
                true,
                block,
                block_off,
                &data[data_off..data_off + len],
            )
            .map_err(WriteFailure::Target)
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
    let mut allocate_block = |io: &mut BlockIo<'_, D>, rcache: &mut Cache<'_>, bad: Option<u32>| {
        if bad.is_some() {
            Ok(None)
        } else {
            allocate(io, rcache).map(Some)
        }
    };
    write_new_from_inner(
        io,
        pcache,
        rcache,
        size,
        scratch,
        &mut read_data,
        &mut allocate_block,
    )
}

pub(super) fn write_new_from_retry<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    size: usize,
    scratch: &mut [u8],
    mut read_data: impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
    allocator: &mut impl BlockAllocator<D>,
    directory: &Directory,
) -> Result<(u32, u32)> {
    let mut allocate_block =
        |io: &mut BlockIo<'_, D>, rcache: &mut Cache<'_>, bad: Option<u32>| match bad {
            Some(block) => Ok(allocator.retry_bad_block(block).then_some(block)),
            None => allocator.allocate(io, rcache, directory).map(Some),
        };
    write_new_from_inner(
        io,
        pcache,
        rcache,
        size,
        scratch,
        &mut read_data,
        &mut allocate_block,
    )
}

fn write_new_from_inner<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    pcache: &mut Cache<'_>,
    rcache: &mut Cache<'_>,
    size: usize,
    scratch: &mut [u8],
    read_data: &mut impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, usize, &mut [u8]) -> Result<()>,
    allocate: &mut impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, Option<u32>) -> Result<Option<u32>>,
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
                read_data(io, rcache, data_off + copied, &mut scratch[..count])
                    .map_err(WriteFailure::Source)?;
                io.prog(
                    pcache,
                    rcache,
                    true,
                    block,
                    block_off + copied,
                    &scratch[..count],
                )
                .map_err(WriteFailure::Target)?;
                copied += count;
            }
            Ok(())
        },
        allocate,
    )
}

enum WriteFailure {
    Source(Error),
    Target(Error),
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
    ) -> core::result::Result<(), WriteFailure>,
    allocate: &mut impl FnMut(&mut BlockIo<'_, D>, &mut Cache<'_>, Option<u32>) -> Result<Option<u32>>,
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
    let mut retries = 0usize;
    while data_off < data_len {
        let block = allocate(io, rcache, None)?.ok_or(Error::NoSpace)?;
        if block as usize >= io.device.config().block_count {
            return Err(Error::Corrupt);
        }

        let attempt = (|| {
            io.erase_validate(rcache, block)
                .map_err(WriteFailure::Target)?;
            if index > 0 {
                let skips = index.trailing_zeros() as usize + 1;
                for skip in 0..skips {
                    let target_index = index
                        .checked_sub(1usize << skip)
                        .ok_or(WriteFailure::Source(Error::Corrupt))?;
                    let target_pos =
                        block_start(target_index, block_size).map_err(WriteFailure::Source)?;
                    let (target, _) = find(
                        io,
                        None,
                        rcache,
                        head,
                        u32::try_from(logical_size)
                            .map_err(|_| WriteFailure::Source(Error::NoSpace))?,
                        target_pos,
                    )
                    .map_err(WriteFailure::Source)?;
                    io.prog(pcache, rcache, true, block, skip * 4, &target.to_le_bytes())
                        .map_err(WriteFailure::Target)?;
                }
            }

            let start = data_start(index).map_err(WriteFailure::Source)?;
            let capacity = block_size
                .checked_sub(start)
                .ok_or(WriteFailure::Source(Error::InvalidConfig))?;
            let chunk_len = core::cmp::min(capacity, data_len - data_off);
            write_data(io, pcache, rcache, block, start, data_off, chunk_len)?;
            io.flush(pcache, rcache, true)
                .map_err(WriteFailure::Target)?;
            Ok(chunk_len)
        })();
        let chunk_len = match attempt {
            Ok(len) => len,
            Err(WriteFailure::Target(Error::Corrupt)) => {
                if retries >= io.device.config().block_count
                    || allocate(io, rcache, Some(block))?.is_none()
                {
                    return Err(Error::Corrupt);
                }
                retries += 1;
                pcache.zero();
                rcache.drop_contents();
                continue;
            }
            Err(WriteFailure::Source(error) | WriteFailure::Target(error)) => return Err(error),
        };
        io.sync(pcache, rcache, true)?;
        data_off += chunk_len;
        logical_size = logical_size.checked_add(chunk_len).ok_or(Error::NoSpace)?;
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
    use crate::{
        block_device::MemoryBlockDevice,
        c_port::{
            allocator::{BlockAllocator, TraversalPair},
            commit::Commit,
            open_files::{FileSlot, Identity, ReservationSlot},
        },
        types::Config,
    };
    use alloc::{vec, vec::Vec};

    #[derive(Clone, Copy)]
    enum Fault {
        Erase,
        Program,
        SilentProgram,
        Read,
        Io,
        Sync,
    }

    struct FaultDevice {
        inner: MemoryBlockDevice,
        fault: Fault,
        bad: u32,
        erases: Vec<u32>,
    }

    impl BlockDevice for FaultDevice {
        fn config(&self) -> Config {
            self.inner.config()
        }

        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<()> {
            if block == self.bad && matches!(self.fault, Fault::Read) {
                return Err(Error::Corrupt);
            }
            self.inner.read(block, off, out)
        }

        fn erase(&mut self, block: u32) -> Result<()> {
            self.erases.push(block);
            if block == self.bad {
                match self.fault {
                    Fault::Erase => return Err(Error::Corrupt),
                    Fault::Io => return Err(Error::Io),
                    _ => {}
                }
            }
            self.inner.erase(block)
        }

        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<()> {
            if block == self.bad {
                match self.fault {
                    Fault::Program => return Err(Error::Corrupt),
                    Fault::SilentProgram => {
                        self.inner.prog(block, off, data)?;
                        return self.inner.prog(block, off, &[0; 1]);
                    }
                    _ => {}
                }
            }
            self.inner.prog(block, off, data)
        }

        fn sync(&mut self) -> Result<()> {
            if matches!(self.fault, Fault::Sync) {
                Err(Error::Corrupt)
            } else {
                Ok(())
            }
        }
    }

    struct Sequential {
        next: u32,
        retry: bool,
        rejected: Vec<u32>,
    }

    impl BlockAllocator<FaultDevice> for Sequential {
        fn allocate(
            &mut self,
            _: &mut BlockIo<'_, FaultDevice>,
            _: &mut Cache<'_>,
            _: &Directory,
        ) -> Result<u32> {
            let block = self.next;
            self.next += 1;
            Ok(block)
        }

        fn retry_bad_block(&mut self, block: u32) -> bool {
            self.rejected.push(block);
            self.retry
        }
    }

    fn test_directory() -> Directory {
        Directory {
            pair: [0, 15],
            revision: 0,
            offset: 0,
            etag: 0,
            count: 0,
            erased: true,
            split: false,
            tail: [LFS_NULL; 2],
        }
    }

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

    #[test]
    fn registered_extension_copies_partial_blocks_and_appends_skip_pointers() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        for size in [0, 1, 127, 255, 256, 257, 507, 508, 509, 755, 756, 1008] {
            let mut device = MemoryBlockDevice::new_erased(cfg).unwrap();
            let mut rb = [0; 128];
            let mut source_buffer = [0; 128];
            let mut file_buffer = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut source_cache = Cache::new(&mut source_buffer);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let input: Vec<u8> = (0..size).map(|i| (i * 13 + 7) as u8).collect();
            let mut next = 2;
            let (head, len) = write_new(&mut io, &mut source_cache, &mut rcache, &input, || {
                let result = next;
                next += 1;
                Ok(result)
            })
            .unwrap();
            let mut slots = [FileSlot::empty()];
            let mut reservations = [ReservationSlot::empty()];
            let mut registry = Registry::new(&mut slots, &mut reservations, 32, 1).unwrap();
            let file = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(&mut file_buffer),
                )
                .unwrap();
            registry.reserve(file, 20).unwrap();
            let offset =
                extend_registered(&mut io, &mut rcache, &mut registry, file, head, len, 20)
                    .unwrap();
            let added = core::cmp::min(37, cfg.block_size - offset);
            assert!(added > 0);
            io.prog(
                registry.cache_mut(file).unwrap(),
                &mut rcache,
                true,
                20,
                offset,
                &vec![0x6a; added],
            )
            .unwrap();
            io.flush(registry.cache_mut(file).unwrap(), &mut rcache, true)
                .unwrap();
            let mut expected = input.clone();
            expected.extend(vec![0x6a; added]);
            let mut actual = vec![0; expected.len()];
            let mut pos = 0;
            while pos < actual.len() {
                let (block, off) = find(
                    &mut io,
                    None,
                    &mut rcache,
                    20,
                    expected.len() as u32,
                    pos as u32,
                )
                .unwrap();
                let count = core::cmp::min(actual.len() - pos, cfg.block_size - off);
                io.read(
                    None,
                    &mut rcache,
                    count,
                    block,
                    off,
                    &mut actual[pos..pos + count],
                )
                .unwrap();
                pos += count;
            }
            assert_eq!(actual, expected, "source size {size}");
            assert!(registry.is_reserved(file, 20).unwrap());
        }
    }

    #[test]
    fn registered_extension_checks_reservations_and_poisoning() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        for fault in [Fault::Erase, Fault::Program, Fault::Io] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: 20,
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut source_buffer = [0; 128];
            let mut file_buffer = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut source_cache = Cache::new(&mut source_buffer);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let (head, len) = write_new(
                &mut io,
                &mut source_cache,
                &mut rcache,
                &[0x53; 200],
                || Ok(2),
            )
            .unwrap();
            let mut slots = [FileSlot::empty()];
            let mut reservations = [ReservationSlot::empty()];
            let mut registry = Registry::new(&mut slots, &mut reservations, 32, 1).unwrap();
            let file = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(&mut file_buffer),
                )
                .unwrap();
            assert_eq!(
                extend_registered(&mut io, &mut rcache, &mut registry, file, head, len, 20),
                Err(Error::Unsupported)
            );
            assert!(!registry.is_poisoned());
            registry.reserve(file, 20).unwrap();
            assert!(
                extend_registered(&mut io, &mut rcache, &mut registry, file, head, len, 20)
                    .is_err()
            );
            assert!(registry.is_poisoned());
            assert_eq!(registry.published(file), Err(Error::Unsupported));
        }
    }

    #[test]
    fn lookahead_append_retries_bad_blocks_and_keeps_allocations_reserved() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        let input: Vec<u8> = (0..700).map(|i| (i * 13 + 7) as u8).collect();
        for fault in [
            Fault::Erase,
            Fault::Program,
            Fault::SilentProgram,
            Fault::Io,
        ] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: 20,
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut fb = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut pcache = Cache::new(&mut pb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            Commit::new_block(&mut io, &mut pcache, &mut rcache, 0, 0, None)
                .unwrap()
                .finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001)
                .unwrap();
            let dir =
                crate::c_port::metadata::fetch(&mut io, &mut rcache, [0, 1], 0x0002_0001, &mut 0)
                    .unwrap();
            let mut files = [FileSlot::empty()];
            let mut reservations = [const { ReservationSlot::empty() }; 16];
            let mut registry = Registry::new(&mut files, &mut reservations, 32, 1).unwrap();
            let id = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(&mut fb),
                )
                .unwrap();
            let mut lookahead_buffer = [0; 1];
            let mut lookahead = Lookahead::new(32, 20, &mut lookahead_buffer).unwrap();
            let mut reserved = [0; 16];
            let mut bitmap = [0; 4];
            let mut pairs = [TraversalPair::default(); 8];
            let mut scratch = RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            };
            let mut head = LFS_NULL;
            let mut size = 0;
            let mut written = 0;
            while written < input.len() {
                let result = append_registered_with_lookahead::<4, _>(
                    &mut io,
                    &mut rcache,
                    &mut registry,
                    id,
                    head,
                    size,
                    &input[written..],
                    &dir,
                    0x0002_0001,
                    &mut lookahead,
                    &mut scratch,
                );
                if matches!(fault, Fault::Io) {
                    assert_eq!(result, Err(Error::Io));
                    assert!(registry.is_poisoned());
                    break;
                }
                let (next, new_size, count) = result.unwrap();
                head = next;
                size = new_size;
                written += count;
            }
            assert_eq!(io.device.erases.iter().filter(|&&b| b == 20).count(), 1);
            if matches!(fault, Fault::Io) {
                continue;
            }
            assert!(registry.is_reserved(id, 20).unwrap());
            assert!(!registry.is_poisoned());
            let mut actual = vec![0; input.len()];
            let mut pos = 0;
            while pos < actual.len() {
                let (block, off) =
                    find(&mut io, None, &mut rcache, head, size, pos as u32).unwrap();
                assert_ne!(block, 20);
                let count = core::cmp::min(actual.len() - pos, cfg.block_size - off);
                io.read(
                    None,
                    &mut rcache,
                    count,
                    block,
                    off,
                    &mut actual[pos..pos + count],
                )
                .unwrap();
                pos += count;
            }
            assert_eq!(actual, input);
        }
    }

    #[test]
    fn registered_append_retries_corrupt_erase_and_program_without_losing_data() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        let source: Vec<u8> = (0..256).map(|i| (i * 13 + 7) as u8).collect();
        let addition: Vec<u8> = (0..850).map(|i| (i * 11 + 3) as u8).collect();
        for fault in [Fault::Erase, Fault::Program, Fault::SilentProgram] {
            for source_len in [0, 100, 256] {
                let mut device = FaultDevice {
                    inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                    fault,
                    bad: 20,
                    erases: Vec::new(),
                };
                let mut rb = [0; 128];
                let mut source_buffer = [0; 128];
                let mut file_buffer = [0; 128];
                let mut rcache = Cache::new(&mut rb);
                let mut source_cache = Cache::new(&mut source_buffer);
                let mut io = BlockIo::new(&mut device, geometry()).unwrap();
                let (mut head, mut size) = write_new(
                    &mut io,
                    &mut source_cache,
                    &mut rcache,
                    &source[..source_len],
                    || Ok(2),
                )
                .unwrap();
                let mut slots = [FileSlot::empty()];
                let mut reservations = [const { ReservationSlot::empty() }; 12];
                let mut registry = Registry::new(&mut slots, &mut reservations, 32, 1).unwrap();
                let file = registry
                    .register(
                        Identity {
                            pair: [0, 1],
                            id: 0,
                        },
                        Cache::new(&mut file_buffer),
                    )
                    .unwrap();
                let mut next = 20;
                let mut rejected = Vec::new();
                let mut done = 0;
                while done < addition.len() {
                    let (new_head, new_size, count) = append_registered(
                        &mut io,
                        &mut rcache,
                        &mut registry,
                        file,
                        head,
                        size,
                        &addition[done..],
                        |_, _, _, _, bad| {
                            if let Some(bad) = bad {
                                rejected.push(bad);
                            }
                            let block = next;
                            next += 1;
                            Ok(block)
                        },
                    )
                    .unwrap();
                    head = new_head;
                    size = new_size;
                    done += count;
                }
                assert_eq!(rejected, [20]);
                assert!(registry.is_reserved(file, 20).unwrap());
                assert!(!registry.is_poisoned());
                let mut expected = source[..source_len].to_vec();
                expected.extend_from_slice(&addition);
                let mut actual = vec![0; expected.len()];
                let mut pos = 0;
                while pos < actual.len() {
                    let (block, off) =
                        find(&mut io, None, &mut rcache, head, size, pos as u32).unwrap();
                    assert_ne!(block, 20);
                    let count = core::cmp::min(actual.len() - pos, cfg.block_size - off);
                    io.read(
                        None,
                        &mut rcache,
                        count,
                        block,
                        off,
                        &mut actual[pos..pos + count],
                    )
                    .unwrap();
                    pos += count;
                }
                assert_eq!(actual, expected);
                assert_eq!(io.device.erases.iter().filter(|&&b| b == 20).count(), 1);
            }
        }
    }

    #[test]
    fn registered_append_respects_filesystem_bound_on_larger_device() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        for block in [15, 16, 31] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault: Fault::Sync,
                bad: 0,
                erases: Vec::new(),
            };
            {
                let mut bounded = crate::block_device::Bounded::new(&mut device, 16);
                let mut rb = [0; 128];
                let mut file_buffer = [0; 128];
                let mut rcache = Cache::new(&mut rb);
                let mut io = BlockIo::new(&mut bounded, geometry()).unwrap();
                let mut slots = [FileSlot::empty()];
                let mut reservations = [ReservationSlot::empty()];
                let mut registry = Registry::new(&mut slots, &mut reservations, 16, 1).unwrap();
                let file = registry
                    .register(
                        Identity {
                            pair: [0, 1],
                            id: 0,
                        },
                        Cache::new(&mut file_buffer),
                    )
                    .unwrap();
                let result = append_registered(
                    &mut io,
                    &mut rcache,
                    &mut registry,
                    file,
                    LFS_NULL,
                    0,
                    &[7; 8],
                    |_, _, _, _, _| Ok(block),
                );
                if block < 16 {
                    assert_eq!(result, Ok((15, 8, 8)));
                    assert!(!registry.is_poisoned());
                } else {
                    assert_eq!(result, Err(Error::Invalid));
                    assert!(registry.is_poisoned());
                }
            }
            assert_eq!(device.erases, if block < 16 { vec![15] } else { vec![] });
        }
    }

    #[test]
    fn registered_append_poisoning_preserves_reservations_on_io_or_allocator_failure() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        for fault in [Fault::Io, Fault::Erase] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: 20,
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut file_buffer = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let mut slots = [FileSlot::empty()];
            let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
            let mut registry = Registry::new(&mut slots, &mut reservations, 32, 1).unwrap();
            let file = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(&mut file_buffer),
                )
                .unwrap();
            let mut calls = 0;
            let result = append_registered(
                &mut io,
                &mut rcache,
                &mut registry,
                file,
                LFS_NULL,
                0,
                &[1; 16],
                |_, _, _, _, bad| {
                    calls += 1;
                    if bad.is_some() {
                        return Err(Error::NoSpace);
                    }
                    Ok(20)
                },
            );
            assert_eq!(
                result,
                Err(if matches!(fault, Fault::Io) {
                    Error::Io
                } else {
                    Error::NoSpace
                })
            );
            assert_eq!(calls, if matches!(fault, Fault::Io) { 1 } else { 2 });
            // Running out of blocks, unlike an I/O error, leaves nothing uncertain.
            assert_eq!(registry.is_poisoned(), matches!(fault, Fault::Io));
            if matches!(fault, Fault::Io) {
                assert_eq!(registry.published(file), Err(Error::Unsupported));
            } else {
                assert_eq!(registry.is_reserved(file, 20), Ok(true));
            }
        }
    }

    #[test]
    fn registered_append_does_not_retry_source_corruption_or_reuse_bad_blocks() {
        let cfg = Config {
            block_size: 256,
            block_count: 32,
        };
        for fault in [Fault::Read, Fault::Erase] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: if matches!(fault, Fault::Read) { 2 } else { 20 },
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut source_buffer = [0; 128];
            let mut file_buffer = [0; 128];
            let mut rcache = Cache::new(&mut rb);
            let mut source_cache = Cache::new(&mut source_buffer);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let (head, size) = if matches!(fault, Fault::Read) {
                // The source is intentionally unreadable after allocation.
                (2, 1)
            } else {
                write_new(&mut io, &mut source_cache, &mut rcache, &[1; 16], || Ok(2)).unwrap()
            };
            let mut slots = [FileSlot::empty()];
            let mut reservations = [ReservationSlot::empty(), ReservationSlot::empty()];
            let mut registry = Registry::new(&mut slots, &mut reservations, 32, 1).unwrap();
            let file = registry
                .register(
                    Identity {
                        pair: [0, 1],
                        id: 0,
                    },
                    Cache::new(&mut file_buffer),
                )
                .unwrap();
            let mut calls = 0;
            let result = append_registered(
                &mut io,
                &mut rcache,
                &mut registry,
                file,
                head,
                size,
                &[1; 16],
                |_, _, _, _, _| {
                    calls += 1;
                    Ok(20)
                },
            );
            assert_eq!(
                result,
                Err(if matches!(fault, Fault::Read) {
                    Error::Corrupt
                } else {
                    Error::AlreadyExists
                })
            );
            assert_eq!(calls, if matches!(fault, Fault::Read) { 1 } else { 2 });
            assert!(registry.is_poisoned());
            assert_eq!(io.device.erases.iter().filter(|&&b| b == 20).count(), 1);
        }
    }

    #[test]
    fn retries_only_corrupt_destination_blocks_and_preserves_chain() {
        let cfg = Config {
            block_size: 256,
            block_count: 16,
        };
        let data: Vec<u8> = (0..800).map(|i| (i * 13 + 7) as u8).collect();
        for fault in [Fault::Erase, Fault::Program, Fault::SilentProgram] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: 2,
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut scratch = [0; 37];
            let mut rcache = Cache::new(&mut rb);
            let mut pcache = Cache::new(&mut pb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let mut allocator = Sequential {
                next: 1,
                retry: true,
                rejected: Vec::new(),
            };
            let (head, size) = write_new_from_retry(
                &mut io,
                &mut pcache,
                &mut rcache,
                data.len(),
                &mut scratch,
                |_, _, off, out| {
                    out.copy_from_slice(&data[off..off + out.len()]);
                    Ok(())
                },
                &mut allocator,
                &test_directory(),
            )
            .unwrap();
            assert_eq!(allocator.rejected, [2]);
            let mut blocks = Vec::new();
            traverse(&mut io, None, &mut rcache, head, size, |block| {
                blocks.push(block);
                Ok(())
            })
            .unwrap();
            assert!(!blocks.contains(&2));
            let mut actual = alloc::vec![0; data.len()];
            let mut pos = 0;
            while pos < actual.len() {
                let (block, off) =
                    find(&mut io, None, &mut rcache, head, size, pos as u32).unwrap();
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
            assert_eq!(io.device.erases.iter().filter(|&&b| b == 2).count(), 1);
        }
    }

    #[test]
    fn does_not_retry_source_sync_or_io_failures() {
        let cfg = Config {
            block_size: 256,
            block_count: 16,
        };
        for (fault, source_error, expected) in [
            (Fault::Io, false, Error::Io),
            (Fault::Sync, false, Error::Corrupt),
            (Fault::Erase, true, Error::Corrupt),
        ] {
            let mut device = FaultDevice {
                inner: MemoryBlockDevice::new_erased(cfg).unwrap(),
                fault,
                bad: if source_error { 9 } else { 1 },
                erases: Vec::new(),
            };
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut scratch = [0; 64];
            let mut rcache = Cache::new(&mut rb);
            let mut pcache = Cache::new(&mut pb);
            let mut io = BlockIo::new(&mut device, geometry()).unwrap();
            let mut allocator = Sequential {
                next: 1,
                retry: true,
                rejected: Vec::new(),
            };
            assert_eq!(
                write_new_from_retry(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    300,
                    &mut scratch,
                    |_, _, _, out| {
                        if source_error {
                            return Err(Error::Corrupt);
                        }
                        out.fill(0x5a);
                        Ok(())
                    },
                    &mut allocator,
                    &test_directory(),
                ),
                Err(expected)
            );
            assert!(allocator.rejected.is_empty());
            assert_eq!(allocator.next, 2);
        }
    }
}
