#![cfg(feature = "c-oracle")]

use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, attributes,
        file::{File, FileConfig},
        metadata::{self, GlobalState},
        mutation,
        namespace::Namespace,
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
