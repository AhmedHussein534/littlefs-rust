#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, attributes,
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
fn split_parent_including_final_segment_is_never_mutated() {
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
    assert!(matches!(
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
            || Ok(4)
        ),
        Err(Error::Unsupported)
    ));
    assert!(ns.resolve(&mut io, &mut rc, b"/z", &mut seed).is_ok());
}

#[test]
fn guarded_rename_and_directory_removal_leave_entries_intact() {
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
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::rename(
            &ns, &mut io, &mut pc, &mut rc, b"a/x", b"b/x", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        mutation::rename(
            &ns, &mut io, &mut pc, &mut rc, b"a/x", b"a/y", FC, &mut seed, &mut alloc
        ),
        Err(Error::Unsupported)
    ));
    assert!(ns.resolve(&mut io, &mut rc, b"a/x", &mut seed).is_ok());
    assert!(ns.resolve(&mut io, &mut rc, b"a/y", &mut seed).is_ok());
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
