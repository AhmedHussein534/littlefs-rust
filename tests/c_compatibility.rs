#![cfg(feature = "c-oracle")]

use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        file::{File, FileConfig},
        lifecycle::{self, Limits, Options},
        metadata::{self, GlobalState},
        namespace::Namespace,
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
                let before_retry = device.device.as_bytes().to_vec();
                match recovery::recover_move(
                    &mut device.device,
                    recovery_options(),
                    &mut [0; 128],
                    &mut [0; 128],
                ) {
                    Ok(()) => verify_recovered_namespace(device.device.as_bytes()),
                    Err(Error::Unsupported) => assert_eq!(device.device.as_bytes(), before_retry),
                    result => panic!("retry cut {cut}, torn {torn}: {result:?}"),
                }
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
