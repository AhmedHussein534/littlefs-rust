// Derived from littlefs lfs.c's metadata commit operations.
// Copyright (c) 2022, The littlefs authors.
// Copyright (c) 2017, Arm Limited. All rights reserved.
// SPDX-License-Identifier: BSD-3-Clause
// See LICENSE-littlefs for the full license.

//! Bounded append-only metadata commit encoding.

use super::{BlockIo, Cache, metadata::Directory};
use crate::{
    block_device::BlockDevice,
    format::{Tag, crc32},
    types::{Error, Result},
};

/// Data for one metadata tag, either borrowed from RAM or copied from flash.
pub enum Source<'a> {
    Memory(&'a [u8]),
    Disk { block: u32, offset: usize },
}

/// State to use when appending the next commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitState {
    pub offset: usize,
    pub etag: u32,
}

/// One metadata commit. After a failure, discard the cache and remount before
/// using that metadata tail again.
pub struct Commit {
    block: u32,
    off: usize,
    ptag: u32,
    crc: u32,
    begin: usize,
    end: usize,
    failure: Option<Error>,
}

impl Commit {
    /// Starts a compacted commit in an already-erased metadata block.
    pub fn new_block<D: BlockDevice>(
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        block: u32,
        revision: u32,
        metadata_max: Option<usize>,
    ) -> Result<Self> {
        io.check_cache(pcache)?;
        io.check_cache(rcache)?;
        let cfg = io.device.config();
        let limit = metadata_max.unwrap_or(cfg.block_size);
        if cfg.block_size < 128
            || limit > cfg.block_size
            || limit < 128
            || limit % io.geometry.prog_size != 0
            || block as usize >= cfg.block_count
            || u32::try_from(io.geometry.prog_size).is_err()
            || pcache.block.is_some()
        {
            return Err(Error::InvalidConfig);
        }

        io.erase_validate(rcache, block)?;
        let revision_bytes = revision.to_le_bytes();
        io.prog(pcache, rcache, false, block, 0, &revision_bytes)?;
        Ok(Self {
            block,
            off: 4,
            ptag: u32::MAX,
            crc: crc32(u32::MAX, &revision_bytes),
            begin: 0,
            end: limit - 8,
            failure: None,
        })
    }

    /// Starts an append to an already-fetched, verified erased metadata tail.
    /// The caller must use the same empty program cache for the entire transaction.
    pub fn append<D: BlockDevice>(
        io: &BlockIo<'_, D>,
        pcache: &Cache<'_>,
        directory: &Directory,
        metadata_max: Option<usize>,
    ) -> Result<Self> {
        io.check_cache(pcache)?;
        let cfg = io.device.config();
        let limit = metadata_max.unwrap_or(cfg.block_size);
        if cfg.block_size < 128
            || limit > cfg.block_size
            || limit < 8
            || limit % io.geometry.prog_size != 0
            || directory.pair[0] as usize >= cfg.block_count
            || !directory.erased
            || directory.offset % io.geometry.prog_size != 0
            || directory.offset > limit - 8
            || u32::try_from(io.geometry.prog_size).is_err()
            || pcache.block.is_some()
        {
            return Err(Error::InvalidConfig);
        }

        Ok(Self {
            block: directory.pair[0],
            off: directory.offset,
            ptag: directory.etag,
            crc: u32::MAX,
            begin: directory.offset,
            end: limit - 8,
            failure: None,
        })
    }

    fn check(&self) -> Result<()> {
        match &self.failure {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn record<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn prog<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        bytes: &[u8],
    ) -> Result<()> {
        io.prog(pcache, rcache, false, self.block, self.off, bytes)?;
        self.crc = crc32(self.crc, bytes);
        self.off += bytes.len();
        Ok(())
    }

    /// Appends a tag and its payload; the tag must not have its valid bit set.
    pub fn attr<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        tag: u32,
        source: Source<'_>,
    ) -> Result<()> {
        self.check()?;
        let result = self.attr_inner(io, pcache, rcache, tag, source);
        self.record(result)
    }

    fn attr_inner<D: BlockDevice>(
        &mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        tag: u32,
        source: Source<'_>,
    ) -> Result<()> {
        let tag = Tag(tag);
        if !tag.is_valid() {
            return Err(Error::InvalidConfig);
        }
        let dsize = tag.dsize()?;
        if self.off.checked_add(dsize).is_none_or(|end| end > self.end) {
            return Err(Error::NoSpace);
        }
        let payload = dsize - 4;
        match &source {
            Source::Memory(bytes) if bytes.len() != payload => return Err(Error::InvalidConfig),
            Source::Disk { block, offset } => io.check_range(*block, *offset, payload)?,
            _ => {}
        }
        self.prog(io, pcache, rcache, &(tag.0 ^ self.ptag).to_be_bytes())?;
        match source {
            Source::Memory(bytes) => self.prog(io, pcache, rcache, bytes)?,
            Source::Disk { block, offset } => {
                for pos in 0..payload {
                    let mut byte = [0];
                    io.read(None, rcache, payload - pos, block, offset + pos, &mut byte)?;
                    self.prog(io, pcache, rcache, &byte)?;
                }
            }
        }
        self.ptag = tag.0;
        Ok(())
    }

    /// Commits, syncs and verifies the new metadata before returning its state.
    pub fn finish<D: BlockDevice>(
        mut self,
        io: &mut BlockIo<'_, D>,
        pcache: &mut Cache<'_>,
        rcache: &mut Cache<'_>,
        disk_version: u32,
    ) -> Result<CommitState> {
        self.check()?;
        let block_size = io.device.config().block_size;
        let prog_size = io.geometry.prog_size;
        let end = self
            .off
            .saturating_add(20)
            .min(block_size)
            .div_ceil(prog_size)
            * prog_size;
        let mut first_crc = None;
        while self.off < end {
            let mut next = (end - (self.off + 4)).min(0x3fe) + self.off + 4;
            if next < end {
                next = next.min(end - 20);
            }
            let mut perturb = 0xffu8;
            if next >= end && next <= block_size - prog_size {
                match io.read(
                    None,
                    rcache,
                    prog_size,
                    self.block,
                    next,
                    core::slice::from_mut(&mut perturb),
                ) {
                    Ok(()) | Err(Error::Corrupt) => {}
                    Err(error) => return Err(error),
                }
                if disk_version > 0x0002_0000 {
                    let mut forward = u32::MAX;
                    match io.crc_update(
                        None,
                        rcache,
                        prog_size,
                        self.block,
                        next..next + prog_size,
                        &mut forward,
                    ) {
                        Ok(()) | Err(Error::Corrupt) => {}
                        Err(error) => return Err(error),
                    }
                    let mut payload = [0; 8];
                    payload[..4].copy_from_slice(&(prog_size as u32).to_le_bytes());
                    payload[4..].copy_from_slice(&forward.to_le_bytes());
                    self.attr(
                        io,
                        pcache,
                        rcache,
                        (0x5ff << 20) | (0x3ff << 10) | 8,
                        Source::Memory(&payload),
                    )?;
                }
            }
            let payload_size = next.checked_sub(self.off + 4).ok_or(Error::NoSpace)?;
            if !(4..=0x3fe).contains(&payload_size) {
                return Err(Error::NoSpace);
            }
            let tag = ((0x500 | ((!perturb as u32) >> 7 & 1)) << 20)
                | (0x3ff << 10)
                | payload_size as u32;
            let raw_tag = (tag ^ self.ptag).to_be_bytes();
            self.crc = crc32(self.crc, &raw_tag);
            let mut ccrc = [0; 8];
            ccrc[..4].copy_from_slice(&raw_tag);
            ccrc[4..].copy_from_slice(&self.crc.to_le_bytes());
            io.prog(pcache, rcache, false, self.block, self.off, &ccrc)?;
            if first_crc.is_none() {
                first_crc = Some((self.off + 4, self.crc));
            }
            self.off = next;
            self.ptag = tag ^ (((!perturb & 0x80) as u32) << 24);
            self.crc = u32::MAX;
            if next >= end || next >= pcache.off + io.geometry.cache_size {
                io.sync(pcache, rcache, false)?;
            }
        }

        let (crc_off, expected) = first_crc.ok_or(Error::Corrupt)?;
        let crc = io.crc(
            None,
            rcache,
            crc_off + 4,
            self.block,
            self.begin..crc_off,
            u32::MAX,
        )?;
        if crc != expected || io.crc(None, rcache, 4, self.block, crc_off..crc_off + 4, crc)? != 0 {
            return Err(Error::Corrupt);
        }
        Ok(CommitState {
            offset: self.off,
            etag: self.ptag,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{c_port::Geometry, types::Config};

    struct FailProgram {
        attempts: usize,
    }

    impl BlockDevice for FailProgram {
        fn config(&self) -> Config {
            Config {
                block_size: 4096,
                block_count: 2,
            }
        }

        fn read(&self, _: u32, _: usize, out: &mut [u8]) -> Result<()> {
            out.fill(0xff);
            Ok(())
        }

        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<()> {
            self.attempts += 1;
            Err(Error::Io)
        }

        fn erase(&mut self, _: u32) -> Result<()> {
            Err(Error::Io)
        }
    }

    #[test]
    fn failed_commit_cannot_be_retried() {
        let mut device = FailProgram { attempts: 0 };
        let mut rbuf = [0; 128];
        let mut pbuf = [0; 128];
        let mut rcache = Cache::new(&mut rbuf);
        let mut pcache = Cache::new(&mut pbuf);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 128,
                prog_size: 128,
                cache_size: 128,
            },
        )
        .unwrap();
        let directory = Directory {
            pair: [0, 1],
            revision: 1,
            offset: 128,
            etag: 0x500f_fc7c,
            count: 1,
            erased: true,
            split: false,
            tail: [u32::MAX; 2],
        };
        let mut commit = Commit::append(&io, &pcache, &directory, None).unwrap();
        let value = [0x5a; 255];
        let tag = (0x325 << 20) | (1 << 10) | value.len() as u32;
        assert_eq!(
            commit.attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                tag,
                Source::Memory(&value)
            ),
            Err(Error::Io)
        );
        assert!(matches!(
            Commit::append(&io, &pcache, &directory, None),
            Err(Error::InvalidConfig)
        ));
        assert_eq!(
            commit.attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                tag,
                Source::Memory(&value)
            ),
            Err(Error::Io)
        );
        assert_eq!(
            commit.finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001),
            Err(Error::Io)
        );
        assert_eq!(device.attempts, 1);
    }

    #[test]
    fn disk_source_read_failure_aborts_commit() {
        struct FailRead;

        impl BlockDevice for FailRead {
            fn config(&self) -> Config {
                Config {
                    block_size: 4096,
                    block_count: 2,
                }
            }

            fn read(&self, _: u32, _: usize, _: &mut [u8]) -> Result<()> {
                Err(Error::Io)
            }

            fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<()> {
                panic!("unexpected program after source read failure")
            }

            fn erase(&mut self, _: u32) -> Result<()> {
                panic!("unexpected erase after source read failure")
            }
        }

        let mut device = FailRead;
        let mut rbuf = [0; 128];
        let mut pbuf = [0; 128];
        let mut rcache = Cache::new(&mut rbuf);
        let mut pcache = Cache::new(&mut pbuf);
        let mut io = BlockIo::new(
            &mut device,
            Geometry {
                read_size: 128,
                prog_size: 128,
                cache_size: 128,
            },
        )
        .unwrap();
        let directory = Directory {
            pair: [0, 1],
            revision: 1,
            offset: 128,
            etag: 0x500f_fc7c,
            count: 1,
            erased: true,
            split: false,
            tail: [u32::MAX; 2],
        };
        let mut commit = Commit::append(&io, &pcache, &directory, None).unwrap();
        assert_eq!(
            commit.attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                (0x325 << 20) | (1 << 10) | 1,
                Source::Disk {
                    block: 1,
                    offset: 0
                }
            ),
            Err(Error::Io)
        );
        assert_eq!(
            commit.finish(&mut io, &mut pcache, &mut rcache, 0x0002_0001),
            Err(Error::Io)
        );
    }
}
