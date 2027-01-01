#![cfg(any(feature = "std", not(feature = "no-alloc")))]

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        commit::{Commit, Source},
        lifecycle::{self, DISK_VERSION, Limits, Options},
        namespace::EntryKind,
    },
    firmware::{ReadFilesystem, ReadPartition, ReadStorage},
};

const CFG: Config = Config {
    block_size: 512,
    block_count: 16,
};
const OPTIONS: Options = Options {
    geometry: Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    },
    disk_version: DISK_VERSION,
    limits: Limits {
        name_max: 0,
        file_max: 0,
        attr_max: 0,
    },
};

struct Bytes(Vec<u8>);
impl ReadStorage for Bytes {
    fn capacity(&self) -> usize {
        self.0.len()
    }

    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        out.copy_from_slice(
            self.0
                .get(offset..offset.checked_add(out.len()).ok_or(Error::OutOfBounds)?)
                .ok_or(Error::OutOfBounds)?,
        );
        Ok(())
    }
}

#[test]
fn partition_checks_ranges_alignment_and_never_writes() {
    assert!(ReadPartition::new(Bytes(vec![0; 1024]), usize::MAX, 512, 512, 16).is_err());
    assert!(ReadPartition::new(Bytes(vec![0; 1024]), 16, 1024, 512, 16).is_err());
    assert!(ReadPartition::new(Bytes(vec![0; 1024]), 1, 512, 512, 16).is_err());
    assert!(ReadPartition::new(Bytes(vec![0; 1024]), 0, 513, 512, 16).is_err());
    let mut device = ReadPartition::new(Bytes(vec![7; 1024]), 512, 512, 512, 16).unwrap();
    assert_eq!(device.read(0, 496, &mut [0; 16]), Ok(()));
    assert_eq!(device.read(1, 0, &mut [0; 16]), Err(Error::OutOfBounds));
    assert_eq!(device.read(0, 512, &mut [0; 16]), Err(Error::OutOfBounds));
    assert_eq!(device.read(0, 1, &mut [0; 16]), Err(Error::InvalidConfig));
    assert_eq!(device.read(0, 0, &mut [0; 15]), Err(Error::InvalidConfig));
    assert_eq!(device.prog(0, 0, &[0; 16]), Err(Error::Unsupported));
    assert_eq!(device.erase(0), Err(Error::Unsupported));
    assert_eq!(device.into_inner().0, vec![7; 1024]);
}

#[test]
fn mounted_adapter_reads_c_image_without_changing_partition() {
    let image = include_bytes!("c_v2_9_3.img");
    let mut raw = vec![0x55; 512];
    raw.extend_from_slice(image);
    raw.extend_from_slice(&[0x33; 512]);
    let before = raw.clone();
    let mut device = ReadPartition::new(Bytes(raw), 512, image.len(), 512, 16).unwrap();
    {
        let mut fs =
            ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
        assert_eq!(fs.superblock().block_count, 16);
        let info = fs.stat(b"/dir/data", &mut [0; 64]).unwrap();
        assert_eq!((info.kind, info.size), (EntryKind::File, 6));
        let mut bytes = [0; 8];
        assert_eq!(fs.read_at(b"/dir/data", 2, &mut bytes, &mut [0; 64]), Ok(4));
        assert_eq!(&bytes[..4], b"acle");
        assert_eq!(fs.read_at(b"/dir/data", 6, &mut bytes, &mut [0; 64]), Ok(0));
        assert_eq!(
            fs.read_at(b"/dir", 0, &mut bytes, &mut [0; 64]),
            Err(Error::IsDir)
        );
        assert_eq!(fs.stat(b"/missing", &mut [0; 64]), Err(Error::NotFound));
        assert_eq!(fs.stat(b"/", &mut [0; 1]), Err(Error::InvalidConfig));
        let mut names = Vec::new();
        fs.read_dir(b"/dir", &mut [0; 64], |info| {
            names.push(info.name);
            Ok(())
        })
        .unwrap();
        assert!(names.contains(&b"data".to_vec()));
        assert!(names.contains(&b".".to_vec()));
        assert!(names.contains(&b"..".to_vec()));
    }
    assert_eq!(device.into_inner().0, before);
}

#[test]
fn firmware_space_and_mtime_reads_use_committed_image_without_writes() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
    let root = lifecycle::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64])
        .unwrap()
        .root;
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut io = BlockIo::new(&mut device, OPTIONS.geometry).unwrap();
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut program);
    let mut commit = Commit::append(&io, &pc, &root, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            ((0x300u32 + u32::from(b't')) << 20) | 8,
            Source::Memory(&(-42i64).to_le_bytes()),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
    drop(io);
    let before = device.as_bytes().to_vec();
    let expected =
        littlefs_rust::c_port::admin::size(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64])
            .unwrap();
    let mut fs = ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(fs.mtime(b"/", &mut [0; 64]), Ok(-42));
    assert_eq!(fs.mtime(b"/missing", &mut [0; 64]), Err(Error::NotFound));
    assert_eq!(fs.mtime(b"/", &mut [0; 1]), Err(Error::InvalidConfig));
    assert_eq!(
        fs.space_blocks(&mut [0; 64], &mut [0; 64]),
        Ok((expected, 16))
    );
    assert_eq!(
        fs.space_blocks(&mut [0; 1], &mut [0; 64]),
        Err(Error::InvalidConfig)
    );
    drop(fs);
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn firmware_mtime_rejects_missing_or_malformed_attributes() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
    let root = lifecycle::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64])
        .unwrap()
        .root;
    {
        let mut fs =
            ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
        assert_eq!(fs.mtime(b"/", &mut [0; 64]), Err(Error::NoAttribute));
    }
    let mut read = [0; 64];
    let mut program = [0; 64];
    let mut io = BlockIo::new(&mut device, OPTIONS.geometry).unwrap();
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut program);
    let mut commit = Commit::append(&io, &pc, &root, None).unwrap();
    commit
        .attr(
            &mut io,
            &mut pc,
            &mut rc,
            ((0x300u32 + u32::from(b't')) << 20) | 3,
            Source::Memory(b"bad"),
        )
        .unwrap();
    commit
        .finish(&mut io, &mut pc, &mut rc, DISK_VERSION)
        .unwrap();
    drop(io);
    let mut fs = ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(fs.mtime(b"/", &mut [0; 64]), Err(Error::Corrupt));
}

#[test]
fn mount_rejects_pending_state_without_mutation() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    lifecycle::format(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]).unwrap();
    let mut rb = [0; 64];
    let mut pb = [0; 64];
    let mut rc = Cache::new(&mut rb);
    let mut pc = Cache::new(&mut pb);
    let mut io = BlockIo::new(&mut device, OPTIONS.geometry).unwrap();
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
    let before = device.as_bytes().to_vec();
    assert!(matches!(
        ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]),
        Err(Error::Unsupported)
    ));
    assert_eq!(device.as_bytes(), before);
}

#[test]
fn failed_mount_never_formats_and_read_failures_propagate() {
    let mut device = MemoryBlockDevice::new_erased(CFG).unwrap();
    let before = device.as_bytes().to_vec();
    assert!(matches!(
        ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]),
        Err(Error::Corrupt)
    ));
    assert_eq!(device.as_bytes(), before);

    struct Fault;
    impl ReadStorage for Fault {
        fn capacity(&self) -> usize {
            512 * 16
        }

        fn read_at(&self, _: usize, _: &mut [u8]) -> Result<(), Error> {
            Err(Error::Io)
        }
    }
    let mut device = ReadPartition::new(Fault, 0, 512 * 16, 512, 16).unwrap();
    assert!(matches!(
        ReadFilesystem::mount(&mut device, OPTIONS, &mut [0; 64], &mut [0; 64]),
        Err(Error::Io)
    ));
}

#[test]
#[ignore = "requires MUEZZIN_C_FIRMWARE_ORACLE; see docs/firmware-integration.md"]
fn reads_c_firmware_geometry_image() {
    let exe = std::env::var_os("MUEZZIN_C_FIRMWARE_ORACLE").expect("missing C firmware oracle");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join(format!("firmware-c-oracle-{}.img", std::process::id()));
    let status = std::process::Command::new(exe)
        .arg("format")
        .arg(&path)
        .status()
        .expect("failed to run C firmware oracle");
    let image = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    assert!(status.success());
    let image = image.expect("C oracle did not write image");
    assert_eq!(image.len(), 4096 * 414);
    let before = image.clone();
    let mut device = ReadPartition::new(Bytes(image), 0, 4096 * 414, 4096, 128).unwrap();
    let options = Options {
        geometry: Geometry {
            read_size: 128,
            prog_size: 128,
            cache_size: 512,
        },
        ..OPTIONS
    };
    {
        let mut fs =
            ReadFilesystem::mount(&mut device, options, &mut [0; 512], &mut [0; 512]).unwrap();
        assert_eq!(fs.superblock().block_count, 414);
        assert_eq!(fs.stat(b"/dir/data", &mut [0; 512]).unwrap().size, 10_000);
        for offset in [0, 4090, 8180, 9990] {
            let mut out = [0; 32];
            let count = fs
                .read_at(b"/dir/data", offset, &mut out, &mut [0; 512])
                .unwrap();
            assert_eq!(count, (10_000 - offset).min(out.len()));
            for (index, byte) in out[..count].iter().enumerate() {
                assert_eq!(*byte, ((offset + index) * 37 + 11) as u8);
            }
        }
    }
    assert_eq!(device.into_inner().0, before);
}
