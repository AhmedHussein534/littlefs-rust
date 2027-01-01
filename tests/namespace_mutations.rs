#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        allocator::{BlockTraversal, FilesystemTraversal, Lookahead, LookaheadAllocator},
        attributes,
        commit::{Commit, Source},
        file::{File, FileConfig},
        file_handle::{
            DirectFileHandle, FileHandle, HandleTracker, OpenFlags, ReadFileHandle, SeekFrom,
        },
        lifecycle::{self, Limits, Options},
        metadata::{self, GlobalState},
        mutation,
        namespace::Namespace,
    },
};

const GEO: Geometry = Geometry {
    read_size: 16,
    prog_size: 16,
    cache_size: 128,
};
const FC: FileConfig = FileConfig {
    disk_version: 0x0002_0001,
    file_max: 0x7fff_ffff,
    name_max: 255,
    inline_max: 64,
    metadata_max: None,
    block_cycles: -1,
};

fn setup() -> (MemoryBlockDevice, Namespace) {
    let mut device = MemoryBlockDevice::new_erased(Config {
        block_size: 512,
        block_count: 64,
    })
    .unwrap();
    lifecycle::format(
        &mut device,
        Options {
            geometry: GEO,
            disk_version: FC.disk_version,
            limits: Limits::default(),
        },
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    (
        device,
        Namespace {
            root: [0, 1],
            disk_version: FC.disk_version,
            global: Some(GlobalState::default()),
        },
    )
}

struct BadErase {
    inner: MemoryBlockDevice,
    block: u32,
    error: Error,
    attempts: usize,
}

struct BadProgram {
    inner: MemoryBlockDevice,
    attempts: usize,
}

impl BlockDevice for BadProgram {
    fn config(&self) -> Config {
        self.inner.config()
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.inner.read(block, off, out)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if block == 2 {
            self.attempts += 1;
            return Err(Error::Corrupt);
        }
        self.inner.prog(block, off, data)
    }

    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.inner.erase(block)
    }

    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.inner.sync()
    }
}

impl BlockDevice for BadErase {
    fn config(&self) -> Config {
        self.inner.config()
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.inner.read(block, off, out)
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        self.inner.prog(block, off, data)
    }

    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        if block == self.block {
            self.attempts += 1;
            return Err(self.error.clone());
        }
        self.inner.erase(block)
    }

    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.inner.sync()
    }
}

#[test]
fn mkdir_retries_corrupt_fresh_pair_blocks_but_not_io_errors() {
    for (bad, error) in [(2, Error::Corrupt), (3, Error::Corrupt), (2, Error::Io)] {
        let (inner, ns) = setup();
        let mut device = BadErase {
            inner,
            block: bad,
            error: error.clone(),
            attempts: 0,
        };
        let mut r = [0; 128];
        let mut p = [0; 128];
        let mut rc = Cache::new(&mut r);
        let mut pc = Cache::new(&mut p);
        let mut io = BlockIo::new(&mut device, GEO).unwrap();
        let mut bitmap = [0; 1];
        let mut lookahead = Lookahead::new(64, 0, &mut bitmap).unwrap();
        let allocator =
            LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(FC.disk_version));
        let mut seed = 0;
        let result = mutation::mkdir(
            &ns, &mut io, &mut pc, &mut rc, b"/child", FC, &mut seed, allocator,
        );
        if error == Error::Corrupt {
            result.unwrap();
            ns.resolve(&mut io, &mut rc, b"/child", &mut seed).unwrap();
            let root =
                metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
            let mut blocks = Vec::new();
            FilesystemTraversal::new(FC.disk_version)
                .traverse(&mut io, &mut rc, &root, &mut |block| {
                    blocks.push(block);
                    Ok(())
                })
                .unwrap();
            assert!(!blocks.contains(&bad));
            assert!(blocks.contains(&4));
        } else {
            assert!(matches!(result, Err(Error::Io)));
            rc.drop_contents();
            assert!(matches!(
                ns.resolve(&mut io, &mut rc, b"/child", &mut seed),
                Err(Error::NotFound)
            ));
        }
        drop(io);
        assert_eq!(device.attempts, 1);
    }
}

#[test]
fn mkdir_does_not_retry_an_allocator_without_a_reservation_guarantee() {
    let (inner, ns) = setup();
    let mut device = BadErase {
        inner,
        block: 3,
        error: Error::Corrupt,
        attempts: 0,
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let result = mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/child",
        FC,
        &mut seed,
        || {
            let block = next;
            next += 1;
            Ok(block)
        },
    );
    assert!(matches!(result, Err(Error::Corrupt)));
    assert_eq!(next, 4);
    rc.drop_contents();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"/child", &mut seed),
        Err(Error::NotFound)
    ));
    drop(io);
    assert_eq!(device.attempts, 1);
}

#[test]
fn mkdir_retries_corrupt_child_commit_with_reserved_allocator() {
    let (inner, ns) = setup();
    let mut device = BadProgram { inner, attempts: 0 };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut bitmap = [0; 1];
    let mut lookahead = Lookahead::new(64, 0, &mut bitmap).unwrap();
    let allocator =
        LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(FC.disk_version));
    let mut seed = 0;
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"/child", FC, &mut seed, allocator,
    )
    .unwrap();
    ns.resolve(&mut io, &mut rc, b"/child", &mut seed).unwrap();
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut blocks = Vec::new();
    FilesystemTraversal::new(FC.disk_version)
        .traverse(&mut io, &mut rc, &root, &mut |block| {
            blocks.push(block);
            Ok(())
        })
        .unwrap();
    assert!(!blocks.contains(&2));
    assert!(blocks.contains(&4));
    drop(io);
    assert_eq!(device.attempts, 1);
}

#[test]
fn mkdir_child_commit_corruption_requires_allocator_reservations() {
    let (inner, ns) = setup();
    let mut device = BadProgram { inner, attempts: 0 };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let result = mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/child",
        FC,
        &mut seed,
        || {
            let block = next;
            next += 1;
            Ok(block)
        },
    );
    assert_eq!(result, Err(Error::Corrupt));
    assert_eq!(next, 4);
    rc.drop_contents();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"/child", &mut seed),
        Err(Error::NotFound)
    ));
}

#[test]
fn mkdir_child_sync_corruption_does_not_retry() {
    struct BadSync {
        inner: MemoryBlockDevice,
        syncs: usize,
        erases: Vec<u32>,
    }
    impl BlockDevice for BadSync {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.inner.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.erases.push(block);
            self.inner.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.syncs += 1;
            Err(Error::Corrupt)
        }
    }
    let (inner, ns) = setup();
    let mut device = BadSync {
        inner,
        syncs: 0,
        erases: Vec::new(),
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut bitmap = [0; 1];
    let mut lookahead = Lookahead::new(64, 0, &mut bitmap).unwrap();
    let allocator =
        LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(FC.disk_version));
    let mut seed = 0;
    assert_eq!(
        mutation::mkdir(
            &ns, &mut io, &mut pc, &mut rc, b"/child", FC, &mut seed, allocator
        ),
        Err(Error::Corrupt)
    );
    assert_eq!(lookahead.allocate(|_| Ok(())), Err(Error::Corrupt));
    rc.drop_contents();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"/child", &mut seed),
        Err(Error::NotFound)
    ));
    drop(io);
    assert_eq!(device.syncs, 1);
    assert_eq!(device.erases.len(), 2);
}

#[test]
fn automatic_splits_keep_sorted_root_chain_and_file_contents() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let block = next;
        next += 1;
        Ok(block)
    };
    for i in (0..60).map(|i| (i * 17) % 60) {
        let name = format!("entry-{i:02}");
        let root = metadata::fetch(&mut io, &mut rc, ns.root, FC.disk_version, &mut seed).unwrap();
        File::create_in_chain_with_split(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            name.as_bytes(),
            name.as_bytes(),
            &mut scratch,
            FC,
            seed,
            &mut alloc,
        )
        .unwrap_or_else(|error| panic!("creating {name}: {error:?}"));
    }
    let root = metadata::fetch(&mut io, &mut rc, ns.root, FC.disk_version, &mut seed).unwrap();
    assert!(root.split);
    for i in 0..60 {
        let name = format!("entry-{i:02}");
        let entry = ns
            .resolve(&mut io, &mut rc, name.as_bytes(), &mut seed)
            .unwrap();
        let dir = entry.parent.unwrap();
        let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
        let mut bytes = [0; 8];
        assert_eq!(file.read_at(&mut io, &mut rc, &dir, 0, &mut bytes), Ok(8));
        assert_eq!(&bytes, name.as_bytes());
    }
    drop(io);
    let before = device.as_bytes().to_vec();
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    assert!(matches!(
        File::create_in_chain_with_split(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            b"entry-17",
            b"",
            &mut scratch,
            FC,
            seed,
            &mut alloc,
        ),
        Err(Error::AlreadyExists)
    ));
    assert!(matches!(
        File::create_in_chain_with_split(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState {
                tag: 1,
                pair: [0; 2]
            },
            b"new",
            b"",
            &mut scratch,
            FC,
            seed,
            &mut alloc,
        ),
        Err(Error::Unsupported)
    ));
    drop(io);
    assert_eq!(device.as_bytes(), before);
    let mounted = lifecycle::mount(
        &mut device,
        Options {
            geometry: GEO,
            disk_version: FC.disk_version,
            limits: Limits::default(),
        },
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
}

#[test]
fn automatic_split_rejects_unsplittable_entry_without_writes_or_allocations() {
    let (mut device, _) = setup();
    let before = device.as_bytes().to_vec();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut allocated = false;
    assert!(matches!(
        File::create_in_chain_with_split(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            &[b'x'; 100],
            b"",
            &mut scratch,
            FileConfig {
                metadata_max: Some(128),
                ..FC
            },
            seed,
            || {
                allocated = true;
                Ok(2)
            },
        ),
        Err(Error::NoSpace)
    ));
    assert!(!allocated);
    drop(io);
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn path_handles_open_nested_files_and_bound_memory() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 32];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"/dir", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    let mut dir = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut tracker = HandleTracker::new();
    let mut handle = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut dir,
        b"/dir/large",
        OpenFlags::RDWR | OpenFlags::CREATE,
        &mut scratch,
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    let data = [0x53; 1400];
    assert_eq!(
        handle.write(
            &mut io,
            &mut pc,
            &mut rc,
            &data,
            &mut scratch,
            seed,
            &mut alloc
        ),
        Ok(data.len())
    );
    assert_eq!(handle.seek(510, SeekFrom::Start), Ok(510));
    assert_eq!(
        handle.write(
            &mut io,
            &mut pc,
            &mut rc,
            b"abc",
            &mut scratch,
            seed,
            &mut alloc
        ),
        Ok(3)
    );
    assert_eq!(handle.seek(1403, SeekFrom::Start), Ok(1403));
    assert_eq!(
        handle.write(
            &mut io,
            &mut pc,
            &mut rc,
            b"z",
            &mut scratch,
            seed,
            &mut alloc
        ),
        Ok(1)
    );
    handle.rewind();
    let mut actual = [0; 1404];
    assert_eq!(handle.read(&mut io, &mut rc, &mut actual), Ok(actual.len()));
    assert_eq!(&actual[..510], &data[..510]);
    assert_eq!(&actual[510..513], b"abc");
    assert_eq!(&actual[513..1400], &data[513..]);
    assert_eq!(&actual[1400..], b"\0\0\0z");
    handle
        .truncate(
            &mut io,
            &mut pc,
            &mut rc,
            600,
            &mut scratch,
            seed,
            &mut alloc,
        )
        .unwrap();
    assert_eq!(handle.tell(), 1404);
    assert_eq!(handle.size(), 600);
    handle.close().unwrap();

    let mut buffer = [0; 600];
    let mut buffered = FileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut dir,
        b"/dir/./large",
        OpenFlags::RDONLY,
        &mut buffer,
        &mut scratch,
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    let mut result = [0; 600];
    assert_eq!(buffered.read(&mut result), Ok(600));
    assert_eq!(&result[..], &actual[..600]);
    buffered
        .close(&mut io, &mut pc, &mut rc, &mut scratch, seed, &mut alloc)
        .unwrap();
    assert!(!tracker.is_poisoned());
}

#[test]
fn path_handles_reject_unsafe_mount_state_and_split_parents() {
    let (mut device, mut ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for name in [&b"a"[..], &b"b"[..]] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            name,
            b"",
            &mut scratch,
            FC,
            &mut seed,
            &mut alloc,
        )
        .unwrap();
    }
    let mut dir = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut tracker = HandleTracker::new();
    ns.global = None;
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"a",
            OpenFlags::RDONLY,
            &mut scratch,
            FC,
            &mut seed,
            &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    ns.global = Some(GlobalState::default());
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"/missing/file",
            OpenFlags::RDWR | OpenFlags::CREATE,
            &mut scratch,
            FC,
            &mut seed,
            &mut alloc
        ),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"a/",
            OpenFlags::RDONLY,
            &mut scratch,
            FC,
            &mut seed,
            &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    let pair = [next, next + 1];
    littlefs_rust::c_port::file::split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &dir,
        GlobalState::default(),
        1,
        pair,
        FC,
        seed,
    )
    .unwrap();
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"b",
            OpenFlags::RDONLY,
            &mut scratch,
            FC,
            &mut seed,
            || Err(Error::NoSpace)
        ),
        Err(Error::Unsupported)
    ));
}

#[test]
fn direct_handle_failure_poisoning_and_flag_guards() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 32];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut dir = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut tracker = HandleTracker::new();
    let mut handle = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut dir,
        b"file",
        OpenFlags::RDWR | OpenFlags::CREATE,
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert_eq!(
        handle.write(
            &mut io,
            &mut pc,
            &mut rc,
            &[7; 256],
            &mut scratch,
            seed,
            || Err(Error::NoSpace)
        ),
        Err(Error::NoSpace)
    );
    assert_eq!(
        handle.write(&mut io, &mut pc, &mut rc, b"x", &mut scratch, seed, || Ok(
            2
        )),
        Err(Error::Unsupported)
    );
    assert_eq!(handle.close(), Err(Error::Unsupported));
    assert!(tracker.is_poisoned());
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"file",
            OpenFlags::RDONLY,
            &mut scratch,
            FC,
            &mut seed,
            || Ok(2),
        ),
        Err(Error::Unsupported)
    ));
}

#[test]
fn shared_read_handles_have_independent_positions() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"file",
        b"abcdef",
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    let mut first_dir =
        metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut second_dir = first_dir;
    let mut tracker = HandleTracker::new();
    let mut first = ReadFileHandle::open_path(
        &tracker,
        &mut io,
        &mut rc,
        &ns,
        &mut first_dir,
        b"/file",
        FC,
        &mut seed,
    )
    .unwrap();
    let mut second = ReadFileHandle::open_path(
        &tracker,
        &mut io,
        &mut rc,
        &ns,
        &mut second_dir,
        b"file",
        FC,
        &mut seed,
    )
    .unwrap();
    let mut out = [0; 3];
    assert_eq!(first.read(&mut io, &mut rc, &mut out), Ok(3));
    assert_eq!(&out, b"abc");
    second.seek(-3, SeekFrom::End).unwrap();
    assert_eq!(second.read(&mut io, &mut rc, &mut out), Ok(3));
    assert_eq!(&out, b"def");
    assert_eq!(first.tell(), 3);
    assert_eq!(first.read(&mut io, &mut rc, &mut out), Ok(3));
    assert_eq!(&out, b"def");
    drop((first, second));
    let writer = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut first_dir,
        b"file",
        OpenFlags::WRONLY,
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    writer.close().unwrap();
}

#[test]
fn direct_open_flags_append_and_truncate() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"file",
        b"abc",
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    let mut dir = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut tracker = HandleTracker::new();
    assert!(matches!(
        DirectFileHandle::open_path(
            &mut tracker,
            &mut io,
            &mut pc,
            &mut rc,
            &ns,
            &mut dir,
            b"file",
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL,
            &mut scratch,
            FC,
            &mut seed,
            || Err(Error::NoSpace)
        ),
        Err(Error::AlreadyExists)
    ));
    let mut handle = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut dir,
        b"file",
        OpenFlags::RDWR | OpenFlags::APPEND,
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    handle
        .write(&mut io, &mut pc, &mut rc, b"d", &mut scratch, seed, || {
            Err(Error::NoSpace)
        })
        .unwrap();
    handle.rewind();
    let mut out = [0; 4];
    assert_eq!(handle.read(&mut io, &mut rc, &mut out), Ok(4));
    assert_eq!(&out, b"abcd");
    handle.close().unwrap();
    let handle = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &ns,
        &mut dir,
        b"file",
        OpenFlags::WRONLY | OpenFlags::TRUNC,
        &mut scratch,
        FC,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert_eq!(handle.size(), 0);
    handle.close().unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"file", &mut seed).unwrap();
    assert_eq!(
        File::open(
            &mut io,
            &mut rc,
            &entry.parent.unwrap(),
            ns.global,
            entry.id
        )
        .unwrap()
        .size(),
        0
    );
}

#[test]
fn nested_mutations_preserve_sorted_entries_data_attributes_and_tail_chain() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"/dir", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"/other", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/dir/z",
        b"payload",
        &mut scratch,
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/dir/m",
        b"middle",
        &mut scratch,
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"/dir/z", &mut seed).unwrap();
    attributes::set(
        &mut io,
        &mut pc,
        &mut rc,
        &entry.parent.unwrap(),
        ns.global,
        entry.id,
        7,
        b"attr",
        1022,
        FC,
        seed,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"/dir/z", b"/dir/a", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"/dir/a", b"/dir/y", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"/dir/y", &mut seed).unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut data = [0; 7];
    assert_eq!(file.read_at(&mut io, &mut rc, &dir, 0, &mut data), Ok(7));
    assert_eq!(&data, b"payload");
    let mut attr = [0; 4];
    assert_eq!(
        attributes::get(
            &mut io, &mut rc, &dir, ns.global, entry.id, 7, 1022, &mut attr
        ),
        Ok(4)
    );
    assert_eq!(&attr, b"attr");
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/dir",
        b"/renamed",
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/renamed/m",
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"/renamed/m", &mut seed),
        Err(Error::NotFound)
    ));
    assert!(
        ns.resolve(&mut io, &mut rc, b"/renamed/y", &mut seed)
            .is_ok()
    );
    assert!(ns.resolve(&mut io, &mut rc, b"/other", &mut seed).is_ok());
    drop(io);
    let mounted = lifecycle::mount(
        &mut device,
        Options {
            geometry: GEO,
            disk_version: FC.disk_version,
            limits: Limits::default(),
        },
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
}

#[test]
fn unsupported_states_fail_before_mutation() {
    let (mut device, mut ns) = setup();
    let before = device.as_bytes().to_vec();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    ns.global = None;
    assert!(matches!(
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            b"x",
            b"",
            &mut scratch,
            FC,
            &mut seed,
            || Ok(2)
        ),
        Err(Error::Unsupported)
    ));
    ns.global = Some(GlobalState {
        tag: 1,
        pair: [0, 0],
    });
    assert!(matches!(
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, b"x", FC, &mut seed, || Ok(
            2
        )),
        Err(Error::Unsupported)
    ));
    ns.global = Some(GlobalState::default());
    assert!(matches!(
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, b"x/", FC, &mut seed, || Ok(
            2
        )),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::remove(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            b"missing",
            FC,
            &mut seed,
            || Ok(2)
        ),
        Err(Error::NotFound)
    ));
    drop(io);
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn split_parent_mutates_and_drops_empty_successor() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut second = Commit::new_block(&mut io, &mut pc, &mut rc, 2, 1, None).unwrap();
    second
        .attr(&mut io, &mut pc, &mut rc, 0x0010_0001, Source::Memory(b"z"))
        .unwrap();
    second
        .attr(&mut io, &mut pc, &mut rc, 0x2010_0000, Source::Memory(&[]))
        .unwrap();
    second
        .finish(&mut io, &mut pc, &mut rc, FC.disk_version)
        .unwrap();
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FC.disk_version, &mut seed).unwrap();
    let mut first = Commit::append(&io, &pc, &root, None).unwrap();
    first
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            0x601f_fc08,
            Source::Memory(&[2, 0, 0, 0, 3, 0, 0, 0]),
        )
        .unwrap();
    first
        .finish(&mut io, &mut pc, &mut rc, FC.disk_version)
        .unwrap();
    assert!(ns.resolve(&mut io, &mut rc, b"/z", &mut seed).is_ok());
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/a",
        b"",
        &mut [0; 128],
        FC,
        &mut seed,
        || Ok(4),
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/zz",
        b"",
        &mut [0; 128],
        FC,
        &mut seed,
        || Ok(4),
    )
    .unwrap();
    mutation::remove(&ns, &mut io, &mut pc, &mut rc, b"/z", FC, &mut seed, || {
        Ok(4)
    })
    .unwrap();
    assert!(ns.resolve(&mut io, &mut rc, b"/a", &mut seed).is_ok());
    assert!(ns.resolve(&mut io, &mut rc, b"/zz", &mut seed).is_ok());
    mutation::remove(&ns, &mut io, &mut pc, &mut rc, b"/a", FC, &mut seed, || {
        Ok(4)
    })
    .unwrap();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"/zz",
        FC,
        &mut seed,
        || Ok(4),
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"/zz", &mut seed),
        Err(Error::NotFound)
    ));
}

#[test]
fn cross_pair_replacement_and_nonempty_directory_removal() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"a", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"b", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"a/x",
        b"x",
        &mut [0; 128],
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"a/y",
        b"y",
        &mut [0; 128],
        FC,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        mutation::remove(
            &ns, &mut io, &mut pc, &mut rc, b"a", FC, &mut seed, &mut alloc
        ),
        Err(Error::NotEmpty)
    ));
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"a/x", b"b/x", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"b/x", b"a/y", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"a/x", &mut seed),
        Err(Error::NotFound)
    ));
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"b/x", &mut seed),
        Err(Error::NotFound)
    ));
    let entry = ns.resolve(&mut io, &mut rc, b"a/y", &mut seed).unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut data = [0; 1];
    file.read_at(&mut io, &mut rc, &dir, 0, &mut data).unwrap();
    assert_eq!(&data, b"x");
    drop(io);
    let mounted = lifecycle::mount(
        &mut device,
        Options {
            geometry: GEO,
            disk_version: FC.disk_version,
            limits: Limits::default(),
        },
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
}

#[test]
fn same_pair_replacement_and_atomic_empty_directory_removal() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for (name, data) in [
        (b"a".as_slice(), b"A".as_slice()),
        (b"b", b"B"),
        (b"c", b"C"),
    ] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            name,
            data,
            &mut [0; 128],
            FC,
            &mut seed,
            &mut alloc,
        )
        .unwrap();
    }
    let c = ns.resolve(&mut io, &mut rc, b"c", &mut seed).unwrap();
    attributes::set(
        &mut io,
        &mut pc,
        &mut rc,
        &c.parent.unwrap(),
        ns.global,
        c.id,
        9,
        b"tag",
        1022,
        FC,
        seed,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"c", b"a", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"a", b"b", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"b", &mut seed).unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut data = [0];
    file.read_at(&mut io, &mut rc, &dir, 0, &mut data).unwrap();
    assert_eq!(&data, b"C");
    let mut attr = [0; 3];
    assert_eq!(
        attributes::get(
            &mut io, &mut rc, &dir, ns.global, entry.id, 9, 1022, &mut attr
        ),
        Ok(3)
    );
    assert_eq!(&attr, b"tag");
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"empty", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::remove(
        &ns, &mut io, &mut pc, &mut rc, b"empty", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"empty", &mut seed),
        Err(Error::NotFound)
    ));
    drop(io);
    assert_eq!(
        lifecycle::mount(
            &mut device,
            Options {
                geometry: GEO,
                disk_version: FC.disk_version,
                limits: Limits::default()
            },
            &mut [0; 128],
            &mut [0; 128]
        )
        .unwrap()
        .global_state,
        GlobalState::default()
    );
}

#[test]
fn directory_removal_with_separate_predecessor() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for name in [b"a", b"b"] {
        mutation::mkdir(
            &ns, &mut io, &mut pc, &mut rc, name, FC, &mut seed, &mut alloc,
        )
        .unwrap();
    }
    assert!(matches!(
        mutation::rename(
            &ns, &mut io, &mut pc, &mut rc, b"b", b"b/moved", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    mutation::remove(
        &ns, &mut io, &mut pc, &mut rc, b"a", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"a", &mut seed),
        Err(Error::NotFound)
    ));
    assert!(ns.resolve(&mut io, &mut rc, b"b", &mut seed).is_ok());
    mutation::remove(
        &ns, &mut io, &mut pc, &mut rc, b"b", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    drop(io);
    assert_eq!(
        lifecycle::mount(
            &mut device,
            Options {
                geometry: GEO,
                disk_version: FC.disk_version,
                limits: Limits::default()
            },
            &mut [0; 128],
            &mut [0; 128]
        )
        .unwrap()
        .global_state,
        GlobalState::default()
    );
}

#[test]
fn replaces_empty_directory_when_parent_is_predecessor() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for path in [b"src", b"dst"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, &mut alloc).unwrap();
    }
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/file",
        b"data",
        &mut [0; 128],
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"src", b"dst", FC, &mut 0, &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"src", &mut 0),
        Err(Error::NotFound)
    ));
    let entry = ns.resolve(&mut io, &mut rc, b"dst/file", &mut 0).unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut data = [0; 4];
    file.read_at(&mut io, &mut rc, &dir, 0, &mut data).unwrap();
    assert_eq!(&data, b"data");
}

#[test]
fn mkdir_in_last_split_parent_segment_is_atomic() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    for name in [b"a", b"y", b"z"] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            name,
            b"data",
            &mut [0; 128],
            FC,
            &mut 0,
            || Err(Error::NoSpace),
        )
        .unwrap();
    }
    let root = metadata::fetch(&mut io, &mut rc, ns.root, FC.disk_version, &mut 0).unwrap();
    let z = metadata::lookup_name_chain(
        &mut io,
        &mut rc,
        &root,
        ns.global,
        b"z",
        FC.disk_version,
        &mut 0,
    )
    .unwrap();
    let (head, tail) = littlefs_rust::c_port::file::split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        z.id - 1,
        [50, 51],
        FC,
        0,
    )
    .unwrap();
    assert!(head.split && !tail.split);
    drop(io);
    let before = device.as_bytes().to_vec();
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    for path in [b"a", b"z"] {
        assert_eq!(
            mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, || Err(
                Error::NoSpace
            )),
            Err(Error::AlreadyExists)
        );
    }
    let mut bad = [50, 51].into_iter();
    assert_eq!(
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, b"0", FC, &mut 0, || bad
            .next()
            .ok_or(Error::NoSpace)),
        Err(Error::InvalidConfig)
    );
    drop(io);
    assert_eq!(device.as_bytes(), before);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    for path in [b"0".as_slice(), b"zz"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, || {
            let n = next;
            next += 1;
            Ok(n)
        })
        .unwrap();
    }
    for path in [b"0".as_slice(), b"a", b"y", b"z", b"zz"] {
        assert!(ns.resolve(&mut io, &mut rc, path, &mut 0).is_ok());
    }
    drop(io);
    assert_eq!(
        lifecycle::mount(
            &mut device,
            Options {
                geometry: GEO,
                disk_version: FC.disk_version,
                limits: Limits::default()
            },
            &mut [0; 128],
            &mut [0; 128]
        )
        .unwrap()
        .global_state,
        GlobalState::default()
    );
}

#[test]
fn removes_empty_directory_from_last_split_parent_segment_atomically() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, b"z", FC, &mut 0, &mut alloc).unwrap();
    for name in [b"a", b"y"] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            name,
            b"data",
            &mut [0; 128],
            FC,
            &mut 0,
            &mut alloc,
        )
        .unwrap();
    }
    let root = metadata::fetch(&mut io, &mut rc, ns.root, FC.disk_version, &mut 0).unwrap();
    let z = metadata::lookup_name_chain(
        &mut io,
        &mut rc,
        &root,
        ns.global,
        b"z",
        FC.disk_version,
        &mut 0,
    )
    .unwrap();
    let (_, tail) = littlefs_rust::c_port::file::split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        z.id - 1,
        [50, 51],
        FC,
        0,
    )
    .unwrap();
    assert!(tail.count >= 2);
    mutation::remove(&ns, &mut io, &mut pc, &mut rc, b"z", FC, &mut 0, &mut alloc).unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"z", &mut 0),
        Err(Error::NotFound)
    ));
    assert!(ns.resolve(&mut io, &mut rc, b"y", &mut 0).is_ok());
}

#[test]
fn move_from_last_split_segment_returns_updated_predecessor() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    for name in [b"a", b"y", b"z"] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            name,
            b"data",
            &mut [0; 128],
            FC,
            &mut 0,
            || Err(Error::NoSpace),
        )
        .unwrap();
    }
    let root = metadata::fetch(&mut io, &mut rc, ns.root, FC.disk_version, &mut 0).unwrap();
    let z = metadata::lookup_name_chain(
        &mut io,
        &mut rc,
        &root,
        ns.global,
        b"z",
        FC.disk_version,
        &mut 0,
    )
    .unwrap();
    let (_, tail) = littlefs_rust::c_port::file::split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        z.id,
        [50, 51],
        FC,
        0,
    )
    .unwrap();
    assert_eq!(tail.count, 1);
    let updated = mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"z",
        b"0",
        FC,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"0", &mut 0).unwrap();
    assert_eq!(updated, entry.parent.unwrap());
    assert!(!updated.split);
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"z", &mut 0),
        Err(Error::NotFound)
    ));
}

#[test]
fn cross_pair_directory_replacement_returns_current_destination() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for path in [b"src".as_slice(), b"dst", b"dst/old", b"src/tree"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, &mut alloc).unwrap();
    }
    let updated = mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/tree",
        b"dst/old",
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"dst/old", &mut 0).unwrap();
    assert_eq!(updated, entry.parent.unwrap());
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"src/tree", &mut 0),
        Err(Error::NotFound)
    ));
}

#[test]
fn cross_pair_directory_move_preserves_children_and_rejects_descendants() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for path in [b"src".as_slice(), b"dst", b"src/tree", b"src/tree/child"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, &mut alloc).unwrap();
    }
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/tree/child/file",
        b"data",
        &mut [0; 128],
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        mutation::rename(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            b"src/tree",
            b"src/tree/child/loop",
            FC,
            &mut 0,
            &mut alloc,
        ),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::rename(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            b"src/tree",
            b"missing/../src/tree/child/loop",
            FC,
            &mut 0,
            &mut alloc,
        ),
        Err(Error::Unsupported)
    ));
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/tree",
        b"dst/missing/../tree",
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"src/tree", &mut 0),
        Err(Error::NotFound)
    ));
    let entry = ns
        .resolve(&mut io, &mut rc, b"dst/tree/child/file", &mut 0)
        .unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut data = [0; 4];
    file.read_at(&mut io, &mut rc, &dir, 0, &mut data).unwrap();
    assert_eq!(&data, b"data");
}

struct CutDevice {
    device: MemoryBlockDevice,
    cut: Option<usize>,
    operations: usize,
    torn: bool,
}

impl CutDevice {
    fn cut_now(&mut self) -> bool {
        let hit = self.cut == Some(self.operations);
        self.operations += 1;
        hit
    }
}

impl BlockDevice for CutDevice {
    fn config(&self) -> Config {
        self.device.config()
    }
    fn read(&self, block: u32, offset: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.device.read(block, offset, out)
    }
    fn prog(&mut self, block: u32, offset: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if self.cut_now() {
            if self.torn {
                self.device.prog(block, offset, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.device.prog(block, offset, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        if self.cut_now() {
            return Err(Error::Io);
        }
        self.device.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        if self.cut_now() {
            return Err(Error::Io);
        }
        Ok(())
    }
}

fn move_file(device: &mut CutDevice, ns: &Namespace) -> littlefs_rust::Result<()> {
    let mut io = BlockIo::new(device, GEO)?;
    let mut r = [0; 128];
    let mut p = [0; 128];
    mutation::rename(
        ns,
        &mut io,
        &mut Cache::new(&mut p),
        &mut Cache::new(&mut r),
        b"src/file",
        b"dst/file",
        FC,
        &mut 0,
        || Ok(40),
    )
    .map(|_| ())
}

#[test]
fn cross_pair_move_interrupted_commits_have_one_visible_copy() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for name in [b"src", b"dst"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, name, FC, &mut 0, &mut alloc).unwrap();
    }
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/file",
        b"data",
        &mut [0; 128],
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    drop(io);
    let image = device.as_bytes().to_vec();
    let make = |cut, torn| CutDevice {
        device: MemoryBlockDevice::from_bytes(device.config(), &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    move_file(&mut complete, &ns).unwrap();
    assert!(complete.operations >= 4);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = make(Some(cut), torn);
            assert_eq!(
                move_file(&mut device, &ns),
                Err(Error::Io),
                "cut {cut} torn {torn}"
            );
            let mounted = lifecycle::mount(
                &mut device.device,
                Options {
                    geometry: GEO,
                    disk_version: FC.disk_version,
                    limits: Limits::default(),
                },
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let ns = Namespace {
                root: mounted.root.pair,
                disk_version: mounted.superblock.version,
                global: Some(mounted.global_state),
            };
            let mut io = BlockIo::new(mounted.unmount(), GEO).unwrap();
            let mut buffer = [0; 128];
            let mut cache = Cache::new(&mut buffer);
            let old = ns.resolve(&mut io, &mut cache, b"src/file", &mut 0);
            let new = ns.resolve(&mut io, &mut cache, b"dst/file", &mut 0);
            assert_ne!(old.is_ok(), new.is_ok(), "cut {cut} torn {torn}");
            let entry = old.or(new).unwrap();
            let dir = entry.parent.unwrap();
            let file = File::open(&mut io, &mut cache, &dir, ns.global, entry.id).unwrap();
            let mut data = [0; 4];
            file.read_at(&mut io, &mut cache, &dir, 0, &mut data)
                .unwrap();
            assert_eq!(&data, b"data");
        }
    }
}

#[test]
fn mkdir_without_metadata_capacity_does_not_allocate_or_publish() {
    let (mut device, ns) = setup();
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut seed = 0;
    let mut calls = 0;
    let config = FileConfig {
        metadata_max: Some(128),
        ..FC
    };
    let name = [b'x'; 200];
    assert!(matches!(
        mutation::mkdir(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            &name,
            config,
            &mut seed,
            || {
                calls += 1;
                Ok(2)
            }
        ),
        Err(Error::NoSpace)
    ));
    assert_eq!(calls, 0);
    rc.drop_contents();
    pc.drop_contents();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, &name, &mut seed),
        Err(Error::NotFound)
    ));
    drop(io);
    assert!(
        lifecycle::mount(
            &mut device,
            Options {
                geometry: GEO,
                disk_version: FC.disk_version,
                limits: Limits::default()
            },
            &mut [0; 128],
            &mut [0; 128]
        )
        .is_ok()
    );
}

#[test]
fn empty_split_head_retains_lookup_iteration_and_safety_guards() {
    let (mut device, ns) = setup();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    let mut next = 2;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    for path in [b"src".as_slice(), b"src/a"] {
        mutation::mkdir(&ns, &mut io, &mut pc, &mut rc, path, FC, &mut 0, &mut alloc).unwrap();
    }
    for path in [b"src/a/file".as_slice(), b"src/y", b"src/z"] {
        mutation::create(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            path,
            b"data",
            &mut [0; 128],
            FC,
            &mut 0,
            &mut alloc,
        )
        .unwrap();
    }
    let head = ns
        .resolve(&mut io, &mut rc, b"src/a", &mut 0)
        .unwrap()
        .parent
        .unwrap();
    let (head, _) = littlefs_rust::c_port::file::split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &head,
        GlobalState::default(),
        1,
        [50, 51],
        FC,
        0,
    )
    .unwrap();
    assert_eq!(head.count, 1);
    drop(io);
    let before = device.as_bytes().to_vec();
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    assert_eq!(
        mutation::remove(
            &ns, &mut io, &mut pc, &mut rc, b"src/a", FC, &mut 0, &mut alloc
        ),
        Err(Error::NotEmpty)
    );
    drop(io);
    assert_eq!(device.as_bytes(), before);
    let mut io = BlockIo::new(&mut device, GEO).unwrap();
    mutation::rename(
        &ns, &mut io, &mut pc, &mut rc, b"src/a", b"src/zz", FC, &mut 0, &mut alloc,
    )
    .unwrap();
    let empty = metadata::fetch(&mut io, &mut rc, head.pair, FC.disk_version, &mut 0).unwrap();
    assert!(empty.split);
    assert_eq!(empty.count, 0);
    assert!(ns.resolve(&mut io, &mut rc, b"src/zz/file", &mut 0).is_ok());
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/0",
        b"data",
        &mut [0; 128],
        FC,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    mutation::mkdir(
        &ns, &mut io, &mut pc, &mut rc, b"src/1", FC, &mut 0, &mut alloc,
    )
    .unwrap();
    let mut cursor = ns.open_dir(&mut io, &mut rc, b"src", &mut 0).unwrap();
    let mut names = Vec::new();
    while let Some(info) = cursor.read(&mut io, &mut rc, &mut 0).unwrap() {
        names.push(info.name);
    }
    assert_eq!(
        names,
        [
            b".".to_vec(),
            b"..".to_vec(),
            b"0".to_vec(),
            b"1".to_vec(),
            b"y".to_vec(),
            b"z".to_vec(),
            b"zz".to_vec()
        ]
    );
}
