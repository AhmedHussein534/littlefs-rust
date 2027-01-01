#![cfg(feature = "c-oracle")]

use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        Geometry, admin, config, lifecycle,
        namespace::EntryKind,
        open_files::{FileSlot, ReservationSlot},
    },
};

const BLOCKS: usize = 64;

fn config(size: usize) -> Config {
    Config {
        block_size: size,
        block_count: BLOCKS,
    }
}

fn options(size: usize) -> config::Options {
    let unit = if size == 1024 { 32 } else { 16 };
    config::Options {
        geometry: Geometry {
            read_size: unit,
            prog_size: unit,
            cache_size: if size == 256 { 64 } else { 128 },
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
    }
}

fn recovery_options(size: usize) -> lifecycle::Options {
    lifecycle::Options {
        geometry: options(size).geometry,
        disk_version: 0x0002_0001,
        limits: lifecycle::Limits::default(),
    }
}

struct OracleResult {
    code: i32,
    value: u32,
    image: Vec<u8>,
}

fn oracle(size: usize, command: &str, args: &[&str], image: &[u8]) -> OracleResult {
    let exe =
        std::env::var_os("LFS_C_VALIDATION_ORACLE").expect("run scripts\\build-oracles.ps1 first");
    let mut child = Command::new(exe)
        .arg(command)
        .arg(size.to_string())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(image).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "oracle {command} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout.len(), size * BLOCKS + 8);
    OracleResult {
        code: i32::from_le_bytes(out.stdout[..4].try_into().unwrap()),
        value: u32::from_le_bytes(out.stdout[4..8].try_into().unwrap()),
        image: out.stdout[8..].to_vec(),
    }
}

fn rust_code(result: &littlefs_rust::Result<u32>) -> i32 {
    match result {
        Ok(_) => 0,
        Err(error) => error.c_error().map_or(i32::MIN, |e| e.code()),
    }
}

fn rust_operation<D: BlockDevice>(
    device: &mut D,
    size: usize,
    op: &str,
    a: &str,
    b: &str,
) -> littlefs_rust::Result<u32> {
    let opt = options(size);
    let n = opt.geometry.cache_size;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut files = [const { FileSlot::empty() }; 2];
    let mut reservations = [const { ReservationSlot::empty() }; 8];
    let mut mount = lifecycle::mount_managed_writable(
        device,
        opt,
        &mut read[..n],
        &mut prog[..n],
        &mut lookahead,
        &mut files,
        &mut reservations,
        1,
    )?;
    let result = match op {
        "mkdir" => mount.mkdir_path(a.as_bytes()).map(|()| 0),
        "remove" => mount.remove_path(a.as_bytes()).map(|()| 0),
        "rename" => mount.rename_path(a.as_bytes(), b.as_bytes()).map(|()| 0),
        "stat" => mount.stat(a.as_bytes()).map(|info| match info.kind {
            EntryKind::File => 1,
            EntryKind::Directory => 2,
        }),
        _ => unreachable!(),
    };
    if result.is_ok() {
        assert!(mount.try_unmount().is_ok());
    }
    result
}

fn rust_stat(size: usize, image: &[u8], path: &str) -> littlefs_rust::Result<u32> {
    let mut device = MemoryBlockDevice::from_bytes(config(size), image).unwrap();
    let opt = options(size);
    let n = opt.geometry.cache_size;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut lookahead = [0; 8];
    let mut mount = lifecycle::mount_managed(
        &mut device,
        opt,
        &mut read[..n],
        &mut prog[..n],
        &mut lookahead,
    )?;
    mount.stat(path.as_bytes()).map(|info| match info.kind {
        EntryKind::File => 1,
        EntryKind::Directory => 2,
    })
}

fn assert_stat_agrees(size: usize, image: &[u8], path: &str) {
    let c = oracle(size, "stat", &[path], image);
    let rust = rust_stat(size, image, path);
    assert_eq!(
        rust_code(&rust),
        c.code,
        "size {size}, path {path}, Rust {rust:?}"
    );
    if let Ok(value) = rust {
        assert_eq!(value, c.value, "size {size}, path {path}");
    }
}

fn random(seed: &mut u32) -> u32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 17;
    *seed ^= *seed << 5;
    *seed
}

#[test]
fn fixed_seed_namespace_sequences_match_c_on_multiple_geometries() {
    for size in [256, 512, 1024] {
        let format = oracle(size, "format", &[], &[]);
        assert_eq!(format.code, 0);
        let initial = oracle(size, "touch", &["file"], &format.image);
        assert_eq!(initial.code, 0);
        let mut c_image = initial.image.clone();
        let mut device = MemoryBlockDevice::from_bytes(config(size), &initial.image).unwrap();
        let paths = [
            "d0",
            "d1",
            "d2",
            "d3",
            "d0/x",
            "d0/y",
            "d1/x",
            "d1/y",
            "file/x",
            "missing/x",
        ];
        let mut seed = 0x63ac_9215;
        let mut successful = [0; 4];
        let mut failed = [0; 4];
        for step in 0..120 {
            let op_index = (random(&mut seed) % 4) as usize;
            let op = ["mkdir", "remove", "rename", "stat"][op_index];
            let a = paths[(random(&mut seed) as usize) % paths.len()];
            let b = paths[(random(&mut seed) as usize) % paths.len()];
            let args = if op == "rename" { vec![a, b] } else { vec![a] };
            let c = oracle(size, op, &args, &c_image);
            let rust = rust_operation(&mut device, size, op, a, b);
            if c.code == 0 {
                successful[op_index] += 1;
            } else {
                failed[op_index] += 1;
            }
            assert_eq!(
                rust_code(&rust),
                c.code,
                "geometry {size}, step {step}, {op} {a} {b}, Rust {rust:?}"
            );
            if op == "stat" {
                if let Ok(value) = rust {
                    assert_eq!(value, c.value);
                }
            }
            c_image = c.image;
            if step % 30 == 29 {
                for path in paths {
                    assert_stat_agrees(size, &c_image, path);
                    assert_stat_agrees(size, device.as_bytes(), path);
                    let c = oracle(size, "stat", &[path], &c_image);
                    let r = rust_stat(size, device.as_bytes(), path);
                    assert_eq!(c.code, rust_code(&r), "step {step}, path {path}");
                    if let Ok(value) = r {
                        assert_eq!(c.value, value);
                    }
                }
            }
        }
        assert!(
            successful.iter().all(|count| *count > 0),
            "geometry {size}: {successful:?}"
        );
        assert!(
            failed.iter().all(|count| *count > 0),
            "geometry {size}: {failed:?}"
        );
    }
}

#[test]
fn namespace_error_codes_match_c() {
    for size in [256, 512, 1024] {
        let mut image = oracle(size, "format", &[], &[]).image;
        image = oracle(size, "mkdir", &["dir"], &image).image;
        image = oracle(size, "mkdir", &["dir/child"], &image).image;
        image = oracle(size, "touch", &["file"], &image).image;
        let long = "x".repeat(256);
        let cases = [
            ("mkdir", "dir", "", -17),
            ("mkdir", "file/child", "", -20),
            ("remove", "missing", "", -2),
            ("remove", "dir", "", -39),
            ("rename", "file", "dir", -21),
            ("rename", "dir", "file", -20),
            ("stat", "file/child", "", -20),
            ("mkdir", long.as_str(), "", -36),
        ];
        for (op, a, b, expected) in cases {
            let args = if op == "rename" { vec![a, b] } else { vec![a] };
            let c = oracle(size, op, &args, &image);
            let mut device = MemoryBlockDevice::from_bytes(config(size), &image).unwrap();
            let rust = rust_operation(&mut device, size, op, a, b);
            assert_eq!(c.code, expected, "C {op} {a}");
            assert_eq!(
                rust_code(&rust),
                expected,
                "geometry {size}, {op} {a}, Rust {rust:?}"
            );
        }
    }
}

#[test]
fn corrupted_root_commits_match_c_mount_and_lookup() {
    for size in [256, 512, 1024] {
        let mut image = oracle(size, "format", &[], &[]).image;
        image = oracle(size, "mkdir", &["stable"], &image).image;
        image = oracle(size, "mkdir", &["recent"], &image).image;
        for block in [0, 1] {
            for offset in [0, 4, 8, 16, 24, 32, 63, 64, 127, size - 1] {
                let mut damaged = image.clone();
                damaged[block * size + offset] ^= 0x40;
                let c = oracle(size, "mount", &[], &damaged);
                let mut device = MemoryBlockDevice::from_bytes(config(size), &damaged).unwrap();
                let mut read = [0; 128];
                let mut prog = [0; 128];
                let n = options(size).geometry.cache_size;
                let rust = lifecycle::mount(
                    &mut device,
                    recovery_options(size),
                    &mut read[..n],
                    &mut prog[..n],
                )
                .map(|_| 0);
                assert_eq!(
                    rust_code(&rust),
                    c.code,
                    "geometry {size}, block {block}, offset {offset}, Rust {rust:?}"
                );
                if c.code == 0 {
                    assert_stat_agrees(size, &damaged, "stable");
                    assert_stat_agrees(size, &damaged, "recent");
                }
            }
        }
        let mut erased = image.clone();
        erased[..2 * size].fill(0xff);
        assert_eq!(oracle(size, "mount", &[], &erased).code, -84);
        let mut device = MemoryBlockDevice::from_bytes(config(size), &erased).unwrap();
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let n = options(size).geometry.cache_size;
        let rust = lifecycle::mount(
            &mut device,
            recovery_options(size),
            &mut read[..n],
            &mut prog[..n],
        )
        .map(|_| 0);
        assert_eq!(rust, Err(Error::Corrupt));
    }
}

struct CutDevice {
    inner: MemoryBlockDevice,
    cut: Option<usize>,
    operations: usize,
    kinds: u8,
    stopped: bool,
    torn: bool,
}
impl CutDevice {
    fn hit(&mut self) -> bool {
        if self.stopped {
            return true;
        }
        let hit = self.cut == Some(self.operations);
        self.operations += 1;
        if hit {
            self.stopped = true;
        }
        hit
    }
}
impl BlockDevice for CutDevice {
    fn config(&self) -> Config {
        self.inner.config()
    }
    fn read(&self, b: u32, o: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        if self.stopped {
            return Err(Error::Io);
        }
        self.inner.read(b, o, out)
    }
    fn prog(&mut self, b: u32, o: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        let was_stopped = self.stopped;
        self.kinds |= 1;
        if self.hit() {
            if self.torn && !was_stopped {
                self.inner.prog(b, o, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.inner.prog(b, o, data)
    }
    fn erase(&mut self, b: u32) -> littlefs_rust::Result<()> {
        let was_stopped = self.stopped;
        self.kinds |= 2;
        if self.hit() {
            if self.torn && !was_stopped {
                let mut bytes = self.inner.as_bytes().to_vec();
                let start = b as usize * self.config().block_size;
                bytes[start..start + self.config().block_size / 2].fill(0xff);
                self.inner = MemoryBlockDevice::from_bytes(self.config(), &bytes)?;
            }
            return Err(Error::Io);
        }
        self.inner.erase(b)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.kinds |= 4;
        if self.hit() {
            Err(Error::Io)
        } else {
            self.inner.sync()
        }
    }
}

fn assert_recovered(size: usize, image: &[u8], context: &str) {
    let c = oracle(size, "recover", &[], image);
    assert_eq!(c.code, 0, "C recovery: {context}");
    let mut device = MemoryBlockDevice::from_bytes(config(size), image).unwrap();
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let n = options(size).geometry.cache_size;
    admin::mkconsistent(
        &mut device,
        recovery_options(size),
        &mut read[..n],
        &mut prog[..n],
    )
    .unwrap();
    for path in ["stable", "new"] {
        assert_stat_agrees(size, &c.image, path);
        assert_stat_agrees(size, device.as_bytes(), path);
        let c_stat = oracle(size, "stat", &[path], &c.image);
        let r_stat = rust_stat(size, device.as_bytes(), path);
        assert_eq!(c_stat.code, rust_code(&r_stat), "{context}, {path}");
        if let Ok(value) = r_stat {
            assert_eq!(c_stat.value, value, "{context}, {path}");
        }
        if path == "stable" {
            assert_eq!(c_stat.code, 0, "{context}");
        }
        if path == "new" {
            assert!(c_stat.code == 0 || c_stat.code == -2, "{context}");
        }
    }
}

#[test]
fn mkdir_power_cuts_recover_in_c_and_rust_on_each_geometry() {
    for size in [256, 512, 1024] {
        let image = oracle(size, "format", &[], &[]).image;
        let image = oracle(size, "mkdir", &["stable"], &image).image;
        let complete_c = oracle(size, "fault-mkdir", &["new", "-1", "0"], &image);
        assert_eq!(complete_c.code, 0);
        assert_eq!(oracle(size, "stat", &["new"], &complete_c.image).value, 2);
        assert_eq!(
            complete_c.value >> 16,
            7,
            "C must exercise program, erase and sync"
        );
        let c_operations = complete_c.value & 0xffff;
        assert!(c_operations > 0);
        let make = |cut, torn| CutDevice {
            inner: MemoryBlockDevice::from_bytes(config(size), &image).unwrap(),
            cut,
            operations: 0,
            kinds: 0,
            stopped: false,
            torn,
        };
        let mut complete_r = make(None, false);
        rust_operation(&mut complete_r, size, "mkdir", "new", "").unwrap();
        assert_eq!(rust_stat(size, complete_r.inner.as_bytes(), "new"), Ok(2));
        assert!(complete_r.operations > 0);
        assert_eq!(
            complete_r.kinds, 7,
            "Rust must exercise program, erase and sync"
        );
        for torn in [false, true] {
            for cut in 0..c_operations {
                let failed = oracle(
                    size,
                    "fault-mkdir",
                    &["new", &cut.to_string(), if torn { "1" } else { "0" }],
                    &image,
                );
                assert!(failed.code < 0);
                assert_recovered(
                    size,
                    &failed.image,
                    &format!("C size {size} cut {cut} torn {torn}"),
                );
            }
            for cut in 0..complete_r.operations {
                let mut failed = make(Some(cut), torn);
                assert!(rust_operation(&mut failed, size, "mkdir", "new", "").is_err());
                assert_recovered(
                    size,
                    failed.inner.as_bytes(),
                    &format!("Rust size {size} cut {cut} torn {torn}"),
                );
            }
        }
    }
}
