#![cfg(feature = "c-oracle")]

use littlefs_rust::{
    Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin,
        file::{File, FileConfig},
        lifecycle::{self, Limits, Options},
    },
};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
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

fn options(disk_version: u32) -> Options {
    Options {
        geometry: GEOMETRY,
        disk_version,
        limits: Limits::default(),
    }
}

fn oracle(version: u32, op: &str, path: Option<&str>, input: &[u8]) -> Output {
    let exe = std::env::var_os("LFS_C_MULTIVERSION_ORACLE").expect("set LFS_C_MULTIVERSION_ORACLE");
    let mut cmd = Command::new(exe);
    cmd.env("LFS_TEST_DISK_VERSION", format!("{version}"));
    cmd.arg(op);
    if let Some(path) = path {
        cmd.arg(path);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn c(version: u32, op: &str, path: Option<&str>, input: &[u8]) -> Vec<u8> {
    let out = oracle(version, op, path, input);
    assert!(
        out.status.success(),
        "{op}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

#[test]
#[ignore = "requires LFS_C_MULTIVERSION_ORACLE compiled with LFS_MULTIVERSION"]
fn formats_mounts_and_writes_at_selected_versions_in_both_directions() {
    for selected in [0, 0x0002_0000, 0x0002_0001] {
        let expected = if selected == 0 {
            lifecycle::DISK_VERSION
        } else {
            selected
        };
        let image = c(selected, "format", None, &[]);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mounted =
            lifecycle::mount(&mut device, options(selected), &mut [0; 128], &mut [0; 128]).unwrap();
        assert_eq!(mounted.superblock.version, expected);
        assert!(!mounted.needs_superblock_upgrade);
        let root = mounted.root;
        let seed = mounted.seed;
        let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
        let mut rb = [0; 128];
        let mut pb = [0; 128];
        let mut read = Cache::new(&mut rb);
        let mut prog = Cache::new(&mut pb);
        File::create(
            &mut io,
            &mut prog,
            &mut read,
            &root,
            b"record",
            b"rust",
            &mut [0; 128],
            FileConfig {
                disk_version: expected,
                file_max: i32::MAX as u32,
                name_max: 255,
                inline_max: 64,
                metadata_max: None,
                block_cycles: -1,
            },
            seed,
            || Err(Error::NoSpace),
        )
        .unwrap();
        drop(io);
        assert_eq!(
            c(selected, "read", Some("record"), device.as_bytes()),
            b"rust"
        );

        let mut device = MemoryBlockDevice::new_erased(CONFIG).unwrap();
        lifecycle::format(&mut device, options(selected), &mut [0; 128], &mut [0; 128]).unwrap();
        let mut input = device.as_bytes().to_vec();
        input.extend_from_slice(b"c-data");
        let image = c(selected, "write", Some("record"), &input);
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        let mounted =
            lifecycle::mount(&mut device, options(selected), &mut [0; 128], &mut [0; 128]).unwrap();
        assert_eq!(mounted.superblock.version, expected);
        let root = mounted.root;
        let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
        let mut buffer = [0; 128];
        let mut cache = Cache::new(&mut buffer);
        let file = File::open(&mut io, &mut cache, &root, None, 1).unwrap();
        let mut data = [0; 16];
        let len = file
            .read_at(&mut io, &mut cache, &root, 0, &mut data)
            .unwrap();
        assert_eq!(&data[..len], b"c-data");
    }

    let old = c(0x0002_0000, "format", None, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &old).unwrap();
    assert!(
        lifecycle::mount(&mut device, options(0), &mut [0; 128], &mut [0; 128])
            .unwrap()
            .needs_superblock_upgrade
    );
    admin::mkconsistent(&mut device, options(0), &mut [0; 128], &mut [0; 128]).unwrap();
    assert!(
        !oracle(0x0002_0000, "count", Some("-"), device.as_bytes())
            .status
            .success()
    );
    assert!(
        oracle(0, "count", Some("-"), device.as_bytes())
            .status
            .success()
    );
}
