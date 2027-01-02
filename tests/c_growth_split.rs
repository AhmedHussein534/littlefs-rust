#![cfg(feature = "c-oracle")]

use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin, attributes,
        file::{File, FileConfig},
        lifecycle::{self, Limits, Options},
        metadata::GlobalState,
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
    block_cycles: -1,
};
fn options() -> Options {
    Options {
        geometry: GEOMETRY,
        disk_version: FILE_CONFIG.disk_version,
        limits: Limits::default(),
    }
}

fn oracle(command: &str, name: Option<&str>, image: &[u8], data: &[u8]) -> Vec<u8> {
    let mut child =
        Command::new(std::env::var_os("LFS_C_ORACLE").expect("run scripts\\build-oracles.ps1"))
            .arg(command)
            .args(name)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(image).unwrap();
    input.write_all(data).unwrap();
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "C {command} {name:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn image_requiring_split() -> (Vec<u8>, u8) {
    let mut image = oracle("format-small", None, &[], &[]);
    image = oracle("write-small", Some("record"), &image, b"stable data");
    image = oracle("write-small", Some("zulu"), &image, b"other data");
    for kind in 0..30u8 {
        let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        {
            let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
            let mut read = [0; 128];
            let mut prog = [0; 128];
            let mut rcache = Cache::new(&mut read);
            let mut pcache = Cache::new(&mut prog);
            let ns = Namespace {
                root: [0, 1],
                disk_version: FILE_CONFIG.disk_version,
                global: Some(GlobalState::default()),
            };
            let entry = ns.resolve(&mut io, &mut rcache, b"record", &mut 0).unwrap();
            let result = attributes::set(
                &mut io,
                &mut pcache,
                &mut rcache,
                &entry.parent.unwrap(),
                ns.global,
                entry.id,
                kind,
                &[kind; 20],
                1022,
                FILE_CONFIG,
                0,
            );
            if result.is_err() {
                break;
            }
        }
        image = device.as_bytes().to_vec();
        let mut probe = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
        if admin::grow(&mut probe, options(), &mut [0; 128], &mut [0; 128], 64).is_ok() {
            let mount =
                lifecycle::mount(&mut probe, options(), &mut [0; 128], &mut [0; 128]).unwrap();
            if mount.root.split {
                return (image, kind + 1);
            }
        }
    }
    panic!("could not construct a root that requires splitting");
}

struct CutDevice {
    inner: MemoryBlockDevice,
    cut: Option<usize>,
    operations: usize,
    tripped: bool,
    torn: bool,
    writes: Vec<u32>,
    kinds: u8,
}
impl CutDevice {
    fn new(image: &[u8], cut: Option<usize>, torn: bool) -> Self {
        Self {
            inner: MemoryBlockDevice::from_bytes(CONFIG, image).unwrap(),
            cut,
            operations: 0,
            tripped: false,
            torn,
            writes: Vec::new(),
            kinds: 0,
        }
    }
    fn cut(&mut self) -> bool {
        if self.tripped {
            return true;
        }
        let result = self.cut == Some(self.operations);
        self.operations += 1;
        self.tripped |= result;
        result
    }
}
impl BlockDevice for CutDevice {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, offset: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        if self.tripped {
            return Err(Error::Io);
        }
        self.inner.read(block, offset, out)
    }
    fn prog(&mut self, block: u32, offset: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        self.kinds |= 1;
        self.writes.push(block);
        let already = self.tripped;
        if self.cut() {
            if self.torn && !already {
                self.inner.prog(block, offset, &data[..data.len() / 2])?;
            }
            return Err(Error::Io);
        }
        self.inner.prog(block, offset, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.kinds |= 2;
        self.writes.push(block);
        let already = self.tripped;
        if self.cut() {
            if self.torn && !already {
                let mut bytes = self.inner.as_bytes().to_vec();
                let start = block as usize * CONFIG.block_size;
                bytes[start..start + CONFIG.block_size / 2].fill(0xff);
                self.inner = MemoryBlockDevice::from_bytes(CONFIG, &bytes)?;
            }
            return Err(Error::Io);
        }
        self.inner.erase(block)
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        self.kinds |= 4;
        if self.cut() { Err(Error::Io) } else { Ok(()) }
    }
}

fn verify(image: &[u8], attrs: u8) {
    let count = u32::from_le_bytes(oracle("count", Some("-"), image, &[]).try_into().unwrap());
    assert!(count == 32 || count == 64);
    assert_eq!(
        oracle("read-auto", Some("record"), image, &[]),
        b"stable data"
    );
    assert_eq!(oracle("read-auto", Some("zulu"), image, &[]), b"other data");
    if attrs > 7 {
        assert_eq!(oracle("getattr-auto", Some("record"), image, &[]), [7; 20]);
    }
    let cfg = Config {
        block_count: count as usize,
        ..CONFIG
    };
    let mut device =
        MemoryBlockDevice::from_bytes(cfg, &image[..cfg.block_size * cfg.block_count]).unwrap();
    let mounted = lifecycle::mount(&mut device, options(), &mut [0; 128], &mut [0; 128]).unwrap();
    assert_eq!(mounted.superblock.block_count, count);
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: FILE_CONFIG.disk_version,
        global: Some(mounted.global_state),
    };
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    let mut read = [0; 128];
    let mut cache = Cache::new(&mut read);
    for (name, expected) in [
        (b"record".as_slice(), b"stable data".as_slice()),
        (b"zulu", b"other data"),
    ] {
        let entry = ns.resolve(&mut io, &mut cache, name, &mut 0).unwrap();
        let directory = entry.parent.unwrap();
        let file = File::open(&mut io, &mut cache, &directory, ns.global, entry.id).unwrap();
        let mut bytes = [0; 32];
        let len = file
            .read_at(&mut io, &mut cache, &directory, 0, &mut bytes)
            .unwrap();
        assert_eq!(&bytes[..len], expected);
    }
    let entry = ns.resolve(&mut io, &mut cache, b"record", &mut 0).unwrap();
    for kind in 0..attrs {
        let mut value = [0; 20];
        assert_eq!(
            attributes::get(
                &mut io,
                &mut cache,
                &entry.parent.unwrap(),
                ns.global,
                entry.id,
                kind,
                1022,
                &mut value
            ),
            Ok(20)
        );
        assert_eq!(value, [kind; 20]);
    }
}

#[test]
fn full_root_growth_splits_and_c_and_rust_recover_every_cut() {
    let (image, attrs) = image_requiring_split();
    assert!(attrs > 7);
    verify(&image, attrs);
    let mut original = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let before = lifecycle::mount_with_block_count(
        &mut original,
        options(),
        0,
        &mut [0; 128],
        &mut [0; 128],
    )
    .unwrap();
    assert!(!before.root.split);
    let c_grown = oracle("grow", Some("-"), &image, &[]);
    assert_eq!(
        u32::from_le_bytes(
            oracle("count", Some("-"), &c_grown, &[])
                .try_into()
                .unwrap()
        ),
        64
    );
    verify(&c_grown, attrs);
    let mut complete = CutDevice::new(&image, None, false);
    admin::grow(&mut complete, options(), &mut [0; 128], &mut [0; 128], 64).unwrap();
    assert_eq!(complete.kinds, 7);
    let root =
        lifecycle::mount(&mut complete.inner, options(), &mut [0; 128], &mut [0; 128]).unwrap();
    assert!(root.root.split);
    drop(root);
    assert!(complete.writes.iter().all(|block| *block < 32));
    assert_eq!(
        u32::from_le_bytes(
            oracle("count", Some("-"), complete.inner.as_bytes(), &[])
                .try_into()
                .unwrap()
        ),
        64
    );
    verify(complete.inner.as_bytes(), attrs);
    for torn in [false, true] {
        for cut in 0..complete.operations {
            let mut device = CutDevice::new(&image, Some(cut), torn);
            assert!(
                admin::grow(&mut device, options(), &mut [0; 128], &mut [0; 128], 64).is_err(),
                "cut {cut} torn {torn}"
            );
            assert!(device.writes.iter().all(|block| *block < 32));
            verify(device.inner.as_bytes(), attrs);
        }
    }
}

struct RejectFresh {
    inner: MemoryBlockDevice,
    attempts: Vec<u32>,
}
impl BlockDevice for RejectFresh {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, offset: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        self.inner.read(block, offset, out)
    }
    fn prog(&mut self, block: u32, offset: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        self.attempts.push(block);
        if block >= 2 {
            return Err(Error::Corrupt);
        }
        self.inner.prog(block, offset, data)
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        self.attempts.push(block);
        if block >= 2 {
            return Err(Error::Corrupt);
        }
        self.inner.erase(block)
    }
}

#[test]
fn full_root_growth_does_not_use_new_geometry_for_split_allocations() {
    let (image, attrs) = image_requiring_split();
    let mut device = RejectFresh {
        inner: MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap(),
        attempts: Vec::new(),
    };
    assert!(matches!(
        admin::grow(&mut device, options(), &mut [0; 128], &mut [0; 128], 64),
        Err(Error::NoSpace)
    ));
    assert!(!device.attempts.is_empty());
    assert!(
        device
            .attempts
            .iter()
            .all(|block| *block >= 2 && *block < 32)
    );
    assert_eq!(device.inner.as_bytes(), image);
    verify(device.inner.as_bytes(), attrs);
}
