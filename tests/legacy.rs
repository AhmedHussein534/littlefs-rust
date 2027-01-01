use littlefs_rust::{
    BlockDevice, Config, Error, SliceBlockDevice,
    c_port::{BlockIo, Cache, Geometry, legacy},
};

const CFG: Config = Config {
    block_size: 512,
    block_count: 16,
};
const GEOMETRY: Geometry = Geometry {
    read_size: 16,
    prog_size: 16,
    cache_size: 64,
};

#[test]
fn inspects_upstream_v1_fixture_without_allocating_or_writing() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    let original = image;
    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
    let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
    let mut cache_data = [0; 64];
    let mut cache = Cache::new(&mut cache_data);
    let sb = legacy::mount(&mut io, &mut cache).unwrap();
    assert_eq!(sb.root, [3, 2]);
    assert_eq!(
        (sb.version, sb.block_size, sb.block_count),
        (0x10001, 512, 16)
    );
    let root = legacy::fetch(&mut io, &mut cache, sb.root).unwrap();
    assert_eq!(root.pair, [2, 3]);
    let dir = legacy::entry(&mut io, &mut cache, &root, 16)
        .unwrap()
        .unwrap();
    let mut name = [0; 5];
    assert_eq!(
        legacy::read_name(&mut io, &mut cache, &root, &dir, &mut name).unwrap(),
        3
    );
    assert_eq!((dir.kind, &name[..3]), (0x22, &b"dir"[..]));
    let file = legacy::entry(&mut io, &mut cache, &root, dir.next_offset)
        .unwrap()
        .unwrap();
    assert_eq!(file.kind, 0x11);
    assert_eq!(file.words[1], 7);
    assert_eq!(
        legacy::read_name(&mut io, &mut cache, &root, &file, &mut name).unwrap(),
        5
    );
    assert_eq!(&name, b"alpha");
    assert_eq!(
        legacy::read_name(&mut io, &mut cache, &root, &file, &mut [0; 4]),
        Err(Error::NoMemory)
    );
    let large = legacy::entry(&mut io, &mut cache, &root, file.next_offset)
        .unwrap()
        .unwrap();
    assert_eq!(large.words[1], 2000);
    assert!(
        legacy::entry(&mut io, &mut cache, &root, large.next_offset)
            .unwrap()
            .is_none()
    );
    let nested = legacy::fetch(&mut io, &mut cache, dir.words).unwrap();
    let entry = legacy::entry(&mut io, &mut cache, &nested, 16)
        .unwrap()
        .unwrap();
    let mut name = [0; 6];
    legacy::read_name(&mut io, &mut cache, &nested, &entry, &mut name).unwrap();
    assert_eq!((&name, entry.words[1]), (b"nested", 6));
    assert_eq!(dev.as_bytes(), original);
}

#[test]
fn reads_v1_ctz_files_and_enforces_filesystem_bounds() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    let original = image;
    with_io(&mut image, |io, cache| {
        let sb = legacy::mount(io, cache).unwrap();
        let root = legacy::fetch(io, cache, sb.root).unwrap();
        let dir = legacy::entry(io, cache, &root, 16).unwrap().unwrap();
        let alpha = legacy::entry(io, cache, &root, dir.next_offset)
            .unwrap()
            .unwrap();
        let large = legacy::entry(io, cache, &root, alpha.next_offset)
            .unwrap()
            .unwrap();
        let mut data = [0; 2100];
        assert_eq!(
            legacy::read_file(io, cache, &sb, &alpha, 0, &mut data),
            Ok(7)
        );
        assert_eq!(&data[..7], b"v1-data");
        assert_eq!(
            legacy::read_file(io, cache, &sb, &large, 0, &mut data),
            Ok(2000)
        );
        for (i, &byte) in data[..2000].iter().enumerate() {
            assert_eq!(
                byte,
                (i as u8).wrapping_mul(37).wrapping_add(11),
                "byte {i}"
            );
        }
        for offset in [0u32, 1, 503, 504, 507, 508, 511, 512, 999, 1999, 2000, 2001] {
            let mut out = [0; 33];
            let n = legacy::read_file(io, cache, &sb, &large, offset, &mut out).unwrap();
            let expected = 2000usize.saturating_sub(offset as usize).min(out.len());
            assert_eq!(n, expected);
            for (i, &byte) in out[..n].iter().enumerate() {
                assert_eq!(
                    byte,
                    (offset as u8)
                        .wrapping_add(i as u8)
                        .wrapping_mul(37)
                        .wrapping_add(11)
                );
            }
        }
        let mut invalid = large;
        invalid.words[0] = sb.block_count;
        assert_eq!(
            legacy::read_file(io, cache, &sb, &invalid, 0, &mut data),
            Err(Error::Corrupt)
        );
        let mut smaller = sb;
        smaller.block_count = 11;
        assert_eq!(
            legacy::read_file(io, cache, &smaller, &large, 0, &mut data),
            Err(Error::Corrupt)
        );
        invalid = alpha;
        invalid.kind |= 0x80;
        assert_eq!(
            legacy::read_file(io, cache, &sb, &invalid, 0, &mut data),
            Err(Error::Unsupported)
        );
        assert_eq!(
            legacy::read_file(io, cache, &sb, &dir, 0, &mut data),
            Err(Error::Invalid)
        );
    });
    assert_eq!(image, original);
}

fn set_pending_alpha(image: &mut [u8]) {
    image[2 * 512 + 31] |= 0x80;
    rewrite_crc(image, 2);
}

fn set_nested_duplicate(image: &mut [u8]) {
    image[5 * 512 + 20..5 * 512 + 24].copy_from_slice(&6u32.to_le_bytes());
    image[5 * 512 + 24..5 * 512 + 28].copy_from_slice(&7u32.to_le_bytes());
    rewrite_crc(image, 5);
}

#[test]
fn pending_move_visibility_matches_duplicate_and_fails_closed_on_cycles() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    set_pending_alpha(&mut image);
    let visibility = |io: &mut BlockIo<'_, SliceBlockDevice<'_>>, cache: &mut Cache<'_>| {
        let sb = legacy::mount(io, cache).unwrap();
        let root = legacy::fetch(io, cache, sb.root).unwrap();
        let dir = legacy::entry(io, cache, &root, 16).unwrap().unwrap();
        let alpha = legacy::entry(io, cache, &root, dir.next_offset)
            .unwrap()
            .unwrap();
        legacy::entry_visible(io, cache, &sb, &alpha)
    };
    assert_eq!(with_io(&mut image, visibility), Ok(true));
    set_nested_duplicate(&mut image);
    assert_eq!(with_io(&mut image, visibility), Ok(false));
    image[5 * 512 + 16] |= 0x80;
    rewrite_crc(&mut image, 5);
    assert_eq!(with_io(&mut image, visibility), Ok(true));
    image[2 * 512 + 8..2 * 512 + 12].copy_from_slice(&3u32.to_le_bytes());
    image[2 * 512 + 12..2 * 512 + 16].copy_from_slice(&2u32.to_le_bytes());
    rewrite_crc(&mut image, 2);
    assert_eq!(with_io(&mut image, visibility), Err(Error::Corrupt));
}

#[test]
fn corrupt_member_is_skipped_but_io_errors_are_not() {
    struct Fault<'a> {
        device: SliceBlockDevice<'a>,
        error: Error,
    }
    impl BlockDevice for Fault<'_> {
        fn config(&self) -> Config {
            CFG
        }
        fn read(&self, block: u32, offset: usize, out: &mut [u8]) -> Result<(), Error> {
            if block == 2 {
                return Err(self.error.clone());
            }
            self.device.read(block, offset, out)
        }
        fn prog(&mut self, _: u32, _: usize, _: &[u8]) -> Result<(), Error> {
            panic!("legacy reader must not write")
        }
        fn erase(&mut self, _: u32) -> Result<(), Error> {
            panic!("legacy reader must not erase")
        }
    }
    for error in [Error::Corrupt, Error::Io] {
        let mut image = *include_bytes!("c_v1_7_2.img");
        let device = SliceBlockDevice::new(CFG, &mut image).unwrap();
        let mut device = Fault {
            device,
            error: error.clone(),
        };
        let mut io = BlockIo::new(&mut device, GEOMETRY).unwrap();
        let mut buf = [0; 64];
        let result = legacy::fetch(&mut io, &mut Cache::new(&mut buf), [2, 3]);
        if error == Error::Corrupt {
            assert_eq!(result.unwrap().pair, [3, 2]);
        } else {
            assert_eq!(result, Err(Error::Io));
        }
    }
}

fn rewrite_crc(image: &mut [u8], block: usize) {
    let start = block * 512;
    let size =
        u32::from_le_bytes(image[start + 4..start + 8].try_into().unwrap()) as usize & 0x7fff_ffff;
    let mut crc = u32::MAX;
    for &byte in &image[start..start + size - 4] {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    image[start + size - 4..start + size].copy_from_slice(&crc.to_le_bytes());
}

fn with_io<R>(
    image: &mut [u8],
    f: impl FnOnce(&mut BlockIo<'_, SliceBlockDevice<'_>>, &mut Cache<'_>) -> R,
) -> R {
    let mut dev = SliceBlockDevice::new(CFG, image).unwrap();
    let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
    let mut buf = [0; 64];
    f(&mut io, &mut Cache::new(&mut buf))
}

#[test]
fn pair_revisions_wrap_ties_and_crc_fallback() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    image[2 * 512..2 * 512 + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    image[3 * 512..3 * 512 + 4].copy_from_slice(&0u32.to_le_bytes());
    rewrite_crc(&mut image, 2);
    rewrite_crc(&mut image, 3);
    with_io(&mut image, |io, cache| {
        assert_eq!(legacy::fetch(io, cache, [2, 3]).unwrap().pair, [3, 2]);
    });
    image[2 * 512..2 * 512 + 4].copy_from_slice(&0u32.to_le_bytes());
    rewrite_crc(&mut image, 2);
    with_io(&mut image, |io, cache| {
        assert_eq!(legacy::fetch(io, cache, [2, 3]).unwrap().pair, [3, 2]);
    });
    image[3 * 512 + 16] ^= 1;
    with_io(&mut image, |io, cache| {
        assert_eq!(legacy::fetch(io, cache, [2, 3]).unwrap().pair, [2, 3]);
        assert_eq!(legacy::fetch(io, cache, [2, 2]), Err(Error::Corrupt));
    });
}

#[test]
fn malformed_entry_lengths_and_oversized_superblock_fail_closed() {
    let mut image = *include_bytes!("c_v1_7_2.img");
    image[2 * 512 + 17] = 255;
    rewrite_crc(&mut image, 2);
    with_io(&mut image, |io, cache| {
        let dir = legacy::fetch(io, cache, [3, 2]).unwrap();
        assert_eq!(legacy::entry(io, cache, &dir, 16), Err(Error::Corrupt));
        assert_eq!(
            legacy::entry(io, cache, &dir, usize::MAX),
            Err(Error::Corrupt)
        );
    });
    image[16 + 16..16 + 20].copy_from_slice(&17u32.to_le_bytes());
    rewrite_crc(&mut image, 0);
    with_io(&mut image, |io, cache| {
        assert_eq!(legacy::mount(io, cache), Err(Error::InvalidConfig));
    });
}

#[cfg(feature = "c-oracle")]
#[test]
#[ignore = "requires LFS_C_V1_READER compiled from tests/c_v1_reader.c"]
fn v1_metadata_matches_v29_migration_reader() {
    use std::{
        fmt::Write as _,
        io::Write as _,
        process::{Command, Stdio},
    };

    let exe = std::env::var_os("LFS_C_V1_READER").expect("set LFS_C_V1_READER");
    let original = *include_bytes!("c_v1_7_2.img");
    let mut fallback = original;
    fallback[2 * 512 + 16] ^= 1;
    let mut wrap = original;
    wrap[2 * 512..2 * 512 + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    wrap[3 * 512..3 * 512 + 4].copy_from_slice(&0u32.to_le_bytes());
    rewrite_crc(&mut wrap, 2);
    rewrite_crc(&mut wrap, 3);
    for (mut image, pair) in [
        (original, [0, 1]),
        (original, [3, 2]),
        (original, [5, 4]),
        (fallback, [3, 2]),
        (wrap, [2, 3]),
    ] {
        let mut child = Command::new(&exe)
            .arg(pair[0].to_string())
            .arg(pair[1].to_string())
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
        let rust = with_io(&mut image, |io, cache| {
            legacy::mount(io, cache).unwrap();
            let dir = legacy::fetch(io, cache, pair).unwrap();
            let mut out = format!(
                "{} {} {} {} {} {} {}\n",
                dir.pair[0],
                dir.pair[1],
                dir.revision,
                dir.size,
                u8::from(dir.split),
                dir.tail[0],
                dir.tail[1]
            );
            let mut offset = 16;
            while let Some(entry) = legacy::entry(io, cache, &dir, offset).unwrap() {
                let mut name = [0; 255];
                let n = legacy::read_name(io, cache, &dir, &entry, &mut name).unwrap();
                writeln!(
                    out,
                    "{} {} {} {} {} {} {}",
                    entry.kind,
                    entry.extra_len,
                    entry.attr_len,
                    entry.name_len,
                    entry.words[0],
                    entry.words[1],
                    std::str::from_utf8(&name[..n]).unwrap()
                )
                .unwrap();
                offset = entry.next_offset;
            }
            out
        });
        assert_eq!(
            rust.lines().collect::<Vec<_>>(),
            c.lines().collect::<Vec<_>>(),
            "pair {pair:?}"
        );
    }
}

#[cfg(feature = "c-oracle")]
#[test]
#[ignore = "requires LFS_C_V1_READER compiled from tests/c_v1_reader.c"]
fn v1_pending_moves_match_v29_migration_reader() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let exe = std::env::var_os("LFS_C_V1_READER").expect("set LFS_C_V1_READER");
    let mut image = *include_bytes!("c_v1_7_2.img");
    set_pending_alpha(&mut image);
    for duplicate in [false, true] {
        if duplicate {
            set_nested_duplicate(&mut image);
        }
        let mut child = Command::new(&exe)
            .args(["move", "6", "7"])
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
        let c_moved: u32 = std::str::from_utf8(&output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let visible = with_io(&mut image, |io, cache| {
            let sb = legacy::mount(io, cache).unwrap();
            let dir = legacy::fetch(io, cache, sb.root).unwrap();
            let first = legacy::entry(io, cache, &dir, 16).unwrap().unwrap();
            let candidate = legacy::entry(io, cache, &dir, first.next_offset)
                .unwrap()
                .unwrap();
            legacy::entry_visible(io, cache, &sb, &candidate).unwrap()
        });
        assert_eq!(!visible, c_moved != 0);
    }
}

#[cfg(feature = "c-oracle")]
#[test]
#[ignore = "requires LFS_C_V1_DATA compiled from tests/c_v1_data.c"]
fn v1_file_reads_match_upstream_v1() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let exe = std::env::var_os("LFS_C_V1_DATA").expect("set LFS_C_V1_DATA");
    let original = *include_bytes!("c_v1_7_2.img");
    for (path, offset, count) in [
        ("alpha", 0u32, 32usize),
        ("dir/nested", 2, 10),
        ("large", 0, 2000),
        ("large", 503, 33),
        ("large", 507, 33),
        ("large", 511, 33),
        ("large", 999, 513),
        ("large", 1999, 33),
        ("large", 2001, 4),
    ] {
        let mut child = Command::new(&exe)
            .arg(path)
            .arg(offset.to_string())
            .arg(count.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&original).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut image = original;
        let rust = with_io(&mut image, |io, cache| {
            let sb = legacy::mount(io, cache).unwrap();
            let root = legacy::fetch(io, cache, sb.root).unwrap();
            let dir = legacy::entry(io, cache, &root, 16).unwrap().unwrap();
            let alpha = legacy::entry(io, cache, &root, dir.next_offset)
                .unwrap()
                .unwrap();
            let file = match path {
                "alpha" => alpha,
                "large" => legacy::entry(io, cache, &root, alpha.next_offset)
                    .unwrap()
                    .unwrap(),
                _ => {
                    let nested = legacy::fetch(io, cache, dir.words).unwrap();
                    legacy::entry(io, cache, &nested, 16).unwrap().unwrap()
                }
            };
            let mut out = vec![0; count];
            let n = legacy::read_file(io, cache, &sb, &file, offset, &mut out).unwrap();
            out.truncate(n);
            out
        });
        assert_eq!(rust, output.stdout, "{path} at {offset}");
    }
}
