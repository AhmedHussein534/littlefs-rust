#![cfg(feature = "c-oracle")]

use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin,
        allocator::{FilesystemTraversal, Lookahead},
        commit::{Commit, Source},
        config::DISABLED,
        file::{File, FileConfig},
        lifecycle::{Limits, Options},
        metadata,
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
};

fn oracle(command: &str, name: Option<&str>, image: &[u8], data: &[u8]) -> Vec<u8> {
    let exe = std::env::var_os("LFS_C_ORACLE")
        .expect("set LFS_C_ORACLE to the compiled tests/c_oracle executable");
    let mut cmd = Command::new(exe);
    cmd.arg(command);
    if let Some(name) = name {
        cmd.arg(name);
    }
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
        "C oracle {command} failed: {}, stderr: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

fn c_format() -> Vec<u8> {
    let image = oracle("format", None, &[], &[]);
    assert_eq!(image.len(), CONFIG.block_size * CONFIG.block_count);
    image
}

fn c_write(image: &[u8], data: &[u8]) -> Vec<u8> {
    oracle("write", Some("record"), image, data)
}

fn c_read(image: &[u8]) -> Vec<u8> {
    oracle("read", Some("record"), image, &[])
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

fn rust_write<D: BlockDevice>(
    device: &mut D,
    data: &[u8],
    create: bool,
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
        if next >= CONFIG.block_count as u32 {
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
