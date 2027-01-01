#![cfg(feature = "c-oracle")]

use std::cell::Cell;
use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        file::{File, FileConfig},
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
    let mut args = vec![command];
    if let Some(name) = name {
        args.push(name);
    }
    oracle_args(&args, image, data)
}

fn oracle_args(args: &[&str], image: &[u8], data: &[u8]) -> Vec<u8> {
    let exe = std::env::var_os("LFS_C_ORACLE")
        .expect("set LFS_C_ORACLE to the compiled tests/c_oracle executable");
    let mut cmd = Command::new(exe);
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

fn c_fault_write(
    image: &[u8],
    data: &[u8],
    kind: &str,
    cut: i32,
    torn: bool,
) -> (i32, usize, Vec<u8>) {
    let cut = cut.to_string();
    let torn = if torn { "1" } else { "0" };
    let output = oracle_args(&["fault-write", "record", kind, &cut, torn], image, data);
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
        let output = oracle_args(&["block", &label], &[], &[]);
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
