#![cfg(feature = "c-oracle")]

use littlefs_rust::{
    Config, Error, MemoryBlockDevice,
    c_port::{
        Geometry,
        lifecycle::{self, Limits, Options},
    },
};
use std::{
    io::Write,
    process::{Command, Stdio},
};

#[test]
#[ignore = "requires LFS_C_READONLY_ORACLE built with combined C modes"]
fn c_readonly_no_malloc_reads_with_caller_buffers() {
    let exe = std::env::var_os("LFS_C_READONLY_ORACLE").expect("set LFS_C_READONLY_ORACLE");
    let mut child = Command::new(exe)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(include_bytes!("c_v2_9_3.img"))
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"oracle");
}

#[ignore = "requires LFS_C_MODES_ORACLE compiled from tests/c_modes_oracle.c"]
#[test]
fn mount_count_matches_c() {
    let exe = std::env::var_os("LFS_C_MODES_ORACLE").expect("set LFS_C_MODES_ORACLE");
    let mut image = vec![0xff; 512 * 32];
    image[..512 * 16].copy_from_slice(include_bytes!("c_v2_9_3.img"));
    let cfg = Config {
        block_size: 512,
        block_count: 32,
    };
    let options = Options {
        geometry: Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 64,
        },
        disk_version: lifecycle::DISK_VERSION,
        limits: Limits::default(),
    };
    for configured in [0u32, 15, 16, 17, 32] {
        let mut child = Command::new(&exe)
            .arg(configured.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&image).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let c = String::from_utf8(output.stdout).unwrap();
        let mut device = MemoryBlockDevice::from_bytes(cfg, &image).unwrap();
        let rust = lifecycle::mount_with_block_count(
            &mut device,
            options,
            configured,
            &mut [0; 64],
            &mut [0; 64],
        );
        let expected = match rust {
            Ok(mount) => format!("0 {}", mount.superblock.block_count),
            Err(Error::InvalidConfig) => "-22 0".into(),
            Err(error) => panic!("unexpected Rust mount error: {error:?}"),
        };
        assert_eq!(c.trim(), expected, "configured count {configured}");
    }
}
