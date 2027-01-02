#![cfg(feature = "c-oracle")]

use std::cell::Cell;
use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin,
        allocator::{
            BlockAllocator, BlockTraversal, FilesystemTraversal, Lookahead, LookaheadAllocator,
            RecoveryFilesystemTraversal, RegisteredTraversalScratch, TraversalPair,
            allocate_registered,
        },
        attributes,
        commit::{Commit, Source},
        config::DISABLED,
        file::{
            File, FileConfig, commit_tail_and_state, drop_empty_segment,
            relocate_child_in_parent_tail, relocate_child_with_predecessor, relocate_hard_tail,
            split_directory,
        },
        file_handle::{
            DirectFileHandle, FileHandle, HandleTracker, OpenFlags, ReadFileHandle, SeekFrom,
        },
        lifecycle::{self, Limits, Options},
        metadata::{self, GlobalState},
        mutation,
        namespace::Namespace,
        open_files::{Chain, FileSlot, Identity, Registry, ReservationSlot},
        recovery,
    },
};

const CONFIG: Config = Config {
    block_size: 512,
    block_count: 64,
};
const GEOMETRY: Geometry = Geometry {
    read_size: 16,
    prog_size: 16,
    cache_size: 128,
};
const FILE_CONFIG: FileConfig = FileConfig {
    disk_version: 0x0002_0001,
    file_max: i32::MAX as u32,
    name_max: 255,
    inline_max: 64,
    metadata_max: None,
    block_cycles: -1,
};

fn oracle(command: &str, name: Option<&str>, image: &[u8], data: &[u8]) -> Vec<u8> {
    oracle_args(
        command,
        name.into_iter().collect::<Vec<_>>().as_slice(),
        image,
        data,
    )
}

fn oracle_args(command: &str, args: &[&str], image: &[u8], data: &[u8]) -> Vec<u8> {
    let exe = std::env::var_os("LFS_C_ORACLE")
        .expect("set LFS_C_ORACLE to the compiled tests/c_oracle executable");
    let mut cmd = Command::new(exe);
    cmd.arg(command);
    cmd.args(args);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(image).unwrap();
    input.write_all(data).unwrap();
    drop(input);
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "C oracle {args:?} failed: {}, stderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

#[test]
fn c_reads_concurrent_buffered_mounted_file_and_attributes() {
    let original = vec![0x34; 400];
    let image = c_write(&c_format(), &original);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        112,
    )
    .unwrap();
    let mut cache_a = [0; 128];
    let mut cache_b = [0; 128];
    let mut data_a = [0; 512];
    let mut data_b = [0; 512];
    let mut value = *b"two";
    let mut attrs = [attributes::OpenAttribute {
        kind: 7,
        buffer: &mut value,
    }];
    let mut writer = mounted
        .open_buffered_file(
            b"/record",
            OpenFlags::RDWR,
            &mut data_a,
            &mut cache_a,
            &mut attrs,
        )
        .unwrap();
    let mut reader = mounted
        .open_buffered_file(
            b"/record",
            OpenFlags::RDONLY,
            &mut data_b,
            &mut cache_b,
            &mut [],
        )
        .unwrap();
    writer.seek(150, SeekFrom::Start).unwrap();
    writer.write(b"patched").unwrap();
    let mut expected = original.clone();
    expected[150..157].copy_from_slice(b"patched");
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mounted
        .close_buffered_file::<4>(
            &mut writer,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    let mut snapshot = [0; 400];
    assert_eq!(reader.read(&mut snapshot), Ok(400));
    assert_eq!(snapshot.as_slice(), original);
    mounted
        .close_buffered_file::<4>(
            &mut reader,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(c_read(device.as_bytes()), expected);
    assert_eq!(
        oracle("getattr", Some("record"), device.as_bytes(), &[]),
        b"two"
    );
}

#[test]
fn legacy_buffered_handles_follow_tracked_rename_and_remove() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        114,
    )
    .unwrap();
    let root = mounted.managed().root();
    let config = mounted.managed().config().file;
    let global = mounted.managed().global_state();
    let mut first_dir = root;
    let mut second_dir = root;
    let mut first_tracker = HandleTracker::new();
    let mut second_tracker = HandleTracker::new();
    let mut first_buffer = [0; 64];
    let mut second_buffer = [0; 64];
    let mut first = mounted
        .with_write(|io, rcache, pcache, _, _| {
            FileHandle::open(
                &mut first_tracker,
                io,
                pcache,
                rcache,
                &mut first_dir,
                global,
                b"alpha",
                OpenFlags::RDWR,
                &mut first_buffer,
                &mut [0; 128],
                config,
                0,
                || Err(Error::NoSpace),
            )
        })
        .unwrap();
    let mut second = mounted
        .with_write(|io, rcache, pcache, _, _| {
            FileHandle::open(
                &mut second_tracker,
                io,
                pcache,
                rcache,
                &mut second_dir,
                global,
                b"zulu",
                OpenFlags::RDWR,
                &mut second_buffer,
                &mut [0; 128],
                config,
                0,
                || Err(Error::NoSpace),
            )
        })
        .unwrap();
    let mut first_cache = [0; 128];
    let mut second_cache = [0; 128];
    first
        .register_tracked(&mut mounted, &mut first_cache)
        .unwrap();
    second
        .register_tracked(&mut mounted, &mut second_cache)
        .unwrap();
    first.write(b"new!!").unwrap();
    second.write(b"lost").unwrap();
    mounted.rename_path(b"/alpha", b"/omega").unwrap();
    mounted.remove_path(b"/zulu").unwrap();
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    first
        .close_tracked::<4, _>(
            &mut mounted,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    second
        .close_tracked::<4, _>(
            &mut mounted,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("read", Some("omega"), device.as_bytes(), &[]),
        b"new!!"
    );
}

#[test]
fn legacy_direct_handles_follow_tracked_rename_and_remove() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let original = vec![0x34; 400];
    let image = oracle("write", Some("zulu"), &image, &original);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 3];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        115,
    )
    .unwrap();
    let root = mounted.managed().root();
    let config = mounted.managed().config().file;
    let global = mounted.managed().global_state();
    let mut first_dir = root;
    let mut second_dir = root;
    let reader_dir = root;
    let reader_tracker = HandleTracker::new();
    let mut first_tracker = HandleTracker::new();
    let mut second_tracker = HandleTracker::new();
    let mut first = mounted
        .with_write(|io, rcache, pcache, _, _| {
            DirectFileHandle::open(
                &mut first_tracker,
                io,
                pcache,
                rcache,
                &mut first_dir,
                global,
                b"alpha",
                OpenFlags::RDWR,
                &mut [0; 128],
                config,
                0,
                || Err(Error::NoSpace),
            )
        })
        .unwrap();
    let mut second = mounted
        .with_write(|io, rcache, pcache, _, _| {
            DirectFileHandle::open(
                &mut second_tracker,
                io,
                pcache,
                rcache,
                &mut second_dir,
                global,
                b"zulu",
                OpenFlags::RDWR,
                &mut [0; 128],
                config,
                0,
                || Err(Error::NoSpace),
            )
        })
        .unwrap();
    let mut reader = mounted
        .with_read(|io, rcache| {
            ReadFileHandle::open(
                &reader_tracker,
                io,
                rcache,
                &reader_dir,
                global,
                b"zulu",
                config,
            )
        })
        .unwrap();
    let mut first_cache = [0; 128];
    let mut second_cache = [0; 128];
    let mut reader_cache = [0; 128];
    first
        .register_tracked(&mut mounted, &mut first_cache)
        .unwrap();
    second
        .register_tracked(&mut mounted, &mut second_cache)
        .unwrap();
    reader
        .register_tracked(&mut mounted, &mut reader_cache)
        .unwrap();
    mounted.rename_path(b"/alpha", b"/omega").unwrap();
    mounted.remove_path(b"/zulu").unwrap();
    let mut snapshot = [0; 400];
    assert_eq!(second.read_tracked(&mut mounted, &mut snapshot), Ok(400));
    assert_eq!(snapshot.as_slice(), original);
    snapshot.fill(0);
    assert_eq!(reader.read_tracked(&mut mounted, &mut snapshot), Ok(400));
    assert_eq!(snapshot.as_slice(), original);
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    assert_eq!(
        first.write_tracked::<4, _>(&mut mounted, b"new!!", &mut scratch),
        Ok(5)
    );
    assert_eq!(first.tell(), 5);
    first.close_tracked(&mut mounted).unwrap();
    second.close_tracked(&mut mounted).unwrap();
    reader.close_tracked(&mut mounted).unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("read", Some("omega"), device.as_bytes(), &[]),
        b"new!!"
    );
}

#[test]
fn mounted_writer_syncs_after_tracked_split_and_relocation() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut directories = [littlefs_rust::c_port::open_files::DirectorySlot::empty()];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        113,
    )
    .unwrap();
    mounted.attach_directory_slots(&mut directories).unwrap();
    let directory = mounted.open_directory(b"/").unwrap();
    let mut name = [0; 32];
    for _ in 0..3 {
        mounted
            .read_directory_into(directory, &mut name)
            .unwrap()
            .unwrap();
    }
    let mut cache = [0; 128];
    let mut contents = [0; 64];
    let mut handle = mounted
        .open_buffered_file(
            b"/zulu",
            OpenFlags::RDWR,
            &mut contents,
            &mut cache,
            &mut [],
        )
        .unwrap();
    handle.write(b"new!").unwrap();
    let file_id = mounted
        .registry_mut()
        .identities()
        .unwrap()
        .next()
        .unwrap()
        .0;
    let root = mounted.managed().root();
    let config = mounted.managed().config().file;
    let global = mounted.managed().global_state();
    let (root, tail) = mounted
        .with_write(|io, rcache, pcache, _, registry| {
            for block in [32, 33, 34] {
                registry.reserve(file_id, block)?;
            }
            Ok(littlefs_rust::c_port::file::split_directory_tracked(
                registry,
                io,
                pcache,
                rcache,
                &root,
                global,
                2,
                [32, 33],
                config,
                0,
            )?
            .value)
        })
        .unwrap();
    mounted
        .with_write(|io, rcache, pcache, _, registry| {
            littlefs_rust::c_port::file::relocate_hard_tail_tracked(
                registry, io, pcache, rcache, &root, &tail, global, 34, config, 0,
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(
        mounted
            .read_directory_into(directory, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b"zulu"
    );
    mounted.seek_directory(directory, 2).unwrap();
    assert_eq!(
        mounted
            .read_directory_into(directory, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b"alpha"
    );
    assert_eq!(
        mounted
            .read_directory_into(directory, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b"zulu"
    );
    mounted.close_directory(directory).unwrap();
    mounted.registry_mut().published(file_id).unwrap();
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mounted
        .close_buffered_file::<4>(
            &mut handle,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("read", Some("zulu"), device.as_bytes(), &[]),
        b"new!"
    );
    assert_eq!(
        oracle("read", Some("alpha"), device.as_bytes(), &[]),
        b"first"
    );
}

fn automatic_nested_create<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let old_a = identity_for_path(&ns, &mut io, &mut rc, b"dir/entry-00");
    let old_z = identity_for_path(&ns, &mut io, &mut rc, b"dir/entry-09");
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut buffers = [[0; 128]; 2];
    let [a, z] = buffers.each_mut();
    let mut reservations = [const { ReservationSlot::empty() }; 4];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1)?;
    let a = registry.register(old_a, Cache::new(a))?;
    let z = registry.register(old_z, Cache::new(z))?;
    let mut window = [0; 8];
    let mut lookahead = Lookahead::new(64, 0, &mut window)?;
    let mut reserved = [0; 4];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 64];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let result = mutation::create_automatically::<4, _>(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"dir/zzzz-long-new-file-name-to-trigger-splitting",
        config,
        &mut 0,
        &mut lookahead,
        &mut registry,
        &mut scratch,
    );
    if let Err(error) = result {
        assert!(registry.is_poisoned());
        return Err(error);
    }
    let new_a = registry.identity(a)?.unwrap();
    let new_z = registry.identity(z)?.unwrap();
    assert_identity_equal(
        new_a,
        identity_for_path(&ns, &mut io, &mut rc, b"dir/entry-00"),
    );
    assert_identity_equal(
        new_z,
        identity_for_path(&ns, &mut io, &mut rc, b"dir/entry-09"),
    );
    assert!(
        new_a.pair != old_a.pair && new_a.pair != [old_a.pair[1], old_a.pair[0]],
        "wear relocation did not occur"
    );
    assert!(
        new_z.pair != new_a.pair && new_z.pair != [new_a.pair[1], new_a.pair[0]],
        "split did not occur"
    );
    Ok(())
}

#[test]
fn automatic_nested_create_relocates_then_splits_and_recovers_cuts() {
    let mut image = oracle("mkdir", Some("dir"), &c_format(), &[]);
    for i in 0..10 {
        image = oracle(
            "write",
            Some(&format!("dir/entry-{i:02}")),
            &image,
            b"value",
        );
    }
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"dir/entry-00", true).unwrap();
    let image = prepared.as_bytes();
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    automatic_nested_create(&mut complete).unwrap();
    assert_eq!(
        oracle(
            "read",
            Some("dir/zzzz-long-new-file-name-to-trigger-splitting"),
            complete.device.as_bytes(),
            &[]
        ),
        b""
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(automatic_nested_create(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("dir/entry-09"), &repaired, &[]),
                b"value",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("dir/entry-09"), failed.device.as_bytes(), &[]),
                b"value",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_automatic_create<D: BlockDevice>(
    device: &mut D,
    name: &[u8],
    append: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        117,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 32];
    let mut existing = mount.open_buffered_file(
        b"/entry-09",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    let mut created_cache = [0; 128];
    if append {
        let opened = mount.open_append_file(
            name,
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::APPEND,
            &mut created_cache,
        );
        let mut created = match opened {
            Ok(file) => file,
            Err(error) => {
                assert_eq!(mount.open_file_count(), Err(Error::Unsupported));
                return Err(error);
            }
        };
        mount.close_append_file(&mut created)?;
    } else {
        let mut created_data = [0; 32];
        let opened = mount.open_buffered_file(
            name,
            OpenFlags::RDWR | OpenFlags::CREATE,
            &mut created_data,
            &mut created_cache,
            &mut [],
        );
        let mut created = match opened {
            Ok(file) => file,
            Err(error) => {
                assert_eq!(mount.open_file_count(), Err(Error::Unsupported));
                return Err(error);
            }
        };
        let mut reserved = [0; 8];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        mount.close_buffered_file::<4>(
            &mut created,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )?;
    }
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert!(
        after.pair != before.pair && after.pair != [before.pair[1], before.pair[0]],
        "expected registered file to move to split tail"
    );
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut existing,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_file_creation_automatically_splits_and_recovers_cuts() {
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    for (name, append) in [("a-new", false), ("z-new", true)] {
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        mounted_automatic_create(&mut complete, name.as_bytes(), append).unwrap();
        assert_eq!(
            oracle("read", Some(name), complete.device.as_bytes(), &[]),
            b""
        );
        assert_eq!(
            oracle("read", Some("entry-09"), complete.device.as_bytes(), &[]),
            b"value"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(mounted_automatic_create(&mut failed, name.as_bytes(), append).is_err());
                assert_eq!(
                    oracle("read", Some("entry-09"), failed.device.as_bytes(), &[]),
                    b"value",
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn mounted_automatic_grow<D: BlockDevice>(
    device: &mut D,
    name: &[u8],
    data: &[u8],
    append: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        117,
    )?;
    let mut cache = [0; 128];
    if append {
        let mut file = mount.open_append_file(name, OpenFlags::RDWR, &mut cache)?;
        let mut reserved = [0; 8];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        mount.write_append_file::<4>(
            &mut file,
            data,
            &mut RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )?;
        mount.close_append_file(&mut file)?;
    } else {
        let mut contents = [0; 64];
        let mut file =
            mount.open_buffered_file(name, OpenFlags::RDWR, &mut contents, &mut cache, &mut [])?;
        file.write(data)?;
        let mut reserved = [0; 8];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        mount.close_buffered_file::<4>(
            &mut file,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )?;
    }
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_sync_splits_full_directory_and_recovers_cuts() {
    // Tail of the chain segment that holds `path`, the directory's first entry.
    let segment_tail = |device: &MemoryBlockDevice, path: &str| {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, device.as_bytes()).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let pair = identity_for_path(&ns, &mut io, &mut cache, path.as_bytes()).pair;
        metadata::fetch(&mut io, &mut cache, pair, FILE_CONFIG.disk_version, &mut 0)
            .unwrap()
            .tail
    };
    // 30 bytes stays inline, 60 bytes moves to a CTZ chain.
    for (dir, append, data) in [
        ("", false, [b'a'; 30].as_slice()),
        ("", true, &[b'b'; 60]),
        ("dir/", false, &[b'c'; 30]),
        ("dir/", true, &[b'd'; 60]),
    ] {
        let mut image = c_format();
        if !dir.is_empty() {
            image = oracle("mkdir", Some("dir"), &image, &[]);
        }
        let entry = |i: usize| format!("{dir}entry-{i:02}");
        for i in 0..10 {
            image = oracle("write", Some(&entry(i)), &image, b"value");
        }
        let mut splits = 0;
        for i in 0..10 {
            let name = entry(i);
            let mut complete = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: None,
                operations: 0,
                torn: false,
            };
            let before = segment_tail(&complete.device, &entry(0));
            mounted_automatic_grow(&mut complete, name.as_bytes(), data, append).unwrap();
            let split = segment_tail(&complete.device, &entry(0)) != before;
            if split {
                splits += 1;
                let neighbor = entry(if i == 0 { 9 } else { 0 });
                let neighbor_data = oracle("read", Some(&neighbor), &image, &[]);
                for torn in [false, true] {
                    for cut in 0..complete.operations {
                        let mut failed = RecoveryCut {
                            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                            cut: Some(cut),
                            operations: 0,
                            torn,
                        };
                        assert!(
                            mounted_automatic_grow(&mut failed, name.as_bytes(), data, append)
                                .is_err()
                        );
                        let bytes = failed.device.as_bytes();
                        let target = oracle("read", Some(&name), bytes, &[]);
                        assert!(
                            target == b"value" || target == data,
                            "cut {cut}, torn {torn}"
                        );
                        assert_eq!(
                            oracle("read", Some(&neighbor), bytes, &[]),
                            neighbor_data,
                            "cut {cut}, torn {torn}"
                        );
                    }
                }
            }
            image = complete.device.as_bytes().to_vec();
        }
        assert!(splits > 0);
        for i in 0..10 {
            assert_eq!(oracle("read", Some(&entry(i)), &image, &[]), data);
        }
    }
}

fn mounted_relocation_fixture(mut image: Vec<u8>) -> Vec<u8> {
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&dir).unwrap()
            && (!dir.erased || dir.offset + 10 + 20 > 256)
        {
            return image;
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    panic!("failed to prepare relocation fixture");
}

fn mounted_relocation_sync<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    mounted_buffered_sync_with_cycles(device, 1, b"/dir/record")
}

fn mounted_buffered_sync_with_cycles<D: BlockDevice>(
    device: &mut D,
    block_cycles: i32,
    path: &[u8],
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [FileSlot::empty()];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file =
        mount.open_buffered_file(path, OpenFlags::RDWR, &mut data, &mut cache, &mut [])?;
    file.write(b"X")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let result = mount.sync_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    );
    if let Err(error) = result {
        assert_eq!(mount.open_file_count(), Err(Error::Unsupported));
        return Err(error);
    }
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn mounted_append_relocation_sync<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    mounted_append_sync_with_cycles(device, 1, b"/dir/record")
}

fn mounted_append_sync_with_cycles<D: BlockDevice>(
    device: &mut D,
    block_cycles: i32,
    path: &[u8],
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut reader_cache = [0; 128];
    let mut reader = mount.open_append_file(path, OpenFlags::RDONLY, &mut reader_cache)?;
    let mut file = mount.open_append_file(path, OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount.write_append_file::<4>(&mut file, b"!", &mut scratch)?;
    mount.sync_append_file(&mut file)?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    if block_cycles == 1 {
        assert!(after.pair != before.pair && after.pair != [before.pair[1], before.pair[0]]);
    } else {
        assert_eq!(before.id, after.id);
    }
    mount.close_append_file(&mut file)?;
    mount.close_append_file(&mut reader)?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn mounted_bad_buffered_sync<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    mounted_buffered_sync_with_cycles(device, -1, b"/dir/record")
}

fn mounted_bad_append_sync<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    mounted_append_sync_with_cycles(device, -1, b"/dir/record")
}

#[test]
fn fixed_root_reports_nospace_for_bad_compaction_in_c_and_rust() {
    let image = oracle("write", Some("record"), &c_format(), b"nested");
    assert_eq!(oracle("root-bad-compact", Some("-"), &image, &[]), b"-28\n");
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let directory = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let active = directory.pair[0];
    let inactive = directory.pair[1];
    struct BadRoot {
        inner: MemoryBlockDevice,
        active: u32,
        inactive: u32,
        hit: bool,
    }
    impl BlockDevice for BadRoot {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            if block == self.active && !self.hit {
                self.hit = true;
                return Err(Error::Corrupt);
            }
            self.inner.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if block == self.inactive {
                return Err(Error::Corrupt);
            }
            self.inner.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.inner.sync()
        }
    }
    let mut failed = BadRoot {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        active,
        inactive,
        hit: false,
    };
    assert_eq!(
        mounted_append_sync_with_cycles(&mut failed, -1, b"/record"),
        Err(Error::NoSpace)
    );
    assert!(failed.hit);
    assert_eq!(
        oracle("read", Some("record"), failed.inner.as_bytes(), &[]),
        b"nested"
    );
}

fn check_active_append_failure(image: Vec<u8>, name: &str) {
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut cache, name.as_bytes());
    let directory = metadata::fetch(
        &mut io,
        &mut cache,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let active = directory.pair[0];
    let inactive = directory.pair[1];
    assert!(directory.erased);
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        mounted_append_sync_with_cycles(&mut device, -1, name.as_bytes()).unwrap();
        assert!(device.failed);
        assert!(device.erases.contains(&inactive));
        assert_eq!(
            oracle("read", Some(name), device.inner.as_bytes(), &[]),
            b"nested!"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(active),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_append_sync_with_cycles(&mut complete, -1, name.as_bytes()).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_append_sync_with_cycles(&mut failed, -1, name.as_bytes()).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let content = oracle("read", Some(name), &repaired, &[]);
            assert!(
                content == b"nested" || content == b"nested!",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let content = oracle("read", Some(name), failed.inner.device.as_bytes(), &[]);
            assert!(
                content == b"nested" || content == b"nested!",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn mounted_append_retries_corrupt_active_metadata_and_recovers_cuts() {
    check_active_append_failure(
        oracle("write-nested", Some("dir/record"), &c_format(), b"nested"),
        "dir/record",
    );
    check_active_append_failure(
        oracle("write", Some("record"), &c_format(), b"nested"),
        "record",
    );
}

fn check_active_buffered_failure(image: Vec<u8>, name: &str, old: &[u8]) {
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut cache, name.as_bytes());
    let directory = metadata::fetch(
        &mut io,
        &mut cache,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    assert!(directory.erased);
    let active = directory.pair[0];
    let inactive = directory.pair[1];
    let mut expected = old.to_vec();
    expected[0] = b'X';
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        mounted_buffered_sync_with_cycles(&mut device, -1, name.as_bytes()).unwrap();
        assert!(device.failed);
        assert!(device.erases.contains(&inactive));
        assert_eq!(
            oracle("read", Some(name), device.inner.as_bytes(), &[]),
            expected
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(active),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_buffered_sync_with_cycles(&mut complete, -1, name.as_bytes()).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_buffered_sync_with_cycles(&mut failed, -1, name.as_bytes()).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let content = oracle("read", Some(name), &repaired, &[]);
            assert!(
                content == old || content == expected,
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let content = oracle("read", Some(name), failed.inner.device.as_bytes(), &[]);
            assert!(
                content == old || content == expected,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn mounted_buffered_retries_corrupt_active_metadata_and_recovers_cuts() {
    for (name, old) in [
        ("record", b"nested".as_slice()),
        ("dir/record", &[b'q'; 80][..]),
    ] {
        let command = if name.contains('/') {
            "write-nested"
        } else {
            "write"
        };
        check_active_buffered_failure(oracle(command, Some(name), &c_format(), old), name, old);
    }
}

fn mounted_namespace_append<D: BlockDevice>(
    device: &mut D,
    operation: usize,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    match operation {
        0 => mount.set_attribute(b"/dir/record", 7, b"new")?,
        1 => mount.mkdir_path(b"/dir/new")?,
        2 => mount.rename_path(b"/dir/record", b"/dir/new")?,
        3 | 4 => mount.rename_path(b"/dir/record", b"/new")?,
        5 => mount.remove_path(b"/dir/record")?,
        _ => unreachable!(),
    }
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn assert_namespace_append_image(image: &[u8], operation: usize, complete: bool) {
    let old = oracle("exists", Some("/dir/record"), image, &[])[0] != 0;
    let new_path = if operation == 3 || operation == 4 {
        "/new"
    } else {
        "/dir/new"
    };
    let new = oracle("exists", Some(new_path), image, &[])[0] != 0;
    match operation {
        0 => {
            assert!(old);
            let attr = oracle("getattr", Some("/dir/record"), image, &[]);
            assert!(attr == b"old" || attr == b"new");
            if complete {
                assert_eq!(attr, b"new");
            }
        }
        1 => {
            assert!(old);
            if complete {
                assert!(new);
            }
        }
        2..=4 => {
            assert_ne!(old, new);
            if complete {
                assert!(new);
            }
            let path = if old { "/dir/record" } else { new_path };
            assert_eq!(oracle("read", Some(path), image, &[]), b"nested");
            assert_eq!(oracle("getattr", Some(path), image, &[]), b"old");
        }
        5 => {
            if complete {
                assert!(!old);
            }
        }
        _ => unreachable!(),
    }
}

fn mounted_wear_due_attribute_append<D: BlockDevice>(
    device: &mut D,
    remove: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache1 = [0; 128];
    let mut cache2 = [0; 128];
    let mut data1 = [0; 128];
    let mut data2 = [0; 128];
    let mut first = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDONLY,
        &mut data1,
        &mut cache1,
        &mut [],
    )?;
    let mut second = mount.open_buffered_file(
        b"/dir/second",
        OpenFlags::RDONLY,
        &mut data2,
        &mut cache2,
        &mut [],
    )?;
    let before: Vec<_> = mount
        .registry_mut()
        .identities()?
        .map(|(_, id)| id.unwrap())
        .collect();
    if remove {
        mount.remove_attribute(b"/dir/record", 7)?;
    } else {
        mount.set_attribute(b"/dir/record", 7, b"new")?;
    }
    let after: Vec<_> = mount
        .registry_mut()
        .identities()?
        .map(|(_, id)| id.unwrap())
        .collect();
    for (before, after) in before.iter().zip(after.iter()) {
        assert_ne!(before.pair, after.pair);
        assert_ne!(before.pair, [after.pair[1], after.pair[0]]);
        assert_eq!(before.id, after.id);
    }
    mount.stat(b"/dir/record")?;
    mount.stat(b"/dir/second")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut first,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mount.close_buffered_file::<4>(
        &mut second,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn c_optional_attribute(image: &[u8]) -> Option<Vec<u8>> {
    let exe = std::env::var_os("LFS_C_ORACLE").unwrap();
    let mut child = Command::new(exe)
        .args(["getattr", "dir/record"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(image).unwrap();
    let result = child.wait_with_output().unwrap();
    if result.status.success() {
        Some(result.stdout)
    } else {
        assert_eq!(result.status.code(), Some(21));
        None
    }
}

fn wear_due_attribute_image() -> (Vec<u8>, u32) {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("write", Some("dir/second"), &image, b"other");
    let mut image = oracle("setattr", Some("dir/record"), &image, b"old");
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut active = None;
    for _ in 0..200 {
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: config.disk_version,
            global: Some(GlobalState::default()),
        };
        let id = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir =
            metadata::fetch(&mut io, &mut cache, id.pair, config.disk_version, &mut 0).unwrap();
        if config.metadata_relocation_due(&dir).unwrap() && dir.erased && dir.offset + 20 + 7 <= 256
        {
            active = Some(dir.pair[0]);
            break;
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    let active = active.expect("failed to prepare wear-due append");
    (image, active)
}

#[test]
fn wear_due_attribute_append_relocates_and_recovers_cuts() {
    let (image, active) = wear_due_attribute_image();
    for remove in [false, true] {
        for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
            let mut device = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: Some(active),
                failed: false,
                erases: Vec::new(),
            };
            mounted_wear_due_attribute_append(&mut device, remove).unwrap();
            assert!(device.failed);
            assert_eq!(
                c_optional_attribute(device.inner.as_bytes()),
                if remove { None } else { Some(b"new".to_vec()) }
            );
        }
        let make = |cut, torn| BadMetadataDevice {
            inner: RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut,
                operations: 0,
                torn,
            },
            mode: MetadataFailure::SilentProgram,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        let mut complete = make(None, false);
        mounted_wear_due_attribute_append(&mut complete, remove).unwrap();
        for torn in [false, true] {
            for cut in 0..complete.inner.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_wear_due_attribute_append(&mut failed, remove).is_err());
                let repaired = oracle(
                    "mkconsistent",
                    Some("-"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                let value = c_optional_attribute(&repaired);
                assert!(
                    value == Some(b"old".to_vec())
                        || value == if remove { None } else { Some(b"new".to_vec()) }
                );
                assert_eq!(oracle("read", Some("dir/second"), &repaired, &[]), b"other");
                admin::mkconsistent(
                    &mut failed.inner.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let value = c_optional_attribute(failed.inner.device.as_bytes());
                assert!(
                    value == Some(b"old".to_vec())
                        || value == if remove { None } else { Some(b"new".to_vec()) }
                );
            }
        }
    }
}

fn mounted_mkdir_relocation<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.mkdir_path(b"/dir/new")?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(after.id, before.id + 1);
    mount.stat(b"/dir/new")?;
    mount.stat(b"/dir/record")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn wear_due_mkdir_append_relocates_and_recovers_cuts() {
    let (image, active) = wear_due_attribute_image();
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        mounted_mkdir_relocation(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("exists", Some("dir/new"), device.inner.as_bytes(), &[]),
            [2]
        );
        assert_eq!(
            oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
            b"nested"
        );
    }
    struct ProgramThenCorrupt {
        device: MemoryBlockDevice,
        active: u32,
        failed: bool,
    }
    impl BlockDevice for ProgramThenCorrupt {
        fn config(&self) -> Config {
            self.device.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.device.read(block, off, out)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.device.erase(block)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.device.prog(block, off, data)?;
            if block == self.active && !self.failed {
                let mut data = [0; 128];
                let mut cache = Cache::new(&mut data);
                let mut io = BlockIo::new(&mut self.device, GEOMETRY)?;
                let ns = Namespace {
                    root: [0, 1],
                    disk_version: FILE_CONFIG.disk_version,
                    global: Some(GlobalState::default()),
                };
                if ns.resolve(&mut io, &mut cache, b"dir/new", &mut 0).is_ok() {
                    self.failed = true;
                    return Err(Error::Corrupt);
                }
            }
            Ok(())
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.device.sync()
        }
    }
    let mut device = ProgramThenCorrupt {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        active,
        failed: false,
    };
    mounted_mkdir_relocation(&mut device).unwrap();
    assert!(device.failed);
    assert_eq!(
        oracle("exists", Some("dir/new"), device.device.as_bytes(), &[]),
        [2]
    );
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(active),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_mkdir_relocation(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_mkdir_relocation(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let exists = oracle("exists", Some("dir/new"), &repaired, &[]);
            assert!(exists == [0] || exists == [2], "cut {cut} torn {torn}");
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let exists = oracle(
                "exists",
                Some("dir/new"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert!(
                exists == [0] || exists == [2],
                "Rust recovery cut {cut} torn {torn}"
            );
        }
    }
}

fn mounted_rename_relocation<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache1 = [0; 128];
    let mut data1 = [0; 128];
    let mut cache2 = [0; 128];
    let mut data2 = [0; 128];
    let mut first = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDONLY,
        &mut data1,
        &mut cache1,
        &mut [],
    )?;
    let mut second = mount.open_buffered_file(
        b"/dir/second",
        OpenFlags::RDONLY,
        &mut data2,
        &mut cache2,
        &mut [],
    )?;
    let before: Vec<_> = mount
        .registry_mut()
        .identities()?
        .map(|(_, id)| id.unwrap())
        .collect();
    mount.rename_path(b"/dir/record", b"/dir/zzz")?;
    let after: Vec<_> = mount
        .registry_mut()
        .identities()?
        .map(|(_, id)| id.unwrap())
        .collect();
    assert_eq!(after[0].id, before[1].id);
    assert_eq!(after[1].id, before[0].id);
    assert!(matches!(mount.stat(b"/dir/record"), Err(Error::NotFound)));
    mount.stat(b"/dir/zzz")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut first,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mount.close_buffered_file::<4>(
        &mut second,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn wear_due_rename_image() -> (Vec<u8>, u32) {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("write", Some("dir/second"), &image, b"other");
    let mut image = oracle("setattr", Some("dir/record"), &image, b"old");
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for _ in 0..200 {
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: config.disk_version,
            global: Some(GlobalState::default()),
        };
        let id = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir =
            metadata::fetch(&mut io, &mut cache, id.pair, config.disk_version, &mut 0).unwrap();
        if config.metadata_relocation_due(&dir).unwrap() && dir.erased && dir.offset + 64 <= 256 {
            return (image, dir.pair[0]);
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    panic!("failed to prepare wear-due rename append");
}

#[test]
fn wear_due_same_pair_rename_relocates_and_recovers_cuts() {
    let (image, active) = wear_due_rename_image();
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        mounted_rename_relocation(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("exists", Some("dir/record"), device.inner.as_bytes(), &[]),
            [0]
        );
        assert_eq!(
            oracle("read", Some("dir/zzz"), device.inner.as_bytes(), &[]),
            b"nested"
        );
        assert_eq!(
            oracle("getattr", Some("dir/zzz"), device.inner.as_bytes(), &[]),
            b"old"
        );
    }
    struct ProgramThenCorrupt {
        device: MemoryBlockDevice,
        active: u32,
        failed: bool,
    }
    impl BlockDevice for ProgramThenCorrupt {
        fn config(&self) -> Config {
            self.device.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.device.read(block, off, out)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.device.erase(block)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.device.prog(block, off, data)?;
            if block == self.active && !self.failed {
                let mut data = [0; 128];
                let mut cache = Cache::new(&mut data);
                let mut io = BlockIo::new(&mut self.device, GEOMETRY)?;
                let ns = Namespace {
                    root: [0, 1],
                    disk_version: FILE_CONFIG.disk_version,
                    global: Some(GlobalState::default()),
                };
                if ns.resolve(&mut io, &mut cache, b"dir/zzz", &mut 0).is_ok()
                    && matches!(
                        ns.resolve(&mut io, &mut cache, b"dir/record", &mut 0),
                        Err(Error::NotFound)
                    )
                {
                    self.failed = true;
                    return Err(Error::Corrupt);
                }
            }
            Ok(())
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.device.sync()
        }
    }
    let mut device = ProgramThenCorrupt {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        active,
        failed: false,
    };
    mounted_rename_relocation(&mut device).unwrap();
    assert!(device.failed);
    assert_eq!(
        oracle("read", Some("dir/zzz"), device.device.as_bytes(), &[]),
        b"nested"
    );
    assert_eq!(
        oracle("getattr", Some("dir/zzz"), device.device.as_bytes(), &[]),
        b"old"
    );
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(active),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_rename_relocation(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_rename_relocation(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let old = oracle("exists", Some("dir/record"), &repaired, &[]);
            let new = oracle("exists", Some("dir/zzz"), &repaired, &[]);
            assert!(
                old == [1] && new == [0] || old == [0] && new == [1],
                "cut {cut} torn {torn}"
            );
            assert_eq!(oracle("read", Some("dir/second"), &repaired, &[]), b"other");
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let old = oracle(
                "exists",
                Some("dir/record"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let new = oracle(
                "exists",
                Some("dir/zzz"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert!(
                old == [1] && new == [0] || old == [0] && new == [1],
                "Rust recovery cut {cut} torn {torn}"
            );
        }
    }
}

fn mounted_remove_directory_relocation<D: BlockDevice>(
    device: &mut D,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.remove_path(b"/dir/victim")?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(before.id, after.id);
    mount.stat(b"/dir/record")?;
    assert!(matches!(mount.stat(b"/dir/victim"), Err(Error::NotFound)));
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn wear_due_directory_remove_image(balanced: bool) -> (Vec<u8>, u32) {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("write", Some("dir/second"), &image, b"other");
    let mut image = oracle("mkdir", Some("dir/victim"), &image, &[]);
    if balanced {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let id = identity_for_path(&ns, &mut io, &mut rc, b"dir/record");
        let parent =
            metadata::fetch(&mut io, &mut rc, id.pair, FILE_CONFIG.disk_version, &mut 0).unwrap();
        let child = metadata::fetch(
            &mut io,
            &mut rc,
            parent.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let delta = GlobalState {
            tag: 0x1000_0000,
            pair: [7, 8],
        };
        for dir in [&parent, &child] {
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                dir,
                None,
                None,
                delta,
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
        drop(io);
        image = device.as_bytes().to_vec();
    }
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for _ in 0..200 {
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: config.disk_version,
            global: Some(GlobalState::default()),
        };
        let id = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir =
            metadata::fetch(&mut io, &mut cache, id.pair, config.disk_version, &mut 0).unwrap();
        let victim = ns
            .resolve(&mut io, &mut cache, b"dir/victim", &mut 0)
            .unwrap();
        assert_eq!(victim.parent.unwrap().pair, dir.pair);
        if config.metadata_relocation_due(&dir).unwrap() && dir.erased && dir.offset + 64 <= 256 {
            return (image, dir.pair[0]);
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    panic!("failed to prepare wear-due directory removal");
}

#[test]
fn wear_due_directory_remove_relocates_and_recovers_cuts() {
    for balanced in [false, true] {
        let (image, active) = wear_due_directory_remove_image(balanced);
        for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
            let mut device = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: Some(active),
                failed: false,
                erases: Vec::new(),
            };
            mounted_remove_directory_relocation(&mut device).unwrap();
            assert!(device.failed);
            assert_eq!(
                oracle("exists", Some("dir/victim"), device.inner.as_bytes(), &[]),
                [0]
            );
            assert_eq!(
                oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
                b"nested"
            );
        }
        struct ProgramThenCorrupt {
            device: MemoryBlockDevice,
            active: u32,
            failed: bool,
        }
        impl BlockDevice for ProgramThenCorrupt {
            fn config(&self) -> Config {
                self.device.config()
            }
            fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
                self.device.read(block, off, out)
            }
            fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
                self.device.erase(block)
            }
            fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
                self.device.prog(block, off, data)?;
                if block == self.active && !self.failed {
                    let mut data = [0; 128];
                    let mut cache = Cache::new(&mut data);
                    let mut io = BlockIo::new(&mut self.device, GEOMETRY)?;
                    let ns = Namespace {
                        root: [0, 1],
                        disk_version: FILE_CONFIG.disk_version,
                        global: Some(GlobalState::default()),
                    };
                    if matches!(
                        ns.resolve(&mut io, &mut cache, b"dir/victim", &mut 0),
                        Err(Error::NotFound)
                    ) {
                        self.failed = true;
                        return Err(Error::Corrupt);
                    }
                }
                Ok(())
            }
            fn sync(&mut self) -> littlefs_rust::Result<()> {
                self.device.sync()
            }
        }
        let mut device = ProgramThenCorrupt {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            active,
            failed: false,
        };
        mounted_remove_directory_relocation(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("exists", Some("dir/victim"), device.device.as_bytes(), &[]),
            [0]
        );
        let make = |cut, torn| BadMetadataDevice {
            inner: RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut,
                operations: 0,
                torn,
            },
            mode: MetadataFailure::SilentProgram,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        let mut complete = make(None, false);
        mounted_remove_directory_relocation(&mut complete).unwrap();
        for torn in [false, true] {
            for cut in 0..complete.inner.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_remove_directory_relocation(&mut failed).is_err());
                let repaired = oracle(
                    "mkconsistent",
                    Some("-"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                let exists = oracle("exists", Some("dir/victim"), &repaired, &[]);
                assert!(exists == [0] || exists == [2], "cut {cut} torn {torn}");
                assert_eq!(
                    oracle("read", Some("dir/record"), &repaired, &[]),
                    b"nested"
                );
                admin::mkconsistent(
                    &mut failed.inner.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let exists = oracle(
                    "exists",
                    Some("dir/victim"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                assert!(
                    exists == [0] || exists == [2],
                    "Rust recovery cut {cut} torn {torn}"
                );
            }
        }
    }
}

#[test]
fn wear_due_file_remove_relocates_and_recovers_cuts() {
    let (image, active) = wear_due_attribute_image();
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        mounted_remove_relocation(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("exists", Some("dir/record"), device.inner.as_bytes(), &[]),
            [0]
        );
        assert_eq!(
            oracle("read", Some("dir/second"), device.inner.as_bytes(), &[]),
            b"other"
        );
    }
    struct ProgramThenCorrupt {
        device: MemoryBlockDevice,
        active: u32,
        failed: bool,
    }
    impl BlockDevice for ProgramThenCorrupt {
        fn config(&self) -> Config {
            self.device.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.device.read(block, off, out)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.device.erase(block)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.device.prog(block, off, data)?;
            if block == self.active && !self.failed {
                let mut data = [0; 128];
                let mut cache = Cache::new(&mut data);
                let mut io = BlockIo::new(&mut self.device, GEOMETRY)?;
                let ns = Namespace {
                    root: [0, 1],
                    disk_version: FILE_CONFIG.disk_version,
                    global: Some(GlobalState::default()),
                };
                if matches!(
                    ns.resolve(&mut io, &mut cache, b"dir/record", &mut 0),
                    Err(Error::NotFound)
                ) {
                    self.failed = true;
                    return Err(Error::Corrupt);
                }
            }
            Ok(())
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.device.sync()
        }
    }
    let mut device = ProgramThenCorrupt {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        active,
        failed: false,
    };
    mounted_remove_relocation(&mut device).unwrap();
    assert!(device.failed);
    assert_eq!(
        oracle("exists", Some("dir/record"), device.device.as_bytes(), &[]),
        [0]
    );
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(active),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_remove_relocation(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_remove_relocation(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let exists = oracle("exists", Some("dir/record"), &repaired, &[]);
            assert!(exists == [0] || exists == [1], "cut {cut} torn {torn}");
            if exists == [1] {
                assert_eq!(
                    oracle("read", Some("dir/record"), &repaired, &[]),
                    b"nested"
                );
            }
            assert_eq!(oracle("read", Some("dir/second"), &repaired, &[]), b"other");
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let exists = oracle(
                "exists",
                Some("dir/record"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert!(exists == [0] || exists == [1], "cut {cut} torn {torn}");
            if exists == [1] {
                assert_eq!(
                    oracle(
                        "read",
                        Some("dir/record"),
                        failed.inner.device.as_bytes(),
                        &[]
                    ),
                    b"nested"
                );
            }
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/second"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"other"
            );
        }
    }
}

#[test]
fn namespace_appends_retry_active_corruption_and_recover_cuts() {
    let base = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("setattr", Some("dir/record"), &base, b"old");
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut cache_data = [0; 128];
    let mut cache = Cache::new(&mut cache_data);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
    let child = metadata::fetch(
        &mut io,
        &mut cache,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let root = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    for operation in 0..6 {
        let active = if operation == 3 {
            root.pair[0]
        } else {
            child.pair[0]
        };
        let inactive = if operation == 3 {
            root.pair[1]
        } else {
            child.pair[1]
        };
        for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
            let mut device = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: Some(active),
                failed: false,
                erases: Vec::new(),
            };
            mounted_namespace_append(&mut device, operation).unwrap();
            assert!(device.failed, "operation {operation}");
            assert!(device.erases.contains(&inactive), "operation {operation}");
            assert_namespace_append_image(device.inner.as_bytes(), operation, true);
        }
        let make = |cut, torn| BadMetadataDevice {
            inner: RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut,
                operations: 0,
                torn,
            },
            mode: MetadataFailure::SilentProgram,
            bad: Some(active),
            failed: false,
            erases: Vec::new(),
        };
        let mut complete = make(None, false);
        mounted_namespace_append(&mut complete, operation).unwrap();
        for torn in [false, true] {
            for cut in 0..complete.inner.operations {
                let mut failed = make(Some(cut), torn);
                assert!(
                    mounted_namespace_append(&mut failed, operation).is_err(),
                    "operation {operation}, cut {cut}"
                );
                let repaired = oracle(
                    "mkconsistent",
                    Some("-"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                assert_namespace_append_image(&repaired, operation, false);
                admin::mkconsistent(
                    &mut failed.inner.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_namespace_append_image(failed.inner.device.as_bytes(), operation, false);
            }
        }
    }
}

#[test]
fn active_metadata_read_and_sync_corruption_are_not_retried() {
    use core::cell::Cell;
    struct Ambiguous {
        inner: MemoryBlockDevice,
        active: u32,
        inactive: u32,
        read_fault: bool,
        written: Cell<bool>,
        erases: usize,
    }
    impl BlockDevice for Ambiguous {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            if self.read_fault && block == self.active && self.written.get() {
                return Err(Error::Corrupt);
            }
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            if block == self.active {
                self.written.set(true);
            }
            self.inner.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if block == self.inactive {
                self.erases += 1;
            }
            self.inner.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            if !self.read_fault && self.written.get() {
                return Err(Error::Corrupt);
            }
            self.inner.sync()
        }
    }
    let image = oracle("write", Some("record"), &c_format(), b"nested");
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let directory = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    for (read_fault, buffered) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut device = Ambiguous {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            active: directory.pair[0],
            inactive: directory.pair[1],
            read_fault,
            written: Cell::new(false),
            erases: 0,
        };
        let result = if buffered {
            mounted_buffered_sync_with_cycles(&mut device, -1, b"record")
        } else {
            mounted_append_sync_with_cycles(&mut device, -1, b"record")
        };
        assert_eq!(result, Err(Error::Corrupt));
        assert!(device.written.get());
        assert_eq!(device.erases, 0);
    }
}

#[test]
fn mounted_sync_retries_bad_compaction_and_recovers_cuts() {
    let image = mounted_relocation_fixture(oracle(
        "write-nested",
        Some("dir/record"),
        &c_format(),
        b"nested",
    ));
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut cache_data = [0; 128];
    let mut cache = Cache::new(&mut cache_data);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
    let directory = metadata::fetch(
        &mut io,
        &mut cache,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let target = directory.pair[1];
    for append in [false, true] {
        for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
            let mut device = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: Some(target),
                failed: false,
                erases: Vec::new(),
            };
            if append {
                mounted_bad_append_sync(&mut device).unwrap();
            } else {
                mounted_bad_buffered_sync(&mut device).unwrap();
            }
            assert!(device.failed);
            assert_eq!(device.bad, Some(target), "append {append}");
            let expected: &[u8] = if append { b"nested!" } else { b"Xested" };
            assert_eq!(
                oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
                expected
            );
        }
        let make = |cut, torn| BadMetadataDevice {
            inner: RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut,
                operations: 0,
                torn,
            },
            mode: MetadataFailure::SilentProgram,
            bad: Some(target),
            failed: false,
            erases: Vec::new(),
        };
        let mut complete = make(None, false);
        if append {
            mounted_bad_append_sync(&mut complete).unwrap();
        } else {
            mounted_bad_buffered_sync(&mut complete).unwrap();
        }
        for torn in [false, true] {
            for cut in 0..complete.inner.operations {
                let mut failed = make(Some(cut), torn);
                let result = if append {
                    mounted_bad_append_sync(&mut failed)
                } else {
                    mounted_bad_buffered_sync(&mut failed)
                };
                assert!(result.is_err());
                let repaired = oracle(
                    "mkconsistent",
                    Some("-"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                let content = oracle("read", Some("dir/record"), &repaired, &[]);
                let expected: &[u8] = if append { b"nested!" } else { b"Xested" };
                assert!(
                    content == b"nested" || content == expected,
                    "cut {cut}, torn {torn}, append {append}"
                );
                admin::mkconsistent(
                    &mut failed.inner.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let content = oracle(
                    "read",
                    Some("dir/record"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                assert!(
                    content == b"nested" || content == expected,
                    "cut {cut}, torn {torn}, append {append}"
                );
            }
        }
    }
}

#[test]
fn mounted_append_relocates_and_recovers_each_cut() {
    let mut image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&dir).unwrap() && (!dir.erased || dir.offset + 32 > 256) {
            break;
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_append_relocation_sync(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
        b"nested!"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_append_relocation_sync(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            let value = oracle("read", Some("dir/record"), &repaired, &[]);
            assert!(
                value == b"nested" || value == b"nested!",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let value = oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]);
            assert!(
                value == b"nested" || value == b"nested!",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_remove_relocation<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    mount.remove_path(b"/dir/record")?;
    assert!(
        mount
            .registry_mut()
            .identities()?
            .next()
            .unwrap()
            .1
            .is_none()
    );
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_remove_relocates_and_recovers_each_cut() {
    for separate in [false, true] {
        let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
        let image = if separate {
            oracle("mkdir", Some("other"), &image, &[])
        } else {
            image
        };
        let image = mounted_relocation_fixture(image);
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_remove_relocation(&mut complete).unwrap();
        assert_eq!(
            oracle(
                "exists",
                Some("dir/record"),
                complete.device.as_bytes(),
                &[]
            ),
            [0]
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_remove_relocation(&mut failed).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                if oracle("exists", Some("dir/record"), &repaired, &[]) == [1] {
                    assert_eq!(
                        oracle("read", Some("dir/record"), &repaired, &[]),
                        b"nested"
                    );
                }
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                if oracle("exists", Some("dir/record"), failed.device.as_bytes(), &[]) == [1] {
                    assert_eq!(
                        oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]),
                        b"nested"
                    );
                }
            }
        }
    }
}

fn mounted_expand_root<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/record",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.expand_root()?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_ne!(before.pair, after.pair);
    assert_eq!(before.id, after.id);
    mount.stat(b"/record")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_root_expansion_is_c_interoperable_and_recovers_cuts() {
    let image = oracle("write", Some("record"), &c_format(), b"original");
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_expand_root(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("record"), complete.device.as_bytes(), &[]),
        b"original"
    );
    let c_updated = oracle("write", Some("another"), complete.device.as_bytes(), b"new");
    assert_eq!(oracle("read", Some("record"), &c_updated, &[]), b"original");
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_expand_root(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("record"), &repaired, &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("record"), failed.device.as_bytes(), &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_automatic_root_create<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/record",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    let mut created_cache = [0; 128];
    let mut created_data = [0; 8];
    let mut created = mount.open_buffered_file(
        b"/new",
        OpenFlags::RDWR | OpenFlags::CREATE,
        &mut created_data,
        &mut created_cache,
        &mut [],
    )?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_ne!(before.pair, after.pair);
    mount.stat(b"/record")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut created,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_create_expands_due_root_and_recovers_cuts() {
    let mut image = oracle("write", Some("record"), &c_format(), b"original");
    let mut found = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        if root.revision.wrapping_add(1) % 3 == 0 && (!root.erased || root.offset + 35 > 256) {
            found = true;
            break;
        }
        image = oracle("write", Some("record"), &image, b"original");
    }
    assert!(found, "could not prepare root expansion");
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_automatic_root_create(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("new"), complete.device.as_bytes(), &[]),
        b""
    );
    assert_eq!(
        oracle("read", Some("record"), complete.device.as_bytes(), &[]),
        b"original"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_automatic_root_create(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("record"), &repaired, &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("record"), failed.device.as_bytes(), &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_root_sync<D: BlockDevice>(device: &mut D, append: bool) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    if append {
        let mut file =
            mount.open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)?;
        let before = mount
            .registry_mut()
            .identities()?
            .next()
            .unwrap()
            .1
            .unwrap();
        mount.write_append_file::<4>(&mut file, b"!", &mut scratch)?;
        mount.sync_append_file(&mut file)?;
        let after = mount
            .registry_mut()
            .identities()?
            .next()
            .unwrap()
            .1
            .unwrap();
        assert_ne!(before.pair, after.pair);
        mount.close_append_file(&mut file)?;
    } else {
        let mut file = mount.open_buffered_file(
            b"/record",
            OpenFlags::RDWR,
            &mut data,
            &mut cache,
            &mut [],
        )?;
        let before = mount
            .registry_mut()
            .identities()?
            .next()
            .unwrap()
            .1
            .unwrap();
        file.write(b"X")?;
        mount.sync_buffered_file::<4>(
            &mut file,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: scratch.reserved,
                bitmap: scratch.bitmap,
                pairs: scratch.pairs,
            },
        )?;
        let after = mount
            .registry_mut()
            .identities()?
            .next()
            .unwrap()
            .1
            .unwrap();
        assert_ne!(before.pair, after.pair);
        mount.close_buffered_file::<4>(&mut file, &mut [0; 128], scratch)?;
    }
    mount.stat(b"/record")?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_sync_expands_due_root_and_recovers_cuts() {
    let mut image = oracle("write", Some("record"), &c_format(), b"original");
    let mut found = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        if root.revision.wrapping_add(1) % 3 == 0 && (!root.erased || root.offset + 32 > 256) {
            found = true;
            break;
        }
        image = oracle("write", Some("record"), &image, b"original");
    }
    assert!(found);
    for append in [false, true] {
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_root_sync(&mut complete, append).unwrap();
        let expected = if append {
            &b"original!"[..]
        } else {
            &b"Xriginal"[..]
        };
        assert_eq!(
            oracle("read", Some("record"), complete.device.as_bytes(), &[]),
            expected
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_root_sync(&mut failed, append).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let value = oracle("read", Some("record"), &repaired, &[]);
                assert!(
                    value == b"original" || value == expected,
                    "cut {cut}, torn {torn}, append {append}"
                );
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let value = oracle("read", Some("record"), failed.device.as_bytes(), &[]);
                assert!(
                    value == b"original" || value == expected,
                    "cut {cut}, torn {torn}, append {append}"
                );
            }
        }
    }
}

fn mounted_mkdir_split<D: BlockDevice>(device: &mut D, name: &[u8]) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/entry-09",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.mkdir_path(name)?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_ne!(before.pair, after.pair);
    mount.stat(name)?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_mkdir_splits_and_recovers_each_cut() {
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    for name in ["a-dir", "z-dir"] {
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_mkdir_split(&mut complete, name.as_bytes()).unwrap();
        assert_eq!(
            oracle("exists", Some(name), complete.device.as_bytes(), &[]),
            [2]
        );
        assert_eq!(
            oracle("read", Some("entry-09"), complete.device.as_bytes(), &[]),
            b"value"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_mkdir_split(&mut failed, name.as_bytes()).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                assert_eq!(
                    oracle("read", Some("entry-09"), &repaired, &[]),
                    b"value",
                    "cut {cut}, torn {torn}"
                );
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(
                    oracle("read", Some("entry-09"), failed.device.as_bytes(), &[]),
                    b"value",
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn mounted_attribute_split<D: BlockDevice>(
    device: &mut D,
    path: &[u8],
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/entry-05",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.set_attribute(path, 7, &[b'n'; 40])?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_ne!(before.pair, after.pair);
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_attribute_splits_and_recovers_each_cut() {
    let mut image = c_format();
    for i in 0..6 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    for name in ["/", "entry-05"] {
        let image = oracle("setattr", Some(name), &image, b"old");
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_attribute_split(&mut complete, name.as_bytes()).unwrap();
        assert_eq!(
            oracle("getattr", Some(name), complete.device.as_bytes(), &[]),
            vec![b'n'; 40]
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_attribute_split(&mut failed, name.as_bytes()).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let attr = oracle("getattr", Some(name), &repaired, &[]);
                assert!(
                    attr == b"old" || attr == vec![b'n'; 40],
                    "cut {cut}, torn {torn}"
                );
                assert_eq!(oracle("read", Some("entry-05"), &repaired, &[]), b"value");
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let attr = oracle("getattr", Some(name), failed.device.as_bytes(), &[]);
                assert!(
                    attr == b"old" || attr == vec![b'n'; 40],
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn mounted_rename_split<D: BlockDevice>(
    device: &mut D,
    old: &[u8],
    new: &[u8],
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file =
        mount.open_buffered_file(old, OpenFlags::RDONLY, &mut data, &mut cache, &mut [])?;
    mount.rename_path(old, new)?;
    let mut new_cache = [0; 128];
    let mut new_data = [0; 128];
    let mut reopened = mount.open_buffered_file(
        new,
        OpenFlags::RDONLY,
        &mut new_data,
        &mut new_cache,
        &mut [],
    )?;
    let identities: Vec<_> = mount
        .registry_mut()
        .identities()?
        .map(|(_, identity)| identity.unwrap())
        .collect();
    assert_eq!(identities.len(), 2);
    assert_eq!(identities[0], identities[1]);
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut reopened,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_rename_splits_and_recovers_each_cut() {
    let mut same = c_format();
    for i in 0..10 {
        same = oracle("write", Some(&format!("entry-{i:02}")), &same, b"value");
    }
    let mut cross = oracle("mkdir", Some("src"), &c_format(), &[]);
    cross = oracle("mkdir", Some("dst"), &cross, &[]);
    cross = oracle("write", Some("src/a"), &cross, b"value");
    for i in 0..9 {
        cross = oracle(
            "write",
            Some(&format!("dst/entry-{i:02}")),
            &cross,
            b"other",
        );
    }
    for (image, old, new) in [
        (same, "entry-05", "z-renamed"),
        (cross, "src/a", "dst/z-renamed"),
    ] {
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_rename_split(&mut complete, old.as_bytes(), new.as_bytes()).unwrap();
        assert_eq!(
            oracle("exists", Some(old), complete.device.as_bytes(), &[]),
            [0]
        );
        assert_eq!(
            oracle("read", Some(new), complete.device.as_bytes(), &[]),
            b"value"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_rename_split(&mut failed, old.as_bytes(), new.as_bytes()).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let source = oracle("exists", Some(old), &repaired, &[]) == [1];
                let destination = oracle("exists", Some(new), &repaired, &[]) == [1];
                assert_ne!(source, destination, "cut {cut}, torn {torn}");
                assert_eq!(
                    oracle("read", Some(if source { old } else { new }), &repaired, &[]),
                    b"value"
                );
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let source = oracle("exists", Some(old), failed.device.as_bytes(), &[]) == [1];
                let destination = oracle("exists", Some(new), failed.device.as_bytes(), &[]) == [1];
                assert_ne!(source, destination, "cut {cut}, torn {torn}");
            }
        }
    }
}

fn mounted_directory_move<D: BlockDevice>(
    device: &mut D,
    new: &[u8],
    check_descendant: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    if check_descendant {
        for path in [
            b"missing/../src/tree/child/loop".as_slice(),
            b"src/tree/./../child/loop",
        ] {
            assert!(matches!(
                mount.rename_path(b"src/tree", path),
                Err(Error::Unsupported)
            ));
        }
    }
    mount.rename_path(b"src/tree", new)?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn normalized_directory_moves_match_c_and_recover_each_cut() {
    let mut image = oracle("mkdir", Some("src"), &c_format(), &[]);
    image = oracle("mkdir", Some("dst"), &image, &[]);
    image = oracle("mkdir", Some("src/tree"), &image, &[]);
    image = oracle("mkdir", Some("src/tree/child"), &image, &[]);
    image = oracle("write", Some("src/tree/child/file"), &image, b"value");
    for i in 0..9 {
        image = oracle(
            "write",
            Some(&format!("dst/entry-{i:02}")),
            &image,
            b"other",
        );
    }
    for new in [
        "dst/missing/../tree",
        "src/tree/../../dst/tree",
        "dst/./../tree",
    ] {
        let c_image = oracle_args("rename", &["src/tree", new], &image, &[]);
        assert_eq!(
            oracle("read", Some("dst/tree/child/file"), &c_image, &[]),
            b"value"
        );
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_directory_move(&mut complete, new.as_bytes(), true).unwrap();
        assert_eq!(
            oracle("exists", Some("src/tree"), complete.device.as_bytes(), &[]),
            [0]
        );
        assert_eq!(
            oracle(
                "read",
                Some("dst/tree/child/file"),
                complete.device.as_bytes(),
                &[]
            ),
            b"value"
        );
        {
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let mut read = [0; 128];
            let mut cache = Cache::new(&mut read);
            let mut io = BlockIo::new(&mut complete.device, GEOMETRY).unwrap();
            let entry = ns
                .resolve(&mut io, &mut cache, b"dst/entry-00", &mut 0)
                .unwrap();
            assert!(entry.parent.unwrap().split);
        }
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_directory_move(&mut failed, new.as_bytes(), true).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                for recovered in [&repaired, &{
                    admin::mkconsistent(
                        &mut failed.device,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128],
                    )
                    .unwrap();
                    failed.device.as_bytes().to_vec()
                }] {
                    let source = oracle("exists", Some("src/tree"), recovered, &[]) != [0];
                    let destination = oracle("exists", Some("dst/tree"), recovered, &[]) != [0];
                    assert_ne!(source, destination, "new {new}, cut {cut}, torn {torn}");
                    let file = if source {
                        "src/tree/child/file"
                    } else {
                        "dst/tree/child/file"
                    };
                    assert_eq!(oracle("read", Some(file), recovered, &[]), b"value");
                }
            }
        }
    }
}

fn mounted_remove_expanding_root<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file = mount.open_buffered_file(
        b"/keeper",
        OpenFlags::RDONLY,
        &mut data,
        &mut cache,
        &mut [],
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.remove_path(b"/record")?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert_ne!(before.pair, after.pair);
    mount.stat(b"/keeper")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_remove_expands_root_and_recovers_cuts() {
    let image = oracle("write", Some("record"), &c_format(), b"original");
    let mut image = oracle("write", Some("keeper"), &image, b"keeper");
    let mut found = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        if root.revision.wrapping_add(1) % 3 == 0 && (!root.erased || root.offset + 24 > 256) {
            found = true;
            break;
        }
        image = oracle("write", Some("record"), &image, b"original");
    }
    assert!(found);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_remove_expanding_root(&mut complete).unwrap();
    assert_eq!(
        oracle("exists", Some("record"), complete.device.as_bytes(), &[]),
        [0]
    );
    assert_eq!(
        oracle("read", Some("keeper"), complete.device.as_bytes(), &[]),
        b"keeper"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_remove_expanding_root(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("keeper"), &repaired, &[]),
                b"keeper",
                "cut {cut}, torn {torn}"
            );
            if oracle("exists", Some("record"), &repaired, &[]) == [1] {
                assert_eq!(oracle("read", Some("record"), &repaired, &[]), b"original");
            }
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("keeper"), failed.device.as_bytes(), &[]),
                b"keeper"
            );
        }
    }
}

fn mounted_expanded_root_relocation<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut cache = [0; 128];
    let mut data = [0; 128];
    let mut file =
        mount.open_buffered_file(b"/record", OpenFlags::RDWR, &mut data, &mut cache, &mut [])?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    file.write(b"X")?;
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mount.sync_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert!(before.pair != after.pair && before.pair != [after.pair[1], after.pair[0]]);
    mount.stat(b"/record")?;
    mount.close_buffered_file::<4>(
        &mut file,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

fn mounted_child_with_expanded_root_preparation<D: BlockDevice>(
    device: &mut D,
    attribute: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    let mut child_cache = [0; 128];
    let mut child_data = [0; 128];
    let mut root_cache = [0; 128];
    let mut root_data = [0; 128];
    let mut child = mount.open_buffered_file(
        b"/dir/record",
        OpenFlags::RDWR,
        &mut child_data,
        &mut child_cache,
        &mut [],
    )?;
    let mut root = mount.open_buffered_file(
        b"/record",
        OpenFlags::RDONLY,
        &mut root_data,
        &mut root_cache,
        &mut [],
    )?;
    if !attribute {
        child.write(b"X")?;
    }
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    if attribute {
        mount.set_attribute(b"/dir/record", 7, b"new")?;
    } else {
        mount.sync_buffered_file::<4>(
            &mut child,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )?;
    }
    mount.stat(b"/record")?;
    mount.stat(b"/dir/record")?;
    mount.close_buffered_file::<4>(
        &mut child,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mount.close_buffered_file::<4>(
        &mut root,
        &mut [0; 128],
        RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn relocation_prepares_expanded_root_and_recovers_cuts() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("write", Some("record"), &image, b"keeper");
    let image = oracle("setattr", Some("dir/record"), &image, b"old");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    mounted_expand_root(&mut device).unwrap();
    let mut image = device.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut ready = false;
    for _ in 0..200 {
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mounted =
            lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128]).unwrap();
        let root = mounted.root;
        mounted.unmount();
        if config.metadata_relocation_due(&root).unwrap()
            && (!root.erased || root.offset + 20 + 28 > 256)
        {
            ready = true;
            break;
        }
        image = oracle("write", Some("record"), &image, b"keeper");
    }
    assert!(ready);
    image = mounted_relocation_fixture(image);
    let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let before = lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root
        .pair;
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    for attribute in [false, true] {
        let mut complete = make(None, false);
        mounted_child_with_expanded_root_preparation(&mut complete, attribute).unwrap();
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, complete.device.as_bytes()).unwrap();
        let after = lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
            .unwrap()
            .root
            .pair;
        assert_ne!(before, after);
        assert_ne!(before, [after[1], after[0]]);
        assert_eq!(
            oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
            if attribute { b"nested" } else { b"Xested" }
        );
        if attribute {
            assert_eq!(
                oracle(
                    "getattr",
                    Some("dir/record"),
                    complete.device.as_bytes(),
                    &[]
                ),
                b"new"
            );
        }
        for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
            let mut bad = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: None,
                failed: false,
                erases: Vec::new(),
            };
            mounted_child_with_expanded_root_preparation(&mut bad, attribute).unwrap();
            assert!(bad.failed);
            assert_eq!(
                oracle("read", Some("dir/record"), bad.inner.as_bytes(), &[]),
                if attribute { b"nested" } else { b"Xested" }
            );
        }
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(
                    mounted_child_with_expanded_root_preparation(&mut failed, attribute).is_err()
                );
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let data = oracle("read", Some("dir/record"), &repaired, &[]);
                assert!(
                    data == b"nested" || data == b"Xested",
                    "cut {cut} torn {torn}"
                );
                assert_eq!(oracle("read", Some("record"), &repaired, &[]), b"keeper");
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let data = oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]);
                assert!(
                    data == b"nested" || data == b"Xested",
                    "cut {cut} torn {torn}"
                );
                assert_eq!(
                    oracle("read", Some("record"), failed.device.as_bytes(), &[]),
                    b"keeper"
                );
            }
        }
    }
}

#[test]
fn relocation_splits_expanded_root_and_recovers_cuts() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("write", Some("record"), &image, b"keeper");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    mounted_expand_root(&mut device).unwrap();
    let mut image = device.as_bytes().to_vec();
    for i in 0..8 {
        image = oracle("write", Some(&format!("f{i:02}")), &image, b"v");
    }
    image = mounted_relocation_fixture(image);
    let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let initial = lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root;
    assert!(!initial.split);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_child_with_expanded_root_preparation(&mut complete, false).unwrap();
    let mut probe = MemoryBlockDevice::from_bytes(CONFIG, complete.device.as_bytes()).unwrap();
    let root = lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root;
    assert!(root.split, "expanded root did not split");
    assert_eq!(
        oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
        b"Xested"
    );
    for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
        let mut bad = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        mounted_child_with_expanded_root_preparation(&mut bad, false).unwrap();
        assert!(bad.failed);
        assert_eq!(
            oracle("read", Some("dir/record"), bad.inner.as_bytes(), &[]),
            b"Xested"
        );
    }
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_child_with_expanded_root_preparation(&mut failed, false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            let content = oracle("read", Some("dir/record"), &repaired, &[]);
            assert!(
                content == b"nested" || content == b"Xested",
                "cut {cut} torn {torn}"
            );
            assert_eq!(oracle("read", Some("record"), &repaired, &[]), b"keeper");
            assert_eq!(oracle("read", Some("f07"), &repaired, &[]), b"v");
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let content = oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]);
            assert!(
                content == b"nested" || content == b"Xested",
                "cut {cut} torn {torn}"
            );
            assert_eq!(
                oracle("read", Some("f07"), failed.device.as_bytes(), &[]),
                b"v"
            );
        }
    }
}

#[test]
fn relocation_splits_fixed_root_and_recovers_cuts() {
    for prefix in ["a", "f"] {
        let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
        let image = oracle("write", Some("record"), &image, b"keeper");
        let mut image = image;
        for i in 0..8 {
            image = oracle("write", Some(&format!("{prefix}{i:02}")), &image, b"v");
        }
        image = mounted_relocation_fixture(image);
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let initial =
            lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
                .unwrap()
                .root;
        assert!(!initial.split);
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        mounted_child_with_expanded_root_preparation(&mut complete, false).unwrap();
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, complete.device.as_bytes()).unwrap();
        let root = lifecycle::mount(&mut probe, recovery_options(), &mut [0; 128], &mut [0; 128])
            .unwrap()
            .root;
        assert!(root.split, "fixed root did not split");
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
        let ns = Namespace {
            root: root.pair,
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let parent = identity_for_path(&ns, &mut io, &mut cache, b"dir").pair;
        assert_eq!(parent.contains(&0) && parent.contains(&1), prefix == "f");
        assert_eq!(
            oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
            b"Xested"
        );
        for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
            let mut bad = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: None,
                failed: false,
                erases: Vec::new(),
            };
            mounted_child_with_expanded_root_preparation(&mut bad, false).unwrap();
            assert!(bad.failed);
            assert_eq!(
                oracle("read", Some("dir/record"), bad.inner.as_bytes(), &[]),
                b"Xested"
            );
        }
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(mounted_child_with_expanded_root_preparation(&mut failed, false).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let content = oracle("read", Some("dir/record"), &repaired, &[]);
                assert!(
                    content == b"nested" || content == b"Xested",
                    "cut {cut} torn {torn}"
                );
                assert_eq!(oracle("read", Some("record"), &repaired, &[]), b"keeper");
                assert_eq!(
                    oracle("read", Some(&format!("{prefix}07")), &repaired, &[]),
                    b"v"
                );
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let content = oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]);
                assert!(
                    content == b"nested" || content == b"Xested",
                    "cut {cut} torn {torn}"
                );
                assert_eq!(
                    oracle(
                        "read",
                        Some(&format!("{prefix}07")),
                        failed.device.as_bytes(),
                        &[]
                    ),
                    b"v"
                );
            }
        }
    }
}

#[test]
fn expanded_root_relocates_and_recovers_each_cut() {
    let image = oracle("write", Some("record"), &c_format(), b"original");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    mounted_expand_root(&mut device).unwrap();
    let mut image = device.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut found = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mounted =
            lifecycle::mount(&mut device, recovery_options(), &mut read, &mut prog).unwrap();
        let root = mounted.root;
        mounted.unmount();
        if config.metadata_relocation_due(&root).unwrap()
            && (!root.erased || root.offset + 32 > 256)
        {
            found = true;
            break;
        }
        image = oracle("write", Some("record"), &image, b"original");
    }
    assert!(found);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_expanded_root_relocation(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("record"), complete.device.as_bytes(), &[]),
        b"Xriginal"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_expanded_root_relocation(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            let contents = oracle("read", Some("record"), &repaired, &[]);
            assert!(
                contents == b"original" || contents == b"Xriginal",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let contents = oracle("read", Some("record"), failed.device.as_bytes(), &[]);
            assert!(
                contents == b"original" || contents == b"Xriginal",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn mounted_relocation_sync_recovers_at_every_write_cut() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let separate = oracle("mkdir", Some("other"), &image, &[]);
    for image in [image, separate] {
        let image = mounted_relocation_fixture(image);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        mounted_relocation_sync(&mut complete).unwrap();
        assert_eq!(
            oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
            b"Xested"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(mounted_relocation_sync(&mut failed).is_err());
                let c_repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let value = oracle("read", Some("dir/record"), &c_repaired, &[]);
                assert!(
                    value == b"nested" || value == b"Xested",
                    "cut {cut}, torn {torn}"
                );
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                let value = oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]);
                assert!(
                    value == b"nested" || value == b"Xested",
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

#[test]
fn mounted_buffered_sync_automatically_relocates_and_fixes_other_handles() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        115,
    )
    .unwrap();
    let mut cache_a = [0; 128];
    let mut cache_b = [0; 128];
    let mut data_a = [0; 128];
    let mut data_b = [0; 128];
    let mut writer = mounted
        .open_buffered_file(
            b"/dir/record",
            OpenFlags::RDWR,
            &mut data_a,
            &mut cache_a,
            &mut [],
        )
        .unwrap();
    let mut reader = mounted
        .open_buffered_file(
            b"/dir/record",
            OpenFlags::RDONLY,
            &mut data_b,
            &mut cache_b,
            &mut [],
        )
        .unwrap();
    let initial = mounted
        .registry_mut()
        .identities()
        .unwrap()
        .next()
        .unwrap()
        .1
        .unwrap()
        .pair;
    let mut relocated = false;
    let mut last = b'0';
    for i in 0..100 {
        last = b'0' + (i % 10) as u8;
        writer.seek(0, SeekFrom::Start).unwrap();
        writer.write(&[last]).unwrap();
        let mut reserved = [0; 8];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        mounted
            .sync_buffered_file::<4>(
                &mut writer,
                &mut [0; 128],
                RegisteredTraversalScratch {
                    reserved: &mut reserved,
                    bitmap: &mut bitmap,
                    pairs: &mut pairs,
                },
            )
            .unwrap();
        let identities = mounted
            .registry_mut()
            .identities()
            .unwrap()
            .map(|(_, id)| id.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(identities.len(), 2);
        assert_identity_equal(identities[0], identities[1]);
        if identities[0].pair != initial && identities[0].pair != [initial[1], initial[0]] {
            relocated = true;
            break;
        }
    }
    assert!(relocated, "wear relocation did not trigger");
    for file in [&mut writer, &mut reader] {
        let mut reserved = [0; 8];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        mounted
            .close_buffered_file::<4>(
                file,
                &mut [0; 128],
                RegisteredTraversalScratch {
                    reserved: &mut reserved,
                    bitmap: &mut bitmap,
                    pairs: &mut pairs,
                },
            )
            .unwrap();
    }
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("read", Some("dir/record"), device.as_bytes(), &[]),
        [last, b'e', b's', b't', b'e', b'd']
    );
}

#[test]
fn mounted_write_failure_poisons_registry_and_blocks_unmount() {
    let original = vec![0x34; 400];
    let image = c_write(&c_format(), &original);
    let mut device = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: Some(0),
        operations: 0,
        torn: false,
    };
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [FileSlot::empty()];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        114,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut data = [0; 512];
    let mut file = mounted
        .open_buffered_file(b"/record", OpenFlags::RDWR, &mut data, &mut cache, &mut [])
        .unwrap();
    file.write(b"changed").unwrap();
    let mut reserved = [0; 8];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    assert_eq!(
        mounted.sync_buffered_file::<2>(
            &mut file,
            &mut [0; 128],
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs
            }
        ),
        Err(Error::Io)
    );
    assert_eq!(mounted.open_file_count(), Err(Error::Unsupported));
    let mounted = mounted
        .try_unmount()
        .err()
        .expect("poisoned mount cannot unmount");
    drop(mounted);
    assert_eq!(c_read(device.device.as_bytes()), original);
}

fn c_format() -> Vec<u8> {
    let image = oracle("format", None, &[], &[]);
    assert_eq!(image.len(), CONFIG.block_size * CONFIG.block_count);
    image
}

fn append_transaction(device: &mut RecoveryCut, addition: &[u8]) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        177,
    )?;
    let mut cache = [0; 128];
    let mut old_cache = [0; 128];
    let mut reader = mounted.open_append_file(b"/record", OpenFlags::RDONLY, &mut old_cache)?;
    let mut file =
        mounted.open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)?;
    let previous = file.size();
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    assert_eq!(
        mounted.write_append_file::<4>(&mut file, addition, &mut scratch)?,
        addition.len()
    );
    assert_eq!(mounted.stat(b"/record")?.size, previous);
    mounted.sync_append_file(&mut file)?;
    assert_eq!(
        mounted.stat(b"/record")?.size,
        previous + addition.len() as u32
    );
    let mut original = vec![0; previous as usize];
    assert_eq!(
        mounted.read_append_file(&mut reader, &mut original)?,
        original.len()
    );
    assert!(original.iter().all(|&b| b == 0x34));
    file.seek(0, SeekFrom::Start)?;
    assert_eq!(
        mounted.write_append_file::<4>(&mut file, &[0x55; 37], &mut scratch)?,
        37
    );
    mounted.close_append_file(&mut file)?;
    mounted.close_append_file(&mut reader)?;
    mounted.try_unmount().ok().expect("handles closed");
    Ok(())
}

fn check_mounted_incremental_append_interruption(old_len: usize) {
    let old = vec![0x34; old_len];
    let addition: Vec<u8> = (0..1000).map(|i| (i * 13 + 7) as u8).collect();
    let image = c_write(&c_format(), &old);
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    append_transaction(&mut complete, &addition).unwrap();
    let mut expected = old.clone();
    expected.extend_from_slice(&addition);
    let intermediate = expected.clone();
    expected.extend_from_slice(&[0x55; 37]);
    assert_eq!(c_read(complete.device.as_bytes()), expected);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(
                append_transaction(&mut failed, &addition).is_err(),
                "cut {cut}"
            );
            let recovered = c_read(failed.device.as_bytes());
            assert!(
                recovered == old || recovered == intermediate || recovered == expected,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn mounted_incremental_append_is_c_readable_at_all_interruption_points() {
    check_mounted_incremental_append_interruption(30);
    check_mounted_incremental_append_interruption(400);
}

fn create_append_transaction(device: &mut RecoveryCut, data: &[u8]) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        179,
    )?;
    let mut cache = [0; 128];
    let mut file = mounted.open_append_file(
        b"/record",
        OpenFlags::RDWR | OpenFlags::APPEND | OpenFlags::CREATE,
        &mut cache,
    )?;
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mounted.write_append_file::<2>(
        &mut file,
        data,
        &mut RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        },
    )?;
    mounted.close_append_file(&mut file)?;
    mounted.try_unmount().ok().expect("handle closed");
    Ok(())
}

#[test]
fn mounted_append_create_survives_interruptions() {
    let image = c_format();
    let data = [0xa7; 700];
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    create_append_transaction(&mut complete, &data).unwrap();
    assert_eq!(c_read(complete.device.as_bytes()), data);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(
                create_append_transaction(&mut failed, &data).is_err(),
                "cut {cut}"
            );
            let image = failed.device.as_bytes();
            if oracle("exists", Some("record"), image, &[]) != [0] {
                let recovered = c_read(image);
                assert!(
                    recovered.is_empty() || recovered == data,
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

#[test]
fn mounted_incremental_append_starts_empty_and_follows_rename() {
    let image = c_format();
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        178,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut file = mounted
        .open_append_file(
            b"/record",
            OpenFlags::RDWR | OpenFlags::APPEND | OpenFlags::CREATE | OpenFlags::EXCL,
            &mut cache,
        )
        .unwrap();
    let mut second_cache = [0; 128];
    assert!(matches!(
        mounted.open_append_file(
            b"/record",
            OpenFlags::RDWR | OpenFlags::APPEND | OpenFlags::CREATE | OpenFlags::EXCL,
            &mut second_cache,
        ),
        Err(Error::AlreadyExists)
    ));
    let data = [0x73; 1100];
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    mounted
        .write_append_file::<2>(
            &mut file,
            &data,
            &mut RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            },
        )
        .unwrap();
    file.seek(1150, SeekFrom::Start).unwrap();
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    assert_eq!(
        mounted.write_append_file::<2>(&mut file, &[], &mut scratch),
        Ok(0)
    );
    assert_eq!(file.size(), 1150);
    file.seek(0, SeekFrom::Start).unwrap();
    assert_eq!(
        mounted.write_append_file::<2>(&mut file, b"tail", &mut scratch),
        Ok(4)
    );
    let mut expected = data.to_vec();
    expected.resize(1150, 0);
    expected.extend_from_slice(b"tail");
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut seed = 0;
    mounted
        .with_write(|io, rcache, pcache, _, registry| {
            mutation::rename_tracked(
                registry,
                &ns,
                io,
                pcache,
                rcache,
                b"/record",
                b"/renamed",
                FILE_CONFIG,
                &mut seed,
                || Err(Error::NoSpace),
            )?;
            Ok(())
        })
        .unwrap();
    mounted.close_append_file(&mut file).unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("read", Some("renamed"), device.as_bytes(), &[]),
        expected
    );
}

fn c_write(image: &[u8], data: &[u8]) -> Vec<u8> {
    oracle("write", Some("record"), image, data)
}

fn c_read(image: &[u8]) -> Vec<u8> {
    oracle("read", Some("record"), image, &[])
}

#[test]
fn mounted_open_flags_match_c() {
    let cases = [
        (false, 0x101, OpenFlags::RDONLY | OpenFlags::CREATE),
        (
            false,
            0x301,
            OpenFlags::RDONLY | OpenFlags::CREATE | OpenFlags::EXCL,
        ),
        (true, 0x401, OpenFlags::RDONLY | OpenFlags::TRUNC),
        (true, 0x801, OpenFlags::RDONLY | OpenFlags::APPEND),
        (true, 0x203, OpenFlags::RDWR | OpenFlags::EXCL),
        (false, 0x203, OpenFlags::RDWR | OpenFlags::EXCL),
        (
            true,
            0x303,
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL,
        ),
        (
            false,
            0x703,
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL | OpenFlags::TRUNC,
        ),
    ];
    for (exists, bits, flags) in cases {
        let image = if exists {
            c_write(&c_format(), b"original")
        } else {
            c_format()
        };
        let value = format!("{bits}");
        let c_result = oracle_args("open-flags", &["record", &value], &image, &[]);
        let c_error = i32::from_le_bytes(c_result[..4].try_into().unwrap());
        let c_image = &c_result[4..];
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 1];
        let mut reservations = [const { ReservationSlot::empty() }; 16];
        let mut mounted = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            186,
        )
        .unwrap();
        let mut cache = [0; 128];
        let error = match mounted.open_append_file(b"/record", flags, &mut cache) {
            Ok(mut file) => {
                mounted.close_append_file(&mut file).unwrap();
                0
            }
            Err(error) => error.c_error().unwrap().code(),
        };
        assert_eq!(error, c_error, "flags {bits:#x}, exists {exists}");
        let device = mounted.try_unmount().ok().unwrap();
        let c_exists = oracle("exists", Some("record"), c_image, &[]);
        let rust_exists = oracle("exists", Some("record"), device.as_bytes(), &[]);
        assert_eq!(c_exists, rust_exists);
        if c_exists != [0] {
            assert_eq!(
                c_read(device.as_bytes()),
                c_read(c_image),
                "flags {bits:#x}"
            );
        }
    }
}

#[test]
fn mounted_buffered_open_flags_match_c() {
    let cases = [
        (false, 0x101, OpenFlags::RDONLY | OpenFlags::CREATE),
        (
            false,
            0x301,
            OpenFlags::RDONLY | OpenFlags::CREATE | OpenFlags::EXCL,
        ),
        (true, 0x401, OpenFlags::RDONLY | OpenFlags::TRUNC),
        (true, 0x801, OpenFlags::RDONLY | OpenFlags::APPEND),
        (true, 0x203, OpenFlags::RDWR | OpenFlags::EXCL),
        (false, 0x203, OpenFlags::RDWR | OpenFlags::EXCL),
        (
            true,
            0x303,
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL,
        ),
        (
            false,
            0x703,
            OpenFlags::RDWR | OpenFlags::CREATE | OpenFlags::EXCL | OpenFlags::TRUNC,
        ),
    ];
    for (exists, bits, flags) in cases {
        let image = if exists {
            c_write(&c_format(), b"original")
        } else {
            c_format()
        };
        let value = format!("{bits}");
        let c_result = oracle_args("open-flags", &["record", &value], &image, &[]);
        let c_error = i32::from_le_bytes(c_result[..4].try_into().unwrap());
        let c_image = &c_result[4..];
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 1];
        let mut reservations = [const { ReservationSlot::empty() }; 16];
        let mut mounted = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            186,
        )
        .unwrap();
        let mut cache = [0; 128];
        let mut buffer = [0; 512];
        let mut attrs = [];
        let error = match mounted.open_buffered_file(
            b"/record",
            flags,
            &mut buffer,
            &mut cache,
            &mut attrs,
        ) {
            Ok(mut file) => {
                assert_eq!(file.seek(-1, SeekFrom::Start), Err(Error::Invalid));
                let mut scratch = [0; 512];
                let mut reserved = [0; 16];
                let mut bitmap = [0; 8];
                let mut pairs = [TraversalPair::default(); 32];
                mounted
                    .close_buffered_file::<2>(
                        &mut file,
                        &mut scratch,
                        RegisteredTraversalScratch {
                            reserved: &mut reserved,
                            bitmap: &mut bitmap,
                            pairs: &mut pairs,
                        },
                    )
                    .unwrap();
                0
            }
            Err(error) => error.c_error().unwrap().code(),
        };
        assert_eq!(error, c_error, "flags {bits:#x}, exists {exists}");
        let device = mounted.try_unmount().ok().unwrap();
        let c_exists = oracle("exists", Some("record"), c_image, &[]);
        let rust_exists = oracle("exists", Some("record"), device.as_bytes(), &[]);
        assert_eq!(c_exists, rust_exists);
        if c_exists != [0] {
            assert_eq!(
                c_read(device.as_bytes()),
                c_read(c_image),
                "flags {bits:#x}"
            );
        }
    }
}

#[test]
fn mounted_unlinked_dirty_file_remains_readable_without_resurrection() {
    let old = vec![0x31; 400];
    let image = c_write(&c_format(), &old);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mounted = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        185,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut file = mounted
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mounted
        .write_append_file::<2>(&mut file, b"tail", &mut scratch)
        .unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut seed = 0;
    mounted
        .with_write(|io, rcache, pcache, _, registry| {
            mutation::remove_tracked(
                registry,
                &ns,
                io,
                pcache,
                rcache,
                b"/record",
                FILE_CONFIG,
                &mut seed,
                || Err(Error::NoSpace),
            )?;
            Ok(())
        })
        .unwrap();
    mounted.sync_append_file(&mut file).unwrap();
    file.seek(0, SeekFrom::Start).unwrap();
    let mut contents = vec![0; 404];
    assert_eq!(mounted.read_append_file(&mut file, &mut contents), Ok(404));
    assert_eq!(&contents[..400], old);
    assert_eq!(&contents[400..], b"tail");
    mounted.close_append_file(&mut file).unwrap();
    let device = mounted.try_unmount().ok().unwrap();
    assert_eq!(
        oracle("exists", Some("record"), device.as_bytes(), &[]),
        [0]
    );
}

#[test]
fn mounted_writes_with_more_than_64_open_ctz_chains() {
    let old = vec![0x31; 700];
    let image = c_write(&c_format(), &old);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 71];
    let mut reservations = [const { ReservationSlot::empty() }; 64];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        210,
    )
    .unwrap();
    let mut caches = [[0; 128]; 70];
    let mut readers = Vec::new();
    for cache in &mut caches {
        readers.push(
            mount
                .open_append_file(b"/record", OpenFlags::RDONLY, cache)
                .unwrap(),
        );
    }
    let mut cache = [0; 128];
    let mut writer = mount
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 64];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 64];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount.mkdir_path(b"/newdir").unwrap();
    mount.rename_path(b"/record", b"/renamed").unwrap();
    assert_eq!(
        mount.write_append_file::<0>(&mut writer, b"tail", &mut scratch),
        Ok(4)
    );
    mount.close_append_file(&mut writer).unwrap();
    for reader in &mut readers {
        let mut snapshot = vec![0; old.len()];
        assert_eq!(mount.read_append_file(reader, &mut snapshot), Ok(old.len()));
        assert_eq!(snapshot, old);
        mount.close_append_file(reader).unwrap();
    }
    let device = mount.try_unmount().ok().unwrap();
    let mut expected = old;
    expected.extend_from_slice(b"tail");
    assert_eq!(
        oracle("read", Some("renamed"), device.as_bytes(), &[]),
        expected
    );
    assert_eq!(
        oracle("exists", Some("newdir"), device.as_bytes(), &[]),
        [2]
    );
}

#[test]
fn first_block_data_error_can_retry_with_other_open_handles() {
    let mut expected = vec![0x31; 400];
    let image = c_write(&c_format(), &expected);
    expected.extend_from_slice(b"tail");
    assert_eq!(
        c_read(&oracle("first-erase-retry", Some("record"), &image, &[])),
        expected
    );
    for size in [20, 400] {
        for cut in [0, 1] {
            // A 4-byte append to 20 bytes only erases; the program waits for sync.
            if (size, cut) == (20, 1) {
                continue;
            }
            for torn in [false, true] {
                let old = vec![0x31; size];
                let image = oracle("write", Some("other"), &c_write(&c_format(), &old), b"old");
                let mut device = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                let options = littlefs_rust::c_port::config::Options {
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
                let mut read = [0; 128];
                let mut program = [0; 128];
                let mut lookahead = [0; 8];
                let mut slots = [const { FileSlot::empty() }; 3];
                let mut reservations = [const { ReservationSlot::empty() }; 48];
                let mut mount = lifecycle::mount_managed_writable(
                    &mut device,
                    options,
                    &mut read,
                    &mut program,
                    &mut lookahead,
                    &mut slots,
                    &mut reservations,
                    195,
                )
                .unwrap();
                let mut reader_cache = [0; 128];
                let mut cache = [0; 128];
                let mut other_cache = [0; 128];
                let mut reader = mount
                    .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
                    .unwrap();
                let mut file = mount
                    .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
                    .unwrap();
                let mut other_buffer = [0; 16];
                let mut attrs = [];
                let mut other = mount
                    .open_buffered_file(
                        b"/other",
                        OpenFlags::RDWR,
                        &mut other_buffer,
                        &mut other_cache,
                        &mut attrs,
                    )
                    .unwrap();
                other.write(b"new").unwrap();
                let mut reserved = [0; 48];
                let mut bitmap = [0; 8];
                let mut pairs = [TraversalPair::default(); 32];
                let mut scratch = RegisteredTraversalScratch {
                    reserved: &mut reserved,
                    bitmap: &mut bitmap,
                    pairs: &mut pairs,
                };
                assert_eq!(
                    mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
                    Err(Error::Io)
                );
                assert_eq!(file.tell(), size as u32);
                assert_eq!(mount.sync_append_file(&mut file), Ok(()));
                assert_eq!(
                    mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
                    Ok(4)
                );
                mount.close_append_file(&mut file).unwrap();
                let mut snapshot = vec![0; size];
                assert_eq!(mount.read_append_file(&mut reader, &mut snapshot), Ok(size));
                assert_eq!(snapshot, old);
                mount.close_append_file(&mut reader).unwrap();
                mount
                    .close_buffered_file::<2>(&mut other, &mut [0; 128], scratch)
                    .unwrap();
                let device = mount.try_unmount().ok().unwrap();
                let mut expected = old;
                expected.extend_from_slice(b"tail");
                assert_eq!(c_read(device.device.as_bytes()), expected);
                assert_eq!(
                    oracle("read", Some("other"), device.device.as_bytes(), &[]),
                    b"new"
                );
            }
        }
    }
}

struct RetryFault {
    device: MemoryBlockDevice,
    fail: std::rc::Rc<std::cell::Cell<u8>>,
}
impl BlockDevice for RetryFault {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.device.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if self.fail.get() == 2 || self.fail.get() == 8 || self.fail.get() == 23 {
            self.fail.set(0);
            self.device.prog(block, off, &data[..data.len() / 2])?;
            return Err(Error::Io);
        }
        if (20..23).contains(&self.fail.get()) {
            self.fail.set(self.fail.get() + 1);
        }
        self.device.prog(block, off, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        if self.fail.get() == 1 || self.fail.get() == 5 || self.fail.get() == 13 {
            self.fail.set(0);
            return Err(Error::Io);
        }
        if self.fail.get() == 4 {
            self.fail.set(5);
        } else if self.fail.get() == 6 {
            self.fail.set(7);
        } else if self.fail.get() == 7 {
            self.fail.set(8);
        } else if self.fail.get() == 11 {
            self.fail.set(12);
        } else if self.fail.get() == 12 {
            self.fail.set(13);
        }
        self.device.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        if self.fail.get() == 3 || self.fail.get() == 10 {
            self.fail.set(0);
            return Err(Error::Io);
        }
        if self.fail.get() == 9 {
            self.fail.set(10);
        }
        Ok(())
    }
}

#[test]
fn data_retry_preserves_prior_unpublished_writes_and_renamed_handles() {
    for kind in [1, 2] {
        let old = vec![0x31; 400];
        let image = c_write(&c_format(), &old);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 48];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            196,
        )
        .unwrap();
        let mut reader_cache = [0; 128];
        let mut cache = [0; 128];
        let mut reader = mount
            .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
            .unwrap();
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
            .unwrap();
        let mut reserved = [0; 48];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        mount
            .write_append_file::<2>(&mut file, b"before", &mut scratch)
            .unwrap();
        mount.rename_path(b"/record", b"/renamed").unwrap();
        // Program the buffered tail so the next append has to copy it.
        assert_eq!(mount.read_append_file(&mut file, &mut []), Ok(0));
        fail.set(kind);
        assert_eq!(
            mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
            Err(Error::Io)
        );
        assert_eq!(file.tell(), 406);
        assert_eq!(
            mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let mut snapshot = [0; 400];
        assert_eq!(mount.read_append_file(&mut reader, &mut snapshot), Ok(400));
        assert_eq!(&snapshot[..], old);
        mount.close_append_file(&mut reader).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        expected.extend_from_slice(b"beforetail");
        assert_eq!(
            oracle("read", Some("renamed"), device.device.as_bytes(), &[]),
            expected
        );
    }
}

#[test]
fn retry_data_sync_without_an_intervening_write_matches_c() {
    let image = c_write(&c_format(), &[0x31; 400]);
    let c_image = oracle("sync-retry", Some("record"), &image, &[]);
    let fail = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut device = RetryFault {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        fail: fail.clone(),
    };
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        197,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut file = mount
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount
        .write_append_file::<2>(&mut file, b"before", &mut scratch)
        .unwrap();
    fail.set(3);
    assert_eq!(mount.sync_append_file(&mut file), Err(Error::Io));
    assert_eq!(mount.sync_append_file(&mut file), Ok(()));
    let mut reader_cache = [0; 128];
    let mut reader = mount
        .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
        .unwrap();
    let mut published = [0; 406];
    assert_eq!(mount.read_append_file(&mut reader, &mut published), Ok(406));
    let mut expected = vec![0x31; 400];
    expected.extend_from_slice(b"before");
    assert_eq!(published.as_slice(), expected);
    mount.close_append_file(&mut reader).unwrap();
    mount.close_append_file(&mut file).unwrap();
    let device = mount.try_unmount().ok().unwrap();
    assert_eq!(c_read(device.device.as_bytes()), expected);
    assert_eq!(c_read(&c_image), expected);
}

#[test]
fn metadata_sync_failure_is_erred_in_c_and_poisoned_in_rust() {
    let old = vec![0x31; 400];
    let image = c_write(&c_format(), &old);
    let c_image = oracle("sync-commit-fail", Some("record"), &image, &[]);
    let fail = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut device = RetryFault {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        fail: fail.clone(),
    };
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        200,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut file = mount
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount
        .write_append_file::<2>(&mut file, b"before", &mut scratch)
        .unwrap();
    fail.set(9);
    assert_eq!(mount.sync_append_file(&mut file), Err(Error::Io));
    assert!(mount.registry_mut().is_poisoned());
    assert_eq!(mount.sync_append_file(&mut file), Ok(()));
    mount.close_append_file(&mut file).unwrap();
    assert!(mount.try_unmount().is_err());
    let mut published = old.clone();
    published.extend_from_slice(b"before");
    for contents in [c_read(&c_image), c_read(device.device.as_bytes())] {
        assert!(contents == old || contents == published);
    }
}

#[test]
fn partial_append_retries_with_pinned_chains_like_c() {
    for (failure, renamed, inline) in [
        (4, false, false),
        (6, false, false),
        (7, true, false),
        (4, false, true),
    ] {
        let old = vec![0x31; if inline { 20 } else { 400 }];
        let image = c_write(&c_format(), &old);
        let command = if inline {
            "partial-inline-erase-retry"
        } else {
            "partial-erase-retry"
        };
        let c_image = oracle(command, Some("record"), &image, &[]);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 48];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            199,
        )
        .unwrap();
        let mut reader_cache = [0; 128];
        let mut cache = [0; 128];
        let mut reader = mount
            .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
            .unwrap();
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
            .unwrap();
        let mut reserved = [0; 48];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        if renamed {
            mount
                .write_append_file::<2>(&mut file, b"before", &mut scratch)
                .unwrap();
            mount.rename_path(b"/record", b"/renamed").unwrap();
        }
        fail.set(failure);
        assert_eq!(
            mount.write_append_file::<2>(&mut file, &[b'P'; 1200], &mut scratch),
            Err(Error::Io)
        );
        assert_eq!(file.tell(), 512);
        assert_eq!(mount.sync_append_file(&mut file), Ok(()));
        assert_eq!(
            mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let mut snapshot = vec![0; old.len()];
        assert_eq!(
            mount.read_append_file(&mut reader, &mut snapshot),
            Ok(old.len())
        );
        assert_eq!(snapshot, old);
        mount.close_append_file(&mut reader).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        if renamed {
            expected.extend_from_slice(b"before");
        }
        expected.resize(512, b'P');
        expected.extend_from_slice(b"tail");
        let path = if renamed { "renamed" } else { "record" };
        assert_eq!(
            oracle("read", Some(path), device.device.as_bytes(), &[]),
            expected
        );
        if !renamed {
            assert_eq!(c_read(&c_image), expected);
        }
    }
}

#[test]
fn partial_gap_fill_retries_at_c_position() {
    for (size, failure, position, command) in [
        (400, 1, 400, "gap-first-erase-retry"),
        (20, 1, 64, "gap-inline-first-erase-retry"),
        (0, 1, 64, "gap-inline-empty-retry"),
        (20, 1, 20, "gap-inline-disabled-retry"),
        (400, 20, 511, "gap-program-retry"),
        (400, 4, 512, "gap-erase-retry"),
        (20, 4, 512, "gap-erase-retry"),
    ] {
        let old = vec![0x31; size];
        let image = c_write(&c_format(), &old);
        let c_image = oracle(command, Some("record"), &image, &[]);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
            geometry: GEOMETRY,
            lookahead_size: 8,
            block_cycles: -1,
            compact_thresh: 0,
            name_max: 0,
            file_max: 0,
            attr_max: 0,
            metadata_max: 0,
            inline_max: if command == "gap-inline-disabled-retry" {
                littlefs_rust::c_port::config::DISABLED
            } else {
                0
            },
            disk_version: 0,
        };
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 48];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            211,
        )
        .unwrap();
        let mut reader_cache = [0; 128];
        let mut cache = [0; 128];
        let mut reader = mount
            .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
            .unwrap();
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR, &mut cache)
            .unwrap();
        let mut reserved = [0; 48];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        assert_eq!(file.seek(1400, SeekFrom::Start), Ok(1400));
        fail.set(failure);
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"target", &mut scratch),
            Err(Error::Io)
        );
        assert_eq!(file.tell(), position);
        assert_eq!(mount.sync_append_file(&mut file), Ok(()));
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let mut snapshot = vec![0; old.len()];
        assert_eq!(
            mount.read_append_file(&mut reader, &mut snapshot),
            Ok(old.len())
        );
        assert_eq!(snapshot, old);
        mount.close_append_file(&mut reader).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        expected.resize(position as usize, 0);
        expected.extend_from_slice(b"tail");
        assert_eq!(c_read(device.device.as_bytes()), expected);
        assert_eq!(c_read(&c_image), expected);
    }
}

#[test]
fn partial_overwrite_retries_with_original_suffix_like_c() {
    for (length, restoring_failure) in [(20, 0), (1500, 0), (1500, 1), (1500, 2), (1500, 4)] {
        let old: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
        let image = c_write(&c_format(), &old);
        let c_image = oracle("overwrite-erase-retry", Some("record"), &image, &[]);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 48];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            212,
        )
        .unwrap();
        let mut reader_cache = [0; 128];
        let mut cache = [0; 128];
        let mut reader = mount
            .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
            .unwrap();
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR, &mut cache)
            .unwrap();
        let mut reserved = [0; 48];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        fail.set(4);
        assert_eq!(
            mount.write_append_file::<0>(&mut file, &vec![b'W'; 900], &mut scratch),
            Err(Error::Io)
        );
        assert_eq!(file.tell(), 512);
        assert_eq!(file.size(), 512.max(length as u32));
        assert_eq!(mount.sync_append_file(&mut file), Ok(()));
        if restoring_failure != 0 {
            fail.set(restoring_failure);
            assert_eq!(
                mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
                Err(Error::Io)
            );
            assert_eq!(file.tell(), 512);
            assert_eq!(file.size(), 1500);
        }
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let mut snapshot = vec![0; old.len()];
        assert_eq!(
            mount.read_append_file(&mut reader, &mut snapshot),
            Ok(old.len())
        );
        assert_eq!(snapshot, old);
        mount.close_append_file(&mut reader).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        expected.resize(expected.len().max(516), 0);
        expected[..512].fill(b'W');
        expected[512..516].copy_from_slice(b"tail");
        assert_eq!(c_read(device.device.as_bytes()), expected);
        assert_eq!(c_read(&c_image), expected);
    }
}

#[test]
fn full_disk_writes_stop_where_c_does_and_leave_the_mount_usable() {
    for (old_len, seek, appends) in [
        (400, 400, 0),
        (400, 100, 0),
        (20, 20, 0),
        (20000, 100, 0),
        (400, 3000, 0),
        // Superseded copies of the tail block must not fill the disk.
        (600, 600, 1000),
    ] {
        let image = c_write(&c_format(), &vec![b'r'; old_len]);
        let image = oracle("write", Some("other"), &image, &[b'o'; 2000]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 80];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            213,
        )
        .unwrap();
        let mut cache = [0; 128];
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR, &mut cache)
            .unwrap();
        let mut reserved = [0; 80];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        file.seek(seek, SeekFrom::Start).unwrap();

        if appends != 0 {
            for _ in 0..appends {
                mount
                    .write_append_file::<0>(&mut file, b"0123456789", &mut scratch)
                    .unwrap();
            }
            mount.close_append_file(&mut file).unwrap();
            let mut expected = vec![b'r'; old_len];
            expected.extend(b"0123456789".repeat(appends));
            let device = mount.try_unmount().ok().unwrap();
            assert_eq!(c_read(device.as_bytes()), expected);
            continue;
        }

        let output = oracle_args("fill-write", &["record", &seek.to_string()], &image, &[]);
        let (report, c_image) = output.split_at(output.len() - image.len());
        let report: Vec<i64> = std::str::from_utf8(report)
            .unwrap()
            .split_whitespace()
            .map(|value| value.parse().unwrap())
            .collect();
        let full = -28;
        for (data, expected) in [
            (vec![b'F'; 40000], &report[..3]),
            (b"tail".to_vec(), &report[4..7]),
        ] {
            assert_eq!(expected[0], full);
            assert_eq!(
                mount.write_append_file::<0>(&mut file, &data, &mut scratch),
                Err(Error::NoSpace)
            );
            assert_eq!(
                [i64::from(file.tell()), i64::from(file.size())],
                expected[1..]
            );
            assert_eq!(mount.sync_append_file(&mut file), Ok(()));
        }
        mount.close_append_file(&mut file).unwrap();
        assert_eq!(mount.remove_path(b"/other"), Ok(()));
        let device = mount.try_unmount().ok().unwrap();
        assert_eq!(c_read(device.as_bytes()), c_read(c_image));
    }
}

#[test]
fn mounted_directory_cursors_follow_mutations_like_c() {
    use littlefs_rust::c_port::open_files::DirectorySlot;
    let image = c_format();
    let expected = oracle("directory-fixups", Some("/"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut files = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut existing_cursor;
    let final_position;
    {
        let mut directories = [DirectorySlot::empty(), DirectorySlot::empty()];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            213,
        )
        .unwrap();
        mount.attach_directory_slots(&mut directories).unwrap();
        mount.mkdir_path(b"/a").unwrap();
        mount.mkdir_path(b"/c").unwrap();
        let namespace = Namespace {
            root: mount.managed().root().pair,
            disk_version: mount.managed().config().file.disk_version,
            global: Some(mount.managed().global_state()),
        };
        existing_cursor = mount
            .with_read(|io, cache| namespace.open_dir(io, cache, b"/", &mut 0))
            .unwrap();
        let d1 = mount
            .register_directory_cursor(&mut existing_cursor)
            .unwrap();
        let d2 = mount.open_directory(b"/").unwrap();
        assert!(matches!(mount.open_directory(b"/"), Err(Error::NoMemory)));
        let mut name = [0; 256];
        for _ in 0..3 {
            mount.read_directory_into(d1, &mut name).unwrap().unwrap();
        }
        for _ in 0..2 {
            mount.read_directory_into(d2, &mut name).unwrap().unwrap();
        }
        mount.mkdir_path(b"/b").unwrap();
        let mut actual = vec![
            mount.tell_directory(d1).unwrap() as u8,
            mount.tell_directory(d2).unwrap() as u8,
        ];
        actual.push(
            mount
                .read_directory_into(d1, &mut name)
                .unwrap()
                .unwrap()
                .name[0],
        );
        actual.push(
            mount
                .read_directory_into(d2, &mut name)
                .unwrap()
                .unwrap()
                .name[0],
        );
        mount.rename_path(b"/c", b"/z").unwrap();
        actual.push(mount.tell_directory(d1).unwrap() as u8);
        actual.push(mount.tell_directory(d2).unwrap() as u8);
        actual.push(
            mount
                .read_directory_into(d2, &mut name)
                .unwrap()
                .unwrap()
                .name[0],
        );
        mount.remove_path(b"/a").unwrap();
        actual.push(mount.tell_directory(d2).unwrap() as u8);
        actual.push(
            mount
                .read_directory_into(d2, &mut name)
                .unwrap()
                .unwrap()
                .name[0],
        );
        mount.seek_directory(d2, 2).unwrap();
        actual.push(
            mount
                .read_directory_into(d2, &mut name)
                .unwrap()
                .unwrap()
                .name[0],
        );
        actual.push(mount.tell_directory(d2).unwrap() as u8);
        assert_eq!(actual, expected);
        let mut mount = mount
            .try_unmount()
            .err()
            .expect("open directories must prevent unmount");
        final_position = mount.tell_directory(d1).unwrap();
        mount.close_directory(d1).unwrap();
        mount.close_directory(d2).unwrap();
        assert_eq!(mount.close_directory(d1), Err(Error::BadFile));
        assert!(mount.try_unmount().is_ok());
    }
    assert_eq!(existing_cursor.tell(), final_position);
}

#[test]
fn unlinked_open_directory_stays_pinned_until_close() {
    use littlefs_rust::c_port::open_files::DirectorySlot;
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &c_format()).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut files = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut directories = [DirectorySlot::empty()];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        214,
    )
    .unwrap();
    mount.attach_directory_slots(&mut directories).unwrap();
    mount.mkdir_path(b"/gone").unwrap();
    let dir = mount.open_directory(b"/gone").unwrap();
    mount.remove_path(b"/gone").unwrap();
    for path in [b"/a", b"/b", b"/c", b"/d"] {
        mount.mkdir_path(path).unwrap();
    }
    let mut name = [0; 32];
    assert_eq!(
        mount
            .read_directory_into(dir, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b"."
    );
    assert_eq!(
        mount
            .read_directory_into(dir, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b".."
    );
    assert!(mount.read_directory_into(dir, &mut name).unwrap().is_none());
    mount.seek_directory(dir, 0).unwrap();
    assert_eq!(
        mount
            .read_directory_into(dir, &mut name)
            .unwrap()
            .unwrap()
            .name,
        b"."
    );
    mount.close_directory(dir).unwrap();
    assert!(mount.try_unmount().is_ok());
}

#[test]
fn inline_prefix_conversion_failure_can_retry_on_same_handle() {
    for failure in [1, 2] {
        let old = vec![0x31; 20];
        let image = c_write(&c_format(), &old);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut files = [const { FileSlot::empty() }; 1];
        let mut reservations = [const { ReservationSlot::empty() }; 32];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            215,
        )
        .unwrap();
        let mut cache = [0; 128];
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
            .unwrap();
        let mut reserved = [0; 32];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        fail.set(failure);
        assert_eq!(
            mount.write_append_file::<0>(&mut file, &vec![b'W'; 900], &mut scratch),
            Err(Error::Io)
        );
        assert_eq!(file.tell(), 20);
        assert_eq!(file.size(), 20);
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        expected.extend_from_slice(b"tail");
        assert_eq!(c_read(device.device.as_bytes()), expected);
    }
}

#[test]
fn inline_gap_program_failure_keeps_prefix_and_progress() {
    for retry_fault in [0, 1, 2, 4] {
        let old = vec![0x31; 20];
        let image = c_write(&c_format(), &old);
        let fail = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = RetryFault {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            fail: fail.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut files = [const { FileSlot::empty() }; 1];
        let mut reservations = [const { ReservationSlot::empty() }; 32];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            216,
        )
        .unwrap();
        let mut cache = [0; 128];
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR, &mut cache)
            .unwrap();
        let mut reserved = [0; 32];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        file.seek(1400, SeekFrom::Start).unwrap();
        fail.set(20);
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"target", &mut scratch),
            Err(Error::Io)
        );
        let position = file.tell();
        assert!(position > old.len() as u32 && position < 512);
        assert_eq!(file.size(), position);
        let mut partial = 0;
        if retry_fault != 0 {
            fail.set(retry_fault);
            assert_eq!(
                mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
                Err(Error::Io)
            );
            // As in C, bytes buffered before the failure stay written.
            partial = (file.tell() - position) as usize;
            assert!(partial < 4);
            assert_eq!(file.size(), file.tell());
        }
        assert_eq!(
            mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
            Ok(4)
        );
        mount.close_append_file(&mut file).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        let mut expected = old;
        expected.resize(position as usize, 0);
        expected.extend_from_slice(&b"tail"[..partial]);
        expected.extend_from_slice(b"tail");
        assert_eq!(c_read(device.device.as_bytes()), expected);
    }
}

/// Silently corrupts every program to the first block programmed after arming.
struct BadProg {
    device: MemoryBlockDevice,
    armed: std::rc::Rc<std::cell::Cell<bool>>,
    bad: Option<u32>,
    erases: std::rc::Rc<std::cell::Cell<usize>>,
}
impl BlockDevice for BadProg {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.device.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if self.armed.replace(false) {
            self.bad = Some(block);
        }
        if self.bad == Some(block) {
            let flipped: Vec<u8> = data.iter().map(|byte| byte & 0x0f).collect();
            return self.device.prog(block, off, &flipped);
        }
        self.device.prog(block, off, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.erases.set(self.erases.get() + 1);
        self.device.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        Ok(())
    }
}

#[test]
fn buffered_appends_limit_wear_and_survive_failed_programs() {
    // Chunk length, and the append before which the open block goes bad.
    for (length, bad_at) in [(10, None), (10, Some(5)), (10, Some(20)), (200, Some(2))] {
        let image = c_write(&c_format(), b"");
        let armed = std::rc::Rc::new(std::cell::Cell::new(false));
        let erases = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut device = BadProg {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            armed: armed.clone(),
            bad: None,
            erases: erases.clone(),
        };
        let options = littlefs_rust::c_port::config::Options {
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
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut files = [const { FileSlot::empty() }; 1];
        let mut reservations = [const { ReservationSlot::empty() }; 32];
        let mut mount = lifecycle::mount_managed_writable(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            217,
        )
        .unwrap();
        let mut cache = [0; 128];
        let mut file = mount
            .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
            .unwrap();
        let mut reserved = [0; 32];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let mut expected = Vec::new();
        for append in 0..100 {
            if bad_at == Some(append) {
                armed.set(true);
            }
            let chunk = vec![append as u8; length];
            assert_eq!(
                mount.write_append_file::<0>(&mut file, &chunk, &mut scratch),
                Ok(length),
                "append {append} of {length} bytes"
            );
            expected.extend_from_slice(&chunk);
            if expected.len() > 8000 {
                break;
            }
        }
        mount.close_append_file(&mut file).unwrap();
        let device = mount.try_unmount().ok().unwrap();
        assert_eq!(c_read(device.device.as_bytes()), expected);
        if length == 10 {
            assert!(erases.get() <= 4, "{} erases", erases.get());
        }
    }
}

#[test]
fn failed_flush_during_sync_errs_like_c_and_keeps_buffered_data() {
    let image = c_write(&c_format(), b"old");
    let fail = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut device = RetryFault {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        fail: fail.clone(),
    };
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut files = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        218,
    )
    .unwrap();
    let mut cache = [0; 128];
    let mut file = mount
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount
        .write_append_file::<0>(&mut file, b"buffered", &mut scratch)
        .unwrap();
    fail.set(2);
    assert_eq!(mount.sync_append_file(&mut file), Err(Error::Io));
    assert_eq!(mount.sync_append_file(&mut file), Ok(()));
    assert_eq!(
        mount.write_append_file::<0>(&mut file, b"tail", &mut scratch),
        Ok(4)
    );
    mount.close_append_file(&mut file).unwrap();
    let device = mount.try_unmount().ok().unwrap();
    assert_eq!(c_read(device.device.as_bytes()), b"oldbufferedtail");
}

struct PublishCut {
    device: MemoryBlockDevice,
    cut: std::rc::Rc<std::cell::Cell<Option<usize>>>,
    operations: std::rc::Rc<std::cell::Cell<usize>>,
    active: std::rc::Rc<std::cell::Cell<bool>>,
    kinds: std::rc::Rc<std::cell::Cell<u8>>,
    torn: bool,
}

impl PublishCut {
    fn hit(&self, kind: u8) -> bool {
        if !self.active.get() {
            return false;
        }
        self.kinds.set(self.kinds.get() | kind);
        let count = self.operations.get();
        self.operations.set(count + 1);
        if self.cut.get() == Some(count) {
            self.cut.set(None);
            true
        } else {
            false
        }
    }
}
impl BlockDevice for PublishCut {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.device.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if self.hit(1) {
            if self.torn {
                self.device.prog(block, off, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.device.prog(block, off, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        if self.hit(2) {
            return Err(Error::Io);
        }
        self.device.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        if self.hit(4) {
            return Err(Error::Io);
        }
        self.device.sync()
    }
}

fn snapshot_publish_retry(cut_at: Option<usize>, torn: bool, repetitions: usize) -> (usize, u8) {
    use std::{cell::Cell, rc::Rc};
    let old = vec![0x31; 400];
    let mut image = c_write(&c_format(), &old);
    for _ in 0..repetitions {
        image = c_write(&image, &old);
    }
    let cut = Rc::new(Cell::new(cut_at));
    let operations = Rc::new(Cell::new(0));
    let active = Rc::new(Cell::new(false));
    let kinds = Rc::new(Cell::new(0));
    let mut device = PublishCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: operations.clone(),
        active: active.clone(),
        kinds: kinds.clone(),
        torn,
    };
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 48];
    let mut mount = lifecycle::mount_managed_writable(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        198,
    )
    .unwrap();
    let mut reader_cache = [0; 128];
    let mut cache = [0; 128];
    let mut reader = mount
        .open_append_file(b"/record", OpenFlags::RDONLY, &mut reader_cache)
        .unwrap();
    let mut file = mount
        .open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
        .unwrap();
    let mut reserved = [0; 48];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount
        .write_append_file::<2>(&mut file, b"before", &mut scratch)
        .unwrap();
    mount.rename_path(b"/record", b"/renamed").unwrap();
    active.set(true);
    let result = mount.sync_append_file(&mut file);
    active.set(false);
    let count = operations.get();
    if cut_at.is_some() {
        assert_eq!(
            result,
            Err(Error::Io),
            "cut={cut_at:?} torn={torn} repetitions={repetitions}"
        );
    } else {
        result.unwrap();
    }
    assert_eq!(mount.sync_append_file(&mut file), Ok(()));
    assert_eq!(
        mount.write_append_file::<2>(&mut file, b"tail", &mut scratch),
        Ok(4),
        "cut={cut_at:?} torn={torn} repetitions={repetitions}"
    );
    mount.close_append_file(&mut file).unwrap();
    let mut snapshot = [0; 400];
    assert_eq!(mount.read_append_file(&mut reader, &mut snapshot), Ok(400));
    assert_eq!(&snapshot[..], &old);
    mount.close_append_file(&mut reader).unwrap();
    let device = mount.try_unmount().ok().unwrap();
    let mut expected = old;
    expected.extend_from_slice(b"beforetail");
    assert_eq!(
        oracle("read", Some("renamed"), device.device.as_bytes(), &[]),
        expected
    );
    (count, kinds.get())
}

#[test]
fn retry_snapshot_publication_at_each_io_cut_with_open_renamed_handles() {
    let mut kinds = 0;
    for repetitions in 0..30 {
        let (count, observed) = snapshot_publish_retry(None, false, repetitions);
        kinds |= observed;
        assert!(count > 0);
        for cut in 0..count {
            for torn in [false, true] {
                snapshot_publish_retry(Some(cut), torn, repetitions);
            }
        }
        if kinds == 7 {
            break;
        }
    }
    assert_eq!(kinds, 7, "test must exercise program, erase and sync");
}

fn erred_append_transaction(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        183,
    )?;
    let mut cache = [0; 128];
    let mut file =
        mounted.open_append_file(b"/record", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)?;
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let result = mounted
        .write_append_file::<2>(&mut file, &[0xc8; 700], &mut scratch)
        .and_then(|_| mounted.sync_append_file(&mut file));
    if let Err(error) = result {
        if !mounted.registry_mut().is_poisoned() {
            mounted.sync_append_file(&mut file)?;
            mounted.close_append_file(&mut file)?;
            assert!(mounted.try_unmount().is_ok());
            return Err(error);
        }
        assert_eq!(mounted.sync_append_file(&mut file), Ok(()));
        assert_eq!(mounted.close_append_file(&mut file), Ok(()));
        assert_eq!(mounted.close_append_file(&mut file), Err(Error::BadFile));
        assert!(mounted.try_unmount().is_err());
        return Err(error);
    }
    mounted.close_append_file(&mut file)?;
    mounted.try_unmount().ok().expect("handle closed");
    Ok(())
}

#[test]
fn errored_mounted_handle_syncs_and_closes_without_publication() {
    let old = vec![0x31; 400];
    let image = c_write(&c_format(), &old);
    let mut expected = old.clone();
    expected.extend_from_slice(&[0xc8; 700]);
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    erred_append_transaction(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(erred_append_transaction(&mut failed).is_err(), "cut {cut}");
            let contents = c_read(failed.device.as_bytes());
            assert!(
                contents == old || contents == expected,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_attribute_relocation<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        193,
    )?;
    let mut cache = [0; 128];
    let mut reader_cache = [0; 128];
    let mut reader =
        mount.open_append_file(b"/dir/record", OpenFlags::RDONLY, &mut reader_cache)?;
    let mut value = [0x53; 96];
    let mut attrs = [littlefs_rust::c_port::attributes::OpenAttribute {
        kind: 7,
        buffer: &mut value,
    }];
    let mut file = mount.open_append_file_configured(
        b"/dir/record",
        OpenFlags::WRONLY,
        &mut cache,
        &mut attrs,
    )?;
    let before = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    mount.sync_append_file(&mut file)?;
    let after = mount
        .registry_mut()
        .identities()?
        .next()
        .unwrap()
        .1
        .unwrap();
    assert!(after.pair != before.pair && after.pair != [before.pair[1], before.pair[0]]);
    mount.close_append_file(&mut file)?;
    mount.close_append_file(&mut reader)?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_attributes_trigger_relocation_and_recover_each_cut() {
    let mut image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let config = FileConfig {
        block_cycles: 1,
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut found = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
        let dir = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&dir).unwrap()
            && dir.erased
            && dir.offset + 30 <= 256
            && dir.offset + 130 > 256
        {
            found = true;
            break;
        }
        image = oracle("write", Some("dir/record"), &image, b"nested");
    }
    assert!(found, "failed to prepare attribute-triggered relocation");
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    mounted_attribute_relocation(&mut complete).unwrap();
    assert_eq!(
        oracle(
            "getattr",
            Some("dir/record"),
            complete.device.as_bytes(),
            &[]
        ),
        [0x53; 96]
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_attribute_relocation(&mut failed).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested"
            );
        }
    }
}

fn erred_buffered_transaction(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        194,
    )?;
    let mut cache = [0; 128];
    let mut buffer = [0; 1200];
    let mut attrs = [];
    let mut file = mounted.open_buffered_file(
        b"/record",
        OpenFlags::RDWR | OpenFlags::APPEND,
        &mut buffer,
        &mut cache,
        &mut attrs,
    )?;
    file.write(&[0xc8; 700])?;
    let mut scratch = [0; 512];
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    macro_rules! traversal {
        () => {
            RegisteredTraversalScratch {
                reserved: &mut reserved,
                bitmap: &mut bitmap,
                pairs: &mut pairs,
            }
        };
    }
    let result = mounted.sync_buffered_file::<2>(&mut file, &mut scratch, traversal!());
    if let Err(error) = result {
        assert_eq!(
            mounted.sync_buffered_file::<2>(&mut file, &mut scratch, traversal!()),
            Ok(())
        );
        assert_eq!(
            mounted.close_buffered_file::<2>(&mut file, &mut scratch, traversal!()),
            Ok(())
        );
        assert_eq!(
            mounted.close_buffered_file::<2>(&mut file, &mut scratch, traversal!()),
            Err(Error::BadFile)
        );
        assert!(mounted.try_unmount().is_err());
        return Err(error);
    }
    mounted.close_buffered_file::<2>(&mut file, &mut scratch, traversal!())?;
    assert!(mounted.try_unmount().is_ok());
    Ok(())
}

#[test]
fn errored_buffered_handle_syncs_and_closes_without_publication() {
    let old = vec![0x31; 400];
    let image = c_write(&c_format(), &old);
    let mut expected = old.clone();
    expected.extend_from_slice(&[0xc8; 700]);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    erred_buffered_transaction(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(erred_buffered_transaction(&mut failed).is_err());
            let recovered = c_read(failed.device.as_bytes());
            assert!(
                recovered == old || recovered == expected,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn mounted_streaming_relocation_sync<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: 1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 16];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        184,
    )?;
    let mut cache = [0; 128];
    let mut old_cache = [0; 128];
    let mut reader = mount.open_append_file(b"/dir/record", OpenFlags::RDONLY, &mut old_cache)?;
    let mut file = mount.open_append_file(b"/dir/record", OpenFlags::RDWR, &mut cache)?;
    let mut reserved = [0; 16];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mount.write_append_file::<4>(&mut file, b"X", &mut scratch)?;
    mount.sync_append_file(&mut file)?;
    let mut old = [0; 6];
    assert_eq!(mount.read_append_file(&mut reader, &mut old)?, 6);
    assert_eq!(&old, b"nested");
    mount.close_append_file(&mut file)?;
    mount.close_append_file(&mut reader)?;
    mount.try_unmount().ok().expect("handles closed");
    Ok(())
}

#[test]
fn mounted_streaming_relocation_recovers_at_every_cut() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let separate = oracle("mkdir", Some("other"), &image, &[]);
    for image in [image, separate] {
        let image = mounted_relocation_fixture(image);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        mounted_streaming_relocation_sync(&mut complete).unwrap();
        assert_eq!(
            oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
            b"Xested"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(
                    mounted_streaming_relocation_sync(&mut failed).is_err(),
                    "cut {cut}"
                );
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                let contents = oracle("read", Some("dir/record"), &repaired, &[]);
                assert!(
                    contents == b"nested" || contents == b"Xested",
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn configured_append_transaction(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 1];
    let mut reservations = [const { ReservationSlot::empty() }; 32];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        182,
    )?;
    let mut cache = [0; 128];
    let mut value = [0; 3];
    let mut attrs = [attributes::OpenAttribute {
        kind: 7,
        buffer: &mut value,
    }];
    let mut file = mounted.open_append_file_configured(
        b"/record",
        OpenFlags::RDWR | OpenFlags::APPEND,
        &mut cache,
        &mut attrs,
    )?;
    assert_eq!(file.attribute_buffer_mut(0).unwrap(), b"old");
    file.attribute_buffer_mut(0)
        .unwrap()
        .copy_from_slice(b"new");
    let mut reserved = [0; 32];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    mounted.write_append_file::<2>(&mut file, &[0xb2; 700], &mut scratch)?;
    mounted.sync_append_file(&mut file)?;
    file.attribute_buffer_mut(0)
        .unwrap()
        .copy_from_slice(b"bad");
    mounted.close_append_file(&mut file)?;
    mounted.try_unmount().ok().expect("handle closed");
    Ok(())
}

#[test]
fn mounted_configured_data_and_attributes_commit_atomically() {
    for length in [30, 400] {
        let old = vec![0x31; length];
        let image = oracle(
            "setattr",
            Some("record"),
            &c_write(&c_format(), &old),
            b"old",
        );
        let mut expected = old.clone();
        expected.extend_from_slice(&[0xb2; 700]);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        configured_append_transaction(&mut complete).unwrap();
        assert_eq!(c_read(complete.device.as_bytes()), expected);
        assert_eq!(
            oracle("getattr", Some("record"), complete.device.as_bytes(), &[]),
            b"new"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(
                    configured_append_transaction(&mut failed).is_err(),
                    "cut {cut}"
                );
                let contents = c_read(failed.device.as_bytes());
                let attr = oracle("getattr", Some("record"), failed.device.as_bytes(), &[]);
                assert!(
                    (contents == old && attr == b"old") || (contents == expected && attr == b"new"),
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn truncate_transaction(
    device: &mut RecoveryCut,
    old: &[u8],
    target: usize,
    open_trunc: bool,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 48];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        181,
    )?;
    let mut cache = [0; 128];
    let mut old_cache = [0; 128];
    let mut reader = mounted.open_append_file(b"/record", OpenFlags::RDONLY, &mut old_cache)?;
    let flags = if open_trunc {
        OpenFlags::RDWR | OpenFlags::TRUNC
    } else {
        OpenFlags::RDWR
    };
    let mut file = mounted.open_append_file(b"/record", flags, &mut cache)?;
    let mut reserved = [0; 48];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    file.seek(17, SeekFrom::Start)?;
    mounted.truncate_append_file::<4>(&mut file, target as u32, &mut scratch)?;
    assert_eq!(file.tell(), 17);
    assert_eq!(file.size(), target as u32);
    assert_eq!(mounted.stat(b"/record")?.size, old.len() as u32);
    let mut old_read = vec![0; old.len()];
    assert_eq!(
        mounted.read_append_file(&mut reader, &mut old_read)?,
        old.len()
    );
    assert_eq!(old_read, old);
    mounted.close_append_file(&mut file)?;
    mounted.close_append_file(&mut reader)?;
    mounted.try_unmount().ok().expect("handles closed");
    Ok(())
}

#[test]
fn mounted_truncate_survives_interruptions() {
    for (length, target, open_trunc) in [
        (30, 8, false),
        (1400, 0, false),
        (1400, 600, false),
        (30, 800, false),
        (1400, 0, true),
    ] {
        let old: Vec<u8> = (0..length).map(|i| (i * 19 + 5) as u8).collect();
        let image = c_write(&c_format(), &old);
        let mut expected = if open_trunc { Vec::new() } else { old.clone() };
        expected.resize(target, 0);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        truncate_transaction(&mut complete, &old, target, open_trunc).unwrap();
        assert_eq!(c_read(complete.device.as_bytes()), expected);
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(
                    truncate_transaction(&mut failed, &old, target, open_trunc).is_err(),
                    "cut {cut}"
                );
                let recovered = c_read(failed.device.as_bytes());
                assert!(
                    recovered == old || recovered == expected,
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn overwrite_transaction(
    device: &mut RecoveryCut,
    old: &[u8],
    offset: usize,
) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 48];
    let mut mounted = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        180,
    )?;
    let mut cache = [0; 128];
    let mut old_cache = [0; 128];
    let mut file = mounted.open_append_file(b"/record", OpenFlags::RDWR, &mut cache)?;
    let mut reader = mounted.open_append_file(b"/record", OpenFlags::RDONLY, &mut old_cache)?;
    let mut reserved = [0; 48];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 32];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    file.seek(offset as i32, SeekFrom::Start)?;
    assert_eq!(
        mounted.write_append_file::<4>(&mut file, &[0xa3; 230], &mut scratch)?,
        230
    );
    let gap_end = core::cmp::max(old.len(), offset + 230) + 300;
    file.seek(gap_end as i32, SeekFrom::Start)?;
    assert_eq!(
        mounted.write_append_file::<4>(&mut file, &[0x59; 70], &mut scratch)?,
        70
    );
    assert_eq!(file.tell(), (gap_end + 70) as u32);
    assert_eq!(mounted.stat(b"/record")?.size, old.len() as u32);
    let mut old_read = vec![0; old.len()];
    assert_eq!(
        mounted.read_append_file(&mut reader, &mut old_read)?,
        old.len()
    );
    assert_eq!(old_read, old);
    mounted.close_append_file(&mut file)?;
    mounted.close_append_file(&mut reader)?;
    mounted.try_unmount().ok().expect("handles closed");
    Ok(())
}

#[test]
fn mounted_overwrites_and_holes_survive_interruptions() {
    for (length, offset) in [(30, 7), (1400, 477)] {
        let old: Vec<u8> = (0..length).map(|i| (i * 17 + 3) as u8).collect();
        let image = c_write(&c_format(), &old);
        let mut expected = old.clone();
        expected.resize(core::cmp::max(length, offset + 230), 0);
        expected[offset..offset + 230].fill(0xa3);
        expected.resize(expected.len() + 300, 0);
        expected.extend_from_slice(&[0x59; 70]);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        overwrite_transaction(&mut complete, &old, offset).unwrap();
        assert_eq!(c_read(complete.device.as_bytes()), expected);
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(
                    overwrite_transaction(&mut failed, &old, offset).is_err(),
                    "cut {cut}"
                );
                let recovered = c_read(failed.device.as_bytes());
                assert!(
                    recovered == old || recovered == expected,
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

fn recovery_options() -> Options {
    Options {
        geometry: GEOMETRY,
        disk_version: FILE_CONFIG.disk_version,
        limits: Limits::default(),
    }
}

fn mounted_state(device: &mut MemoryBlockDevice) -> GlobalState {
    lifecycle::mount(device, recovery_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .global_state
}

fn verify_recovered_namespace(image: &[u8]) {
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    let mounted = lifecycle::mount(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
    let namespace = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let mut seed = mounted.seed;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    assert!(matches!(
        namespace.resolve(&mut io, &mut cache, b"/src/file", &mut seed),
        Err(Error::NotFound)
    ));
    let entry = namespace
        .resolve(&mut io, &mut cache, b"/dst/file", &mut seed)
        .unwrap();
    let file = File::open(&mut io, &mut cache, &entry.parent.unwrap(), None, entry.id).unwrap();
    let mut data = [0; 9];
    file.read_at(&mut io, &mut cache, &entry.parent.unwrap(), 0, &mut data)
        .unwrap();
    assert_eq!(&data, b"move data");
    assert_eq!(oracle("read", Some("/dst/file"), image, &[]), b"move data");
}

struct RecoveryCut {
    device: MemoryBlockDevice,
    cut: Option<usize>,
    operations: usize,
    torn: bool,
}

impl RecoveryCut {
    fn cut_now(&mut self) -> bool {
        let hit = self.cut == Some(self.operations);
        self.operations += 1;
        hit
    }
}

impl BlockDevice for RecoveryCut {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.device.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if self.cut_now() {
            if self.torn {
                self.device.prog(block, off, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.device.prog(block, off, data)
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

#[test]
fn c_interrupted_move_and_rust_recovery_survive_commit_cuts() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let mut fixture = None;
    for cut in 0..30 {
        let image = oracle("move-cut", Some(&cut.to_string()), &setup, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if mounted_state(&mut device).has_move() {
            fixture = Some(image);
            break;
        }
    }
    let fixture = fixture.expect("C rename did not produce an interrupted move");
    let mut original = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    let pending = mounted_state(&mut original);
    let c_size = oracle("size", Some("-"), &fixture, &[]);
    assert_eq!(
        admin::size(
            &mut original,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128]
        ),
        Ok(u32::from_le_bytes(c_size.try_into().unwrap()))
    );
    let mut repaired = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    admin::mkconsistent(
        &mut repaired,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    verify_recovered_namespace(repaired.as_bytes());
    let mut repaired = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    admin::gc(
        &mut repaired,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
        DISABLED,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    verify_recovered_namespace(repaired.as_bytes());
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    recovery::recover_move(
        &mut complete,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert!(complete.operations >= 2);
    verify_recovered_namespace(complete.device.as_bytes());
    let c_repaired = oracle("consistent", Some("-1"), &fixture, &[]);
    verify_recovered_namespace(&c_repaired);

    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                recovery::recover_move(
                    &mut device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Io),
                "cut {cut} torn {torn}"
            );
            let state = mounted_state(&mut device.device);
            assert!(state == pending || state == GlobalState::default());
            let c_repaired = oracle("consistent", Some("-1"), device.device.as_bytes(), &[]);
            verify_recovered_namespace(&c_repaired);
            if state == GlobalState::default() {
                verify_recovered_namespace(device.device.as_bytes());
            } else {
                recovery::recover_move(
                    &mut device.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                verify_recovered_namespace(device.device.as_bytes());
            }
        }
    }
}

fn fill_root_tail(device: &mut MemoryBlockDevice, minimum_offset: usize) {
    fill_pair_tail(device, [0, 1], minimum_offset);
}

fn fill_pair_tail(device: &mut MemoryBlockDevice, pair: [u32; 2], minimum_offset: usize) {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    loop {
        let dir =
            metadata::fetch(&mut io, &mut rc, pair, FILE_CONFIG.disk_version, &mut 0).unwrap();
        if dir.offset >= minimum_offset {
            break;
        }
        assert!(dir.erased);
        Commit::append(&io, &pc, &dir, None)
            .unwrap()
            .finish(&mut io, &mut pc, &mut rc, FILE_CONFIG.disk_version)
            .unwrap();
    }
}

#[test]
fn c_gc_and_growth_compact_full_roots() {
    let image = c_write(&c_format(), b"preserved");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    fill_root_tail(&mut device, 448 + 16);
    let fixture = device.as_bytes().to_vec();
    let c_gc = oracle("gc-auto", Some("-"), &fixture, &[]);
    assert_eq!(c_read(&c_gc), b"preserved");
    let mut complete_gc = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::gc(
        &mut complete_gc,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        0,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    assert_ne!(complete_gc.device.as_bytes(), fixture);
    assert_eq!(c_read(complete_gc.device.as_bytes()), b"preserved");
    assert_eq!(
        oracle("size", Some("-"), complete_gc.device.as_bytes(), &[]),
        oracle("size", Some("-"), &c_gc, &[])
    );
    for torn in [false, true] {
        for cut in 0..complete_gc.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::gc(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    0,
                    -1,
                    &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
                    &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
                ),
                Err(Error::Io)
            );
            assert_eq!(c_read(device.device.as_bytes()), b"preserved");
        }
    }

    let image = oracle(
        "write-small",
        Some("record"),
        &oracle("format-small", None, &[], &[]),
        b"preserved",
    );
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    fill_root_tail(&mut device, 480);
    let fixture = device.as_bytes().to_vec();
    let c_grown = oracle("grow", Some("-"), &fixture, &[]);
    assert_eq!(c_read(&c_grown), b"preserved");
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::grow(
        &mut complete,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        64,
    )
    .unwrap();
    assert_eq!(c_read(complete.device.as_bytes()), b"preserved");
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::grow(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    64
                ),
                Err(Error::Io)
            );
            let image = device.device.as_bytes();
            let count =
                u32::from_le_bytes(oracle("count", Some("-"), image, &[]).try_into().unwrap());
            assert!(count == 32 || count == 64);
            let grown = oracle("grow", Some("-"), image, &[]);
            assert_eq!(c_read(&grown), b"preserved");
        }
    }
}

fn append_local_share(device: &mut MemoryBlockDevice, pair: [u32; 2], share: GlobalState) {
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let dir = metadata::fetch(&mut io, &mut rc, pair, FILE_CONFIG.disk_version, &mut 0).unwrap();
    let mut commit = Commit::append(&io, &pc, &dir, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            (0x7ff << 20) | (0x3ff << 10) | 12,
            Source::Memory(&share.to_le_bytes()),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, FILE_CONFIG.disk_version)
        .unwrap();
}

fn assert_local_shares(device: &mut MemoryBlockDevice, expected: GlobalState) {
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
    let child = metadata::fetch(
        &mut io,
        &mut rc,
        root.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    for dir in [root, child] {
        let mut share = GlobalState::default();
        metadata::xor_global_state(&mut io, &mut rc, &dir, &mut share).unwrap();
        assert_eq!(share, expected);
    }
}

#[test]
fn c_gc_and_growth_preserve_cancelled_local_shares_through_interruptions() {
    let image = oracle(
        "write-nested",
        Some("dir/record"),
        &c_format(),
        b"preserved",
    );
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let root = lifecycle::mount(&mut device, admin_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root;
    let share = GlobalState {
        tag: (0x4ff << 20) | (1 << 10),
        pair: root.tail,
    };
    append_local_share(&mut device, root.pair, share);
    append_local_share(&mut device, root.tail, share);
    assert_eq!(mounted_state(&mut device), GlobalState::default());
    fill_pair_tail(&mut device, root.pair, 480);
    fill_pair_tail(&mut device, root.tail, 464);
    let fixture = device.as_bytes().to_vec();
    let c_gc = oracle("gc-auto", Some("-"), &fixture, &[]);
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_gc).unwrap();
    assert_local_shares(&mut c_device, share);
    assert_eq!(oracle("read", Some("dir/record"), &c_gc, &[]), b"preserved");
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::gc(
        &mut complete,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        0,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::gc(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    0,
                    -1,
                    &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
                    &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
                ),
                Err(Error::Io)
            );
            assert_local_shares(&mut device.device, share);
            assert_eq!(mounted_state(&mut device.device), GlobalState::default());
            assert_eq!(
                oracle("read", Some("dir/record"), device.device.as_bytes(), &[]),
                b"preserved"
            );
        }
    }
    assert_local_shares(&mut complete.device, share);
    assert_eq!(
        oracle("size", Some("-"), complete.device.as_bytes(), &[]),
        oracle("size", Some("-"), &c_gc, &[])
    );

    let image = oracle(
        "write-nested-small",
        Some("dir/record"),
        &oracle("format-small", None, &[], &[]),
        b"preserved",
    );
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
    drop(io);
    let share = GlobalState {
        tag: (0x4ff << 20) | (1 << 10),
        pair: root.tail,
    };
    append_local_share(&mut device, root.pair, share);
    append_local_share(&mut device, root.tail, share);
    fill_pair_tail(&mut device, root.pair, 480);
    let fixture = device.as_bytes().to_vec();
    let c_grown = oracle("grow", Some("-"), &fixture, &[]);
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_grown).unwrap();
    assert_local_shares(&mut c_device, share);
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::grow(
        &mut complete,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        64,
    )
    .unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::grow(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    64,
                ),
                Err(Error::Io)
            );
            assert_local_shares(&mut device.device, share);
            let image = device.device.as_bytes();
            let count =
                u32::from_le_bytes(oracle("count", Some("-"), image, &[]).try_into().unwrap());
            assert!(count == 32 || count == 64);
            let grown = oracle("grow", Some("-"), image, &[]);
            assert_eq!(
                oracle("read", Some("dir/record"), &grown, &[]),
                b"preserved"
            );
        }
    }
    assert_local_shares(&mut complete.device, share);
    assert_eq!(
        oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
        b"preserved"
    );
}

fn tail_shares(device: &mut MemoryBlockDevice) -> Vec<([u32; 2], GlobalState)> {
    let mut result = Vec::new();
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pair = [0, 1];
    while pair != [u32::MAX; 2] {
        let dir =
            metadata::fetch(&mut io, &mut rc, pair, FILE_CONFIG.disk_version, &mut 0).unwrap();
        let mut share = GlobalState::default();
        metadata::xor_global_state(&mut io, &mut rc, &dir, &mut share).unwrap();
        result.push((pair, share));
        pair = dir.tail;
    }
    result
}

#[test]
fn c_gc_preserves_shares_created_by_completed_rename() {
    let setup = oracle("shared-setup", Some("-1"), &c_format(), &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &setup).unwrap();
    let shares = tail_shares(&mut device);
    assert!(
        shares
            .iter()
            .filter(|(_, share)| *share != GlobalState::default())
            .count()
            >= 2
    );
    assert_eq!(mounted_state(&mut device), GlobalState::default());
    for (pair, _) in &shares {
        fill_pair_tail(&mut device, *pair, 464);
    }
    let fixture = device.as_bytes().to_vec();
    let c_gc = oracle("gc-auto", Some("-"), &fixture, &[]);
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_gc).unwrap();
    assert_eq!(tail_shares(&mut c_device), shares);
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::gc(
        &mut complete,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        0,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    assert_eq!(tail_shares(&mut complete.device), shares);
    assert_eq!(
        oracle("size", Some("-"), complete.device.as_bytes(), &[]),
        oracle("size", Some("-"), &c_gc, &[])
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::gc(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    0,
                    -1,
                    &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
                    &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
                ),
                Err(Error::Io)
            );
            assert_eq!(tail_shares(&mut device.device), shares);
            assert_eq!(mounted_state(&mut device.device), GlobalState::default());
            assert_eq!(
                oracle("read", Some("/src/file"), device.device.as_bytes(), &[]),
                b"move data"
            );
            assert_eq!(
                oracle("read", Some("/dst/tmp"), device.device.as_bytes(), &[]),
                b""
            );
        }
    }
}

#[test]
fn move_recovery_compacts_dirty_tail_and_preserves_shifted_entries() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let setup = oracle("write", Some("/src/z"), &setup, b"still here");
    let setup = oracle("setattr", Some("/src/z"), &setup, b"metadata");
    let fixture = (0..40)
        .find_map(|cut| {
            let image = oracle("move-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).has_move() {
                Some(image)
            } else {
                None
            }
        })
        .expect("C rename did not produce an interrupted move");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    let state = mounted_state(&mut device);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    let dir = metadata::fetch(
        &mut io,
        &mut cache,
        state.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    assert!(dir.erased && dir.offset + GEOMETRY.prog_size <= CONFIG.block_size);
    drop(io);
    device.prog(dir.pair[0], dir.offset, &[0; 16]).unwrap();
    let dirty = device.as_bytes().to_vec();
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::mkconsistent(
        &mut complete,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert!(complete.operations >= 3);
    verify_recovered_namespace(complete.device.as_bytes());
    assert_eq!(
        oracle("read", Some("/src/z"), complete.device.as_bytes(), &[]),
        b"still here"
    );
    assert_eq!(
        oracle("getattr", Some("/src/z"), complete.device.as_bytes(), &[]),
        b"metadata"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &dirty).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::mkconsistent(
                    &mut failed,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Io)
            );
            let c_repaired = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            verify_recovered_namespace(&c_repaired);
            assert_eq!(
                oracle("read", Some("/src/z"), &c_repaired, &[]),
                b"still here"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            verify_recovered_namespace(failed.device.as_bytes());
            assert_eq!(
                oracle("read", Some("/src/z"), failed.device.as_bytes(), &[]),
                b"still here"
            );
            assert_eq!(
                oracle("getattr", Some("/src/z"), failed.device.as_bytes(), &[]),
                b"metadata"
            );
        }
    }
}

#[test]
fn default_version_upgrade_survives_interruption_and_c_remount() {
    let mut old = recovery_options();
    old.disk_version = 0x0002_0000;
    let mut defaults = recovery_options();
    defaults.disk_version = 0;
    let mut base = MemoryBlockDevice::new_erased(CONFIG).unwrap();
    lifecycle::format(&mut base, old, &mut [0; 128], &mut [0; 128]).unwrap();
    let image = base.as_bytes().to_vec();
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    admin::mkconsistent(&mut complete, defaults, &mut [0; 128], &mut [0; 128]).unwrap();
    assert!(complete.operations > 0);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert_eq!(
                admin::mkconsistent(&mut failed, defaults, &mut [0; 128], &mut [0; 128]),
                Err(Error::Io)
            );
            assert_eq!(
                oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                2u32.to_le_bytes()
            );
            admin::mkconsistent(&mut failed.device, defaults, &mut [0; 128], &mut [0; 128])
                .unwrap();
            assert_eq!(
                lifecycle::mount(&mut failed.device, defaults, &mut [0; 128], &mut [0; 128])
                    .unwrap()
                    .superblock
                    .version,
                lifecycle::DISK_VERSION
            );
        }
    }
}

#[test]
fn clean_superblock_upgrade_survives_interrupted_compaction() {
    let mut old = recovery_options();
    old.disk_version = 0x0002_0000;
    old.limits.name_max = 42;
    let mut base = MemoryBlockDevice::new_erased(CONFIG).unwrap();
    lifecycle::format(&mut base, old, &mut [0; 128], &mut [0; 128]).unwrap();
    {
        let mounted = lifecycle::mount(&mut base, old, &mut [0; 128], &mut [0; 128]).unwrap();
        let root = mounted.root;
        let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut config = FILE_CONFIG;
        config.disk_version = old.disk_version;
        config.name_max = 42;
        File::create(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            b"old-file",
            b"old data",
            &mut [0; 128],
            config,
            0,
            || Err(Error::NoSpace),
        )
        .unwrap();
    }
    let image = base.as_bytes().to_vec();
    let mut complete = RecoveryCut {
        device: base,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::mkconsistent(
        &mut complete,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    let mounted = lifecycle::mount(
        &mut complete.device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.superblock.version, FILE_CONFIG.disk_version);
    assert_eq!(mounted.limits.name_max, 42);
    assert!(!mounted.needs_superblock_upgrade);
    mounted.unmount();
    assert_eq!(
        oracle("size", Some("-"), complete.device.as_bytes(), &[]),
        2u32.to_le_bytes()
    );
    assert_eq!(
        oracle("read", Some("old-file"), complete.device.as_bytes(), &[]),
        b"old data"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::mkconsistent(
                    &mut failed,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Io)
            );
            let mounted = lifecycle::mount(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert!(
                mounted.superblock.version == old.disk_version
                    || mounted.superblock.version == FILE_CONFIG.disk_version
            );
            assert_eq!(mounted.limits.name_max, 42);
            mounted.unmount();
            assert_eq!(
                oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                2u32.to_le_bytes()
            );
            assert_eq!(
                oracle("read", Some("old-file"), failed.device.as_bytes(), &[]),
                b"old data"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let mounted = lifecycle::mount(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert!(!mounted.needs_superblock_upgrade);
            mounted.unmount();
            assert_eq!(
                oracle("read", Some("old-file"), failed.device.as_bytes(), &[]),
                b"old data"
            );
        }
    }
}

fn old_pending_fixture(state: GlobalState) -> Vec<u8> {
    let mut device = MemoryBlockDevice::new_erased(CONFIG).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut superblock = [0; 24];
    for (chunk, value) in superblock.chunks_exact_mut(4).zip([
        0x0002_0000u32,
        CONFIG.block_size as u32,
        CONFIG.block_count as u32,
        255,
        i32::MAX as u32,
        1022,
    ]) {
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    let tag = |kind: u32, id: u32, size: usize| (kind << 20) | (id << 10) | size as u32;
    for (block, revision) in [(1, 1), (0, 2)] {
        let mut commit =
            Commit::new_block(&mut io, &mut pc, &mut rc, block, revision, None).unwrap();
        for (kind, id, data) in [
            (0x401, 0, &b""[..]),
            (0x0ff, 0, &b"littlefs"[..]),
            (0x201, 0, &superblock[..]),
            (0x401, 1, &b""[..]),
            (0x001, 1, &b"dest"[..]),
            (0x201, 1, &b"data"[..]),
            (0x401, 2, &b""[..]),
            (0x001, 2, &b"source"[..]),
            (0x201, 2, &b"data"[..]),
            (0x7ff, 0x3ff, &state.to_le_bytes()[..]),
        ] {
            commit
                .attr(
                    &mut io,
                    &mut pc,
                    &mut rc,
                    tag(kind, id, data.len()),
                    Source::Memory(data),
                )
                .unwrap();
        }
        commit
            .finish(&mut io, &mut pc, &mut rc, 0x0002_0000)
            .unwrap();
    }
    device.as_bytes().to_vec()
}

fn check_pending_upgrade_repaired(image: &[u8], had_move: bool) {
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    let mounted = lifecycle::mount(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
    let namespace = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    let mut read = [0; 128];
    let source = namespace.resolve(&mut io, &mut Cache::new(&mut read), b"/source", &mut 0);
    if had_move {
        assert!(matches!(source, Err(Error::NotFound)));
    } else {
        assert!(source.is_ok());
    }
    assert_eq!(oracle("read", Some("dest"), image, &[]), b"data");
}

#[test]
fn pending_state_survives_superblock_upgrade_and_every_write_cut() {
    let move_state = GlobalState {
        tag: (0x4ff << 20) | (2 << 10),
        pair: [0, 1],
    };
    for state in [
        move_state,
        GlobalState {
            tag: 0x8000_0000,
            pair: [0, 0],
        },
        GlobalState {
            tag: move_state.tag | 0x8000_0000,
            ..move_state
        },
    ] {
        let image = old_pending_fixture(state);
        let mut base = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let pending = mounted_state(&mut base);
        assert_ne!(pending, GlobalState::default());
        let mut complete = RecoveryCut {
            device: base,
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::upgrade_superblock(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), pending);
        assert_eq!(
            oracle("read", Some("dest"), complete.device.as_bytes(), &[]),
            b"data"
        );
        let c_repaired = oracle("consistent", Some("-1"), complete.device.as_bytes(), &[]);
        check_pending_upgrade_repaired(&c_repaired, state.has_move());

        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    recovery::upgrade_superblock(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "state {state:?}, cut {cut}, torn {torn}"
                );
                assert_eq!(mounted_state(&mut failed.device), pending);
                let repaired = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                check_pending_upgrade_repaired(&repaired, state.has_move());
                recovery::upgrade_superblock(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), pending);
                let repaired = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                check_pending_upgrade_repaired(&repaired, state.has_move());
            }
        }
    }
}

#[test]
fn mkconsistent_upgrades_and_repairs_supported_pending_state_at_each_cut() {
    let move_state = GlobalState {
        tag: (0x4ff << 20) | (2 << 10),
        pair: [0, 1],
    };
    for state in [
        move_state,
        GlobalState {
            tag: 0x8000_0000,
            pair: [0, 0],
        },
        GlobalState {
            tag: move_state.tag | 0x8000_0000,
            ..move_state
        },
    ] {
        let fixture = old_pending_fixture(state);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        admin::mkconsistent(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        check_pending_upgrade_repaired(complete.device.as_bytes(), state.has_move());
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    admin::mkconsistent(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "state {state:?}, cut {cut}, torn {torn}"
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                check_pending_upgrade_repaired(&c, state.has_move());
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                check_pending_upgrade_repaired(failed.device.as_bytes(), state.has_move());
            }
        }
    }
}

#[test]
fn c_interrupted_orphan_is_not_mistaken_for_a_recovered_move() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let mut fixture = None;
    for cut in 0..40 {
        let image = oracle("orphan-cut", Some(&cut.to_string()), &setup, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if mounted_state(&mut device).orphan_count() != 0 {
            fixture = Some(image);
            break;
        }
    }
    let fixture = fixture.expect("C removal did not produce an orphan state");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    assert_eq!(
        admin::size(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128]
        ),
        Ok(u32::from_le_bytes(
            oracle("size", Some("-"), &fixture, &[]).try_into().unwrap()
        ))
    );
    assert_eq!(
        recovery::recover_move(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), fixture);
    let repaired = oracle("consistent", Some("-1"), &fixture, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &repaired).unwrap();
    assert_eq!(mounted_state(&mut device), GlobalState::default());
    assert_eq!(
        oracle("read", Some("/src/file"), &repaired, &[]),
        b"move data"
    );
}

#[test]
fn c_interrupted_empty_orphans_survive_recovery_cuts() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let mut fixtures = 0;
    for source_cut in 0..40 {
        let image = oracle("orphan-cut", Some(&source_cut.to_string()), &setup, &[]);
        let mut original = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if mounted_state(&mut original).orphan_count() == 0 {
            continue;
        }
        fixtures += 1;
        let c_repaired = oracle("consistent", Some("-1"), &image, &[]);
        let expected_dst = oracle("exists", Some("/dst"), &c_repaired, &[]);
        let mut administered = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        admin::mkconsistent(
            &mut administered,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut administered), GlobalState::default());
        assert_eq!(
            oracle("exists", Some("/dst"), administered.as_bytes(), &[]),
            expected_dst
        );
        let mut complete = RecoveryCut {
            device: original,
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::recover_orphans(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        assert_eq!(
            oracle("exists", Some("/dst"), complete.device.as_bytes(), &[]),
            expected_dst
        );
        assert_eq!(
            oracle("read", Some("/src/file"), complete.device.as_bytes(), &[]),
            b"move data"
        );
        assert_eq!(
            oracle("size", Some("-"), complete.device.as_bytes(), &[]),
            oracle("size", Some("-"), &c_repaired, &[])
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    recovery::recover_orphans(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "source cut {source_cut}, recovery cut {cut}, torn {torn}"
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                assert_eq!(oracle("exists", Some("/dst"), &c, &[]), expected_dst);
                assert_eq!(oracle("read", Some("/src/file"), &c, &[]), b"move data");
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
                assert_eq!(
                    oracle("exists", Some("/dst"), failed.device.as_bytes(), &[]),
                    expected_dst
                );
                assert_eq!(
                    oracle("read", Some("/src/file"), failed.device.as_bytes(), &[]),
                    b"move data"
                );
            }
        }
    }
    assert!(fixtures > 0, "C removal did not produce an orphan state");
}

fn unlinked_orphan_fixture() -> Vec<u8> {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    for cut in 0..40 {
        let image = oracle("orphan-cut", Some(&cut.to_string()), &setup, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if mounted_state(&mut device).orphan_count() == 0 {
            continue;
        }
        let repaired = oracle("consistent", Some("-1"), &image, &[]);
        let before = u32::from_le_bytes(oracle("size", Some("-"), &image, &[]).try_into().unwrap());
        let after = u32::from_le_bytes(
            oracle("size", Some("-"), &repaired, &[])
                .try_into()
                .unwrap(),
        );
        if before > after {
            return image;
        }
    }
    panic!("C did not produce an unlinked full-orphan");
}

#[test]
fn orphan_recovery_transfers_local_share_during_append_and_compaction() {
    let image = unlinked_orphan_fixture();
    for compact in [false, true] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let pending = mounted_state(&mut device);
        {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let mut pc = Cache::new(&mut pb);
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let orphan = metadata::fetch(
                &mut io,
                &mut rc,
                root.tail,
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            assert_eq!(orphan.count, 0);
            let share = GlobalState {
                tag: 0x3141_5926,
                pair: [39, 51],
            };
            for dir in [orphan, root] {
                commit_tail_and_state(
                    &mut io,
                    &mut pc,
                    &mut rc,
                    &dir,
                    None,
                    None,
                    share,
                    FILE_CONFIG,
                    0,
                )
                .unwrap();
            }
        }
        assert_eq!(mounted_state(&mut device), pending);
        if compact {
            fill_root_tail(&mut device, 480);
        }
        let fixture = device.as_bytes().to_vec();
        let mut complete = RecoveryCut {
            device,
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::recover_orphans(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        assert_eq!(
            oracle("read", Some("/src/file"), complete.device.as_bytes(), &[]),
            b"move data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    recovery::recover_orphans(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io)
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                assert_eq!(oracle("read", Some("/src/file"), &c, &[]), b"move data");
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            }
        }
    }
}

#[test]
fn move_and_real_orphan_repair_preserves_state_between_commits() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let setup = oracle("write", Some("/moved"), &setup, b"move data");
    let image = (0..40)
        .find_map(|cut| {
            let image = oracle("orphan-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            let repaired = oracle("consistent", Some("-1"), &image, &[]);
            let before =
                u32::from_le_bytes(oracle("size", Some("-"), &image, &[]).try_into().unwrap());
            let after = u32::from_le_bytes(
                oracle("size", Some("-"), &repaired, &[])
                    .try_into()
                    .unwrap(),
            );
            (before > after).then_some(image)
        })
        .expect("C did not produce an unlinked full-orphan");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mounted = lifecycle::mount(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        let root = mounted.root;
        let ns = Namespace {
            root: root.pair,
            disk_version: mounted.superblock.version,
            global: Some(mounted.global_state),
        };
        let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rc = Cache::new(&mut rb);
        let mut pc = Cache::new(&mut pb);
        let src = ns.resolve(&mut io, &mut rc, b"/src/file", &mut 0).unwrap();
        let delta = GlobalState {
            tag: (0x4ff << 20) | (u32::from(src.id) << 10),
            pair: src.parent.unwrap().pair,
        };
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            None,
            None,
            delta,
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    let fixture = device.as_bytes().to_vec();
    let pending = mounted_state(&mut device);
    assert!(pending.has_move() && pending.orphan_count() > 0);
    let c = oracle("consistent", Some("-1"), &fixture, &[]);
    assert_eq!(oracle("exists", Some("/src/file"), &c, &[]), [0]);
    assert_eq!(oracle("read", Some("/moved"), &c, &[]), b"move data");
    let expected_size = oracle("size", Some("-"), &c, &[]);
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::mkconsistent(
        &mut complete,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
    assert_eq!(
        oracle("exists", Some("/src/file"), complete.device.as_bytes(), &[]),
        [0]
    );
    assert_eq!(
        oracle("read", Some("/moved"), complete.device.as_bytes(), &[]),
        b"move data"
    );
    assert_eq!(
        oracle("size", Some("-"), complete.device.as_bytes(), &[]),
        expected_size
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::mkconsistent(
                    &mut failed,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Io)
            );
            let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            assert_eq!(oracle("exists", Some("/src/file"), &c, &[]), [0]);
            assert_eq!(oracle("read", Some("/moved"), &c, &[]), b"move data");
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            assert_eq!(
                oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                expected_size
            );
            assert_eq!(
                oracle("read", Some("/moved"), failed.device.as_bytes(), &[]),
                b"move data"
            );
        }
    }
}

fn src_half_orphan(device: &mut MemoryBlockDevice) -> Option<([u32; 2], [u32; 2])> {
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut rb = [0; 128];
    let mut rc = Cache::new(&mut rb);
    let namespace = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: None,
    };
    let entry = namespace
        .resolve(&mut io, &mut rc, b"/src", &mut 0)
        .unwrap();
    let parent = entry.parent.unwrap();
    let tag = metadata::find_tag(
        &mut io,
        &mut rc,
        &parent,
        None,
        metadata::Query {
            mask: (0x7ff << 20) | (0x3ff << 10),
            tag: (0x200 << 20) | ((entry.id as u32) << 10),
            offset: 0,
        },
    )
    .unwrap();
    let mut data = [0; 8];
    io.read(None, &mut rc, 8, tag.block, tag.offset, &mut data)
        .unwrap();
    let target = [
        u32::from_le_bytes(data[..4].try_into().unwrap()),
        u32::from_le_bytes(data[4..].try_into().unwrap()),
    ];
    let mut pair = [0, 1];
    for _ in 0..CONFIG.block_count {
        if pair == [u32::MAX; 2] {
            return None;
        }
        if pair.iter().any(|b| target.contains(b)) {
            return if pair != target && pair != [target[1], target[0]] {
                Some((pair, target))
            } else {
                None
            };
        }
        pair = metadata::fetch(&mut io, &mut rc, pair, FILE_CONFIG.disk_version, &mut 0)
            .unwrap()
            .tail;
    }
    panic!("cycle in fixture")
}

#[test]
fn c_half_orphans_match_reference_at_every_recovery_cut() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let mut fixtures = 0;
    for source_cut in 0..40 {
        let image = oracle("relocate-cut", Some(&source_cut.to_string()), &setup, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if mounted_state(&mut device).orphan_count() == 0 || src_half_orphan(&mut device).is_none()
        {
            continue;
        }
        fixtures += 1;
        let c = oracle("consistent", Some("-1"), &image, &[]);
        let expected_size = oracle("size", Some("-"), &c, &[]);
        let mut complete = RecoveryCut {
            device,
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::recover_orphans(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        assert!(src_half_orphan(&mut complete.device).is_none());
        assert_eq!(
            oracle("size", Some("-"), complete.device.as_bytes(), &[]),
            expected_size
        );
        assert_eq!(
            oracle("read", Some("/src/file"), complete.device.as_bytes(), &[]),
            b"move data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    recovery::recover_orphans(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "source {source_cut}, cut {cut}, torn {torn}"
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                assert_eq!(oracle("read", Some("/src/file"), &c, &[]), b"move data");
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
                assert!(src_half_orphan(&mut failed.device).is_none());
                assert_eq!(
                    oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                    expected_size
                );
                assert_eq!(
                    oracle("read", Some("/src/file"), failed.device.as_bytes(), &[]),
                    b"move data"
                );
            }
        }
    }
    assert!(fixtures > 0, "C relocation did not produce a half-orphan");
}

#[test]
fn half_orphan_predecessor_compaction_survives_every_cut() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let (mut device, old) = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            let (old, _) = src_half_orphan(&mut device)?;
            Some((device, old))
        })
        .expect("C relocation did not produce a half-orphan");
    let predecessor = {
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut buf = [0; 128];
        let mut rc = Cache::new(&mut buf);
        let mut pair = [0, 1];
        loop {
            let dir =
                metadata::fetch(&mut io, &mut rc, pair, FILE_CONFIG.disk_version, &mut 0).unwrap();
            if dir.tail == old || dir.tail == [old[1], old[0]] {
                break dir.pair;
            }
            assert_ne!(dir.tail, [u32::MAX; 2]);
            pair = dir.tail;
        }
    };
    fill_pair_tail(&mut device, predecessor, 480);
    let image = device.as_bytes().to_vec();
    let mut complete = RecoveryCut {
        device,
        cut: None,
        operations: 0,
        torn: false,
    };
    admin::mkconsistent(
        &mut complete,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert!(src_half_orphan(&mut complete.device).is_none());
    assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert_eq!(
                admin::mkconsistent(
                    &mut failed,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Io)
            );
            let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            assert_eq!(oracle("read", Some("/src/file"), &c, &[]), b"move data");
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            assert!(src_half_orphan(&mut failed.device).is_none());
            assert_eq!(
                oracle("read", Some("/src/file"), failed.device.as_bytes(), &[]),
                b"move data"
            );
        }
    }
}

#[test]
fn half_orphan_changed_successor_and_balanced_shares_survive_cuts() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let setup = oracle("write", Some("/doomed"), &setup, b"old copy");
    let image = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            src_half_orphan(&mut device).map(|_| image)
        })
        .expect("C relocation did not produce a half-orphan");

    for (new_successor, balanced_share, pending_move) in [
        (true, false, false),
        (true, true, false),
        (false, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let pending = mounted_state(&mut device);
        let (old, new) = src_half_orphan(&mut device).unwrap();
        {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let mut pc = Cache::new(&mut pb);
            let old_dir =
                metadata::fetch(&mut io, &mut rc, old, FILE_CONFIG.disk_version, &mut 0).unwrap();
            let new_dir =
                metadata::fetch(&mut io, &mut rc, new, FILE_CONFIG.disk_version, &mut 0).unwrap();
            assert_ne!(old_dir.pair[0], new_dir.pair[0]);
            assert_eq!(old_dir.tail, [u32::MAX; 2]);
            assert_eq!(new_dir.tail, old_dir.tail);
            let share = if balanced_share {
                GlobalState {
                    tag: 0x0010_0000,
                    pair: [15, 17],
                }
            } else {
                GlobalState::default()
            };
            // Synthesize a new, unreferenced successor with a compensating share.
            for block in [40, 41] {
                assert!(!old.contains(&block) && !new.contains(&block));
                io.erase_validate(&mut rc, block).unwrap();
            }
            let mut extra = Commit::new_block(&mut io, &mut pc, &mut rc, 40, 0, None).unwrap();
            if balanced_share {
                extra
                    .attr(
                        &mut io,
                        &mut pc,
                        &mut rc,
                        (0x7ff << 20) | (0x3ff << 10) | 12,
                        Source::Memory(&share.to_le_bytes()),
                    )
                    .unwrap();
            }
            extra
                .finish(&mut io, &mut pc, &mut rc, FILE_CONFIG.disk_version)
                .unwrap();
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                if new_successor { &new_dir } else { &old_dir },
                Some(([40, 41], false)),
                None,
                share,
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
        assert_eq!(mounted_state(&mut device), pending);
        if pending_move {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let mut pc = Cache::new(&mut pb);
            let namespace = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: None,
            };
            let entry = namespace
                .resolve(&mut io, &mut rc, b"/doomed", &mut 0)
                .unwrap();
            let root = entry.parent.unwrap();
            let delta = GlobalState {
                tag: (0x4ff << 20) | (u32::from(entry.id) << 10),
                pair: root.pair,
            };
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                None,
                None,
                delta,
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
        assert_eq!(mounted_state(&mut device).has_move(), pending_move);
        let fixture = device.as_bytes().to_vec();
        let c = oracle("consistent", Some("-1"), &fixture, &[]);
        let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c).unwrap();
        assert_eq!(mounted_state(&mut c_device), GlobalState::default());
        let expected_size = oracle("size", Some("-"), &c, &[]);
        let expected_doomed = oracle("exists", Some("/doomed"), &c, &[]);
        assert_eq!(expected_doomed == [0], pending_move);
        let mut complete = RecoveryCut {
            device,
            cut: None,
            operations: 0,
            torn: false,
        };
        admin::mkconsistent(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        assert_eq!(
            oracle("exists", Some("/doomed"), complete.device.as_bytes(), &[]),
            expected_doomed
        );
        assert_eq!(
            oracle("size", Some("-"), complete.device.as_bytes(), &[]),
            expected_size
        );
        assert_eq!(
            oracle("read", Some("/src/file"), complete.device.as_bytes(), &[]),
            b"move data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    admin::mkconsistent(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "new successor {new_successor}, balanced {balanced_share}, move {pending_move}, cut {cut}, torn {torn}"
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                assert_eq!(oracle("read", Some("/src/file"), &c, &[]), b"move data");
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
                assert_eq!(
                    oracle("exists", Some("/doomed"), failed.device.as_bytes(), &[]),
                    expected_doomed
                );
                assert_eq!(
                    oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                    expected_size
                );
                assert_eq!(
                    oracle("read", Some("/src/file"), failed.device.as_bytes(), &[]),
                    b"move data"
                );
            }
        }
    }
}

#[test]
fn duplicate_half_orphan_parent_references_match_c_or_fail_closed() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let image = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            src_half_orphan(&mut device).map(|_| image)
        })
        .expect("C relocation did not produce a half-orphan");
    for (conflicting, reversed) in [(false, false), (false, true), (true, false)] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let (old, new) = src_half_orphan(&mut device).unwrap();
        {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let mut pc = Cache::new(&mut pb);
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let id = u32::from(root.count);
            let reference = if conflicting {
                old
            } else if reversed {
                [new[1], new[0]]
            } else {
                new
            };
            let mut payload = [0; 8];
            payload[..4].copy_from_slice(&reference[0].to_le_bytes());
            payload[4..].copy_from_slice(&reference[1].to_le_bytes());
            let mut commit = Commit::append(&io, &pc, &root, None).unwrap();
            for (tag, data) in [
                ((0x401 << 20) | (id << 10), &b""[..]),
                ((0x002 << 20) | (id << 10) | 3, &b"zzz"[..]),
                ((0x200 << 20) | (id << 10) | 8, &payload[..]),
            ] {
                commit
                    .attr(&mut io, &mut pc, &mut rc, tag, Source::Memory(data))
                    .unwrap();
            }
            commit
                .finish(&mut io, &mut pc, &mut rc, FILE_CONFIG.disk_version)
                .unwrap();
        }
        let fixture = device.as_bytes().to_vec();
        let c = oracle("consistent", Some("-1"), &fixture, &[]);
        let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c).unwrap();
        assert_eq!(mounted_state(&mut c_device), GlobalState::default());
        for path in ["/src/file", "/zzz/file"] {
            assert_eq!(oracle("read", Some(path), &c, &[]), b"move data");
        }
        if conflicting {
            assert!(src_half_orphan(&mut c_device).is_some());
            assert_eq!(
                recovery::recover_orphans(
                    &mut device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                ),
                Err(Error::Unsupported)
            );
            assert_eq!(device.as_bytes(), fixture);
            continue;
        }
        let mut complete = RecoveryCut {
            device,
            cut: None,
            operations: 0,
            torn: false,
        };
        admin::mkconsistent(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        {
            let mut io = BlockIo::new(&mut complete.device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let namespace = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: None,
            };
            let dst = namespace
                .resolve(&mut io, &mut rc, b"/dst", &mut 0)
                .unwrap();
            let tag = metadata::find_tag(
                &mut io,
                &mut rc,
                &dst.parent.unwrap(),
                None,
                metadata::Query {
                    mask: (0x7ff << 20) | (0x3ff << 10),
                    tag: (0x200 << 20) | (u32::from(dst.id) << 10),
                    offset: 0,
                },
            )
            .unwrap();
            let mut pair = [0; 8];
            io.read(None, &mut rc, 8, tag.block, tag.offset, &mut pair)
                .unwrap();
            let pair = [
                u32::from_le_bytes(pair[..4].try_into().unwrap()),
                u32::from_le_bytes(pair[4..].try_into().unwrap()),
            ];
            assert!(matches!(
                littlefs_rust::c_port::allocator::discover_relocation_topology(
                    &mut io,
                    &mut rc,
                    pair,
                    GlobalState::default(),
                    FILE_CONFIG.disk_version
                ),
                Err(Error::Unsupported)
            ));
        }
        for path in ["/src/file", "/zzz/file"] {
            assert_eq!(
                oracle("read", Some(path), complete.device.as_bytes(), &[]),
                b"move data"
            );
        }
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    admin::mkconsistent(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io)
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                for path in ["/src/file", "/zzz/file"] {
                    assert_eq!(oracle("read", Some(path), &c, &[]), b"move data");
                }
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
                for path in ["/src/file", "/zzz/file"] {
                    assert_eq!(
                        oracle("read", Some(path), failed.device.as_bytes(), &[]),
                        b"move data"
                    );
                }
            }
        }
    }
}

#[test]
fn remount_resolver_verifies_old_and_recovered_relocation() {
    use littlefs_rust::c_port::allocator::resolve_relocation_after_remount;
    use littlefs_rust::c_port::open_files::MetadataChange;
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let (image, old, new) = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            let (old, new) = src_half_orphan(&mut device)?;
            Some((image, old, new))
        })
        .expect("C relocation did not produce a half-orphan");
    let change = MetadataChange::Relocate { from: old, to: new };
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    assert!(matches!(
        resolve_relocation_after_remount(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
            change
        ),
        Err(Error::Unsupported)
    ));
    let clean = oracle("mkconsistent", Some("-"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &clean).unwrap();
    let resolved = resolve_relocation_after_remount(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
        change,
    )
    .unwrap();
    assert_eq!(resolved.change, Some(change));
    let mut original = MemoryBlockDevice::from_bytes(CONFIG, &setup).unwrap();
    let resolved = resolve_relocation_after_remount(
        &mut original,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
        change,
    )
    .unwrap();
    assert_eq!(resolved.change, None);
    for cut in 0..40 {
        let interrupted = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
        let repaired = oracle("mkconsistent", Some("-"), &interrupted, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &repaired).unwrap();
        let resolved = resolve_relocation_after_remount(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
            change,
        )
        .unwrap();
        assert!(
            resolved.change.is_none() || resolved.change == Some(change),
            "cut {cut}"
        );
        assert_eq!(
            oracle("read", Some("src/file"), device.as_bytes(), &[]),
            b"move data"
        );
    }
    assert!(matches!(
        resolve_relocation_after_remount(
            &mut original,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
            MetadataChange::Relocate { from: old, to: old }
        ),
        Err(Error::Invalid)
    ));
}

#[test]
fn recovery_traversal_reserves_overlapping_half_orphan_pairs() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let setup = oracle("write", Some("/doomed"), &setup, &[0x5a; 200]);
    let (image, old, new) = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            let (old, new) = src_half_orphan(&mut device)?;
            Some((image, old, new))
        })
        .expect("C relocation did not produce a half-orphan");
    assert!(old.iter().any(|block| new.contains(block)));
    assert_ne!(old, new);
    for pending_move in [false, true] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if pending_move {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut read = [0; 128];
            let mut prog = [0; 128];
            let mut rc = Cache::new(&mut read);
            let mut pc = Cache::new(&mut prog);
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: None,
            };
            let entry = ns.resolve(&mut io, &mut rc, b"/doomed", &mut 0).unwrap();
            let root = entry.parent.unwrap();
            let delta = GlobalState {
                tag: (0x4ff << 20) | (u32::from(entry.id) << 10),
                pair: root.pair,
            };
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                None,
                None,
                delta,
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
        assert_eq!(mounted_state(&mut device).has_move(), pending_move);
        let mut read = [0; 128];
        let mut cache = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let mut normal = FilesystemTraversal::new(FILE_CONFIG.disk_version);
        assert!(
            normal
                .traverse(&mut io, &mut cache, &root, &mut |_| Ok(()))
                .is_err()
        );
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 128];
        let mut recovery = RecoveryFilesystemTraversal {
            disk_version: FILE_CONFIG.disk_version,
            in_flight: &[],
            reserved: &[],
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        let mut visited = Vec::new();
        recovery
            .traverse(&mut io, &mut cache, &root, &mut |block| {
                visited.push(block);
                Ok(())
            })
            .unwrap();
        for block in old.into_iter().chain(new) {
            assert!(visited.contains(&block), "missing {block}");
        }
        let mut lookahead_bitmap = [0; 8];
        let mut lookahead =
            Lookahead::new(CONFIG.block_count as u32, 0, &mut lookahead_bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, recovery);
        loop {
            match allocator.allocate(&mut io, &mut cache, &root) {
                Ok(block) => assert!(!visited.contains(&block), "allocated live block {block}"),
                Err(Error::NoSpace) => break,
                Err(error) => panic!("unexpected allocation error: {error:?}"),
            }
        }
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 1];
        let mut recovery = RecoveryFilesystemTraversal {
            disk_version: FILE_CONFIG.disk_version,
            in_flight: &[],
            reserved: &[],
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        assert_eq!(
            recovery.traverse(&mut io, &mut cache, &root, &mut |_| Ok(())),
            Err(Error::NoMemory)
        );
        let mut lookahead_bitmap = [0; 8];
        let mut lookahead =
            Lookahead::new(CONFIG.block_count as u32, 0, &mut lookahead_bitmap).unwrap();
        let mut allocator = LookaheadAllocator::new(&mut lookahead, recovery);
        assert_eq!(
            allocator.allocate(&mut io, &mut cache, &root),
            Err(Error::NoMemory)
        );
        assert!(allocator.allocate(&mut io, &mut cache, &root).is_err());
    }
}

#[test]
fn half_orphan_with_different_global_shares_is_guarded() {
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let (mut device, old, new) = (0..40)
        .find_map(|cut| {
            let image = oracle("relocate-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            if mounted_state(&mut device).orphan_count() == 0 {
                return None;
            }
            let (old, new) = src_half_orphan(&mut device)?;
            Some((device, old, new))
        })
        .expect("C relocation did not produce a half-orphan");
    {
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rc = Cache::new(&mut rb);
        let mut pc = Cache::new(&mut pb);
        let old_dir =
            metadata::fetch(&mut io, &mut rc, old, FILE_CONFIG.disk_version, &mut 0).unwrap();
        let new_dir =
            metadata::fetch(&mut io, &mut rc, new, FILE_CONFIG.disk_version, &mut 0).unwrap();
        assert_ne!(old_dir.pair[0], new_dir.pair[0]);
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &new_dir,
            None,
            None,
            GlobalState {
                tag: 0x0010_0000,
                pair: [15, 17],
            },
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    let before = device.as_bytes().to_vec();
    let c = oracle("consistent", Some("-1"), &before, &[]);
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c).unwrap();
    assert_eq!(
        mounted_state(&mut c_device),
        GlobalState {
            tag: 0x0010_0000,
            pair: [15, 17]
        }
    );
    assert_eq!(
        recovery::recover_orphans(
            &mut device,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128]
        ),
        Err(Error::Unsupported)
    );
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn half_orphan_is_repaired_before_an_earlier_full_orphan() {
    let image = unlinked_orphan_fixture();
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut rc = Cache::new(&mut rb);
        let mut pc = Cache::new(&mut pb);
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let orphan = metadata::fetch(
            &mut io,
            &mut rc,
            root.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert!(!orphan.split && orphan.tail != [u32::MAX; 2]);
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &orphan,
            Some(([orphan.tail[0], 10], false)),
            None,
            GlobalState::default(),
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    let expected = oracle("consistent", Some("-1"), device.as_bytes(), &[]);
    recovery::recover_orphans(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted_state(&mut device), GlobalState::default());
    assert_eq!(
        oracle("size", Some("-"), device.as_bytes(), &[]),
        oracle("size", Some("-"), &expected, &[])
    );
    assert_eq!(
        oracle("read", Some("/src/file"), device.as_bytes(), &[]),
        b"move data"
    );
}

#[test]
fn nonempty_and_split_full_orphans_match_c_at_every_recovery_cut() {
    for split in [false, true] {
        let image = unlinked_orphan_fixture();
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut rb = [0; 128];
            let mut pb = [0; 128];
            let mut rc = Cache::new(&mut rb);
            let mut pc = Cache::new(&mut pb);
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let mut orphan = metadata::fetch(
                &mut io,
                &mut rc,
                root.tail,
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            for name in [b"alpha".as_slice(), b"zeta".as_slice()] {
                File::create(
                    &mut io,
                    &mut pc,
                    &mut rc,
                    &orphan,
                    name,
                    b"data",
                    &mut [0; 128],
                    FILE_CONFIG,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
                orphan = metadata::fetch(
                    &mut io,
                    &mut rc,
                    orphan.pair,
                    FILE_CONFIG.disk_version,
                    &mut 0,
                )
                .unwrap();
            }
            if split {
                // Synthesize a split orphan; this is not a supported mounted write.
                split_directory(
                    &mut io,
                    &mut pc,
                    &mut rc,
                    &orphan,
                    GlobalState::default(),
                    1,
                    [60, 61],
                    FILE_CONFIG,
                    0,
                )
                .unwrap();
            }
        }
        let fixture = device.as_bytes().to_vec();
        let expected = oracle("consistent", Some("-1"), &fixture, &[]);
        let expected_size = oracle("size", Some("-"), &expected, &[]);
        let expected_zeta = oracle("exists", Some("/zeta"), &expected, &[]);
        let mut complete = RecoveryCut {
            device,
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::recover_orphans(
            &mut complete,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        assert_eq!(
            oracle("size", Some("-"), complete.device.as_bytes(), &[]),
            expected_size
        );
        assert_eq!(
            oracle("exists", Some("/zeta"), complete.device.as_bytes(), &[]),
            expected_zeta
        );
        assert_eq!(
            oracle("read", Some("/src/file"), complete.device.as_bytes(), &[]),
            b"move data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert_eq!(
                    recovery::recover_orphans(
                        &mut failed,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    ),
                    Err(Error::Io),
                    "split {split} cut {cut} torn {torn}"
                );
                let c = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                assert_eq!(oracle("size", Some("-"), &c, &[]), expected_size);
                assert_eq!(oracle("exists", Some("/zeta"), &c, &[]), expected_zeta);
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
                assert_eq!(
                    oracle("size", Some("-"), failed.device.as_bytes(), &[]),
                    expected_size
                );
                assert_eq!(
                    oracle("exists", Some("/zeta"), failed.device.as_bytes(), &[]),
                    expected_zeta
                );
                assert_eq!(
                    oracle("read", Some("/src/file"), failed.device.as_bytes(), &[]),
                    b"move data"
                );
            }
        }
    }
}

#[test]
fn move_recovery_preserves_existing_source_global_share() {
    let setup = oracle("shared-setup", Some("-1"), &c_format(), &[]);
    let mut fixture = None;
    for cut in 0..40 {
        let image = oracle("move-cut", Some(&cut.to_string()), &setup, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let state = mounted_state(&mut device);
        if state.has_move() {
            fixture = Some((image, state));
            break;
        }
    }
    let (fixture, state) = fixture.expect("C rename did not produce an interrupted move");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    let dir = metadata::fetch(
        &mut io,
        &mut cache,
        state.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let mut share = GlobalState::default();
    metadata::xor_global_state(&mut io, &mut cache, &dir, &mut share).unwrap();
    assert_ne!(share, GlobalState::default());
    recovery::recover_move(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    verify_recovered_namespace(device.as_bytes());
    assert_eq!(
        oracle("read", Some("/dst/tmp"), device.as_bytes(), &[]),
        b""
    );
    let mut dirty = MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap();
    assert!(dir.erased && dir.offset + GEOMETRY.prog_size <= CONFIG.block_size);
    dirty.prog(dir.pair[0], dir.offset, &[0; 16]).unwrap();
    recovery::recover_move(&mut dirty, recovery_options(), &mut [0; 128], &mut [0; 128]).unwrap();
    verify_recovered_namespace(dirty.as_bytes());
    assert_eq!(oracle("read", Some("/dst/tmp"), dirty.as_bytes(), &[]), b"");
}

#[test]
fn c_and_rust_exchange_path_mutations() {
    let c_image = oracle("mkdir", Some("cdir"), &c_format(), &[]);
    let c_image = oracle("write", Some("cdir/from-c"), &c_image, b"C data");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &c_image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let mut next = 32;
    let rust_data: Vec<_> = (0..1300).map(|i| (i * 13) as u8).collect();
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"rust",
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"rust/z",
        &rust_data,
        &mut scratch,
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"rust/z", &mut seed).unwrap();
    attributes::set(
        &mut io,
        &mut pc,
        &mut rc,
        &entry.parent.unwrap(),
        ns.global,
        entry.id,
        7,
        b"attribute",
        1022,
        FILE_CONFIG,
        seed,
    )
    .unwrap();
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"rust/z",
        b"rust/a",
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"cdir/from-c",
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    drop(io);
    assert_eq!(oracle("stat", Some("rust"), device.as_bytes(), &[]), [2]);
    assert_eq!(
        oracle("read", Some("rust/a"), device.as_bytes(), &[]),
        rust_data
    );
    assert_eq!(
        oracle("getattr", Some("rust/a"), device.as_bytes(), &[]),
        b"attribute"
    );
    let image = oracle_args("rename", &["rust/a", "rust/from-c"], device.as_bytes(), &[]);
    let image = oracle("write", Some("cdir/new"), &image, b"new C data");
    let image = oracle("remove", Some("rust/from-c"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    rc.drop_contents();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    assert!(matches!(
        ns.resolve(&mut io, &mut rc, b"rust/from-c", &mut seed),
        Err(Error::NotFound)
    ));
    let entry = ns
        .resolve(&mut io, &mut rc, b"cdir/new", &mut seed)
        .unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &dir, ns.global, entry.id).unwrap();
    let mut output = [0; 10];
    assert_eq!(file.read_at(&mut io, &mut rc, &dir, 0, &mut output), Ok(10));
    assert_eq!(&output, b"new C data");
}

fn rust_move(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::rename(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"/src/file",
        b"/dst/file",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_recovers_rust_cross_pair_move_at_each_write_boundary() {
    let fixture = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_move(&mut complete).unwrap();
    verify_recovered_namespace(complete.device.as_bytes());
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = make(Some(cut), torn);
            assert_eq!(rust_move(&mut device), Err(Error::Io));
            let mut rust_repaired =
                MemoryBlockDevice::from_bytes(CONFIG, device.device.as_bytes()).unwrap();
            if mounted_state(&mut rust_repaired).has_move() {
                match recovery::recover_move(
                    &mut rust_repaired,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                ) {
                    Ok(()) => verify_recovered_namespace(rust_repaired.as_bytes()),
                    Err(Error::Unsupported) => {}
                    result => panic!("unexpected recovery result: {result:?}"),
                }
            }
            let image = oracle("consistent", Some("-1"), device.device.as_bytes(), &[]);
            let old = oracle("exists", Some("/src/file"), &image, &[]) != [0];
            let new = oracle("exists", Some("/dst/file"), &image, &[]) != [0];
            assert_ne!(old, new, "cut {cut} torn {torn}");
            assert_eq!(
                oracle(
                    "read",
                    Some(if old { "/src/file" } else { "/dst/file" }),
                    &image,
                    &[]
                ),
                b"move data"
            );
        }
    }
}

fn rust_move_directory(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::rename(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"/src/tree",
        b"/dst/tree",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_and_rust_recover_interrupted_cross_pair_directory_moves() {
    let mut fixture = c_format();
    for path in ["src", "dst", "src/tree", "src/tree/child"] {
        fixture = oracle("mkdir", Some(path), &fixture, &[]);
    }
    fixture = oracle(
        "write",
        Some("src/tree/child/file"),
        &fixture,
        b"nested data",
    );
    fixture = oracle(
        "setattr",
        Some("src/tree"),
        &fixture,
        b"directory attribute",
    );
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_move_directory(&mut complete).unwrap();
    assert_eq!(
        oracle(
            "read",
            Some("/dst/tree/child/file"),
            complete.device.as_bytes(),
            &[]
        ),
        b"nested data"
    );
    assert_eq!(
        oracle(
            "getattr",
            Some("/dst/tree"),
            complete.device.as_bytes(),
            &[]
        ),
        b"directory attribute"
    );
    let c_moved = oracle_args(
        "rename",
        &["/dst/tree", "/src/tree"],
        complete.device.as_bytes(),
        &[],
    );
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_moved).unwrap();
    let mut io = BlockIo::new(&mut c_device, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    let entry = ns
        .resolve(&mut io, &mut cache, b"/src/tree/child/file", &mut 0)
        .unwrap();
    let dir = entry.parent.unwrap();
    let file = File::open(&mut io, &mut cache, &dir, ns.global, entry.id).unwrap();
    let mut data = [0; 11];
    file.read_at(&mut io, &mut cache, &dir, 0, &mut data)
        .unwrap();
    assert_eq!(&data, b"nested data");
    drop(io);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert_eq!(rust_move_directory(&mut failed), Err(Error::Io));
            let mut rust_repaired =
                MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
            if mounted_state(&mut rust_repaired).has_move() {
                recovery::recover_move(
                    &mut rust_repaired,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
            }
            for image in [
                rust_repaired.as_bytes().to_vec(),
                oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]),
            ] {
                let old = oracle("exists", Some("/src/tree/child/file"), &image, &[]) != [0];
                let new = oracle("exists", Some("/dst/tree/child/file"), &image, &[]) != [0];
                assert_ne!(old, new, "cut {cut} torn {torn}");
                assert_eq!(
                    oracle(
                        "read",
                        Some(if old {
                            "/src/tree/child/file"
                        } else {
                            "/dst/tree/child/file"
                        }),
                        &image,
                        &[],
                    ),
                    b"nested data"
                );
                assert_eq!(
                    oracle(
                        "getattr",
                        Some(if old { "/src/tree" } else { "/dst/tree" }),
                        &image,
                        &[]
                    ),
                    b"directory attribute"
                );
            }
        }
    }
}

fn rust_remove_split_directory(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::remove(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"z",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_reads_interrupted_atomic_directory_removal_in_split_parent() {
    let mut image = oracle("mkdir", Some("z"), &c_format(), &[]);
    for name in ["a", "y"] {
        image = oracle("write", Some(name), &image, b"data");
    }
    let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        assert!(!root.split);
        let z = metadata::lookup_name_chain(
            &mut io,
            &mut rc,
            &root,
            None,
            b"z",
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let mut live = [false; 64];
        FilesystemTraversal::new(FILE_CONFIG.disk_version)
            .traverse(&mut io, &mut rc, &root, &mut |block| {
                live[block as usize] = true;
                Ok(())
            })
            .unwrap();
        let free: Vec<_> = (2..64)
            .filter(|&block| !live[block as usize])
            .take(2)
            .collect();
        let (_, tail) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            z.id - 1,
            [free[0], free[1]],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        assert!(tail.count >= 2);
    }
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_remove_split_directory(&mut complete).unwrap();
    assert_eq!(
        oracle("exists", Some("z"), complete.device.as_bytes(), &[]),
        [0]
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert_eq!(rust_remove_split_directory(&mut failed), Err(Error::Io));
            let mut rust_image =
                MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
            assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
            let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            for image in [rust_image.as_bytes(), c_image.as_slice()] {
                assert_eq!(oracle("read", Some("a"), image, &[]), b"data");
                assert_eq!(oracle("read", Some("y"), image, &[]), b"data");
                let z = oracle("exists", Some("z"), image, &[]);
                assert!(z == [0] || z == [2], "cut {cut} torn {torn}");
            }
        }
    }
}

#[test]
fn c_reads_interrupted_removal_of_last_split_segment_entry() {
    for directory in [false, true] {
        let mut image = c_format();
        image = if directory {
            oracle("mkdir", Some("z"), &image, &[])
        } else {
            oracle("write", Some("z"), &image, b"last")
        };
        for name in ["a", "y"] {
            image = oracle("write", Some(name), &image, b"data");
        }
        let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        {
            let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
            let mut r = [0; 128];
            let mut p = [0; 128];
            let mut rc = Cache::new(&mut r);
            let mut pc = Cache::new(&mut p);
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let z = metadata::lookup_name_chain(
                &mut io,
                &mut rc,
                &root,
                None,
                b"z",
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            let mut live = [false; 64];
            FilesystemTraversal::new(FILE_CONFIG.disk_version)
                .traverse(&mut io, &mut rc, &root, &mut |block| {
                    live[block as usize] = true;
                    Ok(())
                })
                .unwrap();
            let free: Vec<_> = (2..64)
                .filter(|&block| !live[block as usize])
                .take(2)
                .collect();
            let (_, tail) = split_directory(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                GlobalState::default(),
                z.id,
                [free[0], free[1]],
                FILE_CONFIG,
                0,
            )
            .unwrap();
            assert_eq!(tail.count, 1);
        }
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        rust_remove_split_directory(&mut complete).unwrap();
        assert_eq!(
            oracle("exists", Some("z"), complete.device.as_bytes(), &[]),
            [0]
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert_eq!(rust_remove_split_directory(&mut failed), Err(Error::Io));
                let mut rust_image =
                    MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                if mounted_state(&mut rust_image).orphan_count() != 0 {
                    recovery::recover_orphans(
                        &mut rust_image,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128],
                    )
                    .unwrap();
                }
                assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                for image in [rust_image.as_bytes(), c_image.as_slice()] {
                    for name in ["a", "y"] {
                        assert_eq!(
                            oracle("read", Some(name), image, &[]),
                            b"data",
                            "directory {directory} cut {cut} torn {torn}"
                        );
                    }
                    let exists = oracle("exists", Some("z"), image, &[]);
                    assert!(
                        exists == [0] || exists == [if directory { 2 } else { 1 }],
                        "directory {directory} cut {cut} torn {torn}"
                    );
                }
            }
        }
    }
}

#[test]
fn c_recovers_moves_that_empty_a_split_successor() {
    for directory in [false, true] {
        let mut image = oracle("mkdir", Some("src"), &c_format(), &[]);
        image = oracle("mkdir", Some("dst"), &image, &[]);
        for path in ["src/a", "src/y"] {
            image = oracle("write", Some(path), &image, b"other");
        }
        image = if directory {
            oracle("mkdir", Some("src/z"), &image, &[])
        } else {
            oracle("write", Some("src/z"), &image, b"data")
        };
        if directory {
            image = oracle("write", Some("src/z/file"), &image, b"data");
        }
        let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        {
            let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
            let mut r = [0; 128];
            let mut p = [0; 128];
            let mut rc = Cache::new(&mut r);
            let mut pc = Cache::new(&mut p);
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let parent = ns
                .resolve(&mut io, &mut rc, b"src/z", &mut 0)
                .unwrap()
                .parent
                .unwrap();
            let z = metadata::lookup_name_chain(
                &mut io,
                &mut rc,
                &parent,
                None,
                b"z",
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            let mut live = [false; 64];
            FilesystemTraversal::new(FILE_CONFIG.disk_version)
                .traverse(&mut io, &mut rc, &root, &mut |block| {
                    live[block as usize] = true;
                    Ok(())
                })
                .unwrap();
            let free: Vec<_> = (2..64)
                .filter(|&block| !live[block as usize])
                .take(2)
                .collect();
            let (_, tail) = split_directory(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                GlobalState::default(),
                z.id,
                [free[0], free[1]],
                FILE_CONFIG,
                0,
            )
            .unwrap();
            assert_eq!(tail.count, 1);
        }
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        rust_replace_directory(&mut complete, b"src/z", b"dst/z").unwrap();
        let old_path = if directory { "src/z/file" } else { "src/z" };
        let new_path = if directory { "dst/z/file" } else { "dst/z" };
        assert_eq!(
            oracle("read", Some(new_path), complete.device.as_bytes(), &[]),
            b"data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert_eq!(
                    rust_replace_directory(&mut failed, b"src/z", b"dst/z"),
                    Err(Error::Io)
                );
                let mut rust_image =
                    MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                if mounted_state(&mut rust_image).has_move() {
                    recovery::recover_move(
                        &mut rust_image,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128],
                    )
                    .unwrap();
                }
                assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                for image in [rust_image.as_bytes(), c_image.as_slice()] {
                    for path in ["src/a", "src/y"] {
                        assert_eq!(oracle("read", Some(path), image, &[]), b"other");
                    }
                    let old = oracle("exists", Some(old_path), image, &[]) != [0];
                    let new = oracle("exists", Some(new_path), image, &[]) != [0];
                    assert_ne!(old, new, "directory {directory} cut {cut} torn {torn}");
                    assert_eq!(
                        oracle(
                            "read",
                            Some(if old { old_path } else { new_path }),
                            image,
                            &[]
                        ),
                        b"data"
                    );
                }
            }
        }
    }
}

#[test]
fn c_recovers_orphan_removal_from_single_entry_middle_segment() {
    let mut image = oracle("mkdir", Some("m"), &c_format(), &[]);
    for name in ["a", "z"] {
        image = oracle("write", Some(name), &image, b"data");
    }
    let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
        let mut r = [0; 128];
        let mut p = [0; 128];
        let mut rc = Cache::new(&mut r);
        let mut pc = Cache::new(&mut p);
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let m = metadata::lookup_name_chain(
            &mut io,
            &mut rc,
            &root,
            None,
            b"m",
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let mut live = [false; 64];
        FilesystemTraversal::new(FILE_CONFIG.disk_version)
            .traverse(&mut io, &mut rc, &root, &mut |block| {
                live[block as usize] = true;
                Ok(())
            })
            .unwrap();
        let free: Vec<_> = (2..64)
            .filter(|&block| !live[block as usize])
            .take(4)
            .collect();
        let (_, tail) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            m.id,
            [free[0], free[1]],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        let (middle, _) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &tail,
            GlobalState::default(),
            1,
            [free[2], free[3]],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        assert_eq!(middle.count, 1);
        assert!(middle.split);
    }
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let remove = |device: &mut RecoveryCut| {
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut io = BlockIo::new(device, GEOMETRY)?;
        mutation::remove(
            &ns,
            &mut io,
            &mut Cache::new(&mut prog),
            &mut Cache::new(&mut read),
            b"m",
            FILE_CONFIG,
            &mut 0,
            || Err(Error::NoSpace),
        )
        .map(|_| ())
    };
    let mut complete = make(None, false);
    remove(&mut complete).unwrap();
    let mut orphan_seen = false;
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert_eq!(remove(&mut failed), Err(Error::Io));
            let mut rust_image =
                MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
            let state = mounted_state(&mut rust_image);
            orphan_seen |= state.orphan_count() != 0;
            if state.orphan_count() != 0 {
                recovery::recover_orphans(
                    &mut rust_image,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
            }
            assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
            let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            for image in [rust_image.as_bytes(), c_image.as_slice()] {
                for name in ["a", "z"] {
                    assert_eq!(oracle("read", Some(name), image, &[]), b"data");
                }
                let m = oracle("exists", Some("m"), image, &[]);
                assert!(m == [0] || m == [2], "cut {cut} torn {torn}");
            }
        }
    }
    assert!(orphan_seen);
}

fn rust_remove_separate_predecessor(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::remove(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"a",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_recovers_directory_removal_with_separate_predecessor() {
    let mut fixture = oracle("mkdir", Some("a"), &c_format(), &[]);
    fixture = oracle("mkdir", Some("b"), &fixture, &[]);
    fixture = oracle("write", Some("b/file"), &fixture, b"data");
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_remove_separate_predecessor(&mut complete).unwrap();
    assert_eq!(
        oracle("exists", Some("a"), complete.device.as_bytes(), &[]),
        [0]
    );
    assert_eq!(
        oracle("read", Some("b/file"), complete.device.as_bytes(), &[]),
        b"data"
    );
    let mut orphan_seen = false;
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert_eq!(
                rust_remove_separate_predecessor(&mut failed),
                Err(Error::Io)
            );
            let mut rust_image =
                MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
            let state = mounted_state(&mut rust_image);
            orphan_seen |= state.orphan_count() != 0;
            if state != GlobalState::default() {
                recovery::recover_orphans(
                    &mut rust_image,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
            }
            assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
            let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
            for image in [rust_image.as_bytes(), c_image.as_slice()] {
                assert_eq!(
                    oracle("read", Some("b/file"), image, &[]),
                    b"data",
                    "cut {cut} torn {torn}"
                );
                let a = oracle("exists", Some("a"), image, &[]);
                assert!(a == [0] || a == [2], "cut {cut} torn {torn}");
            }
        }
    }
    assert!(orphan_seen);
}

fn rust_mkdir_split_parent(
    device: &mut RecoveryCut,
    pair: [u32; 2],
    path: &[u8],
) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut blocks = pair.into_iter();
    mutation::mkdir(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        path,
        FILE_CONFIG,
        &mut 0,
        || blocks.next().ok_or(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_reads_interrupted_mkdir_in_split_parent_segments() {
    for prefix in ["", "parent/"] {
        let mut image = c_format();
        if !prefix.is_empty() {
            image = oracle("mkdir", Some("parent"), &image, &[]);
        }
        for name in ["a", "y", "z"] {
            image = oracle("write", Some(&format!("{prefix}{name}")), &image, b"data");
        }
        let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let pair;
        {
            let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
            let mut read = [0; 128];
            let mut prog = [0; 128];
            let mut rc = Cache::new(&mut read);
            let mut pc = Cache::new(&mut prog);
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let parent = if prefix.is_empty() {
                root
            } else {
                ns.resolve(&mut io, &mut rc, b"parent/a", &mut 0)
                    .unwrap()
                    .parent
                    .unwrap()
            };
            let z = metadata::lookup_name_chain(
                &mut io,
                &mut rc,
                &parent,
                None,
                b"z",
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            let mut live = [false; 64];
            FilesystemTraversal::new(FILE_CONFIG.disk_version)
                .traverse(&mut io, &mut rc, &root, &mut |block| {
                    live[block as usize] = true;
                    Ok(())
                })
                .unwrap();
            let free: Vec<_> = (2..64)
                .filter(|&block| !live[block as usize])
                .take(4)
                .collect();
            let (head, tail) = split_directory(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                GlobalState::default(),
                z.id - 1,
                [free[0], free[1]],
                FILE_CONFIG,
                0,
            )
            .unwrap();
            assert!(head.split && !tail.split);
            pair = [free[2], free[3]];
        }
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        for name in ["0", "zz"] {
            let path = format!("{prefix}{name}");
            let mut complete = make(None, false);
            rust_mkdir_split_parent(&mut complete, pair, path.as_bytes()).unwrap();
            assert_eq!(
                oracle("exists", Some(&path), complete.device.as_bytes(), &[]),
                [2]
            );
            let nested = format!("{path}/file");
            let c_image = oracle(
                "write",
                Some(&nested),
                complete.device.as_bytes(),
                b"nested",
            );
            assert_eq!(oracle("read", Some(&nested), &c_image, &[]), b"nested");
            let mut orphan_seen = false;
            for torn in [false, true] {
                for cut in 0..complete.operations {
                    let mut failed = make(Some(cut), torn);
                    assert_eq!(
                        rust_mkdir_split_parent(&mut failed, pair, path.as_bytes()),
                        Err(Error::Io)
                    );
                    let mut rust_image =
                        MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                    let state = mounted_state(&mut rust_image);
                    orphan_seen |= state.orphan_count() != 0;
                    if state != GlobalState::default() {
                        recovery::recover_orphans(
                            &mut rust_image,
                            recovery_options(),
                            &mut [0; 128],
                            &mut [0; 128],
                        )
                        .unwrap();
                    }
                    assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                    let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                    for image in [rust_image.as_bytes(), c_image.as_slice()] {
                        for name in ["a", "y", "z"] {
                            assert_eq!(
                                oracle("read", Some(&format!("{prefix}{name}")), image, &[]),
                                b"data",
                                "path {path} cut {cut} torn {torn}"
                            );
                        }
                        let result = oracle("exists", Some(&path), image, &[]);
                        assert!(
                            result == [0] || result == [2],
                            "path {path} cut {cut} torn {torn}"
                        );
                    }
                }
            }
            assert_eq!(orphan_seen, name == "0");
        }
    }
}

fn rust_replace_directory(
    device: &mut RecoveryCut,
    source: &[u8],
    destination: &[u8],
) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::rename(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        source,
        destination,
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_reads_atomic_directory_replacement_at_each_write_boundary() {
    for (source, destination) in [("src", "dst"), ("a", "z")] {
        let mut fixture = oracle("mkdir", Some(source), &c_format(), &[]);
        fixture = oracle("mkdir", Some(destination), &fixture, &[]);
        fixture = oracle("write", Some(&format!("{source}/file")), &fixture, b"data");
        fixture = oracle("setattr", Some(source), &fixture, b"source attribute");
        fixture = oracle("setattr", Some(destination), &fixture, b"target attribute");
        let before_size = u32::from_le_bytes(
            oracle("size", Some("-1"), &fixture, &[])
                .try_into()
                .unwrap(),
        );
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        rust_replace_directory(&mut complete, source.as_bytes(), destination.as_bytes()).unwrap();
        let after_size = u32::from_le_bytes(
            oracle("size", Some("-1"), complete.device.as_bytes(), &[])
                .try_into()
                .unwrap(),
        );
        assert_eq!(after_size + 2, before_size);
        assert_eq!(
            oracle(
                "read",
                Some(&format!("{destination}/file")),
                complete.device.as_bytes(),
                &[]
            ),
            b"data"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert_eq!(
                    rust_replace_directory(&mut failed, source.as_bytes(), destination.as_bytes()),
                    Err(Error::Io)
                );
                let mut rust_image =
                    MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                for image in [rust_image.as_bytes(), c_image.as_slice()] {
                    let old_path = format!("{source}/file");
                    let new_path = format!("{destination}/file");
                    let old = oracle("exists", Some(&old_path), image, &[]) != [0];
                    let new = oracle("exists", Some(&new_path), image, &[]) != [0];
                    assert_ne!(old, new, "cut {cut} torn {torn}");
                    let size = u32::from_le_bytes(
                        oracle("size", Some("-1"), image, &[]).try_into().unwrap(),
                    );
                    assert_eq!(size, if old { before_size } else { after_size });
                    assert_eq!(
                        oracle(
                            "read",
                            Some(if old { &old_path } else { &new_path }),
                            image,
                            &[]
                        ),
                        b"data"
                    );
                    assert_eq!(
                        oracle(
                            "getattr",
                            Some(if old { source } else { destination }),
                            image,
                            &[]
                        ),
                        b"source attribute"
                    );
                    if old {
                        assert_eq!(
                            oracle("getattr", Some(destination), image, &[]),
                            b"target attribute"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn c_recovers_orphan_marked_directory_replacements() {
    for mode in 0..3 {
        let (source, destination, mut fixture) = if mode == 0 {
            let image = oracle("mkdir", Some("a"), &c_format(), &[]);
            let image = oracle("mkdir", Some("b"), &image, &[]);
            ("b", "a", image)
        } else {
            let image = oracle("mkdir", Some("src"), &c_format(), &[]);
            let image = oracle("mkdir", Some("dst"), &image, &[]);
            let image = oracle("mkdir", Some("dst/old"), &image, &[]);
            let image = oracle("mkdir", Some("src/tree"), &image, &[]);
            let image = if mode == 2 {
                oracle("mkdir", Some("dst/other"), &image, &[])
            } else {
                image
            };
            ("src/tree", "dst/old", image)
        };
        fixture = oracle("write", Some(&format!("{source}/file")), &fixture, b"data");
        fixture = oracle("setattr", Some(source), &fixture, b"source attribute");
        fixture = oracle("setattr", Some(destination), &fixture, b"target attribute");
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &fixture).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        rust_replace_directory(&mut complete, source.as_bytes(), destination.as_bytes()).unwrap();
        assert_eq!(
            oracle(
                "read",
                Some(&format!("{destination}/file")),
                complete.device.as_bytes(),
                &[]
            ),
            b"data"
        );
        assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
        let mut orphan_seen = false;
        let mut combined_seen = false;
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert_eq!(
                    rust_replace_directory(&mut failed, source.as_bytes(), destination.as_bytes()),
                    Err(Error::Io)
                );
                let mut rust_image =
                    MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                let state = mounted_state(&mut rust_image);
                orphan_seen |= state.orphan_count() != 0;
                combined_seen |= state.orphan_count() != 0 && state.has_move();
                if state.has_move() {
                    recovery::recover_move(
                        &mut rust_image,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128],
                    )
                    .unwrap();
                }
                if mounted_state(&mut rust_image).orphan_count() != 0 {
                    recovery::recover_orphans(
                        &mut rust_image,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128],
                    )
                    .unwrap();
                }
                assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                for image in [rust_image.as_bytes(), c_image.as_slice()] {
                    let old_path = format!("{source}/file");
                    let new_path = format!("{destination}/file");
                    let old = oracle("exists", Some(&old_path), image, &[]) != [0];
                    let new = oracle("exists", Some(&new_path), image, &[]) != [0];
                    assert_ne!(old, new, "mode {mode} cut {cut} torn {torn}");
                    assert_eq!(
                        oracle(
                            "read",
                            Some(if old { &old_path } else { &new_path }),
                            image,
                            &[]
                        ),
                        b"data"
                    );
                    assert_eq!(
                        oracle(
                            "getattr",
                            Some(if old { source } else { destination }),
                            image,
                            &[]
                        ),
                        b"source attribute"
                    );
                    if old {
                        assert_eq!(
                            oracle("getattr", Some(destination), image, &[]),
                            b"target attribute"
                        );
                    }
                }
            }
        }
        assert!(orphan_seen);
        assert_eq!(combined_seen, mode != 0);
    }
}

#[test]
fn c_reads_rust_replacement_and_atomic_directory_removal() {
    let image = oracle("write", Some("a"), &c_format(), b"first");
    let image = oracle("write", Some("b"), &image, b"second");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"a",
        b"b",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    drop(io);
    let mid = oracle("write", Some("after"), device.as_bytes(), b"ok");
    assert_eq!(oracle("read", Some("after"), &mid, &[]), b"ok");
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut next = 32;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"empty",
        FILE_CONFIG,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"empty",
        FILE_CONFIG,
        &mut 0,
        &mut alloc,
    )
    .unwrap();
    drop(io);
    assert_eq!(oracle("read", Some("b"), device.as_bytes(), &[]), b"first");
    assert_eq!(oracle("exists", Some("a"), device.as_bytes(), &[]), [0]);
    assert_eq!(oracle("exists", Some("empty"), device.as_bytes(), &[]), [0]);
    let image = oracle("write", Some("after"), device.as_bytes(), b"ok");
    assert_eq!(oracle("read", Some("after"), &image, &[]), b"ok");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    rc.drop_contents();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"after",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    drop(io);
    let image = oracle("write", Some("aardvark"), device.as_bytes(), b"new");
    assert_eq!(oracle("read", Some("aardvark"), &image, &[]), b"new");
}

#[test]
fn c_reads_rust_cross_pair_replacement() {
    let image = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let image = oracle("write", Some("/dst/file"), &image, b"replaced");
    let mut source = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut source, GEOMETRY).unwrap();
    let entry = ns.resolve(&mut io, &mut rc, b"/src/file", &mut 0).unwrap();
    attributes::set(
        &mut io,
        &mut pc,
        &mut rc,
        &entry.parent.unwrap(),
        ns.global,
        entry.id,
        7,
        b"moved attribute",
        1022,
        FILE_CONFIG,
        0,
    )
    .unwrap();
    drop(io);
    let mut device = RecoveryCut {
        device: source,
        cut: None,
        operations: 0,
        torn: false,
    };
    rust_move(&mut device).unwrap();
    verify_recovered_namespace(device.device.as_bytes());
    assert_eq!(
        oracle("getattr", Some("/dst/file"), device.device.as_bytes(), &[]),
        b"moved attribute"
    );
    let image = oracle("write", Some("/dst/aaa"), device.device.as_bytes(), b"ok");
    assert_eq!(oracle("read", Some("/dst/aaa"), &image, &[]), b"ok");
}

#[test]
fn c_recovers_interrupted_rust_cross_pair_replacement() {
    let image = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let image = oracle("write", Some("/dst/file"), &image, b"replaced");
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_move(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = make(Some(cut), torn);
            assert_eq!(rust_move(&mut device), Err(Error::Io));
            let repaired = oracle("consistent", Some("-1"), device.device.as_bytes(), &[]);
            let old = oracle("exists", Some("/src/file"), &repaired, &[]) != [0];
            assert_eq!(
                oracle("read", Some("/dst/file"), &repaired, &[]),
                if old {
                    &b"replaced"[..]
                } else {
                    &b"move data"[..]
                },
                "cut {cut} torn {torn}"
            );
            if old {
                assert_eq!(
                    oracle("read", Some("/src/file"), &repaired, &[]),
                    b"move data"
                );
            }
        }
    }
}

fn rust_remove_empty(device: &mut RecoveryCut) -> littlefs_rust::Result<()> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::remove(
        &ns,
        &mut io,
        &mut Cache::new(&mut p),
        &mut Cache::new(&mut r),
        b"empty",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_reads_atomic_empty_directory_removal_at_each_write_boundary() {
    let image = oracle("mkdir", Some("empty"), &c_format(), &[]);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_remove_empty(&mut complete).unwrap();
    assert_eq!(
        oracle("exists", Some("empty"), complete.device.as_bytes(), &[]),
        [0]
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = make(Some(cut), torn);
            assert_eq!(rust_remove_empty(&mut device), Err(Error::Io));
            let repaired = oracle("consistent", Some("-1"), device.device.as_bytes(), &[]);
            let exists = oracle("exists", Some("empty"), &repaired, &[]);
            assert!(exists == [0] || exists == [2], "cut {cut} torn {torn}");
            let written = oracle("write", Some("after"), &repaired, b"ok");
            assert_eq!(oracle("read", Some("after"), &written, &[]), b"ok");
        }
    }
}

#[test]
fn namespace_handles_and_writable_attributes_interoperate() {
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &c_format()).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut contents = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let mut next = 32;
    let mut alloc = || {
        let block = next;
        next += 1;
        Ok(block)
    };
    mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"dir",
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"dir/file",
        b"before",
        &mut scratch,
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    let entry = ns
        .resolve(&mut io, &mut rc, b"dir/file", &mut seed)
        .unwrap();
    let mut directory = entry.parent.unwrap();
    let mut tracker = HandleTracker::new();
    let mut handle = FileHandle::open(
        &mut tracker,
        &mut io,
        &mut pc,
        &mut rc,
        &mut directory,
        GlobalState::default(),
        b"file",
        OpenFlags::RDWR,
        &mut contents,
        &mut scratch,
        FILE_CONFIG,
        seed,
        &mut alloc,
    )
    .unwrap();
    handle.seek(0, SeekFrom::End).unwrap();
    assert_eq!(handle.write(&[0x53; 96]), Ok(96));
    handle
        .close(&mut io, &mut pc, &mut rc, &mut scratch, seed, &mut alloc)
        .unwrap();

    let mut value = *b"meta";
    let mut attrs = [attributes::OpenAttribute {
        kind: 7,
        buffer: &mut value,
    }];
    attributes::open_writable(
        &mut io, &mut rc, &directory, ns.global, entry.id, &mut attrs, 1022, false,
    )
    .unwrap()
    .close(
        &mut io,
        &mut pc,
        &mut rc,
        &mut scratch,
        FILE_CONFIG,
        seed,
        &mut alloc,
    )
    .unwrap();
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"dir/file",
        b"dir/renamed",
        FILE_CONFIG,
        &mut seed,
        &mut alloc,
    )
    .unwrap();
    drop(io);
    let mut expected = b"before".to_vec();
    expected.extend_from_slice(&[0x53; 96]);
    assert_eq!(
        oracle("read", Some("dir/renamed"), device.as_bytes(), &[]),
        expected
    );
    assert_eq!(
        oracle("getattr", Some("dir/renamed"), device.as_bytes(), &[]),
        b"meta"
    );
}

fn admin_options() -> Options {
    Options {
        geometry: GEOMETRY,
        disk_version: FILE_CONFIG.disk_version,
        limits: Limits::default(),
    }
}

#[test]
fn c_filesystem_size_and_growth_agree() {
    for data in [&b"inline"[..], &vec![0x5a; 1300][..]] {
        let image = c_write(&c_format(), data);
        let c_size = oracle("size", Some("-"), &image, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let rust_size =
            admin::size(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]).unwrap();
        assert_eq!(rust_size, u32::from_le_bytes(c_size.try_into().unwrap()));
    }

    let nested = oracle(
        "write-nested",
        Some("dir/record"),
        &c_format(),
        &[0x5a; 1300],
    );
    let c_size = oracle("size", Some("-"), &nested, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &nested).unwrap();
    assert_eq!(
        admin::size(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]),
        Ok(u32::from_le_bytes(c_size.try_into().unwrap()))
    );
    assert_eq!(oracle("gc", Some("-"), &nested, &[]), nested);
    assert_eq!(oracle("mkconsistent", Some("-"), &nested, &[]), nested);
    assert_eq!(
        admin::mkconsistent(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]),
        Ok(())
    );
    let mut lookahead_buffer = [0; 16];
    let mut lookahead = Lookahead::new(64, 0, &mut lookahead_buffer).unwrap();
    admin::gc(
        &mut device,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        DISABLED,
        -1,
        &mut lookahead,
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    assert_eq!(device.as_bytes(), nested);

    let image = oracle("format-small", None, &[], &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    admin::grow(
        &mut device,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        64,
    )
    .unwrap();
    assert_eq!(
        oracle("size", Some("-"), device.as_bytes(), &[]),
        2u32.to_le_bytes()
    );
    let c_grown = oracle("grow", Some("-"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &c_grown).unwrap();
    assert_eq!(
        admin::size(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]),
        Ok(2)
    );
}

#[test]
fn c_size_counts_repeated_ctz_references() {
    let image = c_write(&c_format(), &[0x5a; 1300]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rcache = Cache::new(&mut read);
    let mut pcache = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let found = metadata::find_tag(
        &mut io,
        &mut rcache,
        &dir,
        None,
        metadata::Query {
            mask: 0x7fff_fc00,
            tag: (0x202 << 20) | (1 << 10),
            offset: 0,
        },
    )
    .unwrap();
    let mut payload = [0; 8];
    io.read(
        None,
        &mut rcache,
        8,
        found.block,
        found.offset,
        &mut payload,
    )
    .unwrap();
    let mut commit = Commit::append(&io, &pcache, &dir, None).unwrap();
    for (tag, data) in [
        ((0x401 << 20) | (2 << 10), &b""[..]),
        ((0x001 << 20) | (2 << 10) | 1, &b"z"[..]),
        ((0x202 << 20) | (2 << 10) | 8, &payload[..]),
    ] {
        commit
            .attr(&mut io, &mut pcache, &mut rcache, tag, Source::Memory(data))
            .unwrap();
    }
    commit
        .finish(&mut io, &mut pcache, &mut rcache, FILE_CONFIG.disk_version)
        .unwrap();
    let c_size = oracle("size", Some("-"), device.as_bytes(), &[]);
    let size = admin::size(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]).unwrap();
    assert_eq!(size, u32::from_le_bytes(c_size.try_into().unwrap()));
    assert!(size > 5);
}

#[test]
fn c_size_counts_registered_dirty_and_writing_chains() {
    let image = c_write(&c_format(), &[0x5a; 1300]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    let dir = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let found = metadata::find_tag(
        &mut io,
        &mut cache,
        &dir,
        None,
        metadata::Query {
            mask: 0x7fff_fc00,
            tag: (0x202 << 20) | (1 << 10),
            offset: 0,
        },
    )
    .unwrap();
    let mut bytes = [0; 8];
    io.read(None, &mut cache, 8, found.block, found.offset, &mut bytes)
        .unwrap();
    let chain = Chain {
        head: u32::from_le_bytes(bytes[..4].try_into().unwrap()),
        size: u32::from_le_bytes(bytes[4..].try_into().unwrap()),
    };
    drop(io);
    let mut slots = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
    let mut file_cache = [0; 128];
    let id = registry
        .register(
            Identity {
                pair: dir.pair,
                id: 1,
            },
            Cache::new(&mut file_cache),
        )
        .unwrap();
    registry.set_chains(id, Some(chain), Some(chain)).unwrap();
    registry.reserve(id, 63).unwrap();
    let expected = u32::from_le_bytes(
        oracle("size-open-duplicate", Some("record"), &image, &[])
            .try_into()
            .unwrap(),
    );
    assert_eq!(
        admin::size_with_open_files::<_, 2>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &registry,
            &mut [0; 1],
        ),
        Ok(expected)
    );
    assert_eq!(
        admin::size_with_open_files::<_, 1>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &registry,
            &mut [0; 1],
        ),
        Ok(expected)
    );
    assert_eq!(
        admin::size_with_open_files::<_, 2>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &registry,
            &mut [],
        ),
        Err(Error::NoMemory)
    );
    registry.published(id).unwrap();
    let mut used = [false; 64];
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    FilesystemTraversal::new(FILE_CONFIG.disk_version)
        .traverse(&mut io, &mut cache, &dir, &mut |block| {
            used[block as usize] = true;
            Ok(())
        })
        .unwrap();
    let new_head = used.iter().position(|used| !used).unwrap() as u32;
    io.prog(
        registry.cache_mut(id).unwrap(),
        &mut cache,
        false,
        new_head,
        0,
        &chain.head.to_le_bytes(),
    )
    .unwrap();
    drop(io);
    registry
        .set_chains(
            id,
            None,
            Some(Chain {
                head: new_head,
                size: 600,
            }),
        )
        .unwrap();
    let baseline = admin::size(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]).unwrap();
    assert_eq!(
        admin::size_with_open_files::<_, 1>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &registry,
            &mut [],
        ),
        Ok(baseline + 2)
    );
    let mut other_slots = [];
    let mut other_reservations = [];
    let other = Registry::new(&mut other_slots, &mut other_reservations, 32, 2).unwrap();
    assert_eq!(
        admin::size_with_open_files::<_, 0>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &other,
            &mut [],
        ),
        Err(Error::InvalidConfig)
    );
    registry.poison();
    assert!(
        admin::size_with_open_files::<_, 2>(
            &mut device,
            admin_options(),
            &mut [0; 128],
            &mut [0; 128],
            &registry,
            &mut [0; 1],
        )
        .is_err()
    );
}

fn rust_read<D: BlockDevice>(device: &mut D) -> Vec<u8> {
    let mut read_buffer = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut seed = 0;
    let dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    // The root's superblock occupies ID 0 in these C-formatted fixtures.
    let file = File::open(&mut io, &mut rcache, &dir, None, 1)
        .unwrap_or_else(|error| panic!("directory {dir:?}: {error:?}"));
    let mut output = vec![0; file.size() as usize];
    assert_eq!(
        file.read_at(&mut io, &mut rcache, &dir, 0, &mut output)
            .unwrap(),
        output.len()
    );
    output
}

#[test]
fn c_gc_compacts_each_eligible_directory_at_configured_threshold() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let root = lifecycle::mount(&mut device, admin_options(), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root;
    assert_ne!(root.tail, [u32::MAX; 2]);
    fill_pair_tail(&mut device, root.pair, 272);
    fill_pair_tail(&mut device, root.tail, 272);
    let before = device.as_bytes().to_vec();
    admin::gc(
        &mut device,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        512,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    assert_eq!(device.as_bytes(), before);
    admin::gc(
        &mut device,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        256,
        -1,
        &mut Lookahead::new(64, 0, &mut [0; 16]).unwrap(),
        &mut FilesystemTraversal::new(FILE_CONFIG.disk_version),
    )
    .unwrap();
    let mounted =
        lifecycle::mount(&mut device, admin_options(), &mut [0; 128], &mut [0; 128]).unwrap();
    assert!(mounted.root.offset < 272);
    let root = mounted.root;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    let child = metadata::fetch(
        &mut io,
        &mut Cache::new(&mut [0; 128]),
        root.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    assert!(child.offset < 272);
    drop(io);
    assert_eq!(
        oracle("read", Some("dir/record"), device.as_bytes(), &[]),
        b"nested"
    );
}

#[test]
fn c_and_rust_configured_attribute_handles_agree() {
    let image = c_format();
    let c_image = oracle("attr-handles", Some("record"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut scratch = [0; 128];
    let mut contents = [0; 256];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let mut dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let mut tracker = HandleTracker::new();
    {
        let mut value = *b"one";
        let mut attrs = [attributes::OpenAttribute {
            kind: 7,
            buffer: &mut value,
        }];
        let mut handle = FileHandle::open_with_attributes(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut dir,
            GlobalState::default(),
            b"record",
            OpenFlags::RDWR | OpenFlags::CREATE,
            &mut contents,
            &mut attrs,
            attributes::ATTR_MAX,
            &mut scratch,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        handle.write(b"abc").unwrap();
        handle
            .sync(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
        handle
            .attribute_buffer_mut(0)
            .unwrap()
            .copy_from_slice(b"two");
        handle
            .sync(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
        handle.write(b"d").unwrap();
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
    }
    {
        let mut value = [0; 3];
        let mut attrs = [attributes::OpenAttribute {
            kind: 7,
            buffer: &mut value,
        }];
        let mut handle = FileHandle::open_with_attributes(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut dir,
            GlobalState::default(),
            b"record",
            OpenFlags::RDWR,
            &mut contents,
            &mut attrs,
            attributes::ATTR_MAX,
            &mut scratch,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        assert_eq!(handle.attribute_buffer_mut(0).unwrap(), b"two");
        handle
            .close(
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut scratch,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
    }
    drop(io);
    for result in [&c_image[..], device.as_bytes()] {
        assert_eq!(c_read(result), b"abcd");
        assert_eq!(oracle("getattr", Some("record"), result, &[]), b"two");
        let mut reader = MemoryBlockDevice::from_bytes(CONFIG, result).unwrap();
        let mut cache_data = [0; 128];
        let mut cache = Cache::new(&mut cache_data);
        let mut io = BlockIo::new(&mut reader, GEOMETRY).unwrap();
        let dir = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let mut value = [0; 3];
        assert_eq!(
            attributes::get(
                &mut io,
                &mut cache,
                &dir,
                None,
                1,
                7,
                attributes::ATTR_MAX,
                &mut value
            ),
            Ok(3)
        );
        assert_eq!(&value, b"two");
    }
}

#[test]
fn managed_configured_read_opens_load_c_attributes_without_writes() {
    let image = oracle("attr-handles", Some("record"), &c_format(), &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let options = littlefs_rust::c_port::config::Options {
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
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut file_cache = [0; 128];
    let mut mounted = lifecycle::mount_managed_tracked(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        1,
    )
    .unwrap();
    assert_eq!(mounted.open_file_count(), Ok(0));
    let mut padded = [9; 5];
    let mut short = [9; 2];
    let mut missing = [9; 2];
    let mut attrs = [
        attributes::OpenAttribute {
            kind: 7,
            buffer: &mut padded,
        },
        attributes::OpenAttribute {
            kind: 7,
            buffer: &mut short,
        },
        attributes::OpenAttribute {
            kind: 8,
            buffer: &mut missing,
        },
    ];
    {
        let mut file = mounted
            .open_file_with_attributes(b"record", &mut file_cache, &mut attrs)
            .unwrap();
        let mut data = [0; 4];
        assert_eq!(file.read(&mut data), Ok(4));
        assert_eq!(&data, b"abcd");
    }
    assert_eq!(&padded, b"two\0\0");
    assert_eq!(&short, b"tw");
    assert_eq!(missing, [9; 2]);
    assert_eq!(mounted.open_file_count(), Ok(0));
    assert!(matches!(mounted.try_unmount(), Ok(_)));
    assert_eq!(device.as_bytes(), image);
}

#[test]
fn tracked_attribute_read_failure_releases_slot_and_allows_retry() {
    use std::rc::Rc;

    struct FailRead {
        inner: MemoryBlockDevice,
        calls: Rc<Cell<usize>>,
        fail_at: Rc<Cell<usize>>,
    }
    impl BlockDevice for FailRead {
        fn config(&self) -> Config {
            CONFIG
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            let call = self.calls.get();
            self.calls.set(call + 1);
            if call == self.fail_at.get() {
                out.fill(0x55);
                return Err(Error::Io);
            }
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> littlefs_rust::Result<()> {
            panic!("read-only mount programmed device")
        }
        fn erase(&mut self, _: u32) -> littlefs_rust::Result<()> {
            panic!("read-only mount erased device")
        }
    }
    let image = oracle("attr-handles", Some("record"), &c_format(), &[]);
    let options = littlefs_rust::c_port::config::Options {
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
    let mut total_reads = None;
    let mut cut = 0;
    loop {
        let calls = Rc::new(Cell::new(0));
        let fail_at = Rc::new(Cell::new(usize::MAX));
        let mut device = FailRead {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            calls: calls.clone(),
            fail_at: fail_at.clone(),
        };
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut lookahead = [0; 8];
        let mut slots = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut cache1 = [0; 128];
        let mut cache2 = [0; 128];
        let mut mounted = lifecycle::mount_managed_tracked(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut slots,
            &mut reservations,
            1,
        )
        .unwrap();
        calls.set(0);
        if total_reads.is_some() {
            fail_at.set(cut);
        }
        let mut value = [0; 5];
        let mut attrs = [attributes::OpenAttribute {
            kind: 7,
            buffer: &mut value,
        }];
        let result = mounted
            .open_file_with_attributes(b"record", &mut cache1, &mut attrs)
            .map(drop);
        if total_reads.is_none() {
            result.unwrap();
            total_reads = Some(calls.get());
            assert!(calls.get() > 0);
        } else {
            assert!(matches!(result, Err(Error::Io)), "read cut {cut}");
            assert_eq!(mounted.open_file_count(), Ok(0));
            fail_at.set(usize::MAX);
            let mut value = [0; 5];
            let mut attrs = [attributes::OpenAttribute {
                kind: 7,
                buffer: &mut value,
            }];
            drop(
                mounted
                    .open_file_with_attributes(b"record", &mut cache2, &mut attrs)
                    .unwrap(),
            );
            assert_eq!(&value, b"two\0\0");
            assert_eq!(mounted.open_file_count(), Ok(0));
            cut += 1;
        }
        assert!(mounted.try_unmount().is_ok());
        assert_eq!(device.inner.as_bytes(), image);
        if cut == total_reads.unwrap() {
            break;
        }
    }
}

#[test]
fn configured_attribute_sync_interruption_is_c_readable_and_atomic() {
    fn update(device: &mut FaultDevice) -> littlefs_rust::Result<()> {
        let mut io = BlockIo::new(device, GEOMETRY)?;
        let mut read = [0; 128];
        let mut program = [0; 128];
        let mut rcache = Cache::new(&mut read);
        let mut pcache = Cache::new(&mut program);
        let mut directory = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )?;
        let mut tracker = HandleTracker::new();
        let mut buffer = [0; 256];
        let mut scratch = [0; 128];
        let mut value = *b"new";
        let mut attrs = [attributes::OpenAttribute {
            kind: 7,
            buffer: &mut value,
        }];
        let mut file = FileHandle::open_with_attributes(
            &mut tracker,
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut directory,
            GlobalState::default(),
            b"record",
            OpenFlags::WRONLY,
            &mut buffer,
            &mut attrs,
            attributes::ATTR_MAX,
            &mut scratch,
            FILE_CONFIG,
            0,
            || Err(Error::NoSpace),
        )?;
        file.write(b"WXYZ")?;
        file.close(&mut io, &mut pcache, &mut rcache, &mut scratch, 0, || {
            Err(Error::NoSpace)
        })
    }

    let mut image = oracle("attr-handles", Some("record"), &c_format(), &[]);
    let mut compaction_fixture = false;
    for _ in 0..64 {
        let mut probe = FaultDevice::new(&image, 'e', None);
        update(&mut probe).unwrap();
        if probe.count.get() > 0 {
            compaction_fixture = true;
            break;
        }
        image = oracle("setattr", Some("record"), &image, b"two");
    }
    assert!(compaction_fixture, "could not construct compaction fixture");
    let mut exercised = 0;
    for kind in ['p', 'e', 's'] {
        let mut complete = FaultDevice::new(&image, kind, None);
        update(&mut complete).unwrap();
        assert!(complete.count.get() > 0, "no {kind} callbacks");
        for cut in 0..complete.count.get() {
            exercised += 1;
            let mut device = FaultDevice::new(&image, kind, Some(cut));
            assert_eq!(update(&mut device), Err(Error::Io));
            assert!(device.tripped.get());
            let data = c_read(device.inner.as_bytes());
            let attr = oracle("getattr", Some("record"), device.inner.as_bytes(), &[]);
            assert!(
                (data == b"abcd" && attr == b"two") || (data == b"WXYZ" && attr == b"new"),
                "mixed state at {kind} cut {cut}: {data:?}, {attr:?}"
            );
        }
    }
    assert!(exercised > 0);
}

#[test]
fn c_and_rust_stateful_file_sequence_agrees() {
    let image = c_format();
    let c_image = oracle("handles", Some("record"), &image, &[]);
    let c_sync = oracle("handles-sync", Some("record"), &image, &[]);
    let c_truncate = oracle("handles-truncate", Some("record"), &image, &[]);
    assert_eq!(
        rust_read(&mut MemoryBlockDevice::from_bytes(CONFIG, &c_sync).unwrap()),
        b"abc\0\0z"
    );
    assert_eq!(
        rust_read(&mut MemoryBlockDevice::from_bytes(CONFIG, &c_truncate).unwrap()),
        b"abc"
    );
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut scratch = [0; 128];
    let mut data = [0; 256];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let mut dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let mut tracker = HandleTracker::new();
    let mut next = 32;
    let mut alloc = || {
        let n = next;
        next += 1;
        Ok(n)
    };
    let mut handle = FileHandle::open(
        &mut tracker,
        &mut io,
        &mut pcache,
        &mut rcache,
        &mut dir,
        metadata::GlobalState::default(),
        b"record",
        OpenFlags::RDWR | OpenFlags::CREATE,
        &mut data,
        &mut scratch,
        FILE_CONFIG,
        seed,
        &mut alloc,
    )
    .unwrap();
    assert_eq!(handle.write(b"abc"), Ok(3));
    assert_eq!(handle.seek(5, SeekFrom::Start), Ok(5));
    assert_eq!(handle.write(b"z"), Ok(1));
    assert_eq!(handle.size(), 6);
    handle
        .sync(
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut scratch,
            seed,
            &mut alloc,
        )
        .unwrap();
    drop(io);
    assert_eq!(c_read(device.as_bytes()), c_read(&c_sync));
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    handle.truncate(3).unwrap();
    assert_eq!(handle.tell(), 6);
    handle
        .close(
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut scratch,
            seed,
            &mut alloc,
        )
        .unwrap();
    drop(io);
    assert_eq!(c_read(device.as_bytes()), c_read(&c_truncate));
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut handle = FileHandle::open(
        &mut tracker,
        &mut io,
        &mut pcache,
        &mut rcache,
        &mut dir,
        metadata::GlobalState::default(),
        b"record",
        OpenFlags::RDWR | OpenFlags::APPEND,
        &mut data,
        &mut scratch,
        FILE_CONFIG,
        seed,
        &mut alloc,
    )
    .unwrap();
    assert_eq!(handle.write(b"d"), Ok(1));
    handle
        .close(
            &mut io,
            &mut pcache,
            &mut rcache,
            &mut scratch,
            seed,
            &mut alloc,
        )
        .unwrap();
    drop(io);
    assert_eq!(c_read(device.as_bytes()), c_read(&c_image));
    assert_eq!(c_read(&c_image), b"abcd");
}

#[test]
fn managed_read_retries_failed_ctz_read_on_c_image() {
    use littlefs_rust::c_port::open_files::{FileSlot, ReservationSlot};

    struct FaultyRead<'a> {
        inner: MemoryBlockDevice,
        fail: &'a Cell<bool>,
    }
    impl BlockDevice for FaultyRead<'_> {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<(), Error> {
            if self.fail.replace(false) {
                out.fill(0x5a);
                return Err(Error::Io);
            }
            self.inner.read(block, off, out)
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            panic!("managed read must not program")
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            panic!("managed read must not erase")
        }
        fn sync(&mut self) -> Result<(), Error> {
            panic!("managed unmount must not sync")
        }
    }

    let data: Vec<u8> = (0..1400).map(|i| (i % 251) as u8).collect();
    let image = c_write(&c_format(), &data);
    let expected = c_read(&image);
    assert_eq!(expected, data);
    let fail = Cell::new(false);
    let mut device = FaultyRead {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        fail: &fail,
    };
    let mut read = [0; 128];
    let mut program = [0; 128];
    let mut lookahead = [0; 8];
    let mut file_cache = [0; 128];
    let mut second_file_cache = [0; 128];
    let mut files = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let options = littlefs_rust::c_port::config::Options {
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
    let mut mounted = lifecycle::mount_managed_tracked(
        &mut device,
        options,
        &mut read,
        &mut program,
        &mut lookahead,
        &mut files,
        &mut reservations,
        1,
    )
    .unwrap();
    let mut file = mounted.open_file(b"/record", &mut file_cache).unwrap();
    let mut actual = vec![0; expected.len()];
    fail.set(true);
    assert_eq!(file.read(&mut actual), Err(Error::Io));
    assert_eq!(file.tell(), 0);
    drop(file);
    assert_eq!(mounted.open_file_count(), Ok(0));
    let mut file = mounted
        .open_file(b"/record", &mut second_file_cache)
        .unwrap();
    fail.set(true);
    assert_eq!(file.read(&mut actual), Err(Error::Io));
    assert_eq!(file.tell(), 0);
    assert_eq!(file.read(&mut actual), Ok(expected.len()));
    assert_eq!(actual, expected);
    drop(file);
    assert_eq!(mounted.open_file_count(), Ok(0));
    assert!(mounted.try_unmount().is_ok());
    assert_eq!(device.inner.as_bytes(), image);
}

#[test]
fn c_and_bounded_path_handle_exchange_ctz_data() {
    let original = vec![0x42; 1400];
    let image = c_write(&c_format(), &original);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut scratch = [0; 32];
    let mut bitmap = [0; 16];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let mut dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut tracker = HandleTracker::new();
    let mut lookahead = Lookahead::new(CONFIG.block_count as u32, 2, &mut bitmap).unwrap();
    let mut handle = DirectFileHandle::open_path(
        &mut tracker,
        &mut io,
        &mut pcache,
        &mut rcache,
        &ns,
        &mut dir,
        b"/record",
        OpenFlags::RDWR,
        &mut scratch,
        FILE_CONFIG,
        &mut seed,
        LookaheadAllocator::new(
            &mut lookahead,
            FilesystemTraversal::new(FILE_CONFIG.disk_version),
        ),
    )
    .unwrap();
    let mut read = [0; 1400];
    assert_eq!(
        handle.read(&mut io, &mut rcache, &mut read),
        Ok(original.len())
    );
    assert_eq!(read.as_slice(), original);
    handle.seek(510, SeekFrom::Start).unwrap();
    handle
        .write(
            &mut io,
            &mut pcache,
            &mut rcache,
            b"cross-block",
            &mut scratch,
            seed,
            LookaheadAllocator::new(
                &mut lookahead,
                FilesystemTraversal::new(FILE_CONFIG.disk_version),
            ),
        )
        .unwrap();
    handle.close().unwrap();
    drop(io);
    let mut expected = original;
    expected[510..521].copy_from_slice(b"cross-block");
    assert_eq!(c_read(device.as_bytes()), expected);
}

#[test]
fn c_image_mutation_rescans_new_reservations() {
    let original = vec![0x42; 1400];
    let image = c_write(&c_format(), &original);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let mut live = [false; CONFIG.block_count];
    FilesystemTraversal::new(FILE_CONFIG.disk_version)
        .traverse(&mut io, &mut rcache, &dir, &mut |block| {
            live[block as usize] = true;
            Ok(())
        })
        .unwrap();
    let free: Vec<_> = (0..CONFIG.block_count)
        .filter(|&block| !live[block])
        .collect();
    let pending = free[0] as u32;
    let reserved = free[1] as u32;
    drop(io);
    device.erase(reserved).unwrap();
    device.prog(reserved, 0, &[0x35; 16]).unwrap();
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut bitmap = [0; 1];
    let mut lookahead = Lookahead::new(CONFIG.block_count as u32, pending, &mut bitmap).unwrap();
    {
        let mut allocator = LookaheadAllocator::new(
            &mut lookahead,
            FilesystemTraversal::new(FILE_CONFIG.disk_version),
        );
        assert_eq!(allocator.allocate(&mut io, &mut rcache, &dir), Ok(pending));
    }
    let traversal = FilesystemTraversal {
        disk_version: FILE_CONFIG.disk_version,
        in_flight: &[],
        reserved: &[reserved],
    };
    let mut scratch = [0; 128];
    let contents = vec![0xa7; 900];
    File::create(
        &mut io,
        &mut pcache,
        &mut rcache,
        &dir,
        b"new",
        &contents,
        &mut scratch,
        FILE_CONFIG,
        seed,
        LookaheadAllocator::new(&mut lookahead, traversal),
    )
    .unwrap();
    drop(io);
    let mut sentinel = [0; 16];
    device.read(reserved, 0, &mut sentinel).unwrap();
    assert_eq!(sentinel, [0x35; 16]);
    assert_eq!(c_read(device.as_bytes()), original);
    assert_eq!(
        oracle("read", Some("new"), device.as_bytes(), &[]),
        contents
    );
}

#[test]
fn c_reads_mutation_that_preserves_registry_reservations() {
    let original = vec![0x42; 1400];
    let image = c_write(&c_format(), &original);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut fb = [0; 128];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut seed = 0;
    let dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let mut slots = [FileSlot::empty()];
    let mut reservations = [const { ReservationSlot::empty() }; 4];
    let mut registry =
        Registry::new(&mut slots, &mut reservations, CONFIG.block_count as u32, 1).unwrap();
    let file = registry
        .register(
            Identity {
                pair: [0, 1],
                id: 1,
            },
            Cache::new(&mut fb),
        )
        .unwrap();
    let mut window = [0; 1];
    let mut lookahead = Lookahead::new(CONFIG.block_count as u32, 2, &mut window).unwrap();
    let mut reserved = [0; 4];
    let mut live = [0; 8];
    let mut pairs = [TraversalPair::default(); 4];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut live,
        pairs: &mut pairs,
    };
    let block = allocate_registered::<2, _>(
        &mut io,
        &mut rcache,
        &dir,
        FILE_CONFIG.disk_version,
        &mut lookahead,
        &mut registry,
        file,
        &mut scratch,
    )
    .unwrap();
    io.erase(block).unwrap();
    io.prog(&mut pcache, &mut rcache, true, block, 0, &[0x35; 16])
        .unwrap();
    io.sync(&mut pcache, &mut rcache, true).unwrap();
    let contents = vec![0xa7; 900];
    let mut data_scratch = [0; 128];
    registry
        .with_snapshot::<2, _>(&mut reserved, |snapshot| {
            let traversal = FilesystemTraversal {
                disk_version: FILE_CONFIG.disk_version,
                in_flight: snapshot.chains,
                reserved: snapshot.reserved,
            };
            File::create(
                &mut io,
                &mut pcache,
                &mut rcache,
                &dir,
                b"new",
                &contents,
                &mut data_scratch,
                FILE_CONFIG,
                seed,
                LookaheadAllocator::new(&mut lookahead, traversal),
            )
            .map(|_| ())
        })
        .unwrap();
    drop(io);
    let mut sentinel = [0; 16];
    device.read(block, 0, &mut sentinel).unwrap();
    assert_eq!(sentinel, [0x35; 16]);
    assert_eq!(c_read(device.as_bytes()), original);
    assert_eq!(
        oracle("read", Some("new"), device.as_bytes(), &[]),
        contents
    );
}

fn check_boundary_reads<D: BlockDevice>(device: &mut D, expected: &[u8]) {
    let mut buffer = [0; 128];
    let mut cache = Cache::new(&mut buffer);
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let mut seed = 0;
    let dir = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    let file = File::open(&mut io, &mut cache, &dir, None, 1).unwrap();
    for offset in [
        0,
        63,
        64,
        500,
        503,
        504,
        507,
        508,
        511,
        512,
        1019,
        1020,
        1023,
        1024,
        expected.len(),
        expected.len() + 1,
    ] {
        let mut actual = [0xa5; 41];
        let read = file
            .read_at(&mut io, &mut cache, &dir, offset, &mut actual)
            .unwrap();
        let start = offset.min(expected.len());
        let end = (start + actual.len()).min(expected.len());
        assert_eq!(
            read,
            end - start,
            "length {}, offset {offset}",
            expected.len()
        );
        assert_eq!(
            &actual[..read],
            &expected[start..end],
            "length {}, offset {offset}",
            expected.len()
        );
        assert!(actual[read..].iter().all(|&b| b == 0xa5));
    }
}

#[test]
fn c_reads_concurrently_serialized_filesystem_writes() {
    use littlefs_rust::c_port::synchronized::Synchronized;
    let image = c_write(&c_format(), b"initial");
    let shared = Synchronized::new(MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap());
    std::thread::scope(|scope| {
        for i in 0..4u8 {
            let shared = &shared;
            scope.spawn(move || {
                for _ in 0..3 {
                    shared
                        .with(|device| rust_write(device, &[b'A' + i; 8], false))
                        .unwrap();
                }
            });
        }
    });
    let result = shared
        .with(|device| Ok(device.as_bytes().to_vec()))
        .unwrap();
    let data = c_read(&result);
    assert!((0..4u8).any(|i| data == [b'A' + i; 8]));
}

#[test]
fn synchronized_interrupted_write_requires_recovery_before_reuse() {
    use littlefs_rust::c_port::synchronized::{AccessError, Synchronized};
    let old = b"initial";
    let new = b"updated";
    let image = c_write(&c_format(), old);
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    rust_write(&mut complete, new, false).unwrap();
    assert!(complete.operations > 0);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let shared = Synchronized::new(make(Some(cut), torn));
            assert_eq!(
                shared.with(|device| rust_write(device, new, false)),
                Err(AccessError::Operation(Error::Io))
            );
            assert_eq!(shared.with(|_| Ok(())), Err(AccessError::NeedsRecovery));
            shared
                .recover(|device| {
                    device.cut = None;
                    admin::mkconsistent(device, recovery_options(), &mut [0; 128], &mut [0; 128])
                })
                .unwrap();
            let result = shared
                .with(|device| Ok(device.device.as_bytes().to_vec()))
                .unwrap();
            let data = c_read(&result);
            assert!(data == old || data == new, "cut {cut}, torn {torn}");
        }
    }
}

fn rust_write<D: BlockDevice>(
    device: &mut D,
    data: &[u8],
    create: bool,
) -> littlefs_rust::types::Result<()> {
    rust_write_with_limit(device, data, create, CONFIG.block_count as u32)
}

fn rust_write_with_limit<D: BlockDevice>(
    device: &mut D,
    data: &[u8],
    create: bool,
    limit: u32,
) -> littlefs_rust::types::Result<()> {
    let mut read_buffer = [0; 128];
    let mut prog_buffer = [0; 128];
    let mut scratch = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut pcache = Cache::new(&mut prog_buffer);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut seed = 0;
    let dir = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )?;
    // Calls that allocate start with an inline-only fixture. Reserve the root
    // pair and use a disjoint range, rather than pretending to traverse a FS.
    let mut next = 32;
    let mut allocate = || {
        if next >= limit {
            return Err(Error::NoSpace);
        }
        let block = next;
        next += 1;
        Ok(block)
    };
    if create {
        File::create(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            b"record",
            data,
            &mut scratch,
            FILE_CONFIG,
            seed,
            &mut allocate,
        )?;
    } else {
        let file = File::open(&mut io, &mut rcache, &dir, None, 1)?;
        file.replace(
            &mut io,
            &mut pcache,
            &mut rcache,
            &dir,
            data,
            &mut scratch,
            FILE_CONFIG,
            seed,
            &mut allocate,
        )?;
    }
    Ok(())
}

#[test]
fn ctz_boundary_lengths_round_trip_in_both_directions() {
    let lengths = [
        0, 1, 63, 64, 65, 127, 128, 129, 503, 504, 507, 508, 511, 512, 513, 1015, 1016, 1019, 1020,
        1023, 1024, 1025, 1520, 2047, 2048, 2049, 4095, 4096, 4097, 8191,
    ];
    let empty = c_format();
    for len in lengths {
        let data: Vec<_> = (0..len).map(|i| (i * 37 + i / 251) as u8).collect();
        let image = c_write(&empty, &data);
        let mut from_c = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        assert_eq!(rust_read(&mut from_c), data, "C -> Rust length {len}");
        check_boundary_reads(&mut from_c, &data);

        let mut from_rust = MemoryBlockDevice::from_bytes(CONFIG, &empty).unwrap();
        rust_write(&mut from_rust, &data, true).unwrap();
        assert_eq!(c_read(from_rust.as_bytes()), data, "Rust -> C length {len}");
        check_boundary_reads(&mut from_rust, &data);
    }
}

#[test]
fn c_and_standalone_exchange_inline_and_ctz_files() {
    let c_inline = c_write(&c_format(), b"from C");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &c_inline).unwrap();
    assert_eq!(rust_read(&mut device), b"from C");

    let rust_data: Vec<_> = (0..1300).map(|i| (i * 13) as u8).collect();
    rust_write(&mut device, &rust_data, false).unwrap();
    assert_eq!(c_read(device.as_bytes()), rust_data);
    let c_updated = c_write(device.as_bytes(), b"C replaced Rust CTZ");
    let mut c_updated_device = MemoryBlockDevice::from_bytes(CONFIG, &c_updated).unwrap();
    assert_eq!(rust_read(&mut c_updated_device), b"C replaced Rust CTZ");

    let c_data: Vec<_> = (0..1600).map(|i| (i * 7) as u8).collect();
    let c_ctz = c_write(&c_format(), &c_data);
    let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_ctz).unwrap();
    assert_eq!(rust_read(&mut c_device), c_data);
    rust_write(&mut c_device, b"Rust replaced C CTZ", false).unwrap();
    assert_eq!(c_read(c_device.as_bytes()), b"Rust replaced C CTZ");

    let mut empty = MemoryBlockDevice::from_bytes(CONFIG, &c_format()).unwrap();
    rust_write(&mut empty, b"created by Rust", true).unwrap();
    assert_eq!(c_read(empty.as_bytes()), b"created by Rust");
    let updated = c_write(empty.as_bytes(), &c_data);
    let mut updated_device = MemoryBlockDevice::from_bytes(CONFIG, &updated).unwrap();
    assert_eq!(rust_read(&mut updated_device), c_data);
}

fn split_image<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read_buffer = [0; 128];
    let mut prog_buffer = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut pcache = Cache::new(&mut prog_buffer);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut seed = 0;
    let root = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )?;
    split_directory(
        &mut io,
        &mut pcache,
        &mut rcache,
        &root,
        GlobalState::default(),
        2,
        [32, 33],
        FILE_CONFIG,
        seed,
    )?;
    Ok(())
}

fn relocate_split_tail<D: BlockDevice>(
    device: &mut D,
    replacement: u32,
) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    let tail = metadata::fetch(
        &mut io,
        &mut rc,
        root.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    relocate_hard_tail(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        &tail,
        GlobalState::default(),
        replacement,
        FILE_CONFIG,
        0,
    )?;
    Ok(())
}

fn relocate_child<D: BlockDevice>(
    device: &mut D,
    replacement: u32,
) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let parent = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    let child = metadata::fetch(
        &mut io,
        &mut rc,
        parent.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    relocate_child_in_parent_tail(
        &mut io,
        &mut pc,
        &mut rc,
        &parent,
        1,
        &child,
        GlobalState::default(),
        replacement,
        FILE_CONFIG,
        0,
    )?;
    Ok(())
}

fn assert_nested_readable(image: &[u8]) {
    assert_eq!(oracle("read", Some("dir/record"), image, &[]), b"nested");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    let mounted = lifecycle::mount(
        &mut device,
        recovery_options(),
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
    let namespace = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let mut seed = mounted.seed;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let entry = namespace
        .resolve(&mut io, &mut rc, b"dir/record", &mut seed)
        .unwrap();
    let parent = entry.parent.unwrap();
    let file = File::open(&mut io, &mut rc, &parent, None, entry.id).unwrap();
    let mut data = [0; 6];
    assert_eq!(
        file.read_at(&mut io, &mut rc, &parent, 0, &mut data)
            .unwrap(),
        6
    );
    assert_eq!(&data, b"nested");
}

fn add_balanced_child_shares(image: &[u8]) -> Vec<u8> {
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let parent =
        metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
    let child = metadata::fetch(
        &mut io,
        &mut rc,
        parent.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let delta = GlobalState {
        tag: 0x1000_0000,
        pair: [7, 8],
    };
    for directory in [&parent, &child] {
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            directory,
            None,
            None,
            delta,
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    drop(io);
    device.as_bytes().to_vec()
}

#[test]
fn c_and_rust_read_colocated_parent_tail_relocation_at_all_cuts() {
    let base = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let shared = add_balanced_child_shares(&base);
    for image in [&base, &shared] {
        assert_nested_readable(image);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        relocate_child(&mut complete, 60).unwrap();
        assert_nested_readable(complete.device.as_bytes());
        let updated = oracle("write", Some("dir/new"), complete.device.as_bytes(), b"new");
        assert_eq!(oracle("read", Some("dir/new"), &updated, &[]), b"new");
        assert_nested_readable(&updated);
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(relocate_child(&mut failed, 60).is_err());
                assert_nested_readable(failed.device.as_bytes());
            }
        }
    }
}

#[test]
fn colocated_parent_tail_relocation_rejects_bad_inputs_before_writing() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let parent =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let child = metadata::fetch(
            &mut io,
            &mut rc,
            parent.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert_eq!(
            relocate_child_in_parent_tail(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &child,
                GlobalState::default(),
                parent.pair[0],
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        assert_eq!(
            relocate_child_in_parent_tail(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                parent.count,
                &child,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        let mut stale = child;
        stale.revision = stale.revision.wrapping_add(1);
        assert_eq!(
            relocate_child_in_parent_tail(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &stale,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        let limited = FileConfig {
            metadata_max: Some(128),
            ..FILE_CONFIG
        };
        assert_eq!(
            relocate_child_in_parent_tail(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &child,
                GlobalState::default(),
                60,
                limited,
                0
            ),
            Err(Error::Unsupported)
        );
    }
    assert_eq!(device.as_bytes(), image);
}

#[test]
fn tracked_identities_follow_split_and_hard_tail_relocation() {
    use littlefs_rust::c_port::open_files::{
        FileSlot, Identity, MetadataChange, Registry, ReservationSlot,
    };
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut slots = [FileSlot::empty(), FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut alpha_cache = [0; 128];
    let mut zulu_cache = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
    let alpha = registry
        .register(
            Identity {
                pair: [0, 1],
                id: 1,
            },
            Cache::new(&mut alpha_cache),
        )
        .unwrap();
    let zulu = registry
        .register(
            Identity {
                pair: [0, 1],
                id: 2,
            },
            Cache::new(&mut zulu_cache),
        )
        .unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let split = littlefs_rust::c_port::file::split_directory_tracked(
            &mut registry,
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            2,
            [32, 33],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        assert!(matches!(split.change, MetadataChange::Split { at: 2, .. }));
        let (root, tail) = split.value;
        assert_eq!(registry.identity(alpha).unwrap().unwrap().id, 1);
        assert_eq!(
            registry.identity(zulu),
            Ok(Some(Identity {
                pair: [32, 33],
                id: 0
            }))
        );
        let relocated = littlefs_rust::c_port::file::relocate_hard_tail_tracked(
            &mut registry,
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            &tail,
            GlobalState::default(),
            34,
            FILE_CONFIG,
            0,
        )
        .unwrap();
        assert!(matches!(relocated.change, MetadataChange::Relocate { .. }));
    }
    let identity = registry.identity(zulu).unwrap().unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let dir = metadata::fetch(
        &mut io,
        &mut rc,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    let file = File::open(&mut io, &mut rc, &dir, None, identity.id).unwrap();
    let mut data = [0; 4];
    assert_eq!(
        file.read_at(&mut io, &mut rc, &dir, 0, &mut data).unwrap(),
        4
    );
    assert_eq!(&data, b"last");
    drop(io);
    assert_eq!(
        oracle("read", Some("zulu"), device.as_bytes(), &[]),
        b"last"
    );

    let mut failed = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: Some(0),
        operations: 0,
        torn: false,
    };
    let mut slots = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffer = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 2).unwrap();
    let handle = registry
        .register(
            Identity {
                pair: [0, 1],
                id: 2,
            },
            Cache::new(&mut buffer),
        )
        .unwrap();
    assert_eq!(
        registry.metadata_transaction(
            &[MetadataChange::Split {
                pair: [0, 1],
                tail: [32, 33],
                at: 2
            }],
            |_| split_image(&mut failed)
        ),
        Err(Error::Io)
    );
    assert!(registry.is_poisoned());
    assert_eq!(registry.identity(handle), Err(Error::Unsupported));
    assert_eq!(
        oracle("read", Some("zulu"), failed.device.as_bytes(), &[]),
        b"last"
    );
}

fn distinct_predecessor_directories<D: BlockDevice>(
    io: &mut BlockIo<'_, D>,
    rc: &mut Cache<'_>,
) -> littlefs_rust::types::Result<(
    metadata::Directory,
    metadata::Directory,
    metadata::Directory,
)> {
    let root = metadata::fetch(io, rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    let predecessor = metadata::fetch(io, rc, root.tail, FILE_CONFIG.disk_version, &mut 0)?;
    let child = metadata::fetch(io, rc, predecessor.tail, FILE_CONFIG.disk_version, &mut 0)?;
    Ok((root, predecessor, child))
}

fn relocate_distinct_child<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let (parent, predecessor, child) = distinct_predecessor_directories(&mut io, &mut rc)?;
    relocate_child_with_predecessor(
        &mut io,
        &mut pc,
        &mut rc,
        &parent,
        1,
        &predecessor,
        &child,
        GlobalState::default(),
        60,
        FILE_CONFIG,
        0,
    )?;
    Ok(())
}

fn distinct_child_shared_image(image: &[u8]) -> Vec<u8> {
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let (parent, _, child) = distinct_predecessor_directories(&mut io, &mut rc).unwrap();
    let delta = GlobalState {
        tag: 0x1000_0000,
        pair: [7, 8],
    };
    for directory in [&parent, &child] {
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            directory,
            None,
            None,
            delta,
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    drop(io);
    device.as_bytes().to_vec()
}

#[test]
fn distinct_parent_and_predecessor_relocate_and_recover_at_all_cuts() {
    let base = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let base = oracle("mkdir", Some("other"), &base, &[]);
    let base = oracle("write", Some("other/extra"), &base, b"keep");
    let shared = distinct_child_shared_image(&base);
    let mut full = MemoryBlockDevice::from_bytes(CONFIG, &base).unwrap();
    let predecessor = {
        let mut read = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut io = BlockIo::new(&mut full, GEOMETRY).unwrap();
        distinct_predecessor_directories(&mut io, &mut rc)
            .unwrap()
            .1
            .pair
    };
    fill_pair_tail(&mut full, predecessor, 480);
    let full = full.as_bytes().to_vec();
    for image in [&base, &shared, &full] {
        assert_nested_readable(image);
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        relocate_distinct_child(&mut complete).unwrap();
        assert_nested_readable(complete.device.as_bytes());
        assert_eq!(
            oracle("read", Some("other/extra"), complete.device.as_bytes(), &[]),
            b"keep"
        );
        let updated = oracle("write", Some("dir/new"), complete.device.as_bytes(), b"new");
        assert_nested_readable(&updated);
        assert_eq!(oracle("read", Some("dir/new"), &updated, &[]), b"new");
        let mut half_orphan_cuts = 0;
        let mut half_orphan_fixture = None;
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(relocate_distinct_child(&mut failed).is_err());
                let state = mounted_state(&mut failed.device);
                assert!(
                    state == GlobalState::default()
                        || state
                            == GlobalState {
                                tag: 0x8000_0001,
                                pair: [0, 0]
                            },
                    "cut {cut}, torn {torn}, state {state:?}"
                );
                half_orphan_cuts += usize::from(state.orphan_count() != 0);
                if state.orphan_count() != 0 && half_orphan_fixture.is_none() {
                    half_orphan_fixture = Some(failed.device.as_bytes().to_vec());
                }
                let c_repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                assert_nested_readable(&c_repaired);
                assert_eq!(
                    oracle("read", Some("other/extra"), &c_repaired, &[]),
                    b"keep"
                );
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_nested_readable(failed.device.as_bytes());
                assert_eq!(
                    oracle("read", Some("other/extra"), failed.device.as_bytes(), &[]),
                    b"keep"
                );
            }
        }
        assert!(half_orphan_cuts > 0);
        let half_orphan = half_orphan_fixture.unwrap();
        let mut repaired = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &half_orphan).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        recovery::recover_orphans(
            &mut repaired,
            recovery_options(),
            &mut [0; 128],
            &mut [0; 128],
        )
        .unwrap();
        assert_nested_readable(repaired.device.as_bytes());
        for torn in [false, true] {
            for cut in 0..repaired.operations {
                let mut interrupted = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, &half_orphan).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(
                    recovery::recover_orphans(
                        &mut interrupted,
                        recovery_options(),
                        &mut [0; 128],
                        &mut [0; 128]
                    )
                    .is_err()
                );
                recovery::recover_orphans(
                    &mut interrupted.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_nested_readable(interrupted.device.as_bytes());
            }
        }
    }
}

#[test]
fn distinct_relocation_rejects_bad_inputs_before_writing() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("mkdir", Some("other"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let (parent, predecessor, child) =
            distinct_predecessor_directories(&mut io, &mut rc).unwrap();
        assert_eq!(
            relocate_child_with_predecessor(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &parent,
                &child,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        assert_eq!(
            relocate_child_with_predecessor(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                &child,
                GlobalState::default(),
                predecessor.pair[0],
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        let mut stale = child;
        stale.revision = stale.revision.wrapping_add(1);
        assert_eq!(
            relocate_child_with_predecessor(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                &stale,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
        let limited = FileConfig {
            metadata_max: Some(128),
            ..FILE_CONFIG
        };
        assert_eq!(
            relocate_child_with_predecessor(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                &child,
                GlobalState::default(),
                60,
                limited,
                0
            ),
            Err(Error::Unsupported)
        );
        assert_eq!(
            relocate_child_with_predecessor(
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                &child,
                GlobalState {
                    tag: 0x8000_0001,
                    pair: [0, 0]
                },
                60,
                FILE_CONFIG,
                0
            ),
            Err(Error::Unsupported)
        );
    }
    assert_eq!(device.as_bytes(), image);
}

fn identity_for_path<D: BlockDevice>(
    ns: &Namespace,
    io: &mut BlockIo<'_, D>,
    cache: &mut Cache<'_>,
    path: &[u8],
) -> littlefs_rust::c_port::open_files::Identity {
    let entry = ns.resolve(io, cache, path, &mut 0).unwrap();
    littlefs_rust::c_port::open_files::Identity {
        pair: entry.parent.unwrap().pair,
        id: entry.id,
    }
}

fn assert_identity_equal(
    actual: littlefs_rust::c_port::open_files::Identity,
    expected: littlefs_rust::c_port::open_files::Identity,
) {
    assert!(actual.pair == expected.pair || actual.pair == [expected.pair[1], expected.pair[0]]);
    assert_eq!(actual.id, expected.id);
}

#[test]
fn tracked_file_splices_follow_unsplit_and_split_directories() {
    use littlefs_rust::c_port::open_files::{
        FileSlot, Identity, MetadataChange, Registry, ReservationSlot,
    };
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffers = [[0; 128]; 2];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
    let [zbuf, ybuf] = buffers.each_mut();
    let zulu = registry
        .register(
            identity_for_path(&ns, &mut io, &mut rc, b"zulu"),
            Cache::new(zbuf),
        )
        .unwrap();
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
    let created = File::create_tracked(
        &mut registry,
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        b"charlie",
        b"c",
        &mut scratch,
        FILE_CONFIG,
        0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert!(matches!(created.change, MetadataChange::Insert { .. }));
    assert_identity_equal(
        registry.identity(zulu).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"zulu"),
    );
    let (root, _) = littlefs_rust::c_port::file::split_directory_tracked(
        &mut registry,
        &mut io,
        &mut pc,
        &mut rc,
        &created.value.0,
        GlobalState::default(),
        2,
        [32, 33],
        FILE_CONFIG,
        0,
    )
    .unwrap()
    .value;
    let created = File::create_in_chain_tracked(
        &mut registry,
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        b"yankee",
        b"y",
        &mut scratch,
        FILE_CONFIG,
        0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert!(matches!(created.change, MetadataChange::Insert { .. }));
    assert_identity_equal(
        registry.identity(zulu).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"zulu"),
    );
    let (tail, file) = created.value;
    let yankee = registry
        .register(
            Identity {
                pair: tail.pair,
                id: file.id(),
            },
            Cache::new(ybuf),
        )
        .unwrap();
    let removed = file
        .remove_tracked(
            &mut registry,
            &mut io,
            &mut pc,
            &mut rc,
            &tail,
            FILE_CONFIG,
            0,
            || Err(Error::NoSpace),
        )
        .unwrap();
    assert!(matches!(removed.change, MetadataChange::Remove { .. }));
    assert_eq!(registry.identity(yankee), Ok(None));
    assert_identity_equal(
        registry.identity(zulu).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"zulu"),
    );
    drop(io);
    assert_eq!(
        oracle("read", Some("zulu"), device.as_bytes(), &[]),
        b"last"
    );
}

#[test]
fn tracked_namespace_mutations_derive_cross_pair_replacement_fixups() {
    use littlefs_rust::c_port::open_files::{FileSlot, MetadataChange, Registry, ReservationSlot};
    let image = oracle("mkdir", Some("src"), &c_format(), &[]);
    let image = oracle("mkdir", Some("dst"), &image, &[]);
    let image = oracle("write", Some("src/a"), &image, b"source");
    let image = oracle("write", Some("src/z"), &image, b"src-z");
    let image = oracle("write", Some("dst/a"), &image, b"replaced");
    let image = oracle("write", Some("dst/z"), &image, b"dst-z");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let mut slots = [const { FileSlot::empty() }; 5];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffers = [[0; 128]; 5];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
    let identities = [b"src/a".as_slice(), b"src/z", b"dst/a", b"dst/z", b"src/a"]
        .map(|path| identity_for_path(&ns, &mut io, &mut rc, path));
    let [a, b, c, d, e] = buffers.each_mut();
    let [source, source_z, replaced, target_z, duplicate] = [a, b, c, d, e]
        .into_iter()
        .zip(identities)
        .map(|(buffer, identity)| registry.register(identity, Cache::new(buffer)).unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    let mut seed = 0;
    let created = mutation::create_tracked(
        &mut registry,
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/b",
        b"B",
        &mut scratch,
        FILE_CONFIG,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert!(matches!(created.change, MetadataChange::Insert { .. }));
    assert_identity_equal(
        registry.identity(source_z).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
    );
    let mut next = 60;
    mutation::mkdir_tracked(
        &mut registry,
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/c",
        FILE_CONFIG,
        &mut seed,
        || {
            let block = next;
            next += 1;
            Ok(block)
        },
    )
    .unwrap();
    assert_identity_equal(
        registry.identity(source_z).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
    );
    let removed = mutation::remove_tracked(
        &mut registry,
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/b",
        FILE_CONFIG,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert!(matches!(removed.change, MetadataChange::Remove { .. }));
    assert_identity_equal(
        registry.identity(source_z).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
    );
    let renamed = mutation::rename_tracked(
        &mut registry,
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/a",
        b"dst/a",
        FILE_CONFIG,
        &mut seed,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert!(matches!(
        renamed.change,
        MetadataChange::Rename { replace: true, .. }
    ));
    assert_eq!(registry.identity(replaced), Ok(None));
    for id in [source, duplicate] {
        assert_identity_equal(
            registry.identity(id).unwrap().unwrap(),
            identity_for_path(&ns, &mut io, &mut rc, b"dst/a"),
        );
    }
    assert_identity_equal(
        registry.identity(source_z).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
    );
    assert_identity_equal(
        registry.identity(target_z).unwrap().unwrap(),
        identity_for_path(&ns, &mut io, &mut rc, b"dst/z"),
    );
    drop(io);
    assert_eq!(
        oracle("read", Some("dst/a"), device.as_bytes(), &[]),
        b"source"
    );
    assert_eq!(
        oracle("read", Some("src/z"), device.as_bytes(), &[]),
        b"src-z"
    );
    assert_eq!(
        oracle("read", Some("dst/z"), device.as_bytes(), &[]),
        b"dst-z"
    );
}

fn tracked_rename_attempt<D: BlockDevice>(
    device: &mut D,
) -> (littlefs_rust::types::Result<()>, bool) {
    use littlefs_rust::c_port::open_files::{FileSlot, Registry, ReservationSlot};
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY).unwrap();
    let identity = identity_for_path(&ns, &mut io, &mut rc, b"src/a");
    let mut slots = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffer = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
    let handle = registry
        .register(identity, Cache::new(&mut buffer))
        .unwrap();
    let result = mutation::rename_tracked(
        &mut registry,
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"src/a",
        b"dst/a",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ());
    if result.is_err() {
        assert_eq!(registry.identity(handle), Err(Error::Unsupported));
    }
    (result, registry.is_poisoned())
}

#[test]
fn tracked_cross_pair_rename_poisons_registry_at_each_commit_cut() {
    let image = oracle("mkdir", Some("src"), &c_format(), &[]);
    let image = oracle("mkdir", Some("dst"), &image, &[]);
    let image = oracle("write", Some("src/a"), &image, b"source");
    let image = oracle("write", Some("dst/a"), &image, b"replaced");
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    assert_eq!(tracked_rename_attempt(&mut complete), (Ok(()), false));
    assert_eq!(
        oracle("read", Some("dst/a"), complete.device.as_bytes(), &[]),
        b"source"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            let (result, poisoned) = tracked_rename_attempt(&mut failed);
            assert!(result.is_err());
            assert!(poisoned);
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            let exists = oracle("exists", Some("src/a"), &repaired, &[]);
            if exists == [1] {
                assert_eq!(oracle("read", Some("src/a"), &repaired, &[]), b"source");
                assert_eq!(oracle("read", Some("dst/a"), &repaired, &[]), b"replaced");
            } else {
                assert_eq!(oracle("read", Some("dst/a"), &repaired, &[]), b"source");
            }
        }
    }
}

#[derive(Clone, Copy)]
enum MetadataFailure {
    Erase,
    SilentErase,
    Program,
    SilentProgram,
    Reference,
    RootReference,
}

struct BadMetadataDevice<D> {
    inner: D,
    mode: MetadataFailure,
    bad: Option<u32>,
    failed: bool,
    erases: Vec<u32>,
}

impl<D: BlockDevice> BlockDevice for BadMetadataDevice<D> {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.inner.read(block, off, out)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.erases.push(block);
        let bad = if matches!(
            self.mode,
            MetadataFailure::Program | MetadataFailure::SilentProgram
        ) {
            self.bad
        } else {
            Some(*self.bad.get_or_insert(block))
        };
        if bad == Some(block) && !self.failed {
            match self.mode {
                MetadataFailure::Erase => {
                    self.failed = true;
                    return Err(Error::Corrupt);
                }
                MetadataFailure::SilentErase => {
                    self.failed = true;
                    self.inner.erase(block)?;
                    self.inner.prog(block, 0, &[0])?;
                    return Ok(());
                }
                _ => {}
            }
        }
        self.inner.erase(block)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        if matches!(
            self.mode,
            MetadataFailure::Program | MetadataFailure::SilentProgram
        ) {
            self.bad.get_or_insert(block);
        }
        if !self.failed && self.bad.is_some_and(|bad| bad == block) {
            match self.mode {
                MetadataFailure::Program => {
                    self.failed = true;
                    return Err(Error::Corrupt);
                }
                MetadataFailure::SilentProgram => {
                    self.failed = true;
                    let mut damaged = data.to_vec();
                    let byte = damaged.iter_mut().find(|byte| **byte != 0).unwrap();
                    *byte &= byte.wrapping_sub(1);
                    return self.inner.prog(block, off, &damaged);
                }
                _ => {}
            }
        }
        if !self.failed && matches!(self.mode, MetadataFailure::RootReference) && block < 2 {
            self.failed = true;
            return Err(Error::Corrupt);
        }
        if !self.failed
            && matches!(self.mode, MetadataFailure::Reference)
            && self.bad.is_some_and(|bad| bad != block)
        {
            self.failed = true;
            return Err(Error::Corrupt);
        }
        self.inner.prog(block, off, data)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.inner.sync()
    }
}

fn mounted_mkdir_bad_child<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let options = littlefs_rust::c_port::config::Options {
        geometry: GEOMETRY,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 256,
        inline_max: 0,
        disk_version: 0,
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        options,
        &mut read,
        &mut prog,
        &mut lookahead,
        &mut slots,
        &mut reservations,
        116,
    )?;
    mount.mkdir_path(b"/child")?;
    mount.stat(b"/child")?;
    assert!(mount.try_unmount().is_ok());
    Ok(())
}

#[test]
fn mounted_mkdir_retries_bad_child_commit_and_recovers_cuts() {
    let image = c_format();
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        mounted_mkdir_bad_child(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("exists", Some("child"), device.inner.as_bytes(), &[]),
            [2]
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_mkdir_bad_child(&mut complete).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_mkdir_bad_child(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            let exists = oracle("exists", Some("child"), &repaired, &[]);
            assert!(exists == [0] || exists == [2], "cut {cut}, torn {torn}");
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            let exists = oracle("exists", Some("child"), failed.inner.device.as_bytes(), &[]);
            assert!(exists == [0] || exists == [2], "cut {cut}, torn {torn}");
        }
    }
}

#[test]
fn mounted_split_retries_unpublished_bad_pairs_and_recovers_cuts() {
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    for mode in [
        MetadataFailure::Erase,
        MetadataFailure::SilentErase,
        MetadataFailure::Program,
        MetadataFailure::SilentProgram,
    ] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        mounted_automatic_create(&mut device, b"a-new", false).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("read", Some("a-new"), device.inner.as_bytes(), &[]),
            b""
        );
        assert_eq!(
            oracle("read", Some("entry-09"), device.inner.as_bytes(), &[]),
            b"value"
        );
    }
    let mut reference = BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        mode: MetadataFailure::RootReference,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    assert_eq!(
        mounted_automatic_create(&mut reference, b"a-new", false),
        Err(Error::Corrupt)
    );
    assert!(reference.failed);
    assert_eq!(reference.erases.iter().filter(|&&b| b >= 2).count(), 2);
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_automatic_create(&mut complete, b"a-new", false).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_automatic_create(&mut failed, b"a-new", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("entry-09"), &repaired, &[]),
                b"value",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("entry-09"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"value",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn root_expansion_retries_only_unpublished_bad_pairs() {
    let image = oracle("write", Some("record"), &c_format(), b"original");
    for mode in [
        MetadataFailure::Erase,
        MetadataFailure::SilentErase,
        MetadataFailure::Program,
        MetadataFailure::SilentProgram,
    ] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        mounted_expand_root(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("read", Some("record"), device.inner.as_bytes(), &[]),
            b"original"
        );
    }
    let mut device = BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        mode: MetadataFailure::RootReference,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    assert_eq!(mounted_expand_root(&mut device), Err(Error::Corrupt));
    assert!(device.failed);
    assert_eq!(device.erases.iter().filter(|&&b| b >= 2).count(), 2);
    assert_eq!(
        oracle("read", Some("record"), device.inner.as_bytes(), &[]),
        b"original"
    );
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    mounted_expand_root(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(mounted_expand_root(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("record"), &repaired, &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("record"), failed.inner.device.as_bytes(), &[]),
                b"original",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn discovered_relocation_retries_bad_metadata_blocks() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"dir/record", true).unwrap();
    for mode in [
        MetadataFailure::Erase,
        MetadataFailure::SilentErase,
        MetadataFailure::Program,
        MetadataFailure::SilentProgram,
    ] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, prepared.as_bytes()).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        discovering_compaction(&mut device, b"dir/record", false).unwrap();
        assert!(device.failed);
        assert!(device.erases.len() >= 2);
        assert_ne!(device.erases[0], device.erases[1]);
        assert_eq!(
            oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
            b"nested"
        );
    }
    let mut device = BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, prepared.as_bytes()).unwrap(),
        mode: MetadataFailure::Reference,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    discovering_compaction(&mut device, b"dir/record", false).unwrap();
    assert!(device.failed);
    assert_eq!(
        device.erases.len(),
        2,
        "reference failure compacts its own pair"
    );
    let repaired = oracle("mkconsistent", Some("-"), device.inner.as_bytes(), &[]);
    assert_eq!(
        oracle("read", Some("dir/record"), &repaired, &[]),
        b"nested"
    );
}

#[test]
fn metadata_retry_recovers_every_interrupted_commit() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"dir/record", true).unwrap();
    let image = prepared.as_bytes();
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/record", false).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            recovery::recover_orphans(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/record"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn discovering_compaction<D: BlockDevice>(
    device: &mut D,
    path: &[u8],
    prepare: bool,
) -> littlefs_rust::Result<()> {
    discovering_compaction_with_config(device, path, prepare, FILE_CONFIG)
}

fn discovering_compaction_with_config<D: BlockDevice>(
    device: &mut D,
    path: &[u8],
    prepare: bool,
    base: FileConfig,
) -> littlefs_rust::Result<()> {
    use littlefs_rust::c_port::allocator::compact_directory_discovering;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut rc, path);
    let mut directory = metadata::fetch(
        &mut io,
        &mut rc,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    let mut slots = [const { FileSlot::empty() }; 3];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffer = [0; 128];
    let mut buffer_first = [0; 128];
    let mut buffer_last = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1)?;
    let handle = registry.register(identity, Cache::new(&mut buffer))?;
    let additional = if path.starts_with(b"container/") {
        let first = identity_for_path(&ns, &mut io, &mut rc, b"container/f00");
        let last = identity_for_path(&ns, &mut io, &mut rc, b"container/f10");
        Some((
            registry.register(first, Cache::new(&mut buffer_first))?,
            registry.register(last, Cache::new(&mut buffer_last))?,
        ))
    } else {
        None
    };
    let mut window = [0; 8];
    let mut lookahead = Lookahead::new(64, 0, &mut window)?;
    let mut reserved = [0; 4];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 64];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let wear = FileConfig {
        block_cycles: 1,
        ..base
    };
    if prepare {
        while !wear.metadata_relocation_due(&directory)? {
            directory = compact_directory_discovering::<4, _>(
                &mut io,
                &mut pc,
                &mut rc,
                &directory,
                GlobalState::default(),
                base,
                0,
                &mut lookahead,
                &mut registry,
                &mut scratch,
            )?
            .0;
        }
        return Ok(());
    }
    assert!(wear.metadata_relocation_due(&directory)?);
    let result = compact_directory_discovering::<4, _>(
        &mut io,
        &mut pc,
        &mut rc,
        &directory,
        GlobalState::default(),
        wear,
        0,
        &mut lookahead,
        &mut registry,
        &mut scratch,
    );
    match result {
        Ok((new_directory, Some(report))) => {
            assert!(matches!(
                report.change,
                littlefs_rust::c_port::open_files::MetadataChange::Relocate { .. }
            ));
            assert_ne!(new_directory.pair, directory.pair);
            assert_identity_equal(
                registry.identity(handle)?.unwrap(),
                identity_for_path(&ns, &mut io, &mut rc, path),
            );
            if let Some((first, last)) = additional {
                assert_identity_equal(
                    registry.identity(first)?.unwrap(),
                    identity_for_path(&ns, &mut io, &mut rc, b"container/f00"),
                );
                assert_identity_equal(
                    registry.identity(last)?.unwrap(),
                    identity_for_path(&ns, &mut io, &mut rc, b"container/f10"),
                );
            }
            Ok(())
        }
        Ok(_) => panic!("expected relocation"),
        Err(error) => {
            assert!(registry.is_poisoned());
            Err(error)
        }
    }
}

fn discovering_bad_compaction<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    use littlefs_rust::c_port::allocator::compact_directory_discovering;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut rc, b"dir/record");
    let directory = metadata::fetch(
        &mut io,
        &mut rc,
        identity.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    let mut slots = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffer = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1)?;
    let handle = registry.register(identity, Cache::new(&mut buffer))?;
    let mut window = [0; 8];
    let mut lookahead = Lookahead::new(64, 0, &mut window)?;
    let mut reserved = [0; 4];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 64];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let result = compact_directory_discovering::<4, _>(
        &mut io,
        &mut pc,
        &mut rc,
        &directory,
        GlobalState::default(),
        FILE_CONFIG,
        0,
        &mut lookahead,
        &mut registry,
        &mut scratch,
    );
    match result {
        Ok((new_directory, Some(_))) => {
            assert_ne!(new_directory.pair, directory.pair);
            assert_identity_equal(
                registry.identity(handle)?.unwrap(),
                identity_for_path(&ns, &mut io, &mut rc, b"dir/record"),
            );
            Ok(())
        }
        Ok(_) => panic!("expected bad-block relocation"),
        Err(error) => {
            assert!(registry.is_poisoned());
            Err(error)
        }
    }
}

#[test]
fn discovered_compaction_relocates_bad_inactive_half_and_recovers_cuts() {
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    for mode in [
        MetadataFailure::Erase,
        MetadataFailure::SilentErase,
        MetadataFailure::Program,
        MetadataFailure::SilentProgram,
    ] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        discovering_bad_compaction(&mut device).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
            b"nested"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_bad_compaction(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_bad_compaction(&mut failed).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/record"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn discovered_bad_compaction_fails_closed_on_frozen_parent() {
    struct BadReference(BadMetadataDevice<MemoryBlockDevice>);
    impl BlockDevice for BadReference {
        fn config(&self) -> Config {
            self.0.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.0.read(block, off, out)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.0.erase(block)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            if self.0.failed && block < 2 {
                return Err(Error::Corrupt);
            }
            self.0.prog(block, off, data)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.0.sync()
        }
    }
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let mut device = BadReference(BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        mode: MetadataFailure::Erase,
        bad: None,
        failed: false,
        erases: Vec::new(),
    });
    assert_eq!(discovering_bad_compaction(&mut device), Err(Error::NoSpace));
    assert_eq!(device.0.erases.len(), 3);
    let repaired = oracle("mkconsistent", Some("-"), device.0.inner.as_bytes(), &[]);
    assert_eq!(
        oracle("read", Some("dir/record"), &repaired, &[]),
        b"nested"
    );
}

fn full_parent_relocation_image(separate: bool) -> Vec<u8> {
    let mut image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    if separate {
        image = oracle("mkdir", Some("other"), &image, &[]);
    }
    image = oracle("write", Some("other-file"), &image, b"value");
    let mut ready = false;
    for _ in 0..200 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        if !root.erased || root.offset + 20 + 28 > CONFIG.block_size {
            ready = true;
            break;
        }
        image = oracle("write", Some("other-file"), &image, b"value");
    }
    assert!(ready);
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"dir/record", true).unwrap();
    prepared.as_bytes().to_vec()
}

fn dense_relocation_parent_image(child: &str) -> Vec<u8> {
    let mut image = oracle("mkdir", Some("container"), &c_format(), &[]);
    image = oracle("mkdir", Some(&format!("container/{child}")), &image, &[]);
    image = oracle(
        "write",
        Some(&format!("container/{child}/record")),
        &image,
        b"nested",
    );
    for i in 0..11 {
        image = oracle(
            "write",
            Some(&format!("container/f{i:02}")),
            &image,
            b"value",
        );
    }
    image
}

#[test]
fn relocation_splits_dense_parent_and_recovers_cuts() {
    let config = FileConfig {
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for child in ["aaa", "zzz"] {
        let path = format!("container/{child}/record");
        let mut prepared =
            MemoryBlockDevice::from_bytes(CONFIG, &dense_relocation_parent_image(child)).unwrap();
        discovering_compaction_with_config(&mut prepared, path.as_bytes(), true, config).unwrap();
        let image = prepared.as_bytes().to_vec();
        let initial = {
            let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            let mut bytes = [0; 128];
            let mut cache = Cache::new(&mut bytes);
            let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let id = identity_for_path(&ns, &mut io, &mut cache, b"container/f00");
            metadata::fetch(&mut io, &mut cache, id.pair, config.disk_version, &mut 0).unwrap()
        };
        assert!(!initial.split);
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        discovering_compaction_with_config(&mut complete, path.as_bytes(), false, config).unwrap();
        {
            let mut probe =
                MemoryBlockDevice::from_bytes(CONFIG, complete.device.as_bytes()).unwrap();
            let mut bytes = [0; 128];
            let mut cache = Cache::new(&mut bytes);
            let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
            let head = metadata::fetch(
                &mut io,
                &mut cache,
                initial.pair,
                config.disk_version,
                &mut 0,
            )
            .unwrap();
            assert!(head.split, "parent did not split");
        }
        assert_eq!(
            oracle("read", Some(&path), complete.device.as_bytes(), &[]),
            b"nested"
        );
        for i in 0..11 {
            assert_eq!(
                oracle(
                    "read",
                    Some(&format!("container/f{i:02}")),
                    complete.device.as_bytes(),
                    &[]
                ),
                b"value"
            );
        }
        for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
            let mut bad = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: None,
                failed: false,
                erases: Vec::new(),
            };
            discovering_compaction_with_config(&mut bad, path.as_bytes(), false, config).unwrap();
            assert!(bad.failed);
            assert_eq!(
                oracle("read", Some(&path), bad.inner.as_bytes(), &[]),
                b"nested"
            );
        }
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(
                    discovering_compaction_with_config(&mut failed, path.as_bytes(), false, config)
                        .is_err()
                );
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                assert_eq!(
                    oracle("read", Some(&path), &repaired, &[]),
                    b"nested",
                    "cut {cut} torn {torn}"
                );
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(
                    oracle("read", Some(&path), failed.device.as_bytes(), &[]),
                    b"nested",
                    "cut {cut} torn {torn}"
                );
                for name in ["container/f00", "container/f10"] {
                    assert_eq!(oracle("read", Some(name), &repaired, &[]), b"value");
                    assert_eq!(
                        oracle("read", Some(name), failed.device.as_bytes(), &[]),
                        b"value"
                    );
                }
            }
        }
    }
}

#[test]
fn relocation_prepares_full_parent_and_recovers_cuts() {
    for separate in [false, true] {
        let image = full_parent_relocation_image(separate);
        let make = |cut, torn| RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        };
        let mut complete = make(None, false);
        discovering_compaction(&mut complete, b"dir/record", false).unwrap();
        assert_eq!(
            oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
            b"nested"
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = make(Some(cut), torn);
                assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                assert_eq!(
                    oracle("read", Some("dir/record"), &repaired, &[]),
                    b"nested",
                    "cut {cut}, torn {torn}, separate {separate}"
                );
                admin::mkconsistent(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(
                    oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]),
                    b"nested",
                    "cut {cut}, torn {torn}, separate {separate}"
                );
            }
        }
    }
}

#[test]
fn relocation_with_bad_fixed_parent_fails_closed_like_c() {
    let image = full_parent_relocation_image(false);
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let parent = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    assert!(!parent.erased || parent.offset + 20 + 24 > CONFIG.block_size);
    let mut device = BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        mode: MetadataFailure::Erase,
        bad: Some(parent.pair[1]),
        failed: false,
        erases: Vec::new(),
    };
    assert_eq!(
        discovering_compaction(&mut device, b"dir/record", false),
        Err(Error::NoSpace)
    );
    assert!(device.failed);
    assert_eq!(device.erases.len(), 1);
    assert_eq!(
        oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
        b"nested"
    );
    assert_eq!(oracle("root-bad-compact", Some("-"), &image, &[]), b"-28\n");
}

#[test]
fn relocation_retries_active_predecessor_and_recovers_cuts() {
    use littlefs_rust::c_port::allocator::{
        DiscoveredRelocationTopology, discover_relocation_topology,
    };
    let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let image = oracle("mkdir", Some("other"), &image, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut device, b"dir/record", true).unwrap();
    let image = device.as_bytes().to_vec();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/record");
    let (_, topology) = discover_relocation_topology(
        &mut io,
        &mut cache,
        identity.pair,
        GlobalState::default(),
        FILE_CONFIG.disk_version,
    )
    .unwrap();
    let predecessor = match topology {
        DiscoveredRelocationTopology::ChildWithPredecessor { predecessor, .. } => predecessor,
        _ => panic!("expected separate predecessor"),
    };
    assert!(predecessor.erased && predecessor.offset + 20 + 28 <= CONFIG.block_size);
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(predecessor.pair[0]),
            failed: false,
            erases: Vec::new(),
        };
        discovering_compaction(&mut device, b"dir/record", false).unwrap();
        assert!(device.failed);
        assert!(device.erases.contains(&predecessor.pair[1]));
        assert_eq!(
            oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
            b"nested"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(predecessor.pair[0]),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/record", false).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/record"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn relocation_retries_active_hard_tail_predecessor_and_recovers_cuts() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut baseline).unwrap();
    discovering_compaction(&mut baseline, b"zulu", true).unwrap();
    let image = baseline.as_bytes().to_vec();
    let mut bytes = [0; 128];
    let mut cache = Cache::new(&mut bytes);
    let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
    let parent = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )
    .unwrap();
    assert!(parent.split && parent.erased && parent.offset + 20 + 12 <= CONFIG.block_size);
    for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: Some(parent.pair[0]),
            failed: false,
            erases: Vec::new(),
        };
        discovering_compaction(&mut device, b"zulu", false).unwrap();
        assert!(device.failed);
        assert!(device.erases.contains(&parent.pair[1]));
        assert_eq!(
            oracle("read", Some("zulu"), device.inner.as_bytes(), &[]),
            b"last"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: Some(parent.pair[0]),
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"zulu", false).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"zulu", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("zulu"), &repaired, &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("zulu"), failed.inner.device.as_bytes(), &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn relocation_retries_active_parent_reference_and_recovers_cuts() {
    for separate in [false, true] {
        let image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
        let image = if separate {
            oracle("mkdir", Some("other"), &image, &[])
        } else {
            image
        };
        let mut baseline = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        discovering_compaction(&mut baseline, b"dir/record", true).unwrap();
        let image = baseline.as_bytes().to_vec();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut baseline, GEOMETRY).unwrap();
        let parent = metadata::fetch(
            &mut io,
            &mut cache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert!(parent.erased && parent.offset + 20 + 28 <= CONFIG.block_size);
        for mode in [MetadataFailure::Program, MetadataFailure::SilentProgram] {
            let mut device = BadMetadataDevice {
                inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                mode,
                bad: Some(parent.pair[0]),
                failed: false,
                erases: Vec::new(),
            };
            discovering_compaction(&mut device, b"dir/record", false).unwrap();
            assert!(device.failed);
            assert!(device.erases.contains(&parent.pair[1]));
            assert_eq!(
                oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
                b"nested"
            );
        }
        let make = |cut, torn| BadMetadataDevice {
            inner: RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut,
                operations: 0,
                torn,
            },
            mode: MetadataFailure::SilentProgram,
            bad: Some(parent.pair[0]),
            failed: false,
            erases: Vec::new(),
        };
        let mut complete = make(None, false);
        discovering_compaction(&mut complete, b"dir/record", false).unwrap();
        assert!(complete.failed);
        for torn in [false, true] {
            for cut in 0..complete.inner.operations {
                let mut failed = make(Some(cut), torn);
                assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
                let repaired = oracle(
                    "mkconsistent",
                    Some("-"),
                    failed.inner.device.as_bytes(),
                    &[],
                );
                assert_eq!(
                    oracle("read", Some("dir/record"), &repaired, &[]),
                    b"nested",
                    "cut {cut}, torn {torn}, separate {separate}"
                );
                admin::mkconsistent(
                    &mut failed.inner.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(
                    oracle(
                        "read",
                        Some("dir/record"),
                        failed.inner.device.as_bytes(),
                        &[]
                    ),
                    b"nested",
                    "cut {cut}, torn {torn}, separate {separate}"
                );
            }
        }
    }
}

fn wear_due_parent_relocation_image() -> Vec<u8> {
    let mut image = oracle("mkdir", Some("outer"), &c_format(), &[]);
    image = oracle("write", Some("outer/record"), &image, b"outer");
    image = oracle("mkdir", Some("outer/inner"), &image, &[]);
    image = oracle("write", Some("outer/inner/record"), &image, b"nested");
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"outer/inner/record", true).unwrap();
    image = prepared.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    for _ in 0..400 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"outer/record");
        let parent = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&parent).unwrap()
            && (!parent.erased || parent.offset + 20 + 28 > CONFIG.block_size)
        {
            return image;
        }
        image = oracle("write", Some("outer/record"), &image, b"outer");
    }
    panic!("failed to prepare wear-due parent");
}

fn relocate_with_two_handles<D: BlockDevice>(
    device: &mut D,
    first: &[u8],
    second: &[u8],
) -> littlefs_rust::Result<()> {
    use littlefs_rust::c_port::allocator::compact_directory_discovering;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let parent = identity_for_path(&ns, &mut io, &mut rc, first);
    let child = identity_for_path(&ns, &mut io, &mut rc, second);
    let directory = metadata::fetch(
        &mut io,
        &mut rc,
        child.pair,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    let mut slots = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 2];
    let mut pbuf = [0; 128];
    let mut cbuf = [0; 128];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1)?;
    let p = registry.register(parent, Cache::new(&mut pbuf))?;
    let c = registry.register(child, Cache::new(&mut cbuf))?;
    let mut window = [0; 8];
    let mut lookahead = Lookahead::new(64, 0, &mut window)?;
    let mut reserved = [0; 4];
    let mut bitmap = [0; 8];
    let mut pairs = [TraversalPair::default(); 64];
    let mut scratch = RegisteredTraversalScratch {
        reserved: &mut reserved,
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    let wear = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    compact_directory_discovering::<4, _>(
        &mut io,
        &mut pc,
        &mut rc,
        &directory,
        GlobalState::default(),
        wear,
        0,
        &mut lookahead,
        &mut registry,
        &mut scratch,
    )?;
    let updated_parent = registry.identity(p)?.unwrap();
    let updated_child = registry.identity(c)?.unwrap();
    assert!(
        updated_parent.pair != parent.pair
            && updated_parent.pair != [parent.pair[1], parent.pair[0]]
    );
    assert!(
        updated_child.pair != child.pair && updated_child.pair != [child.pair[1], child.pair[0]]
    );
    assert_identity_equal(
        updated_parent,
        identity_for_path(&ns, &mut io, &mut rc, first),
    );
    assert_identity_equal(
        updated_child,
        identity_for_path(&ns, &mut io, &mut rc, second),
    );
    Ok(())
}

#[test]
fn relocation_prepares_wear_due_parent_and_recovers_cuts() {
    let image = wear_due_parent_relocation_image();
    let mut handles = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    relocate_with_two_handles(&mut handles, b"outer/record", b"outer/inner/record").unwrap();
    assert_eq!(
        oracle("read", Some("outer/record"), handles.as_bytes(), &[]),
        b"outer"
    );
    assert_eq!(
        oracle("read", Some("outer/inner/record"), handles.as_bytes(), &[]),
        b"nested"
    );
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"outer/inner/record", false).unwrap();
    assert_eq!(
        oracle(
            "read",
            Some("outer/inner/record"),
            complete.device.as_bytes(),
            &[]
        ),
        b"nested"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"outer/inner/record", false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("outer/inner/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("outer/inner/record"),
                    failed.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn wear_due_parent_preparation_retries_bad_fresh_blocks_and_recovers_cuts() {
    let image = wear_due_parent_relocation_image();
    for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        discovering_compaction(&mut device, b"outer/inner/record", false).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("read", Some("outer/record"), device.inner.as_bytes(), &[]),
            b"outer"
        );
        assert_eq!(
            oracle(
                "read",
                Some("outer/inner/record"),
                device.inner.as_bytes(),
                &[]
            ),
            b"nested"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"outer/inner/record", false).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"outer/inner/record", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("outer/inner/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("outer/inner/record"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn wear_due_predecessor_relocation_image() -> Vec<u8> {
    let mut image = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    image = oracle("mkdir", Some("other"), &image, &[]);
    image = oracle("write", Some("other/record"), &image, b"other");
    let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut prepared, b"dir/record", true).unwrap();
    image = prepared.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    for _ in 0..400 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"other/record");
        let pred = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&pred).unwrap()
            && (!pred.erased || pred.offset + 20 + 28 > CONFIG.block_size)
        {
            return image;
        }
        image = oracle("write", Some("other/record"), &image, b"other");
    }
    panic!("failed to prepare wear-due predecessor");
}

#[test]
fn relocation_prepares_wear_due_predecessor_and_recovers_cuts() {
    let image = wear_due_predecessor_relocation_image();
    let mut handles = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    relocate_with_two_handles(&mut handles, b"other/record", b"dir/record").unwrap();
    assert_eq!(
        oracle("read", Some("other/record"), handles.as_bytes(), &[]),
        b"other"
    );
    assert_eq!(
        oracle("read", Some("dir/record"), handles.as_bytes(), &[]),
        b"nested"
    );
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/record", false).unwrap();
    assert_eq!(
        oracle("read", Some("dir/record"), complete.device.as_bytes(), &[]),
        b"nested"
    );
    assert_eq!(
        oracle(
            "read",
            Some("other/record"),
            complete.device.as_bytes(),
            &[]
        ),
        b"other"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            assert_eq!(
                oracle("read", Some("other/record"), &repaired, &[]),
                b"other",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("dir/record"), failed.device.as_bytes(), &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            assert_eq!(
                oracle("read", Some("other/record"), failed.device.as_bytes(), &[]),
                b"other",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn wear_due_predecessor_retries_bad_fresh_blocks_and_recovers_cuts() {
    let image = wear_due_predecessor_relocation_image();
    for mode in [MetadataFailure::Erase, MetadataFailure::SilentProgram] {
        let mut device = BadMetadataDevice {
            inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            mode,
            bad: None,
            failed: false,
            erases: Vec::new(),
        };
        discovering_compaction(&mut device, b"dir/record", false).unwrap();
        assert!(device.failed);
        assert_eq!(
            oracle("read", Some("other/record"), device.inner.as_bytes(), &[]),
            b"other"
        );
        assert_eq!(
            oracle("read", Some("dir/record"), device.inner.as_bytes(), &[]),
            b"nested"
        );
    }
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/record", false).unwrap();
    assert!(complete.failed);
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/record", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("dir/record"), &repaired, &[]),
                b"nested",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/record"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"nested",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn wear_due_hard_tail_predecessor_image() -> Vec<u8> {
    let mut image = oracle("mkdir", Some("dir"), &c_format(), &[]);
    image = oracle("write", Some("dir/alpha"), &image, b"first");
    image = oracle("write", Some("dir/zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut rc, b"dir/alpha");
        let dir = metadata::fetch(
            &mut io,
            &mut rc,
            identity.pair,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &dir,
            GlobalState::default(),
            1,
            [32, 33],
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    discovering_compaction(&mut device, b"dir/zulu", true).unwrap();
    image = device.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    for _ in 0..400 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/alpha");
        let pred = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&pred).unwrap()
            && (!pred.erased || pred.offset + 20 + 12 > CONFIG.block_size)
        {
            return image;
        }
        image = oracle("write", Some("dir/alpha"), &image, b"first");
    }
    panic!("failed to prepare wear-due hard-tail predecessor");
}

#[test]
fn relocation_prepares_wear_due_hard_tail_predecessor_and_recovers_cuts() {
    let image = wear_due_hard_tail_predecessor_image();
    let mut handles = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    relocate_with_two_handles(&mut handles, b"dir/alpha", b"dir/zulu").unwrap();
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/zulu", false).unwrap();
    assert_eq!(
        oracle("read", Some("dir/alpha"), complete.device.as_bytes(), &[]),
        b"first"
    );
    assert_eq!(
        oracle("read", Some("dir/zulu"), complete.device.as_bytes(), &[]),
        b"last"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/zulu", false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("dir/zulu"), &repaired, &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("dir/zulu"), failed.device.as_bytes(), &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn wear_due_chained_predecessor_image() -> Vec<u8> {
    let mut image = oracle("mkdir", Some("dir"), &c_format(), &[]);
    for (name, value) in [
        ("dir/alpha", b"first".as_slice()),
        ("dir/middle", b"mid".as_slice()),
        ("dir/zulu", b"last".as_slice()),
    ] {
        image = oracle("write", Some(name), &image, value);
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut rc, b"dir/alpha");
        let dir = metadata::fetch(
            &mut io,
            &mut rc,
            identity.pair,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let (_, tail) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &dir,
            GlobalState::default(),
            1,
            [32, 33],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &tail,
            GlobalState::default(),
            1,
            [34, 35],
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    discovering_compaction(&mut device, b"dir/zulu", true).unwrap();
    image = device.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    for _ in 0..400 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mut bytes = [0; 128];
        let mut cache = Cache::new(&mut bytes);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut cache, b"dir/middle");
        let pred = metadata::fetch(
            &mut io,
            &mut cache,
            identity.pair,
            config.disk_version,
            &mut 0,
        )
        .unwrap();
        if config.metadata_relocation_due(&pred).unwrap()
            && (!pred.erased || pred.offset + 20 + 12 > CONFIG.block_size)
        {
            return image;
        }
        image = oracle("write", Some("dir/middle"), &image, b"mid");
    }
    panic!("failed to prepare wear-due chained predecessor");
}

#[test]
fn relocation_prepares_more_than_sixteen_wear_due_predecessors() {
    let mut image = oracle("mkdir", Some("dir"), &c_format(), &[]);
    for i in 0..19 {
        image = oracle("write", Some(&format!("dir/f{i:02}")), &image, b"x");
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let identity = identity_for_path(&ns, &mut io, &mut rc, b"dir/f00");
        let mut current = metadata::fetch(
            &mut io,
            &mut rc,
            identity.pair,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert_eq!(current.count, 19);
        for i in 0..18 {
            let pair = [24 + 2 * i, 25 + 2 * i];
            (_, current) = split_directory(
                &mut io,
                &mut pc,
                &mut rc,
                &current,
                GlobalState::default(),
                1,
                pair,
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
    }
    image = device.as_bytes().to_vec();
    let config = FileConfig {
        block_cycles: 1,
        ..FILE_CONFIG
    };
    for i in 0..18 {
        let name = format!("dir/f{i:02}");
        let mut ready = false;
        for _ in 0..180 {
            let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            let mut bytes = [0; 128];
            let mut cache = Cache::new(&mut bytes);
            let mut io = BlockIo::new(&mut probe, GEOMETRY).unwrap();
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let identity = identity_for_path(&ns, &mut io, &mut cache, name.as_bytes());
            let dir = metadata::fetch(
                &mut io,
                &mut cache,
                identity.pair,
                config.disk_version,
                &mut 0,
            )
            .unwrap();
            if config.metadata_relocation_due(&dir).unwrap()
                && (!dir.erased || dir.offset + 20 + 12 > CONFIG.block_size)
            {
                ready = true;
                break;
            }
            image = oracle("write", Some(&name), &image, b"x");
        }
        assert!(ready, "predecessor {i} not prepared");
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    discovering_compaction(&mut device, b"dir/f18", true).unwrap();
    image = device.as_bytes().to_vec();
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/f18", false).unwrap();
    let verify = |image: &[u8]| {
        for i in 0..19 {
            assert_eq!(
                oracle("read", Some(&format!("dir/f{i:02}")), image, &[]),
                b"x"
            );
        }
    };
    verify(complete.device.as_bytes());
    let mut bad = BadMetadataDevice {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        mode: MetadataFailure::Erase,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    discovering_compaction(&mut bad, b"dir/f18", false).unwrap();
    assert!(bad.failed);
    verify(bad.inner.as_bytes());
    let count = complete.operations;
    for torn in [false, true] {
        for cut in [0, count / 4, count / 2, count * 3 / 4, count - 1] {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/f18", false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            verify(&repaired);
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            verify(failed.device.as_bytes());
        }
    }
}

#[test]
fn relocation_prepares_hard_tail_only_predecessor_and_recovers_cuts() {
    let image = wear_due_chained_predecessor_image();
    let mut handles = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    relocate_with_two_handles(&mut handles, b"dir/middle", b"dir/zulu").unwrap();
    let make = |cut, torn| RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut,
        operations: 0,
        torn,
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/zulu", false).unwrap();
    assert_eq!(
        oracle("read", Some("dir/middle"), complete.device.as_bytes(), &[]),
        b"mid"
    );
    assert_eq!(
        oracle("read", Some("dir/zulu"), complete.device.as_bytes(), &[]),
        b"last"
    );
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/zulu", false).is_err());
            let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
            assert_eq!(
                oracle("read", Some("dir/zulu"), &repaired, &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle("read", Some("dir/zulu"), failed.device.as_bytes(), &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn chained_predecessor_retries_bad_fresh_block_and_recovers_cuts() {
    let image = wear_due_chained_predecessor_image();
    let make = |cut, torn| BadMetadataDevice {
        inner: RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
            cut,
            operations: 0,
            torn,
        },
        mode: MetadataFailure::SilentProgram,
        bad: None,
        failed: false,
        erases: Vec::new(),
    };
    let mut complete = make(None, false);
    discovering_compaction(&mut complete, b"dir/zulu", false).unwrap();
    assert!(complete.failed);
    assert_eq!(
        oracle(
            "read",
            Some("dir/zulu"),
            complete.inner.device.as_bytes(),
            &[]
        ),
        b"last"
    );
    for torn in [false, true] {
        for cut in 0..complete.inner.operations {
            let mut failed = make(Some(cut), torn);
            assert!(discovering_compaction(&mut failed, b"dir/zulu", false).is_err());
            let repaired = oracle(
                "mkconsistent",
                Some("-"),
                failed.inner.device.as_bytes(),
                &[],
            );
            assert_eq!(
                oracle("read", Some("dir/zulu"), &repaired, &[]),
                b"last",
                "cut {cut}, torn {torn}"
            );
            admin::mkconsistent(
                &mut failed.inner.device,
                recovery_options(),
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(
                oracle(
                    "read",
                    Some("dir/zulu"),
                    failed.inner.device.as_bytes(),
                    &[]
                ),
                b"last",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn discovered_wear_relocation_survives_each_write_cut() {
    let colocated = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let separate = oracle("mkdir", Some("other"), &colocated, &[]);
    let base = oracle("write", Some("alpha"), &c_format(), b"first");
    let base = oracle("write", Some("zulu"), &base, b"last");
    let mut split = MemoryBlockDevice::from_bytes(CONFIG, &base).unwrap();
    split_image(&mut split).unwrap();
    for (image, name, expected) in [
        (colocated.as_slice(), "dir/record", b"nested".as_slice()),
        (separate.as_slice(), "dir/record", b"nested".as_slice()),
        (split.as_bytes(), "zulu", b"last".as_slice()),
    ] {
        let mut prepared = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
        discovering_compaction(&mut prepared, name.as_bytes(), true).unwrap();
        let image = prepared.as_bytes();
        let mut complete = RecoveryCut {
            device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut: None,
            operations: 0,
            torn: false,
        };
        discovering_compaction(&mut complete, name.as_bytes(), false).unwrap();
        assert_eq!(
            oracle("read", Some(name), complete.device.as_bytes(), &[]),
            expected
        );
        for torn in [false, true] {
            for cut in 0..complete.operations {
                let mut failed = RecoveryCut {
                    device: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
                    cut: Some(cut),
                    operations: 0,
                    torn,
                };
                assert!(discovering_compaction(&mut failed, name.as_bytes(), false).is_err());
                let repaired = oracle("mkconsistent", Some("-"), failed.device.as_bytes(), &[]);
                assert_eq!(
                    oracle("read", Some(name), &repaired, &[]),
                    expected,
                    "cut {cut}, torn {torn}"
                );
                recovery::recover_orphans(
                    &mut failed.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                )
                .unwrap();
                assert_eq!(
                    oracle("read", Some(name), failed.device.as_bytes(), &[]),
                    expected,
                    "cut {cut}, torn {torn}"
                );
            }
        }
    }
}

#[test]
fn relocation_discovers_all_supported_reference_topologies() {
    use littlefs_rust::c_port::allocator::{
        DiscoveredRelocationTopology, discover_relocation_topology,
    };
    let colocated = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let separate = oracle("mkdir", Some("other"), &colocated, &[]);
    for (image, distinct) in [(&colocated, false), (&separate, true)] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
        let mut buffer = [0; 128];
        let mut cache = Cache::new(&mut buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let namespace = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let pair = identity_for_path(&namespace, &mut io, &mut cache, b"dir/record").pair;
        let (_, topology) = discover_relocation_topology(
            &mut io,
            &mut cache,
            pair,
            GlobalState::default(),
            FILE_CONFIG.disk_version,
        )
        .unwrap();
        assert_eq!(
            matches!(
                topology,
                DiscoveredRelocationTopology::ChildWithPredecessor { .. }
            ),
            distinct
        );
        assert_eq!(
            matches!(
                topology,
                DiscoveredRelocationTopology::ChildInParentTail { .. }
            ),
            !distinct
        );
        assert_eq!(
            discover_relocation_topology(
                &mut io,
                &mut cache,
                [0, 1],
                GlobalState::default(),
                FILE_CONFIG.disk_version
            ),
            Err(Error::Unsupported)
        );
        assert_eq!(
            discover_relocation_topology(
                &mut io,
                &mut cache,
                pair,
                GlobalState {
                    tag: 0x8000_0001,
                    pair: [0, 0]
                },
                FILE_CONFIG.disk_version
            ),
            Err(Error::Unsupported)
        );
    }
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut device).unwrap();
    let mut buffer = [0; 128];
    let mut cache = Cache::new(&mut buffer);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    let (_, topology) = discover_relocation_topology(
        &mut io,
        &mut cache,
        [32, 33],
        GlobalState::default(),
        FILE_CONFIG.disk_version,
    )
    .unwrap();
    assert!(matches!(
        topology,
        DiscoveredRelocationTopology::HardTail { .. }
    ));
    assert_eq!(
        discover_relocation_topology(
            &mut io,
            &mut cache,
            [32, 34],
            GlobalState::default(),
            FILE_CONFIG.disk_version
        ),
        Err(Error::Unsupported)
    );
}

#[test]
fn tracked_child_relocations_derive_file_identity_changes() {
    use littlefs_rust::c_port::open_files::{FileSlot, MetadataChange, Registry, ReservationSlot};
    let base = oracle("write-nested", Some("dir/record"), &c_format(), b"nested");
    let distinct = oracle("mkdir", Some("other"), &base, &[]);
    for (image, separate) in [(&base, false), (&distinct, true)] {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let identity = identity_for_path(&ns, &mut io, &mut rc, b"dir/record");
        let mut slots = [FileSlot::empty()];
        let mut reservations = [ReservationSlot::empty()];
        let mut buffer = [0; 128];
        let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
        let file = registry
            .register(identity, Cache::new(&mut buffer))
            .unwrap();
        let parent =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let predecessor = metadata::fetch(
            &mut io,
            &mut rc,
            parent.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let change = if separate {
            let child = metadata::fetch(
                &mut io,
                &mut rc,
                predecessor.tail,
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap();
            littlefs_rust::c_port::file::relocate_child_with_predecessor_tracked(
                &mut registry,
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                &child,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0,
            )
            .unwrap()
            .change
        } else {
            littlefs_rust::c_port::file::relocate_child_in_parent_tail_tracked(
                &mut registry,
                &mut io,
                &mut pc,
                &mut rc,
                &parent,
                1,
                &predecessor,
                GlobalState::default(),
                60,
                FILE_CONFIG,
                0,
            )
            .unwrap()
            .change
        };
        assert!(matches!(change, MetadataChange::Relocate { .. }));
        assert_identity_equal(
            registry.identity(file).unwrap().unwrap(),
            identity_for_path(&ns, &mut io, &mut rc, b"dir/record"),
        );
        drop(io);
        assert_nested_readable(device.as_bytes());
    }
}

#[test]
fn c_reads_relocated_hard_tail_at_every_commit_cut() {
    struct BadReplacement(MemoryBlockDevice, u32);
    impl BlockDevice for BadReplacement {
        fn config(&self) -> Config {
            CONFIG
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.0.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.0.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if block == self.1 {
                return Err(Error::Corrupt);
            }
            self.0.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.0.sync()
        }
    }

    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut device).unwrap();
    let image = device.as_bytes().to_vec();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let tail = metadata::fetch(
            &mut io,
            &mut rc,
            root.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let mut overlapping = root;
        overlapping.pair[1] = tail.pair[0];
        assert_eq!(
            relocate_hard_tail(
                &mut io,
                &mut pc,
                &mut rc,
                &overlapping,
                &tail,
                GlobalState::default(),
                34,
                FILE_CONFIG,
                0
            ),
            Err(Error::InvalidConfig)
        );
    }
    assert!(relocate_split_tail(&mut device, 0).is_err());
    assert_eq!(device.as_bytes(), image);
    let mut bad = BadReplacement(MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(), 34);
    assert_eq!(relocate_split_tail(&mut bad, 34), Err(Error::Corrupt));
    assert_eq!(mounted_state(&mut bad.0), GlobalState::default());
    relocate_split_tail(&mut bad, 35).unwrap();
    assert_eq!(oracle("read", Some("zulu"), bad.0.as_bytes(), &[]), b"last");
    let mut worn = BadReplacement(MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(), 33);
    relocate_split_tail(&mut worn, 34).unwrap();
    assert_eq!(
        oracle("read", Some("zulu"), worn.0.as_bytes(), &[]),
        b"last"
    );
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    relocate_split_tail(&mut complete, 34).unwrap();
    let mut read = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut io = BlockIo::new(&mut complete.device, GEOMETRY).unwrap();
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
    assert!(root.tail.contains(&34));
    drop(io);
    for (name, data) in [("alpha", &b"first"[..]), ("zulu", &b"last"[..])] {
        assert_eq!(
            oracle("read", Some(name), complete.device.as_bytes(), &[]),
            data
        );
    }
    let updated = oracle("write", Some("middle"), complete.device.as_bytes(), b"C");
    assert_eq!(oracle("read", Some("middle"), &updated, &[]), b"C");
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(relocate_split_tail(&mut failed, 34).is_err());
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            for (name, data) in [("alpha", &b"first"[..]), ("zulu", &b"last"[..])] {
                assert_eq!(
                    oracle("read", Some(name), failed.device.as_bytes(), &[]),
                    data,
                    "cut {cut}, torn {torn}, name {name}"
                );
            }
        }
    }
}

#[test]
fn c_reads_split_and_cross_pair_creates() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut device).unwrap();
    for (name, data) in [("alpha", &b"first"[..]), ("zulu", &b"last"[..])] {
        assert_eq!(oracle("read", Some(name), device.as_bytes(), &[]), data);
    }

    {
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut seed = 0;
        for (name, value) in [
            (b"aardvark".as_slice(), b"a".as_slice()),
            (b"middle", b"m"),
            (b"zz", b"z"),
        ] {
            let root = metadata::fetch(
                &mut io,
                &mut rcache,
                [0, 1],
                FILE_CONFIG.disk_version,
                &mut seed,
            )
            .unwrap();
            File::create_in_chain(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                GlobalState::default(),
                name,
                value,
                &mut scratch,
                FILE_CONFIG,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
        }
    }
    for (name, data) in [
        ("aardvark", &b"a"[..]),
        ("alpha", b"first"),
        ("middle", b"m"),
        ("zulu", b"last"),
        ("zz", b"z"),
    ] {
        assert_eq!(oracle("read", Some(name), device.as_bytes(), &[]), data);
    }
    let image = oracle("write", Some("middle"), device.as_bytes(), b"C changed");
    assert_eq!(oracle("read", Some("middle"), &image, &[]), b"C changed");
}

#[test]
fn rust_mutates_c_split_chain() {
    let mut image = c_format();
    for i in 0..30 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"old");
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut seed = 0;
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert!(root.split);
        let found = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &root,
            None,
            b"entry-29",
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert_ne!(found.directory.pair, root.pair);
        let file = File::open(&mut io, &mut rcache, &found.directory, None, found.id).unwrap();
        file.replace(
            &mut io,
            &mut pcache,
            &mut rcache,
            &found.directory,
            b"updated",
            &mut scratch,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert!(matches!(
            File::create_in_chain(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                GlobalState::default(),
                b"entry-29",
                b"duplicate",
                &mut scratch,
                FILE_CONFIG,
                seed,
                || Err(Error::NoSpace),
            ),
            Err(Error::AlreadyExists)
        ));
        File::create_in_chain(
            &mut io,
            &mut pcache,
            &mut rcache,
            &root,
            GlobalState::default(),
            b"entry-29x",
            b"new",
            &mut scratch,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        let removed = metadata::lookup_name_chain(
            &mut io,
            &mut rcache,
            &root,
            None,
            b"entry-28",
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert!(removed.directory.count > 1);
        File::open(&mut io, &mut rcache, &removed.directory, None, removed.id)
            .unwrap()
            .remove(
                &mut io,
                &mut pcache,
                &mut rcache,
                &removed.directory,
                FILE_CONFIG,
                seed,
                || Err(Error::NoSpace),
            )
            .unwrap();
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert_eq!(
            metadata::lookup_name_chain(
                &mut io,
                &mut rcache,
                &root,
                None,
                b"entry-28",
                FILE_CONFIG.disk_version,
                &mut seed,
            )
            .unwrap()
            .entry_type,
            None
        );
    }
    assert_eq!(
        oracle("read", Some("entry-00"), device.as_bytes(), &[]),
        b"old"
    );
    assert_eq!(
        oracle("read", Some("entry-29"), device.as_bytes(), &[]),
        b"updated"
    );
    assert_eq!(
        oracle("read", Some("entry-29x"), device.as_bytes(), &[]),
        b"new"
    );
    let restored = oracle("write", Some("entry-28"), device.as_bytes(), b"recreated");
    assert_eq!(
        oracle("read", Some("entry-28"), &restored, &[]),
        b"recreated"
    );
}

#[test]
fn handles_open_and_create_files_in_c_split_chain() {
    let mut image = c_format();
    for i in 0..30 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"old");
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut scratch = [0; 128];
        let mut buffer = [0; 16];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut tracker = HandleTracker::new();
        let mut root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert!(root.split);
        let global = GlobalState::default();
        let create = OpenFlags::RDWR | OpenFlags::CREATE;

        // The same head snapshot serves every open, including after tail commits.
        for name in [&b"entry-29"[..], b"entry-29x"] {
            let mut handle = FileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut root,
                global,
                name,
                create,
                &mut buffer,
                &mut scratch,
                FILE_CONFIG,
                0,
                || Err(Error::NoSpace),
            )
            .unwrap();
            handle.truncate(0).unwrap();
            handle.write(b"buffered").unwrap();
            handle
                .close(&mut io, &mut pcache, &mut rcache, &mut scratch, 0, || {
                    Err(Error::NoSpace)
                })
                .unwrap();
        }
        for name in [&b"entry-28"[..], b"entry-29y", b"aardvark"] {
            let mut handle = DirectFileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut root,
                global,
                name,
                create | OpenFlags::TRUNC,
                &mut scratch,
                FILE_CONFIG,
                0,
                || Err(Error::NoSpace),
            )
            .unwrap();
            handle
                .write(
                    &mut io,
                    &mut pcache,
                    &mut rcache,
                    b"direct",
                    &mut scratch,
                    0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
            handle.close().unwrap();
        }
        assert!(matches!(
            DirectFileHandle::open(
                &mut tracker,
                &mut io,
                &mut pcache,
                &mut rcache,
                &mut root,
                global,
                b"entry-29x",
                create | OpenFlags::EXCL,
                &mut scratch,
                FILE_CONFIG,
                0,
                || Err(Error::NoSpace),
            ),
            Err(Error::AlreadyExists)
        ));
        let mut reader = ReadFileHandle::open(
            &tracker,
            &mut io,
            &mut rcache,
            &root,
            global,
            b"entry-29x",
            FILE_CONFIG,
        )
        .unwrap();
        let mut out = [0; 8];
        assert_eq!(reader.read(&mut io, &mut rcache, &mut out), Ok(8));
        assert_eq!(&out, b"buffered");
        drop(reader);
        assert_eq!(
            root,
            metadata::fetch(
                &mut io,
                &mut rcache,
                [0, 1],
                FILE_CONFIG.disk_version,
                &mut 0,
            )
            .unwrap()
        );
    }
    for (name, data) in [
        ("aardvark", &b"direct"[..]),
        ("entry-00", b"old"),
        ("entry-28", b"direct"),
        ("entry-29", b"buffered"),
        ("entry-29x", b"buffered"),
        ("entry-29y", b"direct"),
    ] {
        assert_eq!(oracle("read", Some(name), device.as_bytes(), &[]), data);
    }
}

#[test]
fn c_reads_namespace_mutations_in_split_chain() {
    let mut image = c_format();
    for i in 0..30 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"old");
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
    mutation::remove(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"entry-29",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    mutation::rename(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"entry-20",
        b"entry-28",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    mutation::create(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"entry-21a",
        b"new",
        &mut [0; 128],
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    drop(io);
    assert_eq!(
        oracle("exists", Some("entry-20"), device.as_bytes(), &[]),
        [0]
    );
    assert_eq!(
        oracle("exists", Some("entry-29"), device.as_bytes(), &[]),
        [0]
    );
    assert_eq!(
        oracle("read", Some("entry-28"), device.as_bytes(), &[]),
        b"old"
    );
    assert_eq!(
        oracle("read", Some("entry-21a"), device.as_bytes(), &[]),
        b"new"
    );
    let image = oracle("write", Some("entry-20"), device.as_bytes(), b"C");
    assert_eq!(oracle("read", Some("entry-20"), &image, &[]), b"C");
}

#[test]
fn interrupted_split_remains_readable_by_c() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut complete = CutDevice::new(&image, None, false);
    split_image(&mut complete).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert!(split_image(&mut device).is_err());
            for (name, data) in [("alpha", &b"first"[..]), ("zulu", &b"last"[..])] {
                assert_eq!(
                    oracle("read", Some(name), device.inner.as_bytes(), &[]),
                    data,
                    "cut {cut}, torn {torn}, name {name}"
                );
            }
        }
    }
}

fn automatic_split_create<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read_buffer = [0; 128];
    let mut prog_buffer = [0; 128];
    let mut scratch = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut pcache = Cache::new(&mut prog_buffer);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut seed = 0;
    let root = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )?;
    let mut next = 40;
    File::create_in_chain_with_split(
        &mut io,
        &mut pcache,
        &mut rcache,
        &root,
        GlobalState::default(),
        b"entry-10",
        &[0x5a; 100],
        &mut scratch,
        FileConfig {
            metadata_max: Some(256),
            ..FILE_CONFIG
        },
        seed,
        || {
            let block = next;
            next += 1;
            Ok(block)
        },
    )?;
    Ok(())
}

fn tracked_automatic_split_create<D: BlockDevice>(
    device: &mut D,
    count: usize,
    name: &[u8],
    config: FileConfig,
) -> littlefs_rust::types::Result<littlefs_rust::c_port::open_files::AutomaticChanges> {
    use littlefs_rust::c_port::open_files::{FileSlot, Registry, ReservationSlot};
    let ns = Namespace {
        root: [0, 1],
        disk_version: config.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], config.disk_version, &mut 0)?;
    let names = (0..count)
        .map(|i| format!("entry-{i:02}"))
        .collect::<Vec<_>>();
    let identities = names
        .iter()
        .map(|name| identity_for_path(&ns, &mut io, &mut rc, name.as_bytes()))
        .collect::<Vec<_>>();
    let mut slots = [const { FileSlot::empty() }; 10];
    let mut reservations = [ReservationSlot::empty()];
    let mut buffers = [[0; 128]; 10];
    let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1)?;
    let handles = buffers
        .iter_mut()
        .zip(identities)
        .map(|(buffer, identity)| registry.register(identity, Cache::new(buffer)).unwrap())
        .collect::<Vec<_>>();
    let mut next = 40;
    let result = File::create_in_chain_with_split_tracked(
        &mut registry,
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        name,
        &[0x5a; 100],
        &mut scratch,
        config,
        0,
        || {
            let block = next;
            next += 1;
            Ok(block)
        },
    );
    match result {
        Ok(result) => {
            for (name, handle) in names.iter().zip(handles) {
                assert_identity_equal(
                    registry.identity(handle)?.unwrap(),
                    identity_for_path(&ns, &mut io, &mut rc, name.as_bytes()),
                );
            }
            Ok(result.changes)
        }
        Err(error) => {
            assert!(registry.is_poisoned());
            for handle in handles {
                assert_eq!(registry.identity(handle), Err(Error::Unsupported));
            }
            Err(error)
        }
    }
}

#[test]
fn tracked_automatic_split_reports_head_tail_and_no_split() {
    use littlefs_rust::c_port::open_files::{AutomaticChanges, MetadataChange};
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    let config = FileConfig {
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    for (name, head) in [("a-new", true), ("z-new", false)] {
        let mut device = CutDevice::new(&image, None, false);
        let changes =
            tracked_automatic_split_create(&mut device, 10, name.as_bytes(), config).unwrap();
        let AutomaticChanges::Two(
            [
                MetadataChange::Split { pair, tail, .. },
                MetadataChange::Insert { pair: target, .. },
            ],
        ) = changes
        else {
            panic!("expected split and insert");
        };
        assert_eq!(target == pair || target == [pair[1], pair[0]], head);
        if !head {
            assert!(target == tail || target == [tail[1], tail[0]]);
        }
        assert_eq!(
            oracle("read", Some(name), device.inner.as_bytes(), &[]),
            &[0x5a; 100]
        );
    }
    let small = oracle("write", Some("entry-00"), &c_format(), b"value");
    let mut device = CutDevice::new(&small, None, false);
    assert!(matches!(
        tracked_automatic_split_create(&mut device, 1, b"a-new", FILE_CONFIG).unwrap(),
        AutomaticChanges::One([MetadataChange::Insert { .. }])
    ));
}

#[test]
fn tracked_automatic_split_poisons_on_interrupted_writes() {
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    let config = FileConfig {
        metadata_max: Some(256),
        ..FILE_CONFIG
    };
    let mut complete = CutDevice::new(&image, None, false);
    tracked_automatic_split_create(&mut complete, 10, b"z-new", config).unwrap();
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert!(tracked_automatic_split_create(&mut device, 10, b"z-new", config).is_err());
            assert_eq!(
                oracle("read", Some("entry-09"), device.inner.as_bytes(), &[]),
                b"value",
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn c_reads_automatic_split_and_interrupted_creation() {
    let mut image = c_format();
    for i in 0..10 {
        image = oracle("write", Some(&format!("entry-{i:02}")), &image, b"value");
    }
    let mut complete = CutDevice::new(&image, None, false);
    automatic_split_create(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("entry-10"), complete.inner.as_bytes(), &[]),
        &[0x5a; 100]
    );
    let c_updated = oracle(
        "write",
        Some("entry-11"),
        complete.inner.as_bytes(),
        b"from-c",
    );
    assert_eq!(oracle("read", Some("entry-11"), &c_updated, &[]), b"from-c");
    assert_eq!(
        oracle("read", Some("entry-10"), &c_updated, &[]),
        &[0x5a; 100]
    );
    let mut check_buffer = [0; 128];
    let mut cache = Cache::new(&mut check_buffer);
    let mut io = BlockIo::new(&mut complete.inner, GEOMETRY).unwrap();
    let mut seed = 0;
    let root = metadata::fetch(
        &mut io,
        &mut cache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    assert!(root.split);
    drop(io);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert!(automatic_split_create(&mut device).is_err());
            let exists = oracle("exists", Some("entry-10"), device.inner.as_bytes(), &[]);
            assert!(exists == [0] || exists == [1]);
            if exists == [1] {
                assert_eq!(
                    oracle("read", Some("entry-10"), device.inner.as_bytes(), &[]),
                    &[0x5a; 100]
                );
            }
            for i in 0..10 {
                assert_eq!(
                    oracle(
                        "read",
                        Some(&format!("entry-{i:02}")),
                        device.inner.as_bytes(),
                        &[]
                    ),
                    b"value",
                    "cut {cut}, torn {torn}, entry {i}"
                );
            }
        }
    }
}

fn drop_empty_root_tail<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read_buffer = [0; 128];
    let mut prog_buffer = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut pcache = Cache::new(&mut prog_buffer);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut seed = 0;
    let root = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )?;
    drop_empty_segment(
        &mut io,
        &mut pcache,
        &mut rcache,
        &root,
        GlobalState::default(),
        FILE_CONFIG,
        seed,
    )?;
    Ok(())
}

const TRANSFER_SHARE: GlobalState = GlobalState {
    tag: 0,
    pair: [0x1234, 0x5678],
};

fn transfer_empty_root_tail<D: BlockDevice>(
    device: &mut D,
    limit: Option<usize>,
    delete_id: Option<u16>,
) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    let tail = metadata::fetch(
        &mut io,
        &mut rc,
        root.tail,
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    assert_eq!(tail.count, 0);
    let mut share = GlobalState::default();
    metadata::xor_global_state(&mut io, &mut rc, &tail, &mut share)?;
    commit_tail_and_state(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        Some((tail.tail, tail.split)),
        delete_id,
        share,
        FileConfig {
            metadata_max: limit,
            ..FILE_CONFIG
        },
        0,
    )?;
    Ok(())
}

fn update_orphan_share<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    commit_tail_and_state(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        None,
        None,
        GlobalState {
            tag: 1,
            pair: [0; 2],
        },
        FILE_CONFIG,
        0,
    )?;
    Ok(())
}

fn split_shared_root<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    split_directory(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        1,
        [34, 35],
        FILE_CONFIG,
        0,
    )?;
    Ok(())
}

fn compact_shared_create<D: BlockDevice>(device: &mut D) -> littlefs_rust::types::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut scratch = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)?;
    File::create_in_chain(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        b"aardvark",
        b"new",
        &mut scratch,
        FileConfig {
            metadata_max: Some(256),
            ..FILE_CONFIG
        },
        0,
        || Err(Error::NoSpace),
    )?;
    Ok(())
}

#[test]
fn state_only_update_and_invalid_preflight() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let mut complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    update_orphan_share(&mut complete).unwrap();
    assert_eq!(mounted_state(&mut complete.device).orphan_count(), 1);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(update_orphan_share(&mut failed).is_err());
            assert!(mounted_state(&mut failed.device).orphan_count() <= 1);
            assert_eq!(
                oracle("read", Some("alpha"), failed.device.as_bytes(), &[]),
                b"first"
            );
        }
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let mut stale = root;
        stale.offset += 1;
        assert!(
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &stale,
                None,
                None,
                GlobalState::default(),
                FILE_CONFIG,
                0
            )
            .is_err()
        );
        assert!(
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                Some(([0, 1], true)),
                None,
                GlobalState::default(),
                FILE_CONFIG,
                0
            )
            .is_err()
        );
        assert!(
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                None,
                Some(0),
                GlobalState::default(),
                FILE_CONFIG,
                0
            )
            .is_err()
        );
    }
    assert_eq!(device.as_bytes(), image);
}

#[test]
fn c_reads_atomic_tail_and_state_transfer_at_all_commit_cuts() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut device).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let tail = metadata::fetch(
            &mut io,
            &mut rc,
            root.tail,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        let file = File::open(&mut io, &mut rc, &tail, None, 0).unwrap();
        let tail = file
            .remove(&mut io, &mut pc, &mut rc, &tail, FILE_CONFIG, 0, || {
                Err(Error::NoSpace)
            })
            .unwrap();
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &tail,
            None,
            None,
            TRANSFER_SHARE,
            FILE_CONFIG,
            0,
        )
        .unwrap();
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            None,
            None,
            TRANSFER_SHARE,
            FILE_CONFIG,
            0,
        )
        .unwrap();
    }
    assert_eq!(mounted_state(&mut device), GlobalState::default());
    let append_fixture = device.as_bytes().to_vec();
    let mut relocated = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &append_fixture).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    relocate_split_tail(&mut relocated, 34).unwrap();
    assert_eq!(mounted_state(&mut relocated.device), GlobalState::default());
    for torn in [false, true] {
        for cut in 0..relocated.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &append_fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(relocate_split_tail(&mut failed, 34).is_err());
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            assert_eq!(
                oracle("read", Some("alpha"), failed.device.as_bytes(), &[]),
                b"first"
            );
        }
    }
    let mut split_complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &append_fixture).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    split_shared_root(&mut split_complete).unwrap();
    assert_eq!(
        mounted_state(&mut split_complete.device),
        GlobalState::default()
    );
    assert_eq!(
        oracle("read", Some("alpha"), split_complete.device.as_bytes(), &[]),
        b"first"
    );
    for torn in [false, true] {
        for cut in 0..split_complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &append_fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(split_shared_root(&mut failed).is_err());
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            assert_eq!(
                oracle("read", Some("alpha"), failed.device.as_bytes(), &[]),
                b"first"
            );
        }
    }
    let mut dropped = MemoryBlockDevice::from_bytes(CONFIG, &append_fixture).unwrap();
    drop_empty_root_tail(&mut dropped).unwrap();
    assert_eq!(mounted_state(&mut dropped), GlobalState::default());
    assert_eq!(
        oracle("read", Some("alpha"), dropped.as_bytes(), &[]),
        b"first"
    );
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        loop {
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            if root.offset >= 240 {
                break;
            }
            commit_tail_and_state(
                &mut io,
                &mut pc,
                &mut rc,
                &root,
                Some((root.tail, root.split)),
                None,
                GlobalState::default(),
                FILE_CONFIG,
                0,
            )
            .unwrap();
        }
    }
    let compact_fixture = device.as_bytes().to_vec();
    let mut compact_complete = RecoveryCut {
        device: MemoryBlockDevice::from_bytes(CONFIG, &compact_fixture).unwrap(),
        cut: None,
        operations: 0,
        torn: false,
    };
    compact_shared_create(&mut compact_complete).unwrap();
    assert_eq!(
        mounted_state(&mut compact_complete.device),
        GlobalState::default()
    );
    assert_eq!(
        oracle(
            "read",
            Some("aardvark"),
            compact_complete.device.as_bytes(),
            &[]
        ),
        b"new"
    );
    for torn in [false, true] {
        for cut in 0..compact_complete.operations {
            let mut failed = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, &compact_fixture).unwrap(),
                cut: Some(cut),
                operations: 0,
                torn,
            };
            assert!(compact_shared_create(&mut failed).is_err());
            assert_eq!(mounted_state(&mut failed.device), GlobalState::default());
            assert_eq!(
                oracle("read", Some("alpha"), failed.device.as_bytes(), &[]),
                b"first"
            );
            let exists = oracle("exists", Some("aardvark"), failed.device.as_bytes(), &[]);
            assert!(exists == [0] || exists == [1]);
            if exists == [1] {
                assert_eq!(
                    oracle("read", Some("aardvark"), failed.device.as_bytes(), &[]),
                    b"new"
                );
            }
        }
    }
    for (fixture, limit) in [(&append_fixture, None), (&compact_fixture, Some(256))] {
        for delete_id in [None, Some(1)] {
            let mut initial = MemoryBlockDevice::from_bytes(CONFIG, fixture).unwrap();
            let mut buffer = [0; 128];
            let mut rc = Cache::new(&mut buffer);
            let mut io = BlockIo::new(&mut initial, GEOMETRY).unwrap();
            let root = metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                .unwrap();
            assert!(root.erased);
            if limit.is_some() {
                assert!(root.offset + 28 + 20 > 256);
            } else {
                assert!(root.offset + 28 + 20 <= CONFIG.block_size);
            }
            let mut complete = RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, fixture).unwrap(),
                cut: None,
                operations: 0,
                torn: false,
            };
            transfer_empty_root_tail(&mut complete, limit, delete_id).unwrap();
            assert_eq!(mounted_state(&mut complete.device), GlobalState::default());
            let mut rc = Cache::new(&mut buffer);
            let mut io = BlockIo::new(&mut complete.device, GEOMETRY).unwrap();
            let updated =
                metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                    .unwrap();
            assert_eq!(
                updated.revision,
                root.revision.wrapping_add(u32::from(limit.is_some()))
            );
            assert_eq!(updated.tail, [u32::MAX; 2]);
            let mut share = GlobalState::default();
            metadata::xor_global_state(&mut io, &mut rc, &updated, &mut share).unwrap();
            assert_eq!(share, GlobalState::default());
            drop(io);
            assert_eq!(
                oracle("exists", Some("alpha"), complete.device.as_bytes(), &[]),
                [u8::from(delete_id.is_none())]
            );
            for torn in [false, true] {
                for cut in 0..complete.operations {
                    let mut failed = RecoveryCut {
                        device: MemoryBlockDevice::from_bytes(CONFIG, fixture).unwrap(),
                        cut: Some(cut),
                        operations: 0,
                        torn,
                    };
                    assert!(transfer_empty_root_tail(&mut failed, limit, delete_id).is_err());
                    assert_eq!(
                        mounted_state(&mut failed.device),
                        GlobalState::default(),
                        "limit {limit:?}, cut {cut}, torn {torn}"
                    );
                    let exists = oracle("exists", Some("alpha"), failed.device.as_bytes(), &[]);
                    assert!(exists == [1] || (delete_id.is_some() && exists == [0]));
                    if delete_id.is_some() {
                        let mut read = [0; 128];
                        let mut rc = Cache::new(&mut read);
                        let mut io = BlockIo::new(&mut failed.device, GEOMETRY).unwrap();
                        let root = metadata::fetch(
                            &mut io,
                            &mut rc,
                            [0, 1],
                            FILE_CONFIG.disk_version,
                            &mut 0,
                        )
                        .unwrap();
                        assert_eq!(root.split, exists == [1]);
                    }
                    if exists == [1] {
                        assert_eq!(
                            oracle("read", Some("alpha"), failed.device.as_bytes(), &[]),
                            b"first"
                        );
                    }
                    let c_updated = oracle("write", Some("after"), failed.device.as_bytes(), b"C");
                    assert_eq!(oracle("read", Some("after"), &c_updated, &[]), b"C");
                }
            }
        }
    }
}

#[test]
fn c_reads_dropped_empty_segment_after_interruption() {
    let image = oracle("write", Some("alpha"), &c_format(), b"first");
    let image = oracle("write", Some("zulu"), &image, b"last");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    split_image(&mut device).unwrap();
    {
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut seed = 0;
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        assert!(matches!(
            drop_empty_segment(
                &mut io,
                &mut pcache,
                &mut rcache,
                &root,
                GlobalState::default(),
                FILE_CONFIG,
                seed
            ),
            Err(Error::Unsupported)
        ));
        let tail = metadata::fetch(
            &mut io,
            &mut rcache,
            root.tail,
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        let file = File::open(&mut io, &mut rcache, &tail, None, 0).unwrap();
        file.remove(
            &mut io,
            &mut pcache,
            &mut rcache,
            &tail,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
    }
    let image = device.as_bytes().to_vec();
    let mut complete = CutDevice::new(&image, None, false);
    drop_empty_root_tail(&mut complete).unwrap();
    assert_eq!(
        oracle("read", Some("alpha"), complete.inner.as_bytes(), &[]),
        b"first"
    );
    let mut read_buffer = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut io = BlockIo::new(&mut complete.inner, GEOMETRY).unwrap();
    let mut seed = 0;
    let root = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut seed,
    )
    .unwrap();
    assert!(!root.split);
    drop(io);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert!(drop_empty_root_tail(&mut device).is_err());
            assert_eq!(
                oracle("read", Some("alpha"), device.inner.as_bytes(), &[]),
                b"first"
            );
        }
    }
}

#[test]
fn c_reads_chain_after_empty_middle_segment_is_dropped() {
    let mut image = c_format();
    for name in ["alpha", "middle", "zulu"] {
        image = oracle("write", Some(name), &image, name.as_bytes());
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read_buffer = [0; 128];
        let mut prog_buffer = [0; 128];
        let mut rcache = Cache::new(&mut read_buffer);
        let mut pcache = Cache::new(&mut prog_buffer);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut seed = 0;
        let root = metadata::fetch(
            &mut io,
            &mut rcache,
            [0, 1],
            FILE_CONFIG.disk_version,
            &mut seed,
        )
        .unwrap();
        let (root, tail) = split_directory(
            &mut io,
            &mut pcache,
            &mut rcache,
            &root,
            GlobalState::default(),
            2,
            [32, 33],
            FILE_CONFIG,
            seed,
        )
        .unwrap();
        let (middle, _) = split_directory(
            &mut io,
            &mut pcache,
            &mut rcache,
            &tail,
            GlobalState::default(),
            1,
            [34, 35],
            FILE_CONFIG,
            seed,
        )
        .unwrap();
        let file = File::open(&mut io, &mut rcache, &middle, None, 0).unwrap();
        file.remove(
            &mut io,
            &mut pcache,
            &mut rcache,
            &middle,
            FILE_CONFIG,
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        let root = drop_empty_segment(
            &mut io,
            &mut pcache,
            &mut rcache,
            &root,
            GlobalState::default(),
            FILE_CONFIG,
            seed,
        )
        .unwrap();
        assert!(root.split);
        assert!(root.tail.contains(&34) && root.tail.contains(&35));
    }
    for name in ["alpha", "zulu"] {
        assert_eq!(
            oracle("read", Some(name), device.as_bytes(), &[]),
            name.as_bytes()
        );
    }
}

struct CutDevice {
    inner: MemoryBlockDevice,
    cut: Option<usize>,
    operations: usize,
    torn: bool,
    tripped: bool,
    erased_root: bool,
}

impl CutDevice {
    fn new(image: &[u8], cut: Option<usize>, torn: bool) -> Self {
        Self {
            inner: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut,
            operations: 0,
            torn,
            tripped: false,
            erased_root: false,
        }
    }

    fn should_cut(&mut self) -> bool {
        let cut = self.cut == Some(self.operations);
        self.operations += 1;
        self.tripped |= cut;
        cut
    }
}

impl BlockDevice for CutDevice {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::types::Result<()> {
        if self.tripped {
            return Err(Error::Io);
        }
        self.inner.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::types::Result<()> {
        if self.should_cut() {
            if self.torn {
                self.inner.prog(block, off, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.inner.prog(block, off, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::types::Result<()> {
        self.erased_root |= block < 2;
        if self.should_cut() {
            if self.torn {
                let mut bytes = self.inner.as_bytes().to_vec();
                let start = block as usize * CONFIG.block_size;
                bytes[start..start + CONFIG.block_size / 2].fill(0xff);
                self.inner = MemoryBlockDevice::from_bytes(CONFIG, &bytes)?;
            }
            return Err(Error::Io);
        }
        self.inner.erase(block)
    }
}

#[test]
fn grow_preserves_data_and_interrupted_commits() {
    let data = vec![0x6a; 1300];
    let image = oracle(
        "write-small",
        Some("record"),
        &oracle("format-small", None, &[], &[]),
        &data,
    );
    let mut complete = CutDevice::new(&image, None, false);
    admin::grow(
        &mut complete,
        admin_options(),
        &mut [0; 128],
        &mut [0; 128],
        64,
    )
    .unwrap();
    assert_eq!(c_read(complete.inner.as_bytes()), data);
    assert!(complete.operations > 0);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert_eq!(
                admin::grow(
                    &mut device,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                    64
                ),
                Err(Error::Io)
            );
            let image = device.inner.as_bytes();
            let c_count = oracle("count", Some("-"), image, &[]);
            let count = u32::from_le_bytes(c_count.try_into().unwrap());
            assert!(count == 32 || count == 64);
            let cfg = Config {
                block_count: count as usize,
                ..CONFIG
            };
            let mut remounted =
                MemoryBlockDevice::from_bytes(cfg, &image[..cfg.block_size * cfg.block_count])
                    .unwrap();
            assert_eq!(rust_read(&mut remounted), data);
            assert!(
                admin::size(
                    &mut remounted,
                    admin_options(),
                    &mut [0; 128],
                    &mut [0; 128]
                )
                .is_ok()
            );
        }
    }
}

#[test]
fn interrupted_rust_replacement_recovers_in_c_and_rust() {
    let old = b"stable content";
    let image = c_write(&c_format(), old);
    let new: Vec<_> = (0..1200).map(|i| (i * 11) as u8).collect();
    exercise_cuts(&image, old, &new, false);
}

fn rust_mkdir<D: BlockDevice>(device: &mut D) -> Result<(), Error> {
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut r = [0; 128];
    let mut p = [0; 128];
    let mut rc = Cache::new(&mut r);
    let mut pc = Cache::new(&mut p);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let mut next = 32;
    mutation::mkdir(
        &ns,
        &mut io,
        &mut pc,
        &mut rc,
        b"newdir",
        FILE_CONFIG,
        &mut 0,
        || {
            let n = next;
            next += 1;
            Ok(n)
        },
    )?;
    Ok(())
}

#[test]
fn interrupted_mkdir_has_consistent_parent_and_tail_in_c_and_rust() {
    let image = c_write(&c_format(), b"stable");
    let mut complete = CutDevice::new(&image, None, false);
    rust_mkdir(&mut complete).unwrap();
    assert!(complete.operations > 1);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert_eq!(rust_mkdir(&mut device), Err(Error::Io));
            let image = device.inner.as_bytes();
            let exists = oracle("exists", Some("newdir"), image, &[]);
            assert!(exists == [0] || exists == [2]);
            assert_eq!(c_read(image), b"stable");
            let mut remounted = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
            let mounted = littlefs_rust::c_port::lifecycle::mount(
                &mut remounted,
                littlefs_rust::c_port::lifecycle::Options {
                    geometry: GEOMETRY,
                    disk_version: FILE_CONFIG.disk_version,
                    limits: Default::default(),
                },
                &mut [0; 128],
                &mut [0; 128],
            )
            .unwrap();
            assert_eq!(mounted.global_state, GlobalState::default());
        }
    }
}

fn exercise_cuts(image: &[u8], old: &[u8], new: &[u8], require_compaction: bool) {
    let mut complete = CutDevice::new(&image, None, false);
    rust_write(&mut complete, new, false).unwrap();
    assert_eq!(c_read(complete.inner.as_bytes()), new);
    assert!(complete.operations > 1);
    if require_compaction {
        assert!(complete.erased_root);
    }

    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(image, Some(cut), torn);
            assert_eq!(
                rust_write(&mut device, new, false),
                Err(Error::Io),
                "cut {cut}, torn {torn}"
            );
            assert!(device.tripped);
            let recovered = c_read(device.inner.as_bytes());
            assert!(
                recovered == old || recovered == new,
                "cut {cut}, torn {torn}"
            );
            let mut remounted =
                MemoryBlockDevice::from_bytes(CONFIG, device.inner.as_bytes()).unwrap();
            assert_eq!(
                rust_read(&mut remounted),
                recovered,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

#[test]
fn interrupted_metadata_compaction_recovers_in_c_and_rust() {
    let mut image = c_write(&c_format(), b"initial");
    let new = [0x53; 48];
    for i in 0..50 {
        let old = format!("C update {i:02}").into_bytes();
        image = c_write(&image, &old);
        let mut probe = CutDevice::new(&image, None, false);
        rust_write(&mut probe, &new, false).unwrap();
        if probe.erased_root {
            exercise_cuts(&image, &old, &new, true);
            return;
        }
    }
    panic!("failed to construct a metadata compaction fixture");
}

#[test]
fn bad_data_block_is_reported_without_publishing_replacement() {
    struct BadBlock(MemoryBlockDevice);
    impl BlockDevice for BadBlock {
        fn config(&self) -> Config {
            CONFIG
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.0.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.0.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if block == 32 {
                return Err(Error::Corrupt);
            }
            self.0.erase(block)
        }
    }

    let old = b"before bad block";
    let image = c_write(&c_format(), old);
    let mut device = BadBlock(MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap());
    assert_eq!(
        rust_write(&mut device, &[42; 256], false),
        Err(Error::Corrupt)
    );
    assert_eq!(c_read(device.0.as_bytes()), old);
    assert_eq!(rust_read(&mut device.0), old);
}

#[test]
fn c_reads_replacement_after_lookahead_retries_bad_data_block() {
    struct BadBlock(MemoryBlockDevice, bool);
    impl BlockDevice for BadBlock {
        fn config(&self) -> Config {
            CONFIG
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.0.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            if block == 2 {
                self.1 = true;
                return Err(Error::Corrupt);
            }
            self.0.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.0.erase(block)
        }
    }

    let image = c_write(&c_format(), b"old");
    let mut device = BadBlock(
        MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        false,
    );
    let data: Vec<_> = (0..1200).map(|i| (i * 13 + 7) as u8).collect();
    rust_write_lookahead(&mut device, &data).unwrap();
    assert!(device.1);
    assert_eq!(c_read(device.0.as_bytes()), data);
    assert_eq!(rust_read(&mut device.0), data);
}

#[test]
fn c_relocates_a_bad_data_block_and_both_readers_agree() {
    let image = c_write(&c_format(), b"old");
    let data: Vec<_> = (0..1200).map(|i| (i * 13 + 7) as u8).collect();
    let output = oracle("bad-write", Some("record"), &image, &data);
    let end = output.iter().position(|&b| b == b'\n').unwrap();
    let bad: usize = std::str::from_utf8(&output[..end])
        .unwrap()
        .parse()
        .unwrap();
    assert!((2..CONFIG.block_count).contains(&bad));
    let result = &output[end + 1..];
    assert_eq!(result.len(), CONFIG.block_size * CONFIG.block_count);
    assert_eq!(c_read(result), data);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, result).unwrap();
    assert_eq!(rust_read(&mut device), data);
}

#[test]
fn damaged_root_member_recovers_the_same_contents_in_c_and_rust() {
    let mut image = c_write(&c_format(), b"initial");
    for i in 0..40 {
        image = c_write(&image, format!("version {i:02}").as_bytes());
    }
    for block in 0..2 {
        let mut damaged = image.clone();
        damaged[block * CONFIG.block_size..(block + 1) * CONFIG.block_size].fill(0xff);
        assert_ne!(damaged, image, "root block {block} was already erased");
        let c = c_read(&damaged);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &damaged).unwrap();
        assert_eq!(rust_read(&mut device), c, "damaged root block {block}");
        assert!(c.starts_with(b"version "), "unexpected recovered contents");
    }
}

fn rust_write_lookahead<D: BlockDevice>(device: &mut D, data: &[u8]) -> littlefs_rust::Result<()> {
    let mut rb = [0; 128];
    let mut pb = [0; 128];
    let mut scratch = [0; 128];
    let mut bitmap = [0; 8];
    let mut rcache = Cache::new(&mut rb);
    let mut pcache = Cache::new(&mut pb);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let directory = metadata::fetch(
        &mut io,
        &mut rcache,
        [0, 1],
        FILE_CONFIG.disk_version,
        &mut 0,
    )?;
    let file = File::open(&mut io, &mut rcache, &directory, None, 1)?;
    let mut lookahead = Lookahead::new(CONFIG.block_count as u32, 2, &mut bitmap)?;
    file.replace(
        &mut io,
        &mut pcache,
        &mut rcache,
        &directory,
        data,
        &mut scratch,
        FILE_CONFIG,
        0,
        LookaheadAllocator::new(
            &mut lookahead,
            FilesystemTraversal::new(FILE_CONFIG.disk_version),
        ),
    )?;
    Ok(())
}

#[test]
fn interrupted_retry_recovers_old_or_new_in_c_and_rust() {
    struct BadErase(CutDevice, bool);
    impl BlockDevice for BadErase {
        fn config(&self) -> Config {
            CONFIG
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.0.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.0.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if block == 2 {
                self.1 = true;
                return Err(Error::Corrupt);
            }
            self.0.erase(block)
        }
    }

    let old = b"old";
    let image = c_write(&c_format(), old);
    let new: Vec<_> = (0..1200).map(|i| (i * 13 + 7) as u8).collect();
    let mut complete = BadErase(CutDevice::new(&image, None, false), false);
    rust_write_lookahead(&mut complete, &new).unwrap();
    assert!(complete.1);
    assert_eq!(c_read(complete.0.inner.as_bytes()), new);
    for torn in [false, true] {
        for cut in 0..complete.0.operations {
            let mut device = BadErase(CutDevice::new(&image, Some(cut), torn), false);
            assert_eq!(rust_write_lookahead(&mut device, &new), Err(Error::Io));
            let recovered = c_read(device.0.inner.as_bytes());
            assert!(
                recovered == old || recovered == new,
                "cut {cut}, torn {torn}"
            );
            let mut remounted =
                MemoryBlockDevice::from_bytes(CONFIG, device.0.inner.as_bytes()).unwrap();
            assert_eq!(
                rust_read(&mut remounted),
                recovered,
                "cut {cut}, torn {torn}"
            );
        }
    }
}

fn c_fault_write(
    image: &[u8],
    data: &[u8],
    kind: &str,
    cut: i32,
    torn: bool,
) -> (i32, usize, Vec<u8>) {
    let cut = cut.to_string();
    let torn = if torn { "1" } else { "0" };
    let output = oracle_args("fault-write", &["record", kind, &cut, torn], image, data);
    let end = output.iter().position(|&b| b == b'\n').unwrap();
    let header = std::str::from_utf8(&output[..end]).unwrap();
    let fields: Vec<_> = header.split_whitespace().collect();
    assert_eq!(fields.len(), 2);
    let image = output[end + 1..].to_vec();
    assert_eq!(image.len(), CONFIG.block_size * CONFIG.block_count);
    (
        fields[0].parse().unwrap(),
        fields[1].parse().unwrap(),
        image,
    )
}

fn assert_recovered(image: &[u8], old: &[u8], new: &[u8], context: &str) {
    let c = c_read(image);
    assert!(c == old || c == new, "{context}: unexpected C contents");
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, image).unwrap();
    assert_eq!(rust_read(&mut device), c, "{context}: readers disagree");
}

#[test]
fn interrupted_c_writes_recover_in_both_readers() {
    let old = b"stable before C replacement";
    let image = c_write(&c_format(), old);
    let new: Vec<_> = (0..1200).map(|i| (i * 19) as u8).collect();
    for kind in ["r", "p", "e", "s"] {
        let (result, count, complete) = c_fault_write(&image, &new, kind, -1, false);
        assert_eq!(result, 0, "C baseline {kind}");
        assert!(count > 0, "C baseline did not exercise {kind}");
        assert_eq!(c_read(&complete), new);
        for cut in 0..count {
            for torn in if kind == "p" || kind == "e" {
                &[false, true][..]
            } else {
                &[false][..]
            } {
                let (result, observed, interrupted) =
                    c_fault_write(&image, &new, kind, cut as i32, *torn);
                assert_eq!(result, -5, "C {kind} cut {cut}, torn {torn}");
                assert_eq!(observed, cut + 1);
                assert_recovered(
                    &interrupted,
                    old,
                    &new,
                    &format!("C {kind} cut {cut}, torn {torn}"),
                );
            }
        }
    }
}

#[test]
fn interrupted_c_metadata_compaction_recovers_in_both_readers() {
    let mut image = c_write(&c_format(), b"initial");
    let new = [0x53; 48];
    for i in 0..50 {
        let old = format!("C update {i:02}").into_bytes();
        image = c_write(&image, &old);
        let (result, erases, _) = c_fault_write(&image, &new, "m", -1, false);
        assert_eq!(result, 0);
        if erases == 0 {
            continue;
        }
        for kind in ["p", "e", "s"] {
            let (result, count, complete) = c_fault_write(&image, &new, kind, -1, false);
            assert_eq!(result, 0);
            assert!(count > 0);
            assert_eq!(c_read(&complete), new);
            for cut in 0..count {
                for torn in if kind == "p" || kind == "e" {
                    &[false, true][..]
                } else {
                    &[false][..]
                } {
                    let (result, observed, interrupted) =
                        c_fault_write(&image, &new, kind, cut as i32, *torn);
                    assert_eq!(result, -5, "C {kind} cut {cut}, torn {torn}");
                    assert_eq!(observed, cut + 1);
                    assert_recovered(
                        &interrupted,
                        &old,
                        &new,
                        &format!("C compaction {kind} cut {cut}, torn {torn}"),
                    );
                }
            }
        }
        return;
    }
    panic!("failed to construct a C metadata compaction fixture");
}

struct FaultDevice {
    inner: MemoryBlockDevice,
    kind: char,
    cut: Option<usize>,
    count: Cell<usize>,
    tripped: Cell<bool>,
}

impl FaultDevice {
    fn new(image: &[u8], kind: char, cut: Option<usize>) -> Self {
        Self {
            inner: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            kind,
            cut,
            count: Cell::new(0),
            tripped: Cell::new(false),
        }
    }

    fn check(&self, kind: char) -> littlefs_rust::Result<()> {
        if self.tripped.get() {
            return Err(Error::Io);
        }
        if self.kind == kind {
            let count = self.count.get();
            self.count.set(count + 1);
            if self.cut == Some(count) {
                self.tripped.set(true);
                return Err(Error::Io);
            }
        }
        Ok(())
    }
}

impl BlockDevice for FaultDevice {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        assert_eq!(off % GEOMETRY.read_size, 0);
        assert_eq!(out.len() % GEOMETRY.read_size, 0);
        self.check('r')?;
        self.inner.read(block, off, out)
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        assert_eq!(off % GEOMETRY.prog_size, 0);
        assert_eq!(data.len() % GEOMETRY.prog_size, 0);
        self.check('p')?;
        self.inner.prog(block, off, data)?;
        if self.kind == 'c' && !data.is_empty() {
            self.count.set(self.count.get() + 1);
            self.inner.prog(block, off, &[0xfe])?;
        }
        Ok(())
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.check('e')?;
        self.inner.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.check('s')
    }
}

#[test]
fn block_cache_operations_and_callback_errors_match_c() {
    let erased = vec![0xff; CONFIG.block_size * CONFIG.block_count];
    for kind in ['n', 'r', 'p', 'e', 's', 'c'] {
        let label = kind.to_string();
        let output = oracle_args("block", &[&label], &[], &[]);
        let end = output.iter().position(|&b| b == b'\n').unwrap();
        let header = std::str::from_utf8(&output[..end]).unwrap();
        let values: Vec<i64> = header
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(values.len(), 4);
        assert_eq!(output.len() - end - 1, 32 + CONFIG.block_size);

        let mut device = FaultDevice::new(&erased, kind, Some(0));
        let mut rbuf = [0; 128];
        let mut pbuf = [0; 128];
        let mut rcache = Cache::new(&mut rbuf);
        let mut pcache = Cache::new(&mut pbuf);
        let mut overlay = [0; 32];
        let mut crc = u32::MAX;
        let mut cmp = -1;
        let data: Vec<u8> = (0..21).map(|i| (i * 11 + 3) as u8).collect();
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let result = (|| {
            io.erase(3)?;
            io.prog(&mut pcache, &mut rcache, true, 3, 3, &data)?;
            io.read(Some(&pcache), &mut rcache, 32, 3, 0, &mut overlay)?;
            io.sync(&mut pcache, &mut rcache, true)?;
            cmp = match io.compare(None, &mut rcache, 21, 3, 3, &data)? {
                std::cmp::Ordering::Equal => 0,
                std::cmp::Ordering::Less => 1,
                std::cmp::Ordering::Greater => 2,
            };
            io.crc_update(None, &mut rcache, 32, 3, 0..32, &mut crc)
        })();
        let error = match result {
            Ok(()) => 0,
            Err(Error::Io) => -5,
            Err(Error::Corrupt) => -84,
            other => panic!("unexpected Rust result {other:?}, kind {kind}"),
        };
        assert_eq!(
            values,
            [error, device.count.get() as i64, crc as i64, cmp],
            "{kind}"
        );
        assert_eq!(&output[end + 1..end + 33], &overlay, "{kind} overlay");
        assert_eq!(
            &output[end + 33..],
            &device.inner.as_bytes()[3 * CONFIG.block_size..4 * CONFIG.block_size],
            "{kind} programmed block"
        );
    }
}

#[test]
fn rust_propagates_each_block_callback_failure_and_preserves_a_valid_commit() {
    let old = b"stable before Rust replacement";
    let image = c_write(&c_format(), old);
    let new: Vec<_> = (0..1200).map(|i| (i * 23) as u8).collect();
    for kind in ['r', 'p', 'e', 's'] {
        let mut complete = FaultDevice::new(&image, kind, None);
        rust_write(&mut complete, &new, false).unwrap();
        let count = complete.count.get();
        assert!(count > 0, "Rust baseline did not exercise {kind}");
        assert_eq!(c_read(complete.inner.as_bytes()), new);
        for cut in 0..count {
            let mut device = FaultDevice::new(&image, kind, Some(cut));
            assert_eq!(
                rust_write(&mut device, &new, false),
                Err(Error::Io),
                "{kind} cut {cut}"
            );
            assert!(device.tripped.get());
            assert_recovered(
                device.inner.as_bytes(),
                old,
                &new,
                &format!("Rust {kind} cut {cut}"),
            );
        }
    }
}

#[test]
fn allocation_exhaustion_does_not_publish_a_partial_file() {
    let old = b"before exhaustion";
    let image = c_write(&c_format(), old);
    let new = vec![0x67; 2400];
    for available in 0..5 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        assert_eq!(
            rust_write_with_limit(&mut device, &new, false, 32 + available),
            Err(Error::NoSpace),
            "available {available}"
        );
        assert_recovered(device.as_bytes(), old, &new, "Rust allocator exhausted");
        assert_eq!(c_read(device.as_bytes()), old);
    }

    let too_large = vec![0x35; CONFIG.block_count * CONFIG.block_size];
    let (result, _, interrupted) = c_fault_write(&image, &too_large, "w", -1, false);
    assert_eq!(result, -28, "C device should be exhausted");
    assert_eq!(c_read(&interrupted), old);
    assert_recovered(&interrupted, old, &too_large, "C device exhausted");
}

#[test]
fn recovery_respects_detected_filesystem_boundary_on_larger_devices() {
    struct Tracked {
        device: MemoryBlockDevice,
        writes: Vec<u32>,
    }
    impl BlockDevice for Tracked {
        fn config(&self) -> Config {
            self.device.config()
        }
        fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            self.device.read(block, off, out)
        }
        fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            self.writes.push(block);
            self.device.prog(block, off, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            self.writes.push(block);
            self.device.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.device.sync()
        }
    }
    let setup = oracle("move-setup", Some("-1"), &c_format(), &[]);
    let move_fixture = (0..30)
        .find_map(|cut| {
            let image = oracle("move-cut", Some(&cut.to_string()), &setup, &[]);
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            mounted_state(&mut device).has_move().then_some(image)
        })
        .expect("C rename did not produce an interrupted move");
    for (image, orphan) in [(move_fixture, false), (unlinked_orphan_fixture(), true)] {
        let mut extended = image;
        extended.extend_from_slice(&[0xa5; 16 * 512]);
        let mut tracked = Tracked {
            device: MemoryBlockDevice::from_bytes(
                Config {
                    block_count: 80,
                    ..CONFIG
                },
                &extended,
            )
            .unwrap(),
            writes: Vec::new(),
        };
        let mut read = [0; 128];
        let mut prog = [0; 128];
        assert_eq!(
            admin::mkconsistent(&mut tracked, recovery_options(), &mut read, &mut prog),
            Err(Error::InvalidConfig)
        );
        assert!(tracked.writes.is_empty());
        {
            let mounted = lifecycle::mount_with_block_count(
                &mut tracked,
                recovery_options(),
                0,
                &mut read,
                &mut prog,
            )
            .unwrap();
            let mut bounded = mounted.unmount_bounded();
            if orphan {
                recovery::recover_orphans(&mut bounded, recovery_options(), &mut read, &mut prog)
                    .unwrap();
            } else {
                recovery::recover_move(&mut bounded, recovery_options(), &mut read, &mut prog)
                    .unwrap();
            }
            assert_eq!(
                lifecycle::mount(&mut bounded, recovery_options(), &mut read, &mut prog)
                    .unwrap()
                    .global_state,
                GlobalState::default()
            );
        }
        assert!(!tracked.writes.is_empty());
        assert!(tracked.writes.iter().all(|&block| block < 64));
        assert_eq!(
            &tracked.device.as_bytes()[64 * 512..],
            &extended[64 * 512..]
        );
    }
}

fn split_head_operation(
    device: &mut RecoveryCut,
    action: u8,
    destination: &str,
) -> littlefs_rust::Result<()> {
    if action != 0 {
        return rust_replace_directory(device, b"src/a", destination.as_bytes());
    }
    let ns = Namespace {
        root: [0, 1],
        disk_version: FILE_CONFIG.disk_version,
        global: Some(GlobalState::default()),
    };
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut io = BlockIo::new(device, GEOMETRY)?;
    mutation::remove(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"src/a",
        FILE_CONFIG,
        &mut 0,
        || Err(Error::NoSpace),
    )
    .map(|_| ())
}

#[test]
fn c_and_rust_recover_mutations_that_empty_split_heads() {
    for directory in [false, true] {
        for action in 0..5 {
            let destination = match action {
                1 | 3 => "dst/a",
                2 => "src/zz",
                4 => "src/z",
                _ => "",
            };
            let mut image = oracle("mkdir", Some("src"), &c_format(), &[]);
            image = oracle("mkdir", Some("dst"), &image, &[]);
            image = if directory {
                oracle("mkdir", Some("src/a"), &image, &[])
            } else {
                oracle("write", Some("src/a"), &image, b"source data")
            };
            if directory && action != 0 {
                image = oracle("write", Some("src/a/file"), &image, b"source data");
            }
            image = oracle("setattr", Some("src/a"), &image, b"source attribute");
            image = oracle("write", Some("src/y"), &image, b"other");
            image = if action == 4 && directory {
                oracle("mkdir", Some("src/z"), &image, &[])
            } else {
                oracle("write", Some("src/z"), &image, b"tail data")
            };
            if action == 3 {
                image = if directory {
                    oracle("mkdir", Some(destination), &image, &[])
                } else {
                    oracle("write", Some(destination), &image, b"target data")
                };
            }
            if action >= 3 {
                image = oracle("setattr", Some(destination), &image, b"target attribute");
            }

            let mut fixture = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            let head_pair;
            {
                let mut io = BlockIo::new(&mut fixture, GEOMETRY).unwrap();
                let mut read = [0; 128];
                let mut prog = [0; 128];
                let mut rc = Cache::new(&mut read);
                let mut pc = Cache::new(&mut prog);
                let ns = Namespace {
                    root: [0, 1],
                    disk_version: FILE_CONFIG.disk_version,
                    global: Some(GlobalState::default()),
                };
                let root =
                    metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0)
                        .unwrap();
                let head = ns
                    .resolve(&mut io, &mut rc, b"src/a", &mut 0)
                    .unwrap()
                    .parent
                    .unwrap();
                let mut live = [false; 64];
                FilesystemTraversal::new(FILE_CONFIG.disk_version)
                    .traverse(&mut io, &mut rc, &root, &mut |block| {
                        live[block as usize] = true;
                        Ok(())
                    })
                    .unwrap();
                let free: Vec<_> = (2..64)
                    .filter(|&block| !live[block as usize])
                    .take(2)
                    .collect();
                let (head, _) = split_directory(
                    &mut io,
                    &mut pc,
                    &mut rc,
                    &head,
                    GlobalState::default(),
                    1,
                    [free[0], free[1]],
                    FILE_CONFIG,
                    0,
                )
                .unwrap();
                assert!(head.split);
                assert_eq!(head.count, 1);
                head_pair = head.pair;
            }
            let make = |cut, torn| RecoveryCut {
                device: MemoryBlockDevice::from_bytes(CONFIG, fixture.as_bytes()).unwrap(),
                cut,
                operations: 0,
                torn,
            };
            let c_complete = if action == 0 {
                oracle("remove", Some("src/a"), fixture.as_bytes(), &[])
            } else {
                oracle_args("rename", &["src/a", destination], fixture.as_bytes(), &[])
            };
            assert_eq!(oracle("exists", Some("src/a"), &c_complete, &[]), [0]);
            assert_eq!(oracle("read", Some("src/y"), &c_complete, &[]), b"other");
            if action != 0 {
                let path = if directory {
                    format!("{destination}/file")
                } else {
                    destination.to_owned()
                };
                assert_eq!(
                    oracle("read", Some(&path), &c_complete, &[]),
                    b"source data"
                );
            }
            let mut c_device = MemoryBlockDevice::from_bytes(CONFIG, &c_complete).unwrap();
            {
                let mut read = [0; 128];
                let mut io = BlockIo::new(&mut c_device, GEOMETRY).unwrap();
                let head = metadata::fetch(
                    &mut io,
                    &mut Cache::new(&mut read),
                    head_pair,
                    FILE_CONFIG.disk_version,
                    &mut 0,
                )
                .unwrap();
                assert_eq!(head.count, 0);
                assert!(head.split);
            }
            let mut complete = make(None, false);
            split_head_operation(&mut complete, action, destination).unwrap();
            {
                let mut read = [0; 128];
                let mut io = BlockIo::new(&mut complete.device, GEOMETRY).unwrap();
                let head = metadata::fetch(
                    &mut io,
                    &mut Cache::new(&mut read),
                    head_pair,
                    FILE_CONFIG.disk_version,
                    &mut 0,
                )
                .unwrap();
                assert_eq!(head.count, 0);
                assert!(head.split);
            }
            let from_c = oracle(
                "write",
                Some("src/0"),
                complete.device.as_bytes(),
                b"C write",
            );
            let mut rust_device = MemoryBlockDevice::from_bytes(CONFIG, &from_c).unwrap();
            {
                let ns = Namespace {
                    root: [0, 1],
                    disk_version: FILE_CONFIG.disk_version,
                    global: Some(GlobalState::default()),
                };
                let mut read = [0; 128];
                let mut prog = [0; 128];
                let mut io = BlockIo::new(&mut rust_device, GEOMETRY).unwrap();
                let mut rc = Cache::new(&mut read);
                let mut pc = Cache::new(&mut prog);
                assert!(ns.resolve(&mut io, &mut rc, b"src/0", &mut 0).is_ok());
                mutation::create(
                    &ns,
                    &mut io,
                    &mut pc,
                    &mut rc,
                    b"src/1",
                    b"Rust write",
                    &mut [0; 128],
                    FILE_CONFIG,
                    &mut 0,
                    || Err(Error::NoSpace),
                )
                .unwrap();
            }
            assert_eq!(
                oracle("read", Some("src/1"), rust_device.as_bytes(), &[]),
                b"Rust write"
            );

            for torn in [false, true] {
                for cut in 0..complete.operations {
                    let mut failed = make(Some(cut), torn);
                    assert_eq!(
                        split_head_operation(&mut failed, action, destination),
                        Err(Error::Io)
                    );
                    let mut rust_image =
                        MemoryBlockDevice::from_bytes(CONFIG, failed.device.as_bytes()).unwrap();
                    if mounted_state(&mut rust_image).has_move() {
                        recovery::recover_move(
                            &mut rust_image,
                            recovery_options(),
                            &mut [0; 128],
                            &mut [0; 128],
                        )
                        .unwrap();
                    }
                    if mounted_state(&mut rust_image).orphan_count() != 0 {
                        recovery::recover_orphans(
                            &mut rust_image,
                            recovery_options(),
                            &mut [0; 128],
                            &mut [0; 128],
                        )
                        .unwrap();
                    }
                    assert_eq!(mounted_state(&mut rust_image), GlobalState::default());
                    let c_image = oracle("consistent", Some("-1"), failed.device.as_bytes(), &[]);
                    for image in [rust_image.as_bytes(), c_image.as_slice()] {
                        assert_eq!(oracle("read", Some("src/y"), image, &[]), b"other");
                        let old = oracle("exists", Some("src/a"), image, &[]) != [0];
                        if action == 0 {
                            if old {
                                assert_eq!(
                                    oracle("getattr", Some("src/a"), image, &[]),
                                    b"source attribute"
                                );
                            }
                        } else {
                            let new_path = if directory {
                                format!("{destination}/file")
                            } else {
                                destination.to_owned()
                            };
                            let old_path = if directory { "src/a/file" } else { "src/a" };
                            let new = oracle("exists", Some(&new_path), image, &[]) != [0]
                                && oracle("read", Some(&new_path), image, &[]) == b"source data";
                            assert_ne!(
                                old, new,
                                "directory {directory} action {action} cut {cut} torn {torn}"
                            );
                            assert_eq!(
                                oracle(
                                    "read",
                                    Some(if old { old_path } else { &new_path }),
                                    image,
                                    &[]
                                ),
                                b"source data"
                            );
                            assert_eq!(
                                oracle(
                                    "getattr",
                                    Some(if old { "src/a" } else { destination }),
                                    image,
                                    &[]
                                ),
                                b"source attribute"
                            );
                            if old && action >= 3 {
                                assert_eq!(
                                    oracle("getattr", Some(destination), image, &[]),
                                    b"target attribute"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn tracked_mutations_fix_identities_when_split_head_becomes_empty() {
    for rename in [false, true] {
        let mut image = oracle("mkdir", Some("src"), &c_format(), &[]);
        image = oracle("mkdir", Some("dst"), &image, &[]);
        image = oracle("write", Some("src/a"), &image, b"source");
        image = oracle("write", Some("src/z"), &image, b"tail");
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let ns = Namespace {
            root: [0, 1],
            disk_version: FILE_CONFIG.disk_version,
            global: Some(GlobalState::default()),
        };
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root =
            metadata::fetch(&mut io, &mut rc, [0, 1], FILE_CONFIG.disk_version, &mut 0).unwrap();
        let head = ns
            .resolve(&mut io, &mut rc, b"src/a", &mut 0)
            .unwrap()
            .parent
            .unwrap();
        let mut live = [false; 64];
        FilesystemTraversal::new(FILE_CONFIG.disk_version)
            .traverse(&mut io, &mut rc, &root, &mut |block| {
                live[block as usize] = true;
                Ok(())
            })
            .unwrap();
        let free: Vec<_> = (2..64)
            .filter(|&block| !live[block as usize])
            .take(2)
            .collect();
        let (head, _) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &head,
            GlobalState::default(),
            1,
            [free[0], free[1]],
            FILE_CONFIG,
            0,
        )
        .unwrap();
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [ReservationSlot::empty()];
        let mut first = [0; 128];
        let mut second = [0; 128];
        let mut registry = Registry::new(&mut slots, &mut reservations, 64, 1).unwrap();
        let source = registry
            .register(
                identity_for_path(&ns, &mut io, &mut rc, b"src/a"),
                Cache::new(&mut first),
            )
            .unwrap();
        let tail = registry
            .register(
                identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
                Cache::new(&mut second),
            )
            .unwrap();
        if rename {
            mutation::rename_tracked(
                &mut registry,
                &ns,
                &mut io,
                &mut pc,
                &mut rc,
                b"src/a",
                b"dst/a",
                FILE_CONFIG,
                &mut 0,
                || Err(Error::NoSpace),
            )
            .unwrap();
            assert_identity_equal(
                registry.identity(source).unwrap().unwrap(),
                identity_for_path(&ns, &mut io, &mut rc, b"dst/a"),
            );
        } else {
            mutation::remove_tracked(
                &mut registry,
                &ns,
                &mut io,
                &mut pc,
                &mut rc,
                b"src/a",
                FILE_CONFIG,
                &mut 0,
                || Err(Error::NoSpace),
            )
            .unwrap();
            assert_eq!(registry.identity(source), Ok(None));
        }
        assert_identity_equal(
            registry.identity(tail).unwrap().unwrap(),
            identity_for_path(&ns, &mut io, &mut rc, b"src/z"),
        );
        let updated = metadata::fetch(
            &mut io,
            &mut rc,
            head.pair,
            FILE_CONFIG.disk_version,
            &mut 0,
        )
        .unwrap();
        assert!(updated.split);
        assert_eq!(updated.count, 0);
        drop(io);
        assert_eq!(
            oracle("read", Some("src/z"), device.as_bytes(), &[]),
            b"tail"
        );
        if rename {
            assert_eq!(
                oracle("read", Some("dst/a"), device.as_bytes(), &[]),
                b"source"
            );
        }
    }
}
