#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    Config, Error, MemoryBlockDevice,
    c_port::{
        Geometry,
        allocator::{RegisteredTraversalScratch, TraversalPair},
        attributes::OpenAttribute,
        config,
        file_handle::SeekFrom,
        lifecycle::{self, Limits, Options},
        open_files::{FileSlot, ReservationSlot},
    },
    firmware::{
        FileAccess, FlashPartition, FlashStorage, OpenOptions, ReadFilesystem, ReadStorage,
        WritableFilesystem,
    },
};
use std::{cell::Cell, rc::Rc};

const GEOMETRY: Geometry = Geometry {
    read_size: 16,
    prog_size: 16,
    cache_size: 64,
};
const FORMAT: Options = Options {
    geometry: GEOMETRY,
    disk_version: 0,
    limits: Limits {
        name_max: 0,
        file_max: 0,
        attr_max: 0,
    },
};
const MOUNT: config::Options = config::Options {
    geometry: GEOMETRY,
    lookahead_size: 8,
    block_cycles: -1,
    compact_thresh: 0,
    name_max: 0,
    file_max: 0,
    attr_max: 0,
    metadata_max: 0,
    inline_max: 0,
    disk_version: 0,
};

struct Flash {
    data: Vec<u8>,
    fail_writes: Rc<Cell<bool>>,
    fail_syncs: Rc<Cell<bool>>,
}
impl ReadStorage for Flash {
    fn capacity(&self) -> usize {
        self.data.len()
    }
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        let end = offset.checked_add(out.len()).ok_or(Error::OutOfBounds)?;
        out.copy_from_slice(self.data.get(offset..end).ok_or(Error::OutOfBounds)?);
        Ok(())
    }
}
impl FlashStorage for Flash {
    fn program_at(&mut self, offset: usize, data: &[u8]) -> Result<(), Error> {
        if self.fail_writes.get() {
            return Err(Error::Io);
        }
        let end = offset.checked_add(data.len()).ok_or(Error::OutOfBounds)?;
        let out = self.data.get_mut(offset..end).ok_or(Error::OutOfBounds)?;
        if out.iter().zip(data).any(|(old, new)| old & new != *new) {
            return Err(Error::Corrupt);
        }
        out.copy_from_slice(data);
        Ok(())
    }
    fn erase_at(&mut self, offset: usize, length: usize) -> Result<(), Error> {
        if self.fail_writes.get() {
            return Err(Error::Io);
        }
        let end = offset.checked_add(length).ok_or(Error::OutOfBounds)?;
        self.data
            .get_mut(offset..end)
            .ok_or(Error::OutOfBounds)?
            .fill(0xff);
        Ok(())
    }
    fn sync(&mut self) -> Result<(), Error> {
        if self.fail_syncs.get() {
            Err(Error::Io)
        } else {
            Ok(())
        }
    }
}

fn rw_create() -> OpenOptions {
    OpenOptions {
        access: FileAccess::ReadWrite,
        create: true,
        ..Default::default()
    }
}

#[test]
fn writable_partition_lifecycle_tracks_open_chains_and_timestamps() {
    let fail = Rc::new(Cell::new(false));
    let mut device = FlashPartition::new(
        Flash {
            data: vec![0x55; 512 * 34],
            fail_writes: fail,
            fail_syncs: Rc::new(Cell::new(false)),
        },
        512,
        512 * 32,
        512,
        16,
        16,
        512,
    )
    .unwrap();
    lifecycle::format(&mut device, FORMAT, &mut [0; 64], &mut [0; 64]).unwrap();
    let (mut read, mut program, mut lookahead) = ([0; 64], [0; 64], [0; 8]);
    let mut slots = [const { FileSlot::empty() }; 4];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut cache = [0; 64];
    let mut read_cache = [0; 64];
    let mut mtime = [0; 8];
    let mut attrs = [OpenAttribute {
        kind: b't',
        buffer: &mut mtime,
    }];
    let mut fs = WritableFilesystem::mount(
        &mut device,
        MOUNT,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        401,
    )
    .unwrap();
    let (mut reserved, mut bitmap, mut pairs) = ([0; 32], [0; 4], [TraversalPair::default(); 32]);
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    assert_eq!(fs.mtime(b"/"), Ok(None));
    let initial = fs.space_blocks::<8>(&mut scratch).unwrap();
    assert_eq!(initial, (2, 32));
    fs.mkdir(b"/dir", -1).unwrap();
    assert_eq!(fs.mtime(b"/dir"), Ok(Some(-1)));
    let mut file = fs
        .open(b"/dir/file", rw_create(), &mut cache, &mut attrs)
        .unwrap();
    assert_eq!(fs.mtime(b"/dir/file"), Ok(None));
    let before_write = fs.space_blocks::<8>(&mut scratch).unwrap().0;
    assert_eq!(
        fs.write::<8>(&mut file, &[0x45; 700], &mut scratch),
        Ok(700)
    );
    assert_eq!(fs.stat(b"/dir/file").unwrap().size, 0);
    assert!(fs.space_blocks::<8>(&mut scratch).unwrap().0 > before_write);
    let mut tiny_bitmap = [0; 4];
    let mut tiny_pairs = [TraversalPair::default(); 32];
    let mut tiny = RegisteredTraversalScratch {
        reserved: &mut [],
        bitmap: &mut tiny_bitmap,
        pairs: &mut tiny_pairs,
    };
    assert_eq!(fs.space_blocks::<8>(&mut tiny), Err(Error::NoMemory));
    fs.rename(b"/dir/file", b"/dir/renamed").unwrap();
    fs.sync(&mut file, -42).unwrap();
    assert_eq!(fs.mtime(b"/dir/renamed"), Ok(Some(-42)));
    assert_eq!(fs.stat(b"/dir/renamed").unwrap().size, 700);
    fs.sync(&mut file, -43).unwrap();
    assert_eq!(fs.mtime(b"/dir/renamed"), Ok(Some(-43)));
    file.seek(10, SeekFrom::Start).unwrap();
    fs.write::<8>(&mut file, b"abc", &mut scratch).unwrap();
    fs.truncate::<8>(&mut file, 20, &mut scratch).unwrap();
    fs.truncate::<8>(&mut file, 24, &mut scratch).unwrap();
    file.seek(0, SeekFrom::Start).unwrap();
    let mut actual = [0; 24];
    assert_eq!(fs.read(&mut file, &mut actual), Ok(24));
    assert_eq!(&actual[10..13], b"abc");
    assert_eq!(&actual[20..], &[0; 4]);
    let mut names = Vec::new();
    fs.read_dir(b"/dir", |entry| {
        names.push(entry.name.clone());
        Ok(())
    })
    .unwrap();
    assert!(names.contains(&b"renamed".to_vec()));
    assert_eq!(fs.open_file_count(), Ok(1));
    let mut fs = match fs.try_unmount() {
        Ok(_) => panic!("open file unmounted"),
        Err(fs) => fs,
    };
    fs.close(&mut file, 99).unwrap();
    assert_eq!(fs.open_file_count(), Ok(0));
    let mut reader = fs
        .open(
            b"/dir/renamed",
            OpenOptions::default(),
            &mut read_cache,
            &mut [],
        )
        .unwrap();
    fs.close(&mut reader, 777).unwrap();
    assert_eq!(fs.mtime(b"/dir/renamed"), Ok(Some(99)));
    assert!(fs.try_unmount().is_ok());
    let mut ro = ReadFilesystem::mount(&mut device, FORMAT, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(ro.mtime(b"/dir/renamed", &mut [0; 64]), Ok(99));
    let mut persisted = [0; 24];
    assert_eq!(
        ro.read_at(b"/dir/renamed", 0, &mut persisted, &mut [0; 64]),
        Ok(24)
    );
    assert_eq!(persisted, actual);
    drop(ro);
    let raw = device.into_inner().data;
    assert_eq!(&raw[..512], &[0x55; 512]);
    assert_eq!(&raw[512 * 33..], &[0x55; 512]);
}

#[test]
fn invalid_open_is_rejected_before_creation_and_remove_detaches_open_file() {
    let mut device = MemoryBlockDevice::new_erased(Config {
        block_size: 512,
        block_count: 32,
    })
    .unwrap();
    lifecycle::format(&mut device, FORMAT, &mut [0; 64], &mut [0; 64]).unwrap();
    let (mut read, mut program, mut lookahead) = ([0; 64], [0; 64], [0; 8]);
    let mut slots = [const { FileSlot::empty() }; 3];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let (mut cache1, mut cache2, mut cache3) = ([0; 64], [0; 64], [0; 64]);
    let mut fs = WritableFilesystem::mount(
        &mut device,
        MOUNT,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        402,
    )
    .unwrap();
    assert!(matches!(
        fs.open(b"/missing", rw_create(), &mut cache1, &mut []),
        Err(Error::InvalidConfig)
    ));
    assert_eq!(fs.stat(b"/missing"), Err(Error::NotFound));
    let mut badtime = [0; 7];
    let mut badattrs = [OpenAttribute {
        kind: b't',
        buffer: &mut badtime,
    }];
    assert!(matches!(
        fs.open(b"/missing", rw_create(), &mut cache2, &mut badattrs),
        Err(Error::Invalid)
    ));
    let mut mtime = [0; 8];
    let mut attrs = [OpenAttribute {
        kind: b't',
        buffer: &mut mtime,
    }];
    let mut file = fs
        .open(b"/file", rw_create(), &mut cache3, &mut attrs)
        .unwrap();
    fs.remove(b"/file").unwrap();
    let (mut reserved, mut bitmap, mut pairs) = ([0; 32], [0; 4], [TraversalPair::default(); 32]);
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    fs.write::<8>(&mut file, b"detached", &mut scratch).unwrap();
    fs.close(&mut file, 123).unwrap();
    assert_eq!(fs.stat(b"/file"), Err(Error::NotFound));
    assert!(fs.try_unmount().is_ok());
}

#[test]
fn firmware_sync_retries_data_failure_but_poisoned_commit_requires_remount() {
    let fail = Rc::new(Cell::new(false));
    let fail_sync = Rc::new(Cell::new(false));
    let mut device = FlashPartition::new(
        Flash {
            data: vec![0xff; 512 * 32],
            fail_writes: fail.clone(),
            fail_syncs: fail_sync.clone(),
        },
        0,
        512 * 32,
        512,
        16,
        16,
        512,
    )
    .unwrap();
    lifecycle::format(&mut device, FORMAT, &mut [0; 64], &mut [0; 64]).unwrap();
    let (mut read, mut program, mut lookahead) = ([0; 64], [0; 64], [0; 8]);
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut cache = [0; 64];
    let mut mtime = [0; 8];
    let mut attrs = [OpenAttribute {
        kind: b't',
        buffer: &mut mtime,
    }];
    let mut fs = WritableFilesystem::mount(
        &mut device,
        MOUNT,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        403,
    )
    .unwrap();
    let mut file = fs
        .open(b"/file", rw_create(), &mut cache, &mut attrs)
        .unwrap();
    fs.sync(&mut file, 7).unwrap();
    let (mut reserved, mut bitmap, mut pairs) = ([0; 32], [0; 4], [TraversalPair::default(); 32]);
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    fs.write::<8>(&mut file, b"new data", &mut scratch).unwrap();
    fail_sync.set(true);
    assert_eq!(fs.sync(&mut file, 8), Err(Error::Io));
    assert_eq!(fs.sync(&mut file, 8), Err(Error::Io));
    assert_eq!(fs.mtime(b"/file"), Ok(Some(7)));
    fail_sync.set(false);
    fs.sync(&mut file, 8).unwrap();
    assert_eq!(fs.mtime(b"/file"), Ok(Some(8)));

    fs.write::<8>(&mut file, b"extra", &mut scratch).unwrap();
    // Program the buffered data first so the failure hits the metadata commit.
    assert_eq!(fs.read(&mut file, &mut []), Ok(0));
    fail.set(true);
    assert_eq!(fs.sync(&mut file, 9), Err(Error::Io));
    assert_eq!(fs.sync(&mut file, 10), Err(Error::Unsupported));
    assert_eq!(fs.mtime(b"/file"), Err(Error::Unsupported));
    assert!(fs.try_unmount().is_err());
    fail.set(false);
    let mut ro = ReadFilesystem::mount(&mut device, FORMAT, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(ro.mtime(b"/file", &mut [0; 64]), Ok(8));
    assert_eq!(ro.stat(b"/file", &mut [0; 64]).unwrap().size, 8);
}

#[cfg(feature = "c-oracle")]
#[test]
fn c_reads_writable_firmware_file_and_mtime() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 128,
    };
    let format = Options { geometry, ..FORMAT };
    let options = config::Options { geometry, ..MOUNT };
    let mut device = MemoryBlockDevice::new_erased(Config {
        block_size: 512,
        block_count: 64,
    })
    .unwrap();
    lifecycle::format(&mut device, format, &mut [0; 128], &mut [0; 128]).unwrap();
    let (mut read, mut program, mut lookahead) = ([0; 128], [0; 128], [0; 8]);
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 64];
    let mut cache = [0; 128];
    let mut mtime = [0; 8];
    let mut attrs = [OpenAttribute {
        kind: b't',
        buffer: &mut mtime,
    }];
    let mut fs = WritableFilesystem::mount(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        404,
    )
    .unwrap();
    let mut file = fs
        .open(b"/file", rw_create(), &mut cache, &mut attrs)
        .unwrap();
    let (mut reserved, mut bitmap, mut pairs) = ([0; 64], [0; 8], [TraversalPair::default(); 64]);
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let content = [0x5a; 700];
    fs.write::<8>(&mut file, &content, &mut scratch).unwrap();
    fs.close(&mut file, -1234).unwrap();
    assert!(fs.try_unmount().is_ok());
    let oracle = std::env::var_os("LFS_C_ORACLE").expect("set LFS_C_ORACLE");
    let run = |op: &str| {
        let mut child = Command::new(&oracle)
            .args([op, "/file"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(device.as_bytes())
            .unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    };
    assert_eq!(run("read"), content);
    assert_eq!(run("getattr-mtime"), (-1234i64).to_le_bytes());
}
