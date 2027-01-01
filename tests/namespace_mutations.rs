#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, attributes,
        commit::{Commit, Source},
        file::{File, FileConfig},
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
fn split_parent_mutates_segments_without_dropping_empty_segments() {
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
    assert!(matches!(
        mutation::remove(&ns, &mut io, &mut pc, &mut rc, b"/z", FC, &mut seed, || Ok(
            4
        )),
        Err(Error::Unsupported)
    ));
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
    assert!(matches!(
        mutation::remove(
            &ns,
            &mut io,
            &mut pc,
            &mut rc,
            b"/zz",
            FC,
            &mut seed,
            || Ok(4)
        ),
        Err(Error::Unsupported)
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
fn directory_removal_requires_direct_predecessor() {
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
            &ns, &mut io, &mut pc, &mut rc, b"b", b"a", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::rename(
            &ns, &mut io, &mut pc, &mut rc, b"b", b"a/moved", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::remove(
            &ns, &mut io, &mut pc, &mut rc, b"a", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    mutation::remove(
        &ns, &mut io, &mut pc, &mut rc, b"b", FC, &mut seed, &mut alloc,
    )
    .unwrap();
    mutation::remove(
        &ns, &mut io, &mut pc, &mut rc, b"a", FC, &mut seed, &mut alloc,
    )
    .unwrap();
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
