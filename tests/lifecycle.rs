#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin,
        allocator::{BlockAllocator, FilesystemTraversal, Lookahead, LookaheadAllocator},
        commit::{Commit, Source},
        config::DISABLED,
        lifecycle::{self, ATTR_MAX, DISK_VERSION, FILE_MAX, Limits, NAME_MAX, Options},
    },
};

const CFG: Config = Config {
    block_size: 512,
    block_count: 16,
};
fn options() -> Options {
    Options {
        geometry: Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 64,
        },
        disk_version: DISK_VERSION,
        limits: Limits::default(),
    }
}

fn managed_options() -> littlefs_rust::c_port::config::Options {
    littlefs_rust::c_port::config::Options {
        geometry: options().geometry,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 0,
        inline_max: 0,
        disk_version: 0,
    }
}

#[test]
fn managed_mount_reconciles_limits_and_retains_read_only_resources() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    let mut old = options();
    old.disk_version = 0x0002_0000;
    old.limits = Limits {
        name_max: 42,
        file_max: 1234,
        attr_max: 12,
    };
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let original = device.as_bytes().to_vec();
    let mut read = [7; 64];
    let mut program = [7; 64];
    let mut bitmap = [7; 8];
    {
        let mut mounted = lifecycle::mount_managed(
            &mut device,
            managed_options(),
            &mut read,
            &mut program,
            &mut bitmap,
        )
        .unwrap();
        assert!(mounted.needs_superblock_upgrade());
        assert_eq!(mounted.superblock().version, old.disk_version);
        assert_eq!(mounted.limits(), old.limits);
        assert_eq!(mounted.config().file.name_max, 42);
        assert_eq!(mounted.config().file.file_max, 1234);
        assert_eq!(mounted.config().attr_max, 12);
        assert_eq!(mounted.config().file.inline_max, 12);
        assert_eq!(mounted.config().file.disk_version, DISK_VERSION);
        assert_eq!(mounted.config().block_cycles, -1);
        assert_eq!(mounted.root().pair, [0, 1]);
        assert_eq!(mounted.global_state().tag, 0);
        let root = mounted.root();
        mounted
            .with_read(|io, cache| {
                let fetched = littlefs_rust::c_port::metadata::fetch(
                    io,
                    cache,
                    root.pair,
                    DISK_VERSION,
                    &mut 0,
                )?;
                assert_eq!(fetched.pair, root.pair);
                assert_eq!(io.erase(0), Err(Error::Unsupported));
                Ok(())
            })
            .unwrap();
        let err: Result<(), Error> = mounted.with_read(|io, cache| {
            let mut other = [0; 64];
            let mut other = Cache::new(&mut other);
            io.prog(cache, &mut other, false, 0, 0, &[0])?;
            Err(Error::Io)
        });
        assert_eq!(err, Err(Error::Io));
        mounted
            .with_read(|io, cache| {
                let mut actual = [0];
                io.read(None, cache, 1, 0, 0, &mut actual)?;
                assert_eq!(actual[0], original[0]);
                Ok(())
            })
            .unwrap();
        assert_eq!(mounted.unmount().as_bytes(), original);
    }
    let remounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(remounted.limits(), old.limits);
    remounted.unmount();
}

#[test]
fn managed_mount_rejects_bad_buffers_before_io_or_initialization() {
    struct NoIo;
    impl BlockDevice for NoIo {
        fn config(&self) -> Config {
            CFG
        }
        fn read(&self, _: u32, _: usize, _: &mut [u8]) -> Result<(), Error> {
            panic!("validation must precede I/O")
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            panic!("mount must not write")
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            panic!("mount must not erase")
        }
    }
    let mut read = [7; 64];
    let mut program = [7; 64];
    let mut bitmap = [7; 7];
    assert!(matches!(
        lifecycle::mount_managed(
            &mut NoIo,
            managed_options(),
            &mut read,
            &mut program,
            &mut bitmap
        ),
        Err(Error::InvalidConfig)
    ));
    assert_eq!(read, [7; 64]);
    assert_eq!(program, [7; 64]);
    assert_eq!(bitmap, [7; 7]);
    let mut opts = managed_options();
    opts.block_cycles = 0;
    assert!(matches!(
        lifecycle::mount_managed(&mut NoIo, opts, &mut read, &mut program, &mut [7; 8]),
        Err(Error::InvalidConfig)
    ));
}

#[test]
fn autodetected_managed_mount_traverses_with_filesystem_not_physical_count() {
    let physical = Config {
        block_size: 512,
        block_count: 32,
    };
    let mut image = vec![0xff; physical.block_size * physical.block_count];
    image[..CFG.block_size * CFG.block_count].copy_from_slice(include_bytes!("c_v2_9_3.img"));
    let mut device = MemoryBlockDevice::from_bytes(physical, &image).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut bitmap = [0; 8];
    let mut mounted = lifecycle::mount_managed_with_block_count(
        &mut device,
        managed_options(),
        0,
        &mut read,
        &mut prog,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(mounted.stat(b"/dir/data").unwrap().size, 6);
    assert!(mounted.live_block_count().unwrap() > 0);
    mounted.prepare_lookahead().unwrap();
    assert_eq!(mounted.unmount().as_bytes(), image);
}

fn mount_result(device: &mut MemoryBlockDevice, options: Options) -> Result<(), Error> {
    lifecycle::mount(device, options, &mut [0; 64], &mut [0; 64]).map(|_| ())
}

#[test]
fn mounts_c_2_9_3_filesystem_with_directories() {
    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.version, DISK_VERSION);
    assert_eq!(mounted.superblock.block_count, 16);
    assert_eq!(
        mounted.limits,
        Limits {
            name_max: NAME_MAX,
            file_max: FILE_MAX,
            attr_max: ATTR_MAX,
        }
    );
    assert_eq!(mounted.global_state.tag, 0);
    let device = mounted.unmount();
    assert!(mount_result(device, options()).is_ok());
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    let mut managed = lifecycle::mount_managed(
        device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    let ns = littlefs_rust::c_port::namespace::Namespace {
        root: managed.root().pair,
        disk_version: managed.superblock().version,
        global: Some(managed.global_state()),
    };
    let mut seed = managed.seed();
    managed
        .with_read(|io, cache| {
            let entry = ns.resolve(io, cache, b"/dir/data", &mut seed)?;
            let parent = entry.parent.unwrap();
            let file =
                littlefs_rust::c_port::file::File::open(io, cache, &parent, ns.global, entry.id)?;
            let mut data = [0; 6];
            assert_eq!(file.read_at(io, cache, &parent, 0, &mut data)?, 6);
            assert_eq!(&data, b"oracle");
            Ok(())
        })
        .unwrap();
    managed.unmount();
}

#[test]
fn mounted_c_image_supports_namespace_reads_and_live_traversal() {
    use littlefs_rust::c_port::{
        allocator::{
            BlockTraversal, BufferedFilesystemTraversal, FilesystemTraversal, TraversalPair,
        },
        file::File,
        namespace::{EntryKind, Namespace},
    };

    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let namespace = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let root = mounted.root;
    let mut seed = mounted.seed;
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, options().geometry).unwrap();
    let mut read = [0; 64];
    let mut cache = Cache::new(&mut read);
    let entry = namespace
        .resolve(&mut io, &mut cache, b"/dir/data", &mut seed)
        .unwrap();
    assert_eq!(entry.kind, EntryKind::File);
    let parent = entry.parent.unwrap();
    let file = File::open(&mut io, &mut cache, &parent, namespace.global, entry.id).unwrap();
    let mut data = [0; 6];
    assert_eq!(
        file.read_at(&mut io, &mut cache, &parent, 0, &mut data),
        Ok(6)
    );
    assert_eq!(&data, b"oracle");
    let mut name = [0; 8];
    let info = namespace
        .stat_into(&mut io, &mut cache, b"/dir/data", &mut seed, &mut name)
        .unwrap();
    assert_eq!((info.name, info.size), (&b"data"[..], 6));

    let mut blocks = Vec::new();
    FilesystemTraversal::new(DISK_VERSION)
        .traverse(&mut io, &mut cache, &root, &mut |block| {
            blocks.push(block);
            Ok(())
        })
        .unwrap();
    blocks.sort_unstable();
    blocks.dedup();
    assert!(root.pair.iter().all(|block| blocks.contains(block)));
    assert!(parent.pair.iter().all(|block| blocks.contains(block)));
    let mut bitmap = [0; 2];
    let mut pairs = [TraversalPair::default(); 8];
    let mut buffered_blocks = Vec::new();
    BufferedFilesystemTraversal {
        disk_version: DISK_VERSION,
        in_flight: &[],
        reserved: &[],
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    }
    .traverse(&mut io, &mut cache, &root, &mut |block| {
        buffered_blocks.push(block);
        Ok(())
    })
    .unwrap();
    buffered_blocks.sort_unstable();
    assert_eq!(buffered_blocks, blocks);
}

#[test]
fn writable_mount_gate_binds_registry_allocator_and_remounts_clean() {
    use littlefs_rust::c_port::open_files::{FileSlot, ReservationSlot};

    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut files = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        77,
    )
    .unwrap();

    assert!(mounted.is_write_ready());
    assert_eq!(mounted.prepare_write(), Ok(()));
    assert_eq!(
        mounted.with_write(|_io, _read, _prog, _lookahead, registry| {
            assert_eq!(registry.identities()?.count(), 0);
            Ok(42)
        }),
        Ok(42)
    );
}

#[test]
fn buffered_mounted_handles_follow_rename_and_detach_on_remove() {
    use littlefs_rust::c_port::{
        allocator::{RegisteredTraversalScratch, TraversalPair},
        attributes::OpenAttribute,
        file_handle::{OpenFlags, SeekFrom},
        mutation,
        namespace::Namespace,
        open_files::{FileSlot, ReservationSlot},
    };
    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 3];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        44,
    )
    .unwrap();
    let mut cache_a = [0; 64];
    let mut cache_b = [0; 64];
    let mut data_a = [0; 512];
    let mut data_b = [0; 512];
    let mut attr = [9, 8, 7];
    let mut attrs = [OpenAttribute {
        kind: 42,
        buffer: &mut attr,
    }];
    let mut a = mounted
        .open_buffered_file(
            b"/dir/data",
            OpenFlags::RDWR,
            &mut data_a,
            &mut cache_a,
            &mut attrs,
        )
        .unwrap();
    let mut b = mounted
        .open_buffered_file(
            b"/dir/data",
            OpenFlags::RDWR,
            &mut data_b,
            &mut cache_b,
            &mut [],
        )
        .unwrap();
    assert_eq!(mounted.open_file_count(), Ok(2));
    a.rewind();
    assert_eq!(a.write(&[0x5a; 300]), Ok(300));
    assert_eq!(mounted.stat(b"/dir/data").unwrap().size, 6);
    let mut reserved = [0; 16];
    let mut bitmap = [0; 2];
    let mut pairs = [TraversalPair::default(); 16];
    mounted
        .sync_buffered_file::<6>(
            &mut a,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    assert_eq!(mounted.stat(b"/dir/data").unwrap().size, 300);
    let mut read_attr = [0; 3];
    let mut cache_reader = [0; 64];
    {
        let mut open_attrs = [OpenAttribute {
            kind: 42,
            buffer: &mut read_attr,
        }];
        let mut reader = mounted
            .open_file_with_attributes(b"/dir/data", &mut cache_reader, &mut open_attrs)
            .unwrap();
        let mut bytes = [0; 4];
        assert_eq!(reader.read(&mut bytes), Ok(4));
        assert_eq!(bytes, [0x5a; 4]);
    }
    assert_eq!(read_attr, [9, 8, 7]);
    let ns = Namespace {
        root: mounted.managed().root().pair,
        disk_version: DISK_VERSION,
        global: Some(mounted.managed().global_state()),
    };
    let config = mounted.managed().config().file;
    let mut seed = mounted.managed().seed();
    mounted
        .with_write(|io, rcache, pcache, _lookahead, registry| {
            mutation::rename_tracked(
                registry,
                &ns,
                io,
                pcache,
                rcache,
                b"/dir/data",
                b"/dir/renamed",
                config,
                &mut seed,
                || Err(Error::NoSpace),
            )?;
            Ok(())
        })
        .unwrap();
    b.seek(0, SeekFrom::Start).unwrap();
    b.write(b"old").unwrap();
    mounted
        .sync_buffered_file::<6>(
            &mut b,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    assert!(mounted.stat(b"/dir/data").is_err());
    assert_eq!(mounted.stat(b"/dir/renamed").unwrap().size, 6);
    let mut renamed_reader_cache = [0; 64];
    {
        let mut reader = mounted
            .open_file(b"/dir/renamed", &mut renamed_reader_cache)
            .unwrap();
        let mut actual = [0; 6];
        assert_eq!(reader.read(&mut actual), Ok(6));
        assert_eq!(&actual, b"oldcle");
    }
    let ns = Namespace {
        root: mounted.managed().root().pair,
        disk_version: DISK_VERSION,
        global: Some(mounted.managed().global_state()),
    };
    let mut seed = mounted.managed().seed();
    mounted
        .with_write(|io, rcache, pcache, _lookahead, registry| {
            mutation::remove_tracked(
                registry,
                &ns,
                io,
                pcache,
                rcache,
                b"/dir/renamed",
                config,
                &mut seed,
                || Err(Error::NoSpace),
            )?;
            Ok(())
        })
        .unwrap();
    a.write(b"unlinked").unwrap();
    mounted
        .close_buffered_file::<6>(
            &mut a,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    mounted
        .close_buffered_file::<6>(
            &mut b,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    assert_eq!(mounted.open_file_count(), Ok(0));
    assert_eq!(a.write(b"closed"), Err(Error::BadFile));
    assert!(mounted.stat(b"/dir/renamed").is_err());
}

#[test]
fn buffered_mounted_create_updates_other_handles_and_close_publishes() {
    use littlefs_rust::c_port::{
        allocator::{RegisteredTraversalScratch, TraversalPair},
        file_handle::{OpenFlags, SeekFrom},
        open_files::{FileSlot, ReservationSlot},
    };
    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 3];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        45,
    )
    .unwrap();
    let mut cache_a = [0; 64];
    let mut cache_b = [0; 64];
    let mut cache_c = [0; 64];
    let mut data_a = [0; 128];
    let mut data_b = [0; 128];
    let mut data_c = [0; 128];
    let mut a = mounted
        .open_buffered_file(
            b"/dir/data",
            OpenFlags::RDWR,
            &mut data_a,
            &mut cache_a,
            &mut [],
        )
        .unwrap();
    let mut b = mounted
        .open_buffered_file(
            b"/dir/aaa",
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL | OpenFlags::APPEND,
            &mut data_b,
            &mut cache_b,
            &mut [],
        )
        .unwrap();
    assert!(matches!(
        mounted.open_buffered_file(
            b"/dir/aaa",
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL,
            &mut data_c,
            &mut cache_c,
            &mut []
        ),
        Err(Error::AlreadyExists)
    ));
    b.write(b"a").unwrap();
    b.seek(0, SeekFrom::Start).unwrap();
    b.write(b"b").unwrap();
    assert_eq!(mounted.stat(b"/dir/aaa").unwrap().size, 0);
    a.rewind();
    a.write(b"xyz").unwrap();
    let mut reserved = [0; 16];
    let mut bitmap = [0; 2];
    let mut pairs = [TraversalPair::default(); 16];
    mounted
        .close_buffered_file::<6>(
            &mut a,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    mounted
        .close_buffered_file::<6>(
            &mut b,
            &mut [0; 64],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    assert_eq!(mounted.stat(b"/dir/aaa").unwrap().size, 2);
    let mut reader_cache = [0; 64];
    let mut reader = mounted.open_file(b"/dir/data", &mut reader_cache).unwrap();
    let mut actual = [0; 6];
    assert_eq!(reader.read(&mut actual), Ok(6));
    assert_eq!(&actual, b"xyzcle");
}

#[test]
fn managed_reads_keep_cursor_and_count_live_blocks_without_writes() {
    use littlefs_rust::c_port::{file_handle::SeekFrom, namespace::EntryKind};

    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let before = device.as_bytes().to_vec();
    let expected = admin::size(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    let mut mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(mounted.live_block_count(), Ok(expected));
    assert_eq!(mounted.prepare_lookahead(), Ok(()));
    assert_eq!(mounted.prepare_lookahead(), Ok(()));
    let info = mounted.stat(b"/dir/data").unwrap();
    assert_eq!(info.kind, EntryKind::File);
    assert_eq!(info.size, 6);
    assert!(matches!(mounted.open_file(b"/dir"), Err(Error::IsDir)));
    assert!(matches!(
        mounted.open_file(b"/missing"),
        Err(Error::NotFound)
    ));
    {
        let mut file = mounted.open_file(b"/dir/data").unwrap();
        assert_eq!(file.size(), 6);
        let mut out = [0; 4];
        assert_eq!(file.read(&mut out), Ok(4));
        assert_eq!(&out, b"orac");
        assert_eq!(file.tell(), 4);
        assert_eq!(file.seek(-2, SeekFrom::Current), Ok(2));
        assert_eq!(file.read(&mut out), Ok(4));
        assert_eq!(&out, b"acle");
        assert_eq!(file.seek(-7, SeekFrom::End), Err(Error::OutOfBounds));
        assert_eq!(file.tell(), 6);
        assert_eq!(file.seek(3, SeekFrom::End), Ok(9));
        assert_eq!(file.read(&mut out), Ok(0));
        assert_eq!(file.tell(), 9);
    }
    assert_eq!(mounted.live_block_count(), Ok(expected));
    assert_eq!(mounted.unmount().as_bytes(), before);
}

#[test]
fn managed_configured_read_open_preserves_missing_attribute_buffer() {
    use littlefs_rust::c_port::attributes::OpenAttribute;

    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let before = device.as_bytes().to_vec();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
    )
    .unwrap();
    let mut value = [9; 5];
    let mut attrs = [OpenAttribute {
        kind: 7,
        buffer: &mut value,
    }];
    {
        let mut file = mounted
            .open_file_with_attributes(b"/dir/data", &mut attrs)
            .unwrap();
        let mut contents = [0; 6];
        assert_eq!(file.read(&mut contents), Ok(6));
        assert_eq!(&contents, b"oracle");
    }
    assert_eq!(value, [9; 5]);
    assert_eq!(mounted.unmount().as_bytes(), before);
}

#[test]
fn tracked_mount_registers_and_closes_serialized_read_handles() {
    use littlefs_rust::c_port::open_files::{FileSlot, ReservationSlot};

    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let before = device.as_bytes().to_vec();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut first_cache = [0; 64];
    let mut second_cache = [0; 64];
    let mut files = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut mounted = lifecycle::mount_managed_tracked(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        1,
    )
    .unwrap();
    assert_eq!(mounted.open_file_count(), Ok(0));
    assert_eq!(mounted.stat(b"/dir/data").unwrap().size, 6);
    {
        let mut file = mounted.open_file(b"/dir/data", &mut first_cache).unwrap();
        let mut out = [0; 6];
        assert_eq!(file.read(&mut out), Ok(6));
        assert_eq!(&out, b"oracle");
    }
    assert_eq!(mounted.open_file_count(), Ok(0));
    {
        let file = mounted.open_file(b"/dir/data", &mut second_cache).unwrap();
        assert_eq!(file.size(), 6);
    }
    assert_eq!(mounted.open_file_count(), Ok(0));
    let device = match mounted.try_unmount() {
        Ok(device) => device,
        Err(_) => panic!("closed read handles must permit unmount"),
    };
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn tracked_mount_rejects_leaked_handles_and_invalid_incarnations() {
    use littlefs_rust::c_port::open_files::{FileSlot, ReservationSlot};

    let mut device = MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut file_cache = [0; 64];
    let mut second_cache = [0; 64];
    let mut files = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    assert!(matches!(
        lifecycle::mount_managed_tracked(
            &mut device,
            managed_options(),
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            0,
        ),
        Err(Error::InvalidConfig)
    ));
    let mut mounted = lifecycle::mount_managed_tracked(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        2,
    )
    .unwrap();
    let file = mounted.open_file(b"/dir/data", &mut file_cache).unwrap();
    std::mem::forget(file);
    assert_eq!(mounted.open_file_count(), Ok(1));
    assert!(matches!(
        mounted.open_file(b"/dir/data", &mut second_cache),
        Err(Error::NoMemory)
    ));
    assert_eq!(mounted.open_file_count(), Ok(1));
    let mounted = match mounted.try_unmount() {
        Ok(_) => panic!("leaked handle must prevent unmount"),
        Err(mounted) => mounted,
    };
    assert_eq!(mounted.open_file_count(), Ok(1));
    drop(mounted);
    assert!(matches!(
        lifecycle::mount_managed_tracked(
            &mut device,
            managed_options(),
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            3,
        ),
        Err(Error::InvalidConfig)
    ));
}

#[test]
fn managed_lookahead_scan_failure_requires_remount() {
    use std::{cell::Cell, rc::Rc};

    struct FaultyRead {
        inner: MemoryBlockDevice,
        fail: Rc<Cell<bool>>,
    }
    impl BlockDevice for FaultyRead {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<(), Error> {
            if self.fail.get() {
                Err(Error::Io)
            } else {
                self.inner.read(block, off, out)
            }
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            panic!("managed operations must not program")
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            panic!("managed operations must not erase")
        }
    }

    let fail = Rc::new(Cell::new(false));
    let mut device = FaultyRead {
        inner: MemoryBlockDevice::from_bytes(CFG, include_bytes!("c_v2_9_3.img")).unwrap(),
        fail: fail.clone(),
    };
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    let mut mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    fail.set(true);
    assert_eq!(mounted.prepare_lookahead(), Err(Error::Io));
    fail.set(false);
    assert_eq!(mounted.prepare_lookahead(), Err(Error::Corrupt));
    assert!(mounted.stat(b"/dir/data").is_ok());
    {
        let mut file = mounted.open_file(b"/dir/data").unwrap();
        let mut out = [0; 6];
        fail.set(true);
        assert_eq!(file.read(&mut out), Err(Error::Io));
        assert_eq!(file.tell(), 0);
        fail.set(false);
        assert_eq!(file.read(&mut out), Ok(6));
        assert_eq!(&out, b"oracle");
    }
    mounted.unmount();
    let mut mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(mounted.prepare_lookahead(), Ok(()));
}

#[test]
fn failed_mount_reads_can_retry_with_the_same_working_buffers() {
    use std::cell::Cell;

    struct FaultyRead {
        inner: MemoryBlockDevice,
        calls: Cell<usize>,
        fail_at: Cell<usize>,
    }
    impl BlockDevice for FaultyRead {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<(), Error> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            if call == self.fail_at.get() {
                out.fill(0x5a);
                return Err(Error::Io);
            }
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            panic!("mount must not program")
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            panic!("mount must not erase")
        }
        fn sync(&mut self) -> Result<(), Error> {
            panic!("mount and unmount must not sync")
        }
    }

    let image = include_bytes!("c_v2_9_3.img");
    let mut device = FaultyRead {
        inner: MemoryBlockDevice::from_bytes(CFG, image).unwrap(),
        calls: Cell::new(0),
        fail_at: Cell::new(usize::MAX),
    };
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap()
    .unmount();
    let mount_reads = device.calls.get();
    assert!(mount_reads > 0);

    for fail_at in 0..mount_reads {
        device.calls.set(0);
        device.fail_at.set(fail_at);
        assert!(matches!(
            lifecycle::mount_managed(
                &mut device,
                managed_options(),
                &mut read,
                &mut program,
                &mut bitmap,
            ),
            Err(Error::Io)
        ));
        device.fail_at.set(usize::MAX);
        let mut mounted = lifecycle::mount_managed(
            &mut device,
            managed_options(),
            &mut read,
            &mut program,
            &mut bitmap,
        )
        .unwrap();
        let mut file = mounted.open_file(b"/dir/data").unwrap();
        let mut out = [0; 6];
        assert_eq!(file.read(&mut out), Ok(6));
        assert_eq!(&out, b"oracle");
        drop(file);
        mounted.unmount();
        assert_eq!(device.inner.as_bytes(), image);
    }
}

#[test]
fn formats_remounts_and_recovers_one_damaged_half() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.root.pair, [0, 1]);
    mounted.unmount();

    let mut bytes = device.as_bytes().to_vec();
    bytes[8] ^= 1;
    let mut damaged = MemoryBlockDevice::from_bytes(CFG, &bytes).unwrap();
    let mounted = lifecycle::mount(&mut damaged, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.root.pair, [1, 0]);
    mounted.unmount();
    bytes[CFG.block_size + 8] ^= 1;
    let mut damaged = MemoryBlockDevice::from_bytes(CFG, &bytes).unwrap();
    assert_eq!(mount_result(&mut damaged, options()), Err(Error::Corrupt));
}

#[test]
fn zero_version_defaults_for_format_mount_and_recovery() {
    let mut defaults = options();
    defaults.disk_version = 0;
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, defaults, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(
        lifecycle::mount(&mut device, defaults, &mut [0; 64], &mut [0; 64])
            .unwrap()
            .superblock
            .version,
        DISK_VERSION
    );
    let mut old = options();
    old.disk_version = 0x0002_0000;
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    assert!(
        !lifecycle::mount(&mut device, old, &mut [0; 64], &mut [0; 64])
            .unwrap()
            .needs_superblock_upgrade
    );
    assert!(
        lifecycle::mount(&mut device, defaults, &mut [0; 64], &mut [0; 64])
            .unwrap()
            .needs_superblock_upgrade
    );
    admin::mkconsistent(&mut device, defaults, &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, defaults, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.version, DISK_VERSION);
    assert!(!mounted.needs_superblock_upgrade);
    mounted.unmount();
    assert!(matches!(
        lifecycle::mount(&mut device, old, &mut [0; 64], &mut [0; 64]),
        Err(Error::InvalidConfig)
    ));
}

#[test]
fn validates_versions_geometry_limits_and_reformat() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    assert_eq!(mount_result(&mut device, options()), Err(Error::Corrupt));
    let mut old = options();
    old.disk_version = 0x0002_0000;
    old.limits.name_max = 42;
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert!(mounted.needs_superblock_upgrade);
    assert_eq!(mounted.limits.name_max, 42);
    mounted.unmount();
    let mut too_small = options();
    too_small.limits.name_max = 41;
    assert_eq!(
        mount_result(&mut device, too_small),
        Err(Error::InvalidConfig)
    );
    let mut invalid = options();
    invalid.disk_version = 0x0002_0002;
    assert_eq!(
        lifecycle::format(&mut device, invalid, &mut [0; 64], &mut [0; 64]),
        Err(Error::InvalidConfig)
    );
    invalid = options();
    invalid.geometry.read_size = 3;
    assert_eq!(
        mount_result(&mut device, invalid),
        Err(Error::InvalidConfig)
    );
    assert_eq!(
        lifecycle::format(&mut device, options(), &mut [0; 32], &mut [0; 64]),
        Err(Error::InvalidConfig)
    );
    // Reformat replaces both old copies, including the older version.
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert!(!mounted.needs_superblock_upgrade);
    assert_eq!(mounted.limits.name_max, NAME_MAX);
    mounted.unmount();
    assert_eq!(mount_result(&mut device, old), Err(Error::InvalidConfig));
}

fn write_metadata(device: &mut MemoryBlockDevice, block: u32, attrs: &[(u32, &[u8])]) {
    let mut rb = [0; 64];
    let mut pb = [0; 64];
    let mut rc = Cache::new(&mut rb);
    let mut pc = Cache::new(&mut pb);
    let mut io = BlockIo::new(device, options().geometry).unwrap();
    let mut commit = Commit::new_block(&mut io, &mut pc, &mut rc, block, 10, None).unwrap();
    for (tag, data) in attrs {
        commit
            .attr(&mut io, &mut pc, &mut rc, *tag, Source::Memory(data))
            .unwrap();
    }
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
}

#[test]
fn detects_missing_superblock_and_tail_cycles() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    write_metadata(&mut device, 0, &[]);
    assert_eq!(mount_result(&mut device, options()), Err(Error::Corrupt));
    let mut tail = [0u8; 8];
    tail[4..].copy_from_slice(&1u32.to_le_bytes());
    write_metadata(
        &mut device,
        0,
        &[((0x600 << 20) | (0x3ff << 10) | 8, &tail)],
    );
    assert_eq!(mount_result(&mut device, options()), Err(Error::Corrupt));
}

#[test]
fn autodetect_rejects_tail_pairs_outside_the_discovered_count() {
    let physical = Config {
        block_size: 512,
        block_count: 32,
    };
    let mut device = MemoryBlockDevice::new_erased(physical).unwrap();
    let mut tail = [0; 8];
    tail[..4].copy_from_slice(&16u32.to_le_bytes());
    tail[4..].copy_from_slice(&17u32.to_le_bytes());
    let mut superblock = [0; 24];
    for (chunk, value) in
        superblock
            .chunks_exact_mut(4)
            .zip([DISK_VERSION, 512, 16, NAME_MAX, FILE_MAX, ATTR_MAX])
    {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    let attrs: [(u32, &[u8]); 3] = [
        (0x401 << 20, &[]),
        ((0x0ff << 20) | 8, b"littlefs"),
        ((0x201 << 20) | 24, &superblock),
    ];
    let tail_tag = (0x600 << 20) | (0x3ff << 10) | 8;
    for root_contains_superblock in [true, false] {
        if root_contains_superblock {
            write_metadata(
                &mut device,
                0,
                &[attrs[0], attrs[1], attrs[2], (tail_tag, &tail)],
            );
            write_metadata(&mut device, 16, &[]);
        } else {
            write_metadata(&mut device, 0, &[(tail_tag, &tail)]);
            write_metadata(&mut device, 16, &attrs);
        }
        assert!(matches!(
            lifecycle::mount_with_block_count(
                &mut device,
                options(),
                0,
                &mut [0; 64],
                &mut [0; 64]
            ),
            Err(Error::Corrupt)
        ));
    }
}

#[test]
fn format_replaces_preexisting_high_revision_metadata() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    write_metadata(&mut device, 0, &[]);
    write_metadata(&mut device, 1, &[]);
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.root.revision, 2);
}

#[test]
#[ignore = "requires LITTLEFS_C_ORACLE; see README.md"]
fn c_oracle_accepts_rust_formatted_image() {
    let oracle = std::env::var_os("LITTLEFS_C_ORACLE")
        .expect("set LITTLEFS_C_ORACLE to the compiled tests/c_oracle.c executable");
    for version in [0x0002_0000, DISK_VERSION] {
        let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
        let mut opts = options();
        opts.disk_version = version;
        lifecycle::format(&mut device, opts, &mut [0; 64], &mut [0; 64]).unwrap();
        use std::io::Write;
        let path = format!("lifecycle-oracle-test-{}.img", std::process::id());
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.write_all(device.as_bytes()).unwrap();
        drop(file);
        let status = std::process::Command::new(&oracle)
            .arg("check")
            .arg(&path)
            .status()
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(status.success(), "C oracle exited with {status}");
    }
}

#[test]
fn rejects_mismatched_on_disk_geometry() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let different_count = Config {
        block_count: 17,
        ..CFG
    };
    let mut data = device.as_bytes().to_vec();
    data.extend_from_slice(&[0xff; 512]);
    let mut device = MemoryBlockDevice::from_bytes(different_count, &data).unwrap();
    assert_eq!(
        mount_result(&mut device, options()),
        Err(Error::InvalidConfig)
    );
}

#[test]
fn rejects_unsupported_superblocks() {
    let make_superblock = |version: u32, name_max: u32| {
        [version, 512, 16, name_max, FILE_MAX, ATTR_MAX]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>()
    };
    for (version, name_max) in [
        (0x0003_0000, NAME_MAX),
        (0x0002_0002, NAME_MAX),
        (DISK_VERSION, NAME_MAX + 1),
    ] {
        let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
        let sb = make_superblock(version, name_max);
        write_metadata(
            &mut device,
            0,
            &[
                ((0x401 << 20), &[]),
                ((0x0ff << 20) | 8, b"littlefs"),
                ((0x201 << 20) | 24, &sb),
            ],
        );
        assert_eq!(
            mount_result(&mut device, options()),
            Err(Error::InvalidConfig)
        );
    }
}

#[test]
fn mount_reports_pending_global_state() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut rb = [0; 64];
    let mut pb = [0; 64];
    let mut rc = Cache::new(&mut rb);
    let mut pc = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, options().geometry).unwrap();
    let dir =
        littlefs_rust::c_port::metadata::fetch(&mut io, &mut rc, [0, 1], DISK_VERSION, &mut 0)
            .unwrap();
    let state = [1u32.to_le_bytes(), 3u32.to_le_bytes(), 4u32.to_le_bytes()].concat();
    let mut commit = Commit::append(&io, &pc, &dir, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            (0x7ff << 20) | (0x3ff << 10) | 12,
            Source::Memory(&state),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.global_state.tag, 1);
    assert_eq!(mounted.global_state.pair, [3, 4]);
    mounted.unmount();
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    let mut mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(mounted.global_state().orphan_count(), 1);
    assert_eq!(
        mounted.global_state().require_no_pending_state(),
        Err(Error::Unsupported)
    );
    assert_eq!(mounted.stat(b"/"), Err(Error::Unsupported));
    assert!(matches!(mounted.open_file(b"/"), Err(Error::Unsupported)));
    assert_eq!(mounted.live_block_count(), Err(Error::Unsupported));
    assert_eq!(mounted.prepare_lookahead(), Err(Error::Unsupported));
    mounted.unmount();
    let before = device.as_bytes().to_vec();
    assert_eq!(
        littlefs_rust::c_port::recovery::recover_move(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64]
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(
        admin::mkconsistent(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Err(Error::Unsupported)
    );
    assert_eq!(
        admin::size(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Ok(2)
    );
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            DISABLED,
            -1,
            &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
            &mut FilesystemTraversal::new(DISK_VERSION)
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(
        admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 16),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn move_recovery_accepts_selected_v20_but_not_unupgraded_default() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let before = device.as_bytes().to_vec();
    littlefs_rust::c_port::recovery::recover_move(
        &mut device,
        options(),
        &mut [0; 64],
        &mut [0; 64],
    )
    .unwrap();
    assert_eq!(device.as_bytes(), before);

    let mut old = options();
    old.disk_version = 0x0002_0000;
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let before = device.as_bytes().to_vec();
    assert_eq!(
        littlefs_rust::c_port::recovery::recover_move(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64]
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
    assert_eq!(
        littlefs_rust::c_port::recovery::recover_move(&mut device, old, &mut [0; 64], &mut [0; 64]),
        Ok(())
    );
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn upgrade_rejects_extension_tags_before_erasing() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    let mut old = options();
    old.disk_version = 0x0002_0000;
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let root = lifecycle::mount(&mut device, old, &mut [0; 64], &mut [0; 64])
        .unwrap()
        .root;
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, old.geometry).unwrap();
    let mut commit = Commit::append(&io, &pc, &root, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            (0x701 << 20) | 1,
            Source::Memory(b"x"),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, old.disk_version)
        .unwrap();
    drop(io);
    let before = device.as_bytes().to_vec();
    assert_eq!(
        admin::mkconsistent(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn administration_clean_upgrade_and_growth() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(
        admin::size(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Ok(2)
    );
    assert_eq!(
        admin::mkconsistent(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Ok(())
    );
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            0,
            -1,
            &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
            &mut FilesystemTraversal::new(DISK_VERSION)
        ),
        Ok(())
    );
    let mut bitmap = [0; 2];
    let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
    let mut traversal = FilesystemTraversal::new(DISK_VERSION);
    admin::gc(
        &mut device,
        options(),
        &mut [0; 64],
        &mut [0; 64],
        DISABLED,
        -1,
        &mut lookahead,
        &mut traversal,
    )
    .unwrap();
    let root = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64])
        .unwrap()
        .root;
    let mut io = BlockIo::new(&mut device, options().geometry).unwrap();
    let mut read = [0; 64];
    let mut cache = Cache::new(&mut read);
    let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
    assert_eq!(allocator.allocate(&mut io, &mut cache, &root), Ok(2));
    let mut bytes = device.as_bytes().to_vec();
    bytes.extend_from_slice(&[0xff; 512 * 4]);
    let larger = Config {
        block_count: 20,
        ..CFG
    };
    let mut device = MemoryBlockDevice::from_bytes(larger, &bytes).unwrap();
    assert_eq!(
        admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 19),
        Err(Error::InvalidConfig)
    );
    admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 20).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.block_count, 20);
    mounted.unmount();
    assert_eq!(
        admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 20),
        Ok(())
    );
    assert_eq!(
        admin::size(&mut device, options(), &mut [0; 64], &mut [0; 64]),
        Ok(2)
    );

    let mut old = options();
    old.disk_version = 0x0002_0000;
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let before = device.as_bytes().to_vec();
    assert_eq!(
        admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 16),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
    admin::mkconsistent(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.version, DISK_VERSION);
    assert!(!mounted.needs_superblock_upgrade);
}

#[test]
fn grow_compacts_a_full_root() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut rcache = Cache::new(&mut read);
    let mut pcache = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, options().geometry).unwrap();
    loop {
        let dir = littlefs_rust::c_port::metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            DISK_VERSION,
            &mut 0,
        )
        .unwrap();
        if !dir.erased || dir.offset + 20 + 28 > CFG.block_size {
            break;
        }

        let mut commit = Commit::append(&io, &pcache, &dir, None).unwrap();
        commit
            .attr(
                &mut io,
                &mut pcache,
                &mut rcache,
                0x300 << 20,
                Source::Memory(&[]),
            )
            .unwrap();
        commit
            .finish(&mut io, &mut pcache, &mut rcache, DISK_VERSION)
            .unwrap();
    }
    let mut bytes = device.as_bytes().to_vec();
    bytes.extend_from_slice(&[0xff; 512 * 4]);
    let mut device = MemoryBlockDevice::from_bytes(
        Config {
            block_count: 20,
            ..CFG
        },
        &bytes,
    )
    .unwrap();
    admin::grow(&mut device, options(), &mut [0; 64], &mut [0; 64], 20).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.block_count, 20);
}

#[test]
fn gc_thresholds_and_local_move_share() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, options().geometry).unwrap();
    let mut dir =
        littlefs_rust::c_port::metadata::fetch(&mut io, &mut rc, [0, 1], DISK_VERSION, &mut 0)
            .unwrap();
    let mut commit = Commit::append(&io, &pc, &dir, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            (0x7ff << 20) | (0x3ff << 10) | 12,
            Source::Memory(&[0; 12]),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
    loop {
        dir =
            littlefs_rust::c_port::metadata::fetch(&mut io, &mut rc, [0, 1], DISK_VERSION, &mut 0)
                .unwrap();
        if dir.offset > 256 {
            break;
        }
        Commit::append(&io, &pc, &dir, None)
            .unwrap()
            .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
            .unwrap();
    }
    drop(io);
    let before = device.as_bytes().to_vec();
    for (threshold, expected) in [(255, Err(Error::InvalidConfig)), (512, Ok(()))] {
        assert_eq!(
            admin::gc(
                &mut device,
                options(),
                &mut [0; 64],
                &mut [0; 64],
                threshold,
                -1,
                &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
                &mut FilesystemTraversal::new(DISK_VERSION),
            ),
            expected
        );
        assert_eq!(device.as_bytes(), before);
    }
    // A pair due for wear relocation is left for a mounted write.
    assert_eq!(dir.revision, 2);
    admin::gc(
        &mut device,
        options(),
        &mut [0; 64],
        &mut [0; 64],
        256,
        2,
        &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
        &mut FilesystemTraversal::new(DISK_VERSION),
    )
    .unwrap();
    assert_eq!(device.as_bytes(), before);
    admin::gc(
        &mut device,
        options(),
        &mut [0; 64],
        &mut [0; 64],
        256,
        -1,
        &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
        &mut FilesystemTraversal::new(DISK_VERSION),
    )
    .unwrap();
    assert_ne!(device.as_bytes(), before);
    assert_eq!(
        lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64])
            .unwrap()
            .global_state,
        Default::default()
    );
}

#[test]
fn gc_compacts_v20_local_move_share() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    let mut old_options = options();
    old_options.disk_version = 0x0002_0000;
    lifecycle::format(&mut device, old_options, &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, old_options.geometry).unwrap();
    let dir = littlefs_rust::c_port::metadata::fetch(
        &mut io,
        &mut rc,
        [0, 1],
        old_options.disk_version,
        &mut 0,
    )
    .unwrap();
    let mut commit = Commit::append(&io, &pc, &dir, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            (0x7ff << 20) | (0x3ff << 10) | 12,
            Source::Memory(&[0; 12]),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, old_options.disk_version)
        .unwrap();
    loop {
        let dir = littlefs_rust::c_port::metadata::fetch(
            &mut io,
            &mut rc,
            [0, 1],
            old_options.disk_version,
            &mut 0,
        )
        .unwrap();
        if dir.offset > 256 {
            break;
        }
        Commit::append(&io, &pc, &dir, None)
            .unwrap()
            .finish(&mut io, &mut pc, &mut rc, old_options.disk_version)
            .unwrap();
    }
    drop(io);
    let before = device.as_bytes().to_vec();
    assert_eq!(
        admin::gc(
            &mut device,
            old_options,
            &mut [0; 64],
            &mut [0; 64],
            256,
            -1,
            &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
            &mut FilesystemTraversal::new(old_options.disk_version),
        ),
        Ok(())
    );
    assert_ne!(device.as_bytes(), before);
    assert_eq!(
        lifecycle::mount(&mut device, old_options, &mut [0; 64], &mut [0; 64])
            .unwrap()
            .global_state,
        Default::default()
    );
}

#[test]
fn gc_rejects_extensions_before_compacting_local_move_share() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, options().geometry).unwrap();
    let dir =
        littlefs_rust::c_port::metadata::fetch(&mut io, &mut rc, [0, 1], DISK_VERSION, &mut 0)
            .unwrap();
    let mut commit = Commit::append(&io, &pc, &dir, None).unwrap();
    for (tag, data) in [
        ((0x7ff << 20) | (0x3ff << 10) | 12, &[0; 12][..]),
        ((0x701 << 20) | 1, &b"x"[..]),
    ] {
        commit
            .attr(&mut io, &mut pc, &mut rc, tag, Source::Memory(data))
            .unwrap();
    }
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
    loop {
        let dir =
            littlefs_rust::c_port::metadata::fetch(&mut io, &mut rc, [0, 1], DISK_VERSION, &mut 0)
                .unwrap();
        if dir.offset > 256 {
            break;
        }
        Commit::append(&io, &pc, &dir, None)
            .unwrap()
            .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
            .unwrap();
    }
    drop(io);
    let before = device.as_bytes().to_vec();
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            256,
            -1,
            &mut Lookahead::new(16, 0, &mut [0; 2]).unwrap(),
            &mut FilesystemTraversal::new(DISK_VERSION),
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn gc_scan_errors_poison_lookahead_until_discarded() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    let mut bitmap = [0; 2];
    let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
    let mut failing = |_: &mut BlockIo<'_, MemoryBlockDevice>,
                       _: &mut Cache<'_>,
                       _: &littlefs_rust::c_port::metadata::Directory,
                       _: &mut dyn FnMut(u32) -> Result<(), Error>|
     -> Result<(), Error> { Err(Error::Io) };
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            DISABLED,
            -1,
            &mut lookahead,
            &mut failing
        ),
        Err(Error::Io)
    );
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            DISABLED,
            -1,
            &mut lookahead,
            &mut FilesystemTraversal::new(DISK_VERSION)
        ),
        Err(Error::Corrupt)
    );
    lookahead.drop_window();
    assert_eq!(
        admin::gc(
            &mut device,
            options(),
            &mut [0; 64],
            &mut [0; 64],
            DISABLED,
            -1,
            &mut lookahead,
            &mut FilesystemTraversal::new(DISK_VERSION)
        ),
        Ok(())
    );
}

#[test]
fn propagates_device_errors() {
    struct Faulty;
    impl BlockDevice for Faulty {
        fn config(&self) -> Config {
            CFG
        }
        fn read(&self, _: u32, _: usize, _: &mut [u8]) -> Result<(), Error> {
            Err(Error::Io)
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            Err(Error::Io)
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            Err(Error::Io)
        }
    }
    assert_eq!(
        lifecycle::mount(&mut Faulty, options(), &mut [0; 64], &mut [0; 64]).err(),
        Some(Error::Io)
    );
    assert_eq!(
        lifecycle::format(&mut Faulty, options(), &mut [0; 64], &mut [0; 64]),
        Err(Error::Io)
    );
}

#[test]
fn respects_device_alignment_and_unmount_does_not_sync() {
    struct Aligned {
        device: MemoryBlockDevice,
        syncs: usize,
    }
    impl BlockDevice for Aligned {
        fn config(&self) -> Config {
            self.device.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<(), Error> {
            assert_eq!(off % 16, 0);
            assert_eq!(out.len() % 16, 0);
            self.device.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<(), Error> {
            assert_eq!(off % 16, 0);
            assert_eq!(data.len() % 16, 0);
            self.device.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> Result<(), Error> {
            self.device.erase(block)
        }
        fn sync(&mut self) -> Result<(), Error> {
            self.syncs += 1;
            Ok(())
        }
    }
    let mut device = Aligned {
        device: MemoryBlockDevice::new_erased(CFG).unwrap(),
        syncs: 0,
    };
    lifecycle::format(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert!(device.syncs >= 2);
    let before = device.syncs;
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.unmount().syncs, before);
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut bitmap = [0; 8];
    let mounted = lifecycle::mount_managed(
        &mut device,
        managed_options(),
        &mut read,
        &mut program,
        &mut bitmap,
    )
    .unwrap();
    assert_eq!(mounted.unmount().syncs, before);
}

#[test]
fn autodetected_allocation_traversal_and_growth_stay_within_old_geometry() {
    use littlefs_rust::c_port::allocator::BlockTraversal;
    struct Tracked {
        inner: MemoryBlockDevice,
        writes: Vec<u32>,
    }
    impl BlockDevice for Tracked {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, b: u32, o: usize, out: &mut [u8]) -> Result<(), Error> {
            self.inner.read(b, o, out)
        }
        fn prog(&mut self, b: u32, o: usize, data: &[u8]) -> Result<(), Error> {
            self.writes.push(b);
            self.inner.prog(b, o, data)
        }
        fn erase(&mut self, b: u32) -> Result<(), Error> {
            self.writes.push(b);
            self.inner.erase(b)
        }
        fn sync(&mut self) -> Result<(), Error> {
            self.inner.sync()
        }
    }
    let mut image = include_bytes!("c_v2_9_3.img").to_vec();
    image.extend_from_slice(&[0xa5; 512 * 16]);
    let mut device = Tracked {
        inner: MemoryBlockDevice::from_bytes(
            Config {
                block_count: 32,
                ..CFG
            },
            &image,
        )
        .unwrap(),
        writes: Vec::new(),
    };
    let mut read = [0; 64];
    let mut prog = [0; 64];
    {
        let mut mounted =
            lifecycle::mount_with_block_count(&mut device, options(), 0, &mut read, &mut prog)
                .unwrap();
        let root = mounted.root;
        // Public superblock metadata must not change the validated boundary.
        mounted.superblock.block_count = 32;
        let mut bounded = mounted.unmount_bounded();
        assert_eq!(bounded.config().block_count, 16);
        assert_eq!(bounded.erase(16), Err(Error::OutOfBounds));
        let mut io = BlockIo::new(&mut bounded, options().geometry).unwrap();
        let mut cache = Cache::new(&mut read);
        let mut traversal = FilesystemTraversal::new(DISK_VERSION);
        let mut seen = Vec::new();
        traversal
            .traverse(&mut io, &mut cache, &root, &mut |block| {
                assert!(block < 16);
                seen.push(block);
                Ok(())
            })
            .unwrap();
        assert!(!seen.is_empty());
        let mut bitmap = [0; 2];
        let mut lookahead = Lookahead::new(16, 0, &mut bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, traversal);
        let mut allocated = Vec::new();
        loop {
            match allocator.allocate(&mut io, &mut cache, &root) {
                Ok(block) => {
                    assert!(block < 16);
                    allocated.push(block);
                }
                Err(Error::NoSpace) => break,
                other => panic!("unexpected allocation result: {other:?}"),
            }
        }
        assert!(!allocated.is_empty());
        drop(io);
        for block in allocated {
            bounded.erase(block).unwrap();
        }
    }
    assert!(device.writes.iter().all(|&b| b < 16));
    device.writes.clear();
    admin::grow(&mut device, options(), &mut read, &mut prog, 32).unwrap();
    assert!(!device.writes.is_empty());
    assert!(device.writes.iter().all(|&b| b < 16));
    assert_eq!(&device.inner.as_bytes()[16 * 512..], &image[16 * 512..]);
    assert_eq!(
        lifecycle::mount(&mut device, options(), &mut read, &mut prog)
            .unwrap()
            .superblock
            .block_count,
        32
    );
}

#[test]
fn superblock_upgrade_respects_detected_filesystem_boundary() {
    use littlefs_rust::c_port::recovery;
    let mut old = options();
    old.disk_version = 0x0002_0000;
    let mut small = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut small, old, &mut [0; 64], &mut [0; 64]).unwrap();
    let mut image = small.as_bytes().to_vec();
    image.extend_from_slice(&[0xa5; 16 * 512]);
    let mut device = MemoryBlockDevice::from_bytes(
        Config {
            block_count: 32,
            ..CFG
        },
        &image,
    )
    .unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    assert_eq!(
        recovery::upgrade_superblock(&mut device, options(), &mut read, &mut prog),
        Err(Error::InvalidConfig)
    );
    assert_eq!(device.as_bytes(), image);
    {
        let mounted =
            lifecycle::mount_with_block_count(&mut device, options(), 0, &mut read, &mut prog)
                .unwrap();
        let mut bounded = mounted.unmount_bounded();
        recovery::upgrade_superblock(&mut bounded, options(), &mut read, &mut prog).unwrap();
        assert_eq!(
            lifecycle::mount(&mut bounded, options(), &mut read, &mut prog)
                .unwrap()
                .superblock
                .version,
            DISK_VERSION
        );
    }
    assert_eq!(&device.as_bytes()[16 * 512..], &image[16 * 512..]);
}
