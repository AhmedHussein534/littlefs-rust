#![cfg(feature = "no-alloc")]

use littlefs_rust::{
    BlockDevice, Config, Error, ReadOnly, SliceBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        file::File,
        lifecycle::{self, Limits, Options},
        namespace::Namespace,
    },
};

#[test]
fn c_fixture_is_readable_without_alloc_through_write_rejecting_view() {
    let original = *include_bytes!("c_v2_9_3.img");
    let mut image = original;
    let config = Config {
        block_size: 512,
        block_count: 16,
    };
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    };
    let options = Options {
        geometry,
        disk_version: 0,
        limits: Limits::default(),
    };
    let mut device = SliceBlockDevice::new(config, &mut image).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mounted = lifecycle::mount(&mut device, options, &mut read, &mut prog).unwrap();
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let device = mounted.unmount();
    let mut readonly = ReadOnly::new(&*device);
    assert_eq!(readonly.prog(0, 0, &[0; 16]), Err(Error::Unsupported));
    assert_eq!(readonly.erase(0), Err(Error::Unsupported));
    let mut io = BlockIo::new(&mut readonly, geometry).unwrap();
    let mut cache = Cache::new(&mut read);
    assert_eq!(
        ns.stat_into(&mut io, &mut cache, b"/dir/data", &mut 0, &mut [0; 2]),
        Err(Error::NoMemory)
    );
    let entry = ns
        .resolve(&mut io, &mut cache, b"/dir/data", &mut 0)
        .unwrap();
    let parent = entry.parent.unwrap();
    let file = File::open(&mut io, &mut cache, &parent, ns.global, entry.id).unwrap();
    let mut data = [0; 16];
    let len = file
        .read_at(&mut io, &mut cache, &parent, 0, &mut data)
        .unwrap();
    assert_eq!(&data[..len], b"oracle");
    drop(io);
    assert_eq!(image, original);
}

#[test]
fn tracked_directory_reads_use_caller_owned_slots_without_alloc() {
    use littlefs_rust::c_port::{
        config,
        open_files::{DirectorySlot, FileSlot, ReservationSlot},
    };
    let mut image = *include_bytes!("c_v2_9_3.img");
    let mut device = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: 16,
        },
        &mut image,
    )
    .unwrap();
    let options = config::Options {
        geometry: Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 64,
        },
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
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut lookahead = [0; 8];
    let mut files = [FileSlot::empty()];
    let mut reservations = [ReservationSlot::empty()];
    let mut existing_cursor;
    {
        let mut directories = [DirectorySlot::empty()];
        let mut mount = lifecycle::mount_managed_tracked(
            &mut device,
            options,
            &mut read,
            &mut program,
            &mut lookahead,
            &mut files,
            &mut reservations,
            77,
        )
        .unwrap();
        mount.attach_directory_slots(&mut directories).unwrap();
        let namespace = Namespace {
            root: mount.managed().root().pair,
            disk_version: mount.managed().config().file.disk_version,
            global: Some(mount.managed().global_state()),
        };
        existing_cursor = mount
            .with_read(|io, cache| namespace.open_dir(io, cache, b"/dir", &mut 0))
            .unwrap();
        let dir = mount
            .register_directory_cursor(&mut existing_cursor)
            .unwrap();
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
        assert_eq!(
            mount
                .read_directory_into(dir, &mut name)
                .unwrap()
                .unwrap()
                .name,
            b"data"
        );
        mount.seek_directory(dir, 2).unwrap();
        assert_eq!(
            mount
                .read_directory_into(dir, &mut name)
                .unwrap()
                .unwrap()
                .name,
            b"data"
        );
        mount.close_directory(dir).unwrap();
        assert!(mount.try_unmount().is_ok());
    }
    assert_eq!(existing_cursor.tell(), 3);
}

fn migrate_v1_with_workspace(image: &mut [u8], short: Option<usize>) -> littlefs_rust::Result<()> {
    use littlefs_rust::c_port::migration_no_alloc::{
        self, DirectorySlot, EntrySlot, Scratch, SegmentSlot,
    };
    let mut blocks = [0; 16];
    let mut chain = [0; 16];
    let mut parents = [0; 16];
    let mut directories = [DirectorySlot::empty(); 16];
    let mut entries = [EntrySlot::empty(); 16];
    let mut segments = [SegmentSlot::empty(); 16];
    let mut scratch = Scratch {
        blocks: &mut blocks[..if short == Some(0) { 15 } else { 16 }],
        chain: &mut chain[..if short == Some(1) { 0 } else { 16 }],
        parents: &mut parents[..if short == Some(2) { 0 } else { 16 }],
        directories: &mut directories[..if short == Some(3) { 0 } else { 16 }],
        entries: &mut entries[..if short == Some(4) { 0 } else { 16 }],
        segments: &mut segments[..if short == Some(5) { 0 } else { 16 }],
    };
    let mut dev = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: image.len() / 512,
        },
        image,
    )?;
    let options = Options {
        geometry: Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 64,
        },
        disk_version: 0,
        limits: Limits::default(),
    };
    migration_no_alloc::migrate(&mut dev, options, &mut [0; 64], &mut [0; 64], &mut scratch)
}

fn verify_migrated_v1(image: &mut [u8]) {
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    };
    let options = Options {
        geometry,
        disk_version: 0,
        limits: Limits::default(),
    };
    let mut dev = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: image.len() / 512,
        },
        image,
    )
    .unwrap();
    let mut read = [0; 64];
    let mounted = lifecycle::mount(&mut dev, options, &mut read, &mut [0; 64]).unwrap();
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let mut io = BlockIo::new(mounted.unmount(), geometry).unwrap();
    let mut cache = Cache::new(&mut read);
    for (path, expected) in [
        (b"alpha".as_slice(), b"v1-data".as_slice()),
        (b"dir/nested".as_slice(), b"nested".as_slice()),
    ] {
        let entry = ns.resolve(&mut io, &mut cache, path, &mut 0).unwrap();
        let parent = entry.parent.unwrap();
        let file = File::open(&mut io, &mut cache, &parent, ns.global, entry.id).unwrap();
        let mut data = [0; 16];
        let len = file
            .read_at(&mut io, &mut cache, &parent, 0, &mut data)
            .unwrap();
        assert_eq!(&data[..len], expected);
    }
}

#[test]
fn migration_without_allocation_interoperates_with_c_no_malloc() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    fn oracle(path: &std::ffi::OsStr, command: &str, image: &[u8]) -> Vec<u8> {
        let mut child = Command::new(path)
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(image).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "C {command}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }
    let original = *include_bytes!("c_v1_7_2.img");
    let mut image = original;
    migrate_v1_with_workspace(&mut image, None).unwrap();
    verify_migrated_v1(&mut image);
    if let Some(path) = std::env::var_os("LFS_C_V1_MIGRATION_NOALLOC_ORACLE") {
        oracle(&path, "check", &image);
        let mut c_image = oracle(&path, "migrate", &original);
        verify_migrated_v1(&mut c_image);
        oracle(&path, "check", &c_image);
    }
}

#[test]
fn migration_rejects_each_short_workspace_before_writing() {
    let original = *include_bytes!("c_v1_7_2.img");
    for short in 0..6 {
        let mut image = original;
        assert_eq!(
            migrate_v1_with_workspace(&mut image, Some(short)),
            Err(Error::NoMemory),
            "workspace {short}"
        );
        assert_eq!(image, original, "workspace {short} wrote to the device");
    }
}

#[test]
fn migration_without_allocation_respects_filesystem_size() {
    let mut image = [0xa5; 20 * 512];
    image[..16 * 512].copy_from_slice(include_bytes!("c_v1_7_2.img"));
    migrate_v1_with_workspace(&mut image, None).unwrap();
    assert!(image[16 * 512..].iter().all(|&byte| byte == 0xa5));
    verify_migrated_v1(&mut image[..16 * 512]);
}

#[test]
fn migration_without_allocation_reuses_v1_metadata_when_full() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    for block in 0..2 {
        let start = block * 512;
        image[start + 32..start + 36].copy_from_slice(&12u32.to_le_bytes());
        let size = u32::from_le_bytes(image[start + 4..start + 8].try_into().unwrap()) as usize
            & 0x7fff_ffff;
        let mut crc = u32::MAX;
        for &byte in &image[start..start + size - 4] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
            }
        }
        image[start + size - 4..start + size].copy_from_slice(&crc.to_le_bytes());
    }
    let original = image;
    migrate_v1_with_workspace(&mut image, None).unwrap();
    verify_migrated_v1(&mut image[..12 * 512]);
    assert_eq!(&image[12 * 512..], &original[12 * 512..]);
}
