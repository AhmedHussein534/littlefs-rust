#![cfg(feature = "c-oracle")]

use littlefs_rust::{
    BlockDevice, Config, Error, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry, admin,
        allocator::{FilesystemTraversal, Lookahead, LookaheadAllocator},
        file::{File, FileConfig, commit_tail_and_state, drop_empty_segment, split_directory},
        lifecycle::{self, Limits, Options},
        metadata::{self, GlobalState},
        mutation,
        namespace::Namespace,
        recovery,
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

const OLD: u32 = 0x0002_0000;

struct CutDevice {
    image: Vec<u8>,
    cut: usize,
    calls: usize,
    mode: usize,
}
impl CutDevice {
    fn hit(&mut self) -> bool {
        let hit = self.calls == self.cut;
        self.calls += 1;
        hit
    }
}
impl BlockDevice for CutDevice {
    fn config(&self) -> Config {
        CONFIG
    }
    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
        let start = block as usize * CONFIG.block_size + off;
        out.copy_from_slice(&self.image[start..start + out.len()]);
        Ok(())
    }
    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> littlefs_rust::Result<()> {
        let fail = self.hit();
        let n = if !fail || self.mode == 2 {
            data.len()
        } else if self.mode == 1 {
            data.len() / 2
        } else {
            0
        };
        let start = block as usize * CONFIG.block_size + off;
        for (old, new) in self.image[start..start + n].iter_mut().zip(data) {
            *old &= *new;
        }
        if fail { Err(Error::Io) } else { Ok(()) }
    }
    fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
        let fail = self.hit();
        let n = if !fail || self.mode == 2 {
            CONFIG.block_size
        } else if self.mode == 1 {
            CONFIG.block_size / 2
        } else {
            0
        };
        let start = block as usize * CONFIG.block_size;
        self.image[start..start + n].fill(0xff);
        if fail { Err(Error::Io) } else { Ok(()) }
    }
    fn sync(&mut self) -> littlefs_rust::Result<()> {
        if self.hit() { Err(Error::Io) } else { Ok(()) }
    }
}

fn cut_device(image: &[u8], cut: usize, mode: usize) -> CutDevice {
    CutDevice {
        image: image.to_vec(),
        cut,
        calls: 0,
        mode,
    }
}

fn v20_rename<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let mounted = lifecycle::mount(device, options(OLD), &mut [0; 128], &mut [0; 128])?;
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: OLD,
        global: Some(mounted.global_state),
    };
    let mut seed = mounted.seed;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY)?;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    mutation::rename(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"/src/file",
        b"/dst/file",
        FileConfig {
            disk_version: OLD,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: -1,
        },
        &mut seed,
        || Err(Error::NoSpace),
    )?;
    Ok(())
}

fn repaired_v20(image: &[u8]) -> Vec<u8> {
    c(OLD, "consistent", Some("-1"), image)
}
fn assert_move_data(image: &[u8]) {
    let src = c(OLD, "exists", Some("/src/file"), image)[0] != 0;
    let dst = c(OLD, "exists", Some("/dst/file"), image)[0] != 0;
    assert_ne!(src, dst);
    assert_eq!(
        c(
            OLD,
            "read",
            Some(if src { "/src/file" } else { "/dst/file" }),
            image
        ),
        b"move data"
    );
}

#[test]
#[ignore = "requires LFS_C_MULTIVERSION_ORACLE compiled with LFS_MULTIVERSION"]
fn v20_namespace_and_recovery_survive_cuts() {
    let formatted = c(OLD, "format", None, &[]);
    let setup = c(OLD, "move-setup", Some("-1"), &formatted);
    let mut complete = cut_device(&setup, usize::MAX, 0);
    v20_rename(&mut complete).unwrap();
    assert!(complete.calls > 0);
    assert_move_data(&complete.image);
    for mode in 0..3 {
        for cut in 0..complete.calls {
            let mut failed = cut_device(&setup, cut, mode);
            assert_eq!(
                v20_rename(&mut failed),
                Err(Error::Io),
                "rename cut {cut} mode {mode}"
            );
            assert_move_data(&repaired_v20(&failed.image));
            let mut retry = MemoryBlockDevice::from_bytes(CONFIG, &failed.image).unwrap();
            admin::mkconsistent(&mut retry, options(OLD), &mut [0; 128], &mut [0; 128]).unwrap();
            assert_move_data(retry.as_bytes());
        }
    }

    for (command, is_move) in [("move-cut", true), ("orphan-cut", false)] {
        let mut fixture = None;
        for cut in 0..40 {
            let image = c(OLD, command, Some(&cut.to_string()), &setup);
            let mut dev = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
            let state = lifecycle::mount(&mut dev, options(OLD), &mut [0; 128], &mut [0; 128])
                .unwrap()
                .global_state;
            if if is_move {
                state.has_move()
            } else {
                state.orphan_count() != 0
            } {
                fixture = Some(image);
                break;
            }
        }
        let image = fixture.expect("C produced no pending v2.0 state");
        let expected = repaired_v20(&image);
        let expected_dst = c(OLD, "exists", Some("/dst"), &expected);
        let repair = |device: &mut CutDevice| {
            if is_move {
                recovery::recover_move(device, options(OLD), &mut [0; 128], &mut [0; 128])
            } else {
                recovery::recover_orphans(device, options(OLD), &mut [0; 128], &mut [0; 128])
            }
        };
        let mut complete = cut_device(&image, usize::MAX, 0);
        repair(&mut complete).unwrap();
        assert!(complete.calls > 0);
        for mode in 0..3 {
            for cut in 0..complete.calls {
                let mut failed = cut_device(&image, cut, mode);
                assert_eq!(
                    repair(&mut failed),
                    Err(Error::Io),
                    "{command} cut {cut} mode {mode}"
                );
                let c_repaired = repaired_v20(&failed.image);
                assert_eq!(c(OLD, "exists", Some("/dst"), &c_repaired), expected_dst);
                let mut retry = MemoryBlockDevice::from_bytes(CONFIG, &failed.image).unwrap();
                admin::mkconsistent(&mut retry, options(OLD), &mut [0; 128], &mut [0; 128])
                    .unwrap();
                assert_eq!(
                    lifecycle::mount(&mut retry, options(OLD), &mut [0; 128], &mut [0; 128])
                        .unwrap()
                        .global_state,
                    GlobalState::default()
                );
                assert_eq!(
                    c(OLD, "exists", Some("/dst"), retry.as_bytes()),
                    expected_dst
                );
                assert_eq!(
                    c(
                        OLD,
                        "read",
                        Some(if is_move { "/dst/file" } else { "/src/file" }),
                        retry.as_bytes()
                    ),
                    b"move data"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires LFS_C_MULTIVERSION_ORACLE compiled with LFS_MULTIVERSION"]
fn v20_rejects_partially_programmed_tail_even_after_erased_prefix() {
    let mut image = c(OLD, "format", None, &[]);
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let root = lifecycle::mount(&mut device, options(OLD), &mut [0; 128], &mut [0; 128])
        .unwrap()
        .root;
    assert!(root.erased);
    image[root.pair[0] as usize * 512 + root.offset + 128] = 0;
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    let mounted =
        lifecycle::mount(&mut device, options(OLD), &mut [0; 128], &mut [0; 128]).unwrap();
    let root = mounted.root;
    assert!(!root.erased);
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY).unwrap();
    File::create(
        &mut io,
        &mut Cache::new(&mut [0; 128]),
        &mut Cache::new(&mut [0; 128]),
        &root,
        b"safe",
        b"data",
        &mut [0; 128],
        FileConfig {
            disk_version: OLD,
            file_max: i32::MAX as u32,
            name_max: 255,
            inline_max: 64,
            metadata_max: None,
            block_cycles: -1,
        },
        0,
        || Err(Error::NoSpace),
    )
    .unwrap();
    assert_eq!(c(OLD, "read", Some("safe"), device.as_bytes()), b"data");
}

fn old_file_config() -> FileConfig {
    FileConfig {
        disk_version: OLD,
        file_max: i32::MAX as u32,
        name_max: 255,
        inline_max: 64,
        metadata_max: None,
        block_cycles: -1,
    }
}

fn v20_drop_shared_tail<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut rc = Cache::new(&mut read);
    let mut pc = Cache::new(&mut prog);
    let mut io = BlockIo::new(device, GEOMETRY)?;
    let root = metadata::fetch(&mut io, &mut rc, [0, 1], OLD, &mut 0)?;
    drop_empty_segment(
        &mut io,
        &mut pc,
        &mut rc,
        &root,
        GlobalState::default(),
        old_file_config(),
        0,
    )?;
    Ok(())
}

#[test]
#[ignore = "requires LFS_C_MULTIVERSION_ORACLE compiled with LFS_MULTIVERSION"]
fn v20_drop_transfers_cancelled_shares_across_all_cuts() {
    let mut image = c(OLD, "format", None, &[]);
    for (name, data) in [("alpha", b"first".as_slice()), ("zulu", b"last".as_slice())] {
        let mut input = image;
        input.extend_from_slice(data);
        image = c(OLD, "write", Some(name), &input);
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &image).unwrap();
    {
        let mut read = [0; 128];
        let mut prog = [0; 128];
        let mut rc = Cache::new(&mut read);
        let mut pc = Cache::new(&mut prog);
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let root = metadata::fetch(&mut io, &mut rc, [0, 1], OLD, &mut 0).unwrap();
        let (root, tail) = split_directory(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            GlobalState::default(),
            2,
            [32, 33],
            old_file_config(),
            0,
        )
        .unwrap();
        let file = File::open(&mut io, &mut rc, &tail, None, 0).unwrap();
        let tail = file
            .remove(
                &mut io,
                &mut pc,
                &mut rc,
                &tail,
                old_file_config(),
                0,
                || Err(Error::NoSpace),
            )
            .unwrap();
        let share = GlobalState {
            tag: 0,
            pair: [0x1234, 0x5678],
        };
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &root,
            None,
            None,
            share,
            old_file_config(),
            0,
        )
        .unwrap();
        commit_tail_and_state(
            &mut io,
            &mut pc,
            &mut rc,
            &tail,
            None,
            None,
            share,
            old_file_config(),
            0,
        )
        .unwrap();
    }
    let image = device.as_bytes().to_vec();
    let mut complete = cut_device(&image, usize::MAX, 0);
    v20_drop_shared_tail(&mut complete).unwrap();
    assert!(complete.calls > 0);
    for mode in 0..3 {
        for cut in 0..complete.calls {
            let mut failed = cut_device(&image, cut, mode);
            assert_eq!(v20_drop_shared_tail(&mut failed), Err(Error::Io));
            let mut device = MemoryBlockDevice::from_bytes(CONFIG, &failed.image).unwrap();
            let state = lifecycle::mount(&mut device, options(OLD), &mut [0; 128], &mut [0; 128])
                .unwrap()
                .global_state;
            assert_eq!(state, GlobalState::default());
            assert_eq!(c(OLD, "read", Some("alpha"), &failed.image), b"first");
        }
    }
    let mut device = MemoryBlockDevice::from_bytes(CONFIG, &complete.image).unwrap();
    let mounted =
        lifecycle::mount(&mut device, options(OLD), &mut [0; 128], &mut [0; 128]).unwrap();
    assert_eq!(mounted.global_state, GlobalState::default());
    assert!(!mounted.root.split);
    assert_eq!(c(OLD, "read", Some("alpha"), &complete.image), b"first");
}

fn v20_mkdir<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let mounted = lifecycle::mount(device, options(OLD), &mut [0; 128], &mut [0; 128])?;
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: OLD,
        global: Some(mounted.global_state),
    };
    let mut seed = mounted.seed;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY)?;
    let mut read = [0; 128];
    let mut prog = [0; 128];
    let mut bitmap = [0; 8];
    let mut lookahead = Lookahead::new(64, 0, &mut bitmap)?;
    mutation::mkdir(
        &ns,
        &mut io,
        &mut Cache::new(&mut prog),
        &mut Cache::new(&mut read),
        b"/new",
        old_file_config(),
        &mut seed,
        LookaheadAllocator::new(&mut lookahead, FilesystemTraversal::new(OLD)),
    )?;
    Ok(())
}

fn v20_remove<D: BlockDevice>(device: &mut D) -> littlefs_rust::Result<()> {
    let mounted = lifecycle::mount(device, options(OLD), &mut [0; 128], &mut [0; 128])?;
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: OLD,
        global: Some(mounted.global_state),
    };
    let mut seed = mounted.seed;
    let mut io = BlockIo::new(mounted.unmount(), GEOMETRY)?;
    mutation::remove(
        &ns,
        &mut io,
        &mut Cache::new(&mut [0; 128]),
        &mut Cache::new(&mut [0; 128]),
        b"/dst",
        old_file_config(),
        &mut seed,
        || Err(Error::NoSpace),
    )?;
    Ok(())
}

#[test]
#[ignore = "requires LFS_C_MULTIVERSION_ORACLE compiled with LFS_MULTIVERSION"]
fn v20_mkdir_and_remove_survive_cuts() {
    let formatted = c(OLD, "format", None, &[]);
    let setup = c(OLD, "move-setup", Some("-1"), &formatted);
    for (image, path, operation) in [
        (
            &formatted,
            "/new",
            v20_mkdir::<CutDevice> as fn(&mut CutDevice) -> littlefs_rust::Result<()>,
        ),
        (&setup, "/dst", v20_remove::<CutDevice>),
    ] {
        let mut complete = cut_device(image, usize::MAX, 0);
        operation(&mut complete).unwrap();
        assert!(complete.calls > 0);
        assert_eq!(
            c(OLD, "exists", Some(path), &complete.image)[0] != 0,
            path == "/new"
        );
        for mode in 0..3 {
            for cut in 0..complete.calls {
                let mut failed = cut_device(image, cut, mode);
                assert_eq!(
                    operation(&mut failed),
                    Err(Error::Io),
                    "{path}, cut {cut}, mode {mode}"
                );
                let c_repaired = repaired_v20(&failed.image);
                let c_exists = c(OLD, "exists", Some(path), &c_repaired);
                let mut retry = MemoryBlockDevice::from_bytes(CONFIG, &failed.image).unwrap();
                admin::mkconsistent(&mut retry, options(OLD), &mut [0; 128], &mut [0; 128])
                    .unwrap();
                assert_eq!(c(OLD, "exists", Some(path), retry.as_bytes()), c_exists);
                if path == "/dst" {
                    assert_eq!(
                        c(OLD, "read", Some("/src/file"), retry.as_bytes()),
                        b"move data"
                    );
                }
            }
        }
    }
}
