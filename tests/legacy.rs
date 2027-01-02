#[cfg(any(feature = "std", not(feature = "no-alloc")))]
mod migration_tests {
    use super::*;
    use littlefs_rust::c_port::{
        config,
        lifecycle::{self, Limits, Options},
        migration,
    };
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    fn migrate<D: BlockDevice>(
        device: &mut D,
        options: Options,
        read: &mut [u8],
        prog: &mut [u8],
    ) -> littlefs_rust::Result<()> {
        if std::env::var_os("LFS_TEST_NOALLOC_MIGRATION").is_none() {
            return migration::migrate(device, options, read, prog);
        }
        use littlefs_rust::c_port::migration_no_alloc::{
            self, DirectorySlot, EntrySlot, Scratch, SegmentSlot,
        };
        let mut blocks = [0; 32];
        let mut chain = [0; 32];
        let mut parents = [0; 32];
        let mut directories = [DirectorySlot::empty(); 32];
        let mut entries = [EntrySlot::empty(); 128];
        let mut segments = [SegmentSlot::empty(); 32];
        let mut scratch = Scratch {
            blocks: &mut blocks,
            chain: &mut chain,
            parents: &mut parents,
            directories: &mut directories,
            entries: &mut entries,
            segments: &mut segments,
        };
        migration_no_alloc::migrate(device, options, read, prog, &mut scratch)
    }

    fn options() -> Options {
        Options {
            geometry: GEOMETRY,
            disk_version: 0,
            limits: Limits::default(),
        }
    }
    fn managed_options() -> config::Options {
        config::Options {
            geometry: GEOMETRY,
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
    fn verify_v2(image: &mut [u8]) {
        let cfg = Config {
            block_size: 512,
            block_count: image.len() / 512,
        };
        let mut dev = SliceBlockDevice::new(cfg, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        for (path, expected) in [
            (b"alpha".as_slice(), b"v1-data".to_vec()),
            (b"dir/nested".as_slice(), b"nested".to_vec()),
            (
                b"large".as_slice(),
                (0..2000)
                    .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                    .collect(),
            ),
        ] {
            let mut file = fs.open_file(path).unwrap();
            let mut actual = vec![0; expected.len() + 1];
            let n = file.read(&mut actual).unwrap();
            assert_eq!(n, expected.len());
            assert_eq!(&actual[..n], expected);
        }
    }
    fn verify_v1(image: &mut [u8]) {
        with_io(image, |io, cache| {
            let sb = legacy::mount(io, cache).unwrap();
            let root = legacy::fetch(io, cache, sb.root).unwrap();
            let dir = legacy::entry(io, cache, &root, 16).unwrap().unwrap();
            let alpha = legacy::entry(io, cache, &root, dir.next_offset)
                .unwrap()
                .unwrap();
            let large = legacy::entry(io, cache, &root, alpha.next_offset)
                .unwrap()
                .unwrap();
            let nested_dir = legacy::fetch(io, cache, dir.words).unwrap();
            let nested = legacy::entry(io, cache, &nested_dir, 16).unwrap().unwrap();
            for (file, expected) in [
                (alpha, b"v1-data".to_vec()),
                (nested, b"nested".to_vec()),
                (
                    large,
                    (0..2000)
                        .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                        .collect(),
                ),
            ] {
                let mut actual = vec![0; expected.len() + 1];
                let n = legacy::read_file(io, cache, &sb, &file, 0, &mut actual).unwrap();
                assert_eq!(&actual[..n], expected);
            }
        });
    }
    fn oracle_result(image: &[u8], command: &str) -> Option<std::process::Output> {
        let path = std::env::var_os("LFS_C_V1_MIGRATION_ORACLE")?;
        let mut child = Command::new(path)
            .arg(command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(image).unwrap();
        Some(child.wait_with_output().unwrap())
    }
    fn oracle(image: &[u8], command: &str) -> Option<Vec<u8>> {
        let output = oracle_result(image, command)?;
        assert!(
            output.status.success(),
            "C oracle {command}: {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Some(output.stdout)
    }
    #[test]
    fn migration_interoperates_with_c() {
        let mut image = *include_bytes!("c_v1_7_2.img");
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_v2(&mut image);
        assert!(with_io(&mut image, |io, cache| legacy::mount(io, cache)).is_err());
        if oracle(&image, "check").is_some() {
            let mut migrated = oracle(include_bytes!("c_v1_7_2.img"), "migrate").unwrap();
            verify_v2(&mut migrated);
            oracle(&migrated, "check").unwrap();
        }
    }
    struct Fault<'a> {
        image: &'a mut [u8],
        call: usize,
        fail: usize,
        mode: u8,
    }
    impl BlockDevice for Fault<'_> {
        fn config(&self) -> Config {
            Config {
                block_size: 512,
                block_count: self.image.len() / 512,
            }
        }
        fn read(&self, b: u32, o: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            let start = b as usize * 512 + o;
            out.copy_from_slice(&self.image[start..start + out.len()]);
            Ok(())
        }
        fn prog(&mut self, b: u32, o: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            let fail = self.call == self.fail;
            self.call += 1;
            let count = if fail {
                match self.mode {
                    0 => 0,
                    1 => data.len() / 2,
                    _ => data.len(),
                }
            } else {
                data.len()
            };
            let start = b as usize * 512 + o;
            for i in 0..count {
                self.image[start + i] &= data[i];
            }
            if fail { Err(Error::Io) } else { Ok(()) }
        }
        fn erase(&mut self, b: u32) -> littlefs_rust::Result<()> {
            let fail = self.call == self.fail;
            self.call += 1;
            let count = if fail {
                match self.mode {
                    0 => 0,
                    1 => 256,
                    _ => 512,
                }
            } else {
                512
            };
            let start = b as usize * 512;
            self.image[start..start + count].fill(0xff);
            if fail { Err(Error::Io) } else { Ok(()) }
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            let fail = self.call == self.fail;
            self.call += 1;
            if fail {
                return Err(Error::Io);
            }
            Ok(())
        }
    }
    #[test]
    fn every_write_interruption_keeps_v1_or_v2_readable_and_retryable() {
        let mut baseline = *include_bytes!("c_v1_7_2.img");
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = *include_bytes!("c_v1_7_2.img");
                let mut dev = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err(),
                    "cut {cut}"
                );
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                let v2 = lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_ok();
                if v2 {
                    verify_v2(&mut image);
                    oracle(&image, "check");
                } else {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                    verify_v2(&mut image);
                }
            }
        }
    }
    #[test]
    fn resolves_pending_moves_like_c() {
        for duplicate in [false, true] {
            let mut image = *include_bytes!("c_v1_7_2.img");
            set_pending_alpha(&mut image);
            if duplicate {
                set_nested_duplicate(&mut image);
            }
            let input = image;
            let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
            let command = if duplicate { "check-move" } else { "check" };
            if duplicate {
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                let mut read = [0; 64];
                let mut prog = [0; 64];
                let mut look = [0; 8];
                let mut fs = lifecycle::mount_managed(
                    &mut dev,
                    managed_options(),
                    &mut read,
                    &mut prog,
                    &mut look,
                )
                .unwrap();
                assert!(matches!(fs.stat(b"alpha"), Err(Error::NotFound)));
                let mut file = fs.open_file(b"dir/nested").unwrap();
                let mut data = [0; 16];
                let n = file.read(&mut data).unwrap();
                assert_eq!(&data[..n], b"v1-data");
            } else {
                verify_v2(&mut image);
            }
            if oracle(&image, command).is_some() {
                let migrated = oracle(&input, "migrate").unwrap();
                oracle(&migrated, command).unwrap();
            }
        }
    }
    #[test]
    fn rejects_inconsistent_ctz_before_writes() {
        let mut corrupt = *include_bytes!("c_v1_7_2.img");
        corrupt[10 * 512 + 4..10 * 512 + 8].copy_from_slice(&12u32.to_le_bytes());
        let original = corrupt;
        let mut dev = SliceBlockDevice::new(CFG, &mut corrupt).unwrap();
        assert_eq!(
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
            Err(Error::Corrupt)
        );
        assert_eq!(corrupt, original);
    }
    fn verify_shared_v2(image: &mut [u8], large: bool) {
        let mut dev = SliceBlockDevice::new(CFG, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        let mut file = fs.open_file(b"dir/nested").unwrap();
        let mut data = [0; 2001];
        let n = file.read(&mut data).unwrap();
        if large {
            assert_eq!(n, 2000);
            for (i, &byte) in data[..n].iter().enumerate() {
                assert_eq!(byte, (i as u8).wrapping_mul(37).wrapping_add(11));
            }
        } else {
            assert_eq!(&data[..n], b"v1-data");
        }
    }

    #[test]
    fn shared_ctz_chains_match_c_and_survive_interruption() {
        for large in [false, true] {
            let mut input = *include_bytes!("c_v1_7_2.img");
            set_nested_duplicate(&mut input);
            if large {
                input[5 * 512 + 20..5 * 512 + 24].copy_from_slice(&11u32.to_le_bytes());
                input[5 * 512 + 24..5 * 512 + 28].copy_from_slice(&2000u32.to_le_bytes());
                rewrite_crc(&mut input, 5);
            }
            let mut image = input;
            let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
            verify_shared_v2(&mut image, large);
            let command = if large {
                "check-shared-large"
            } else {
                "check-shared"
            };
            if oracle(&image, command).is_some() {
                let mut c_image = oracle(&input, "migrate").unwrap();
                verify_shared_v2(&mut c_image, large);
                oracle(&c_image, command).unwrap();
            }
            let mut baseline = input;
            let mut complete = Fault {
                image: &mut baseline,
                call: 0,
                fail: usize::MAX,
                mode: 0,
            };
            migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
            let calls = complete.call;
            for mode in 0..3 {
                for cut in 0..calls {
                    let mut image = input;
                    let mut fault = Fault {
                        image: &mut image,
                        call: 0,
                        fail: cut,
                        mode,
                    };
                    assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                        with_io(&mut image, |io, cache| {
                            let sb = legacy::mount(io, cache).unwrap();
                            let root = legacy::fetch(io, cache, sb.root).unwrap();
                            let entry = legacy::entry(io, cache, &root, 16).unwrap().unwrap();
                            let dir = legacy::fetch(io, cache, entry.words).unwrap();
                            let file = legacy::entry(io, cache, &dir, 16).unwrap().unwrap();
                            let mut data = [0; 2000];
                            let n = legacy::read_file(io, cache, &sb, &file, 0, &mut data).unwrap();
                            assert_eq!(n, if large { 2000 } else { 7 });
                            if large {
                                for (i, &byte) in data[..n].iter().enumerate() {
                                    assert_eq!(byte, (i as u8).wrapping_mul(37).wrapping_add(11));
                                }
                            } else {
                                assert_eq!(&data[..n], b"v1-data");
                            }
                        });
                        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                    }
                    verify_shared_v2(&mut image, large);
                    oracle(&image, command);
                }
            }
        }
    }

    #[test]
    fn file_blocks_cannot_alias_metadata_or_cycle() {
        for bad in [2u32, 10] {
            let mut image = *include_bytes!("c_v1_7_2.img");
            if bad == 2 {
                image[5 * 512 + 20..5 * 512 + 24].copy_from_slice(&bad.to_le_bytes());
                rewrite_crc(&mut image, 5);
            } else {
                image[10 * 512..10 * 512 + 4].copy_from_slice(&bad.to_le_bytes());
            }
            let original = image;
            let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
            assert_eq!(
                migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
                Err(Error::Corrupt)
            );
            assert_eq!(image, original);
        }
    }

    fn orphan_fixture() -> [u8; 8192] {
        let mut image = *include_bytes!("c_v1_7_2.img");
        image.copy_within(2 * 512 + 31..2 * 512 + 65, 2 * 512 + 16);
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&54u32.to_le_bytes());
        rewrite_crc(&mut image, 2);
        image
    }

    fn verify_orphan(image: &mut [u8]) {
        use littlefs_rust::c_port::{file::File, metadata};
        let mut dev = SliceBlockDevice::new(CFG, image).unwrap();
        let root = lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64])
            .unwrap()
            .root;
        let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
        let mut data = [0; 64];
        let mut cache = Cache::new(&mut data);
        let mut last = root;
        while last.split {
            last = metadata::fetch(
                &mut io,
                &mut cache,
                last.tail,
                lifecycle::DISK_VERSION,
                &mut 0,
            )
            .unwrap();
        }
        let dir = metadata::fetch(
            &mut io,
            &mut cache,
            last.tail,
            lifecycle::DISK_VERSION,
            &mut 0,
        )
        .unwrap();
        let file = File::open(&mut io, &mut cache, &dir, None, 0).unwrap();
        let mut result = [0; 10];
        let n = file
            .read_at(&mut io, &mut cache, &dir, 0, &mut result)
            .unwrap();
        assert_eq!(&result[..n], b"nested");
    }

    /// The state left by `rename("dir", "dir/self")`: an orphan containing itself.
    fn cyclic_orphan_fixture() -> [u8; 8192] {
        let mut image = orphan_fixture();
        let block = 5 * 512;
        let size = u32::from_le_bytes(image[block + 4..block + 8].try_into().unwrap());
        let start = block + size as usize - 4;
        image[start..start + 4].copy_from_slice(&[0x22, 8, 0, 4]);
        image[start + 4..start + 8].copy_from_slice(&5u32.to_le_bytes());
        image[start + 8..start + 12].copy_from_slice(&4u32.to_le_bytes());
        image[start + 12..start + 16].copy_from_slice(b"self");
        image[block + 4..block + 8].copy_from_slice(&(size + 16).to_le_bytes());
        rewrite_crc(&mut image, 5);
        image
    }

    #[test]
    fn orphan_directory_is_preserved_and_matches_c_after_interruptions() {
        check_orphan_migration(orphan_fixture());
    }

    #[test]
    fn cyclic_orphan_directory_is_preserved_and_matches_c_after_interruptions() {
        check_orphan_migration(cyclic_orphan_fixture());
    }

    fn check_orphan_migration(input: [u8; 8192]) {
        let mut image = input;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_orphan(&mut image);
        if oracle(&image, "check-orphan").is_some() {
            let mut c_image = oracle(&input, "migrate").unwrap();
            verify_orphan(&mut c_image);
            oracle(&c_image, "check-orphan").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    with_io(&mut image, |io, cache| {
                        let sb = legacy::mount(io, cache).unwrap();
                        let root = legacy::fetch(io, cache, sb.root).unwrap();
                        let dir = legacy::fetch(io, cache, root.tail).unwrap();
                        let file = legacy::entry(io, cache, &dir, 16).unwrap().unwrap();
                        let mut data = [0; 10];
                        let n = legacy::read_file(io, cache, &sb, &file, 0, &mut data).unwrap();
                        assert_eq!(&data[..n], b"nested");
                    });
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_orphan(&mut image);
                oracle(&image, "check-orphan");
            }
        }
    }

    fn split_fixture() -> [u8; 8192] {
        let mut image = *include_bytes!("c_v1_7_2.img");
        let mut alpha = [0; 17];
        alpha.copy_from_slice(&image[2 * 512 + 31..2 * 512 + 48]);
        let mut tail = [0; 8];
        tail.copy_from_slice(&image[2 * 512 + 8..2 * 512 + 16]);
        image[12 * 512..12 * 512 + 4].copy_from_slice(&1u32.to_le_bytes());
        image[12 * 512 + 4..12 * 512 + 8].copy_from_slice(&37u32.to_le_bytes());
        image[12 * 512 + 8..12 * 512 + 16].copy_from_slice(&tail);
        image[12 * 512 + 16..12 * 512 + 33].copy_from_slice(&alpha);
        rewrite_crc(&mut image, 12);
        image.copy_within(2 * 512 + 48..2 * 512 + 65, 2 * 512 + 31);
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&(0x8000_0000u32 | 52).to_le_bytes());
        image[2 * 512 + 8..2 * 512 + 12].copy_from_slice(&12u32.to_le_bytes());
        image[2 * 512 + 12..2 * 512 + 16].copy_from_slice(&13u32.to_le_bytes());
        rewrite_crc(&mut image, 2);
        image
    }

    #[test]
    fn split_v1_directory_migrates_like_c_and_survives_interruptions() {
        let input = split_fixture();
        let mut image = input;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_v2(&mut image);
        if oracle(&image, "check").is_some() {
            let mut larger = [0xffu8; 32 * 512];
            larger[..input.len()].copy_from_slice(&input);
            for block in 0..2 {
                larger[block * 512 + 32..block * 512 + 36].copy_from_slice(&32u32.to_le_bytes());
                rewrite_crc(&mut larger, block);
            }
            let mut c_image = oracle(&larger, "migrate").unwrap();
            verify_v2(&mut c_image);
            oracle(&c_image, "check").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    with_io(&mut image, |io, cache| {
                        let sb = legacy::mount(io, cache).unwrap();
                        let root = legacy::fetch(io, cache, sb.root).unwrap();
                        assert!(root.split);
                        let continuation = legacy::fetch(io, cache, root.tail).unwrap();
                        let file = legacy::entry(io, cache, &continuation, 16)
                            .unwrap()
                            .unwrap();
                        let mut data = [0; 10];
                        let n = legacy::read_file(io, cache, &sb, &file, 0, &mut data).unwrap();
                        assert_eq!(&data[..n], b"v1-data");
                    });
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_v2(&mut image);
                oracle(&image, "check");
            }
        }
    }

    fn many_fixture() -> [u8; 32 * 512] {
        let mut image = [0xffu8; 32 * 512];
        image[..16 * 512].copy_from_slice(include_bytes!("c_v1_7_2.img"));
        for block in 0..2 {
            image[block * 512 + 32..block * 512 + 36].copy_from_slice(&32u32.to_le_bytes());
            rewrite_crc(&mut image, block);
        }
        let mut offset = 2 * 512 + 65;
        for i in 0..25 {
            image[offset..offset + 4].copy_from_slice(&[0x11, 8, 0, 3]);
            image[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
            image[offset + 8..offset + 12].copy_from_slice(&0u32.to_le_bytes());
            image[offset + 12..offset + 15].copy_from_slice(format!("f{i:02}").as_bytes());
            offset += 15;
        }
        let size = (offset - 2 * 512 + 4) as u32;
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&size.to_le_bytes());
        rewrite_crc(&mut image, 2);
        image
    }

    fn verify_many(image: &mut [u8]) {
        verify_v2(image);
        let cfg = Config {
            block_size: 512,
            block_count: image.len() / 512,
        };
        let mut dev = SliceBlockDevice::new(cfg, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        for i in 0..25 {
            let path = format!("f{i:02}");
            let mut file = fs
                .open_file(path.as_bytes())
                .unwrap_or_else(|error| panic!("{path}: {error:?}"));
            assert_eq!(file.read(&mut [0; 1]), Ok(0));
        }
    }

    #[test]
    fn oversized_directory_splits_for_c_and_survives_interruptions() {
        let input = many_fixture();
        let cfg = Config {
            block_size: 512,
            block_count: 32,
        };
        let mut image = input;
        let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let root = lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64])
            .unwrap()
            .root;
        assert!(root.split);
        verify_many(&mut image);
        if oracle(&image, "check-many").is_some() {
            let mut c_image = oracle(&input, "migrate").unwrap();
            verify_many(&mut c_image);
            oracle(&c_image, "check-many").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
                    let mut data = [0; 64];
                    let mut cache = Cache::new(&mut data);
                    let sb = legacy::mount(&mut io, &mut cache).unwrap();
                    let root = legacy::fetch(&mut io, &mut cache, sb.root).unwrap();
                    let mut offset = 16;
                    let mut count = 0;
                    while let Some(entry) =
                        legacy::entry(&mut io, &mut cache, &root, offset).unwrap()
                    {
                        offset = entry.next_offset;
                        count += 1;
                    }
                    assert_eq!(count, 28);
                    drop(io);
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_many(&mut image);
                oracle(&image, "check-many");
            }
        }
    }

    fn child_many_fixture() -> [u8; 32 * 512] {
        let mut image = many_fixture();
        image[2 * 512..3 * 512].copy_from_slice(&include_bytes!("c_v1_7_2.img")[2 * 512..3 * 512]);
        let mut offset = 5 * 512 + 34;
        for i in 0..25 {
            image[offset..offset + 4].copy_from_slice(&[0x11, 8, 0, 3]);
            image[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
            image[offset + 8..offset + 12].copy_from_slice(&0u32.to_le_bytes());
            image[offset + 12..offset + 15].copy_from_slice(format!("f{i:02}").as_bytes());
            offset += 15;
        }
        image[5 * 512 + 4..5 * 512 + 8]
            .copy_from_slice(&((offset - 5 * 512 + 4) as u32).to_le_bytes());
        rewrite_crc(&mut image, 5);
        image
    }

    fn verify_child_many(image: &mut [u8]) {
        verify_v2(image);
        let cfg = Config {
            block_size: 512,
            block_count: 32,
        };
        let mut dev = SliceBlockDevice::new(cfg, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        for i in 0..25 {
            let path = format!("dir/f{i:02}");
            let mut file = fs.open_file(path.as_bytes()).unwrap();
            assert_eq!(file.read(&mut [0; 1]), Ok(0));
        }
    }

    #[test]
    fn oversized_child_directory_interoperates_and_survives_interruptions() {
        let input = child_many_fixture();
        let cfg = Config {
            block_size: 512,
            block_count: 32,
        };
        let mut image = input;
        let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_child_many(&mut image);
        if oracle(&image, "check-child-many").is_some() {
            let mut c_image = oracle(&input, "migrate").unwrap();
            verify_child_many(&mut c_image);
            oracle(&c_image, "check-child-many").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
                    let mut buffer = [0; 64];
                    let mut cache = Cache::new(&mut buffer);
                    let sb = legacy::mount(&mut io, &mut cache).unwrap();
                    let root = legacy::fetch(&mut io, &mut cache, sb.root).unwrap();
                    let child = legacy::entry(&mut io, &mut cache, &root, 16)
                        .unwrap()
                        .unwrap();
                    let dir = legacy::fetch(&mut io, &mut cache, child.words).unwrap();
                    let mut offset = 16;
                    let mut count = 0;
                    while let Some(entry) =
                        legacy::entry(&mut io, &mut cache, &dir, offset).unwrap()
                    {
                        offset = entry.next_offset;
                        count += 1;
                    }
                    assert_eq!(count, 26);
                    drop(io);
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_child_many(&mut image);
                oracle(&image, "check-child-many");
            }
        }
    }

    #[test]
    fn oversized_root_uses_legacy_halves_without_free_blocks() {
        let large = many_fixture();
        let mut input = [0u8; 16 * 512];
        input.copy_from_slice(&large[..16 * 512]);
        for block in 0..2 {
            input[block * 512 + 32..block * 512 + 36].copy_from_slice(&12u32.to_le_bytes());
            rewrite_crc(&mut input, block);
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        verify_many(&mut baseline[..12 * 512]);
        oracle(&baseline[..12 * 512], "check-many");
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(
                    Config {
                        block_size: 512,
                        block_count: 12,
                    },
                    &mut image[..12 * 512],
                )
                .unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_many(&mut image[..12 * 512]);
                assert_eq!(&image[12 * 512..], &input[12 * 512..]);
                oracle(&image[..12 * 512], "check-many");
            }
        }
    }

    #[test]
    fn c_migrated_empty_ctz_file_can_be_written() {
        use littlefs_rust::c_port::{
            allocator::{RegisteredTraversalScratch, TraversalPair},
            file_handle::OpenFlags,
            open_files::{FileSlot, ReservationSlot},
        };
        let Some(mut image) = oracle(&many_fixture(), "migrate") else {
            return;
        };
        let cfg = Config {
            block_size: 512,
            block_count: 32,
        };
        let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut slots = [const { FileSlot::empty() }; 2];
        let mut reservations = [const { ReservationSlot::empty() }; 16];
        let mut mount = lifecycle::mount_managed_writable(
            &mut dev,
            managed_options(),
            &mut read,
            &mut prog,
            &mut look,
            &mut slots,
            &mut reservations,
            88,
        )
        .unwrap();
        let mut cache = [0; 64];
        let mut file = mount
            .open_append_file(b"f00", OpenFlags::RDWR | OpenFlags::APPEND, &mut cache)
            .unwrap();
        let mut reserved = [0; 16];
        let mut bitmap = [0; 8];
        let mut pairs = [TraversalPair::default(); 32];
        let mut scratch = RegisteredTraversalScratch {
            reserved: &mut reserved,
            bitmap: &mut bitmap,
            pairs: &mut pairs,
        };
        assert_eq!(
            mount.write_append_file::<4>(&mut file, b"x", &mut scratch),
            Ok(1)
        );
        mount.close_append_file(&mut file).unwrap();
        assert!(mount.try_unmount().is_ok());
        oracle(&image, "check-many-written").unwrap();
    }

    struct BadBlocks<'a> {
        inner: Fault<'a>,
        mask: u32,
        operation: u8,
    }
    impl BlockDevice for BadBlocks<'_> {
        fn config(&self) -> Config {
            self.inner.config()
        }
        fn read(&self, block: u32, offset: usize, out: &mut [u8]) -> littlefs_rust::Result<()> {
            if self.operation == 2 && self.mask & (1u32 << block) != 0 {
                return Err(Error::Corrupt);
            }
            self.inner.read(block, offset, out)
        }
        fn prog(&mut self, block: u32, offset: usize, data: &[u8]) -> littlefs_rust::Result<()> {
            if self.operation == 1 && self.mask & (1u32 << block) != 0 {
                return Err(Error::Corrupt);
            }
            self.inner.prog(block, offset, data)
        }
        fn erase(&mut self, block: u32) -> littlefs_rust::Result<()> {
            if self.operation == 0 && self.mask & (1u32 << block) != 0 {
                return Err(Error::Corrupt);
            }
            self.inner.erase(block)
        }
        fn sync(&mut self) -> littlefs_rust::Result<()> {
            self.inner.sync()
        }
    }

    #[test]
    fn retries_bad_metadata_blocks_and_preserves_cross_segment_pointers() {
        let input = many_fixture();
        for (operation, mask) in [
            (0, 1 << 12),
            (0, 1 << 13),
            (0, 1 << 14),
            (0, 1 << 15),
            (1, 1 << 12),
            (1, 1 << 14),
            (2, 1 << 13),
            (2, 1 << 15),
            (0, 0xf000),
        ] {
            let mut image = input;
            let mut dev = BadBlocks {
                inner: Fault {
                    image: &mut image,
                    call: 0,
                    fail: usize::MAX,
                    mode: 0,
                },
                mask,
                operation,
            };
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
            verify_many(&mut image);
            oracle(&image, "check-many");
        }
    }

    #[test]
    fn c_migration_bad_block_observations() {
        let input = many_fixture();
        for (command, succeeds) in [
            ("bad-erase-12", false),
            ("bad-program-12", false),
            ("bad-erase-14", true),
            ("bad-program-14", true),
        ] {
            if let Some(output) = oracle_result(&input, command) {
                assert_eq!(
                    output.status.success(),
                    succeeds,
                    "{command}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                if succeeds {
                    let mut image = output.stdout;
                    verify_many(&mut image);
                    oracle(&image, "check-many").unwrap();
                } else {
                    assert_eq!(output.status.code(), Some(4));
                    assert!(String::from_utf8_lossy(&output.stderr).contains("-84"));
                }
            }
        }
    }

    #[test]
    fn bad_block_retry_survives_every_write_interruption() {
        let input = many_fixture();
        let mut baseline = input;
        let mut complete = BadBlocks {
            inner: Fault {
                image: &mut baseline,
                call: 0,
                fail: usize::MAX,
                mode: 0,
            },
            mask: 1 << 14,
            operation: 1,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.inner.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = BadBlocks {
                    inner: Fault {
                        image: &mut image,
                        call: 0,
                        fail: cut,
                        mode,
                    },
                    mask: 1 << 14,
                    operation: 1,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let cfg = Config {
                    block_size: 512,
                    block_count: 32,
                };
                let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    let mut io = BlockIo::new(&mut dev, GEOMETRY).unwrap();
                    let mut buffer = [0; 64];
                    let mut cache = Cache::new(&mut buffer);
                    let sb = legacy::mount(&mut io, &mut cache).unwrap();
                    let root = legacy::fetch(&mut io, &mut cache, sb.root).unwrap();
                    let mut offset = 16;
                    let mut count = 0;
                    while let Some(entry) =
                        legacy::entry(&mut io, &mut cache, &root, offset).unwrap()
                    {
                        offset = entry.next_offset;
                        count += 1;
                    }
                    assert_eq!(count, 28);
                    drop(io);
                    let mut retry = BadBlocks {
                        inner: Fault {
                            image: &mut image,
                            call: 0,
                            fail: usize::MAX,
                            mode: 0,
                        },
                        mask: 1 << 14,
                        operation: 1,
                    };
                    migrate(&mut retry, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_many(&mut image);
                oracle(&image, "check-many");
            }
        }
    }

    #[test]
    fn fixed_superblock_failure_and_exhausted_retries_remain_fail_closed() {
        for (mask, operation, expected) in [
            (1 << 1, 0, Error::Corrupt),
            (1 << 1, 1, Error::Corrupt),
            (0xf000, 0, Error::NoSpace),
        ] {
            let mut image = *include_bytes!("c_v1_7_2.img");
            let mut dev = BadBlocks {
                inner: Fault {
                    image: &mut image,
                    call: 0,
                    fail: usize::MAX,
                    mode: 0,
                },
                mask,
                operation,
            };
            assert_eq!(
                migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
                Err(expected)
            );
            verify_v1(&mut image);
        }
    }

    #[test]
    fn malformed_split_fails_before_writing() {
        let mut split = *include_bytes!("c_v1_7_2.img");
        split[2 * 512 + 7] |= 0x80;
        rewrite_crc(&mut split, 2);
        let original = split;
        let mut dev = SliceBlockDevice::new(CFG, &mut split).unwrap();
        assert_eq!(
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
            Err(Error::Corrupt)
        );
        assert_eq!(split, original);
    }

    #[test]
    fn split_flag_on_v1_superblock_matches_c_and_survives_interruptions() {
        let mut input = *include_bytes!("c_v1_7_2.img");
        for block in 0..2 {
            input[block * 512 + 7] |= 0x80;
            rewrite_crc(&mut input, block);
        }
        let mut image = input;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_v2(&mut image);
        if oracle(&image, "check").is_some() {
            let mut c_image = oracle(&input, "migrate").unwrap();
            verify_v2(&mut c_image);
            oracle(&c_image, "check").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_v2(&mut image);
                oracle(&image, "check");
            }
        }
    }

    #[test]
    fn c_migrated_directory_alias_is_broken_by_removal_and_rust_rejects_it() {
        let mut image = *include_bytes!("c_v1_7_2.img");
        let start = 2 * 512 + 65;
        image[start..start + 4].copy_from_slice(&[0x22, 8, 0, 4]);
        image[start + 4..start + 8].copy_from_slice(&5u32.to_le_bytes());
        image[start + 8..start + 12].copy_from_slice(&4u32.to_le_bytes());
        image[start + 12..start + 16].copy_from_slice(b"dir2");
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&85u32.to_le_bytes());
        rewrite_crc(&mut image, 2);
        image[5 * 512 + 4..5 * 512 + 8].copy_from_slice(&20u32.to_le_bytes());
        rewrite_crc(&mut image, 5);
        let original = image;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        assert_eq!(
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
            Err(Error::Unsupported)
        );
        assert_eq!(image, original);
        if let Some(c_image) = oracle(&original, "migrate") {
            let result = oracle(&c_image, "alias-diagnose").unwrap();
            assert_eq!(result, b"11 0 9 0 0 1000 0 0 0");
        }
    }

    fn two_directories_with_two_free_blocks() -> [u8; 8192] {
        let mut image = *include_bytes!("c_v1_7_2.img");
        image.copy_within(5 * 512..6 * 512, 12 * 512);
        image[5 * 512 + 8..5 * 512 + 12].copy_from_slice(&12u32.to_le_bytes());
        image[5 * 512 + 12..5 * 512 + 16].copy_from_slice(&13u32.to_le_bytes());
        rewrite_crc(&mut image, 5);
        let start = 2 * 512 + 65;
        image[start..start + 4].copy_from_slice(&[0x22, 8, 0, 4]);
        image[start + 4..start + 8].copy_from_slice(&12u32.to_le_bytes());
        image[start + 8..start + 12].copy_from_slice(&13u32.to_le_bytes());
        image[start + 12..start + 16].copy_from_slice(b"dir2");
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&85u32.to_le_bytes());
        rewrite_crc(&mut image, 2);
        image
    }

    fn verify_two_directories(image: &mut [u8]) {
        verify_v2(image);
        let cfg = Config {
            block_size: 512,
            block_count: image.len() / 512,
        };
        let mut dev = SliceBlockDevice::new(cfg, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        let mut file = fs.open_file(b"dir2/nested").unwrap();
        let mut data = [0; 16];
        let n = file.read(&mut data).unwrap();
        assert_eq!(&data[..n], b"nested");
    }

    fn two_segment_root_fixture() -> [u8; 8192] {
        let large = many_fixture();
        let mut image = [0xffu8; 16 * 512];
        image.copy_from_slice(&large[..16 * 512]);
        for block in 0..2 {
            image[block * 512 + 32..block * 512 + 36].copy_from_slice(&14u32.to_le_bytes());
            rewrite_crc(&mut image, block);
        }
        let mut old_tail = [0; 8];
        old_tail.copy_from_slice(&image[2 * 512 + 8..2 * 512 + 16]);
        image[2 * 512 + 7] |= 0x80;
        image[2 * 512 + 8..2 * 512 + 12].copy_from_slice(&12u32.to_le_bytes());
        image[2 * 512 + 12..2 * 512 + 16].copy_from_slice(&13u32.to_le_bytes());
        rewrite_crc(&mut image, 2);
        let start = 12 * 512;
        image[start..start + 4].copy_from_slice(&1u32.to_le_bytes());
        image[start + 4..start + 8].copy_from_slice(&395u32.to_le_bytes());
        image[start + 8..start + 16].copy_from_slice(&old_tail);
        for i in 0..25 {
            let offset = start + 16 + 15 * i;
            image[offset..offset + 4].copy_from_slice(&[0x11, 8, 0, 3]);
            image[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
            image[offset + 8..offset + 12].copy_from_slice(&0u32.to_le_bytes());
            image[offset + 12..offset + 15].copy_from_slice(format!("f{:02}", i + 25).as_bytes());
        }
        rewrite_crc(&mut image, 12);
        image
    }

    #[test]
    fn legacy_split_segments_are_reused_without_free_blocks() {
        let input = two_segment_root_fixture();
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        verify_many(&mut baseline[..14 * 512]);
        oracle(&baseline[..14 * 512], "check-many-50");
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let cfg = Config {
                    block_size: 512,
                    block_count: 14,
                };
                let mut dev = SliceBlockDevice::new(cfg, &mut image[..14 * 512]).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_many(&mut image[..14 * 512]);
                assert_eq!(&image[14 * 512..], &input[14 * 512..]);
                oracle(&image[..14 * 512], "check-many-50");
            }
        }
    }

    #[test]
    fn extra_output_segments_without_free_pairs_fail_before_writes() {
        let mut image = two_segment_root_fixture();
        for i in 25..29 {
            let offset = 2 * 512 + 65 + 15 * i;
            image[offset..offset + 4].copy_from_slice(&[0x11, 8, 0, 3]);
            image[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
            image[offset + 8..offset + 12].copy_from_slice(&0u32.to_le_bytes());
            image[offset + 12..offset + 15].copy_from_slice(format!("f{i:02}").as_bytes());
        }
        image[2 * 512 + 4..2 * 512 + 8].copy_from_slice(&(0x8000_0000u32 | 504).to_le_bytes());
        rewrite_crc(&mut image, 2);
        for i in 0..32 {
            let offset = 12 * 512 + 16 + 15 * i;
            image[offset..offset + 4].copy_from_slice(&[0x11, 8, 0, 3]);
            image[offset + 4..offset + 8].copy_from_slice(&u32::MAX.to_le_bytes());
            image[offset + 8..offset + 12].copy_from_slice(&0u32.to_le_bytes());
            image[offset + 12..offset + 15].copy_from_slice(format!("f{:02}", i + 29).as_bytes());
        }
        image[12 * 512 + 4..12 * 512 + 8].copy_from_slice(&500u32.to_le_bytes());
        rewrite_crc(&mut image, 12);
        let original = image;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        assert_eq!(
            migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]),
            Err(Error::NoSpace)
        );
        assert_eq!(image, original);
    }

    fn verify_empty_directory(image: &mut [u8]) {
        let cfg = Config {
            block_size: 512,
            block_count: image.len() / 512,
        };
        let mut dev = SliceBlockDevice::new(cfg, image).unwrap();
        let mut read = [0; 64];
        let mut prog = [0; 64];
        let mut look = [0; 8];
        let mut fs =
            lifecycle::mount_managed(&mut dev, managed_options(), &mut read, &mut prog, &mut look)
                .unwrap();
        fs.stat(b"dir").unwrap();
        let mut file = fs.open_file(b"alpha").unwrap();
        let mut data = [0; 16];
        let n = file.read(&mut data).unwrap();
        assert_eq!(&data[..n], b"v1-data");
    }

    #[test]
    fn empty_v1_directory_reuses_legacy_pair_at_all_cuts() {
        let mut input = *include_bytes!("c_v1_7_2.img");
        for block in 0..2 {
            input[block * 512 + 32..block * 512 + 36].copy_from_slice(&12u32.to_le_bytes());
            rewrite_crc(&mut input, block);
        }
        input[5 * 512 + 4..5 * 512 + 8].copy_from_slice(&20u32.to_le_bytes());
        rewrite_crc(&mut input, 5);
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        verify_empty_directory(&mut baseline[..12 * 512]);
        oracle(&baseline[..12 * 512], "check-empty-dir");
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(
                    Config {
                        block_size: 512,
                        block_count: 12,
                    },
                    &mut image[..12 * 512],
                )
                .unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    with_io(&mut image, |io, cache| {
                        let sb = legacy::mount(io, cache).unwrap();
                        legacy::fetch(io, cache, sb.root).unwrap();
                    });
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_empty_directory(&mut image[..12 * 512]);
                assert_eq!(&image[12 * 512..], &input[12 * 512..]);
                oracle(&image[..12 * 512], "check-empty-dir");
            }
        }
    }

    #[test]
    fn migration_with_no_free_blocks_is_bounded_and_retryable() {
        let mut input = *include_bytes!("c_v1_7_2.img");
        for block in 0..2 {
            input[block * 512 + 32..block * 512 + 36].copy_from_slice(&12u32.to_le_bytes());
            rewrite_crc(&mut input, block);
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        verify_v2(&mut baseline[..12 * 512]);
        assert_eq!(&baseline[12 * 512..], &input[12 * 512..]);
        oracle(&baseline[..12 * 512], "check");
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(
                    Config {
                        block_size: 512,
                        block_count: 12,
                    },
                    &mut image[..12 * 512],
                )
                .unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_v2(&mut image[..12 * 512]);
                assert_eq!(&image[12 * 512..], &input[12 * 512..]);
                oracle(&image[..12 * 512], "check");
            }
        }
    }

    #[test]
    fn reused_bad_half_is_replaced_and_interrupted_migration_is_retryable() {
        let input = two_directories_with_two_free_blocks();
        for operation in 0..2 {
            let mut baseline = input;
            let mut complete = BadBlocks {
                inner: Fault {
                    image: &mut baseline,
                    call: 0,
                    fail: usize::MAX,
                    mode: 0,
                },
                mask: 1 << 4,
                operation,
            };
            migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
            let calls = complete.inner.call;
            verify_two_directories(&mut baseline);
            for mode in 0..3 {
                for cut in 0..calls {
                    let mut image = input;
                    let mut failed = BadBlocks {
                        inner: Fault {
                            image: &mut image,
                            call: 0,
                            fail: cut,
                            mode,
                        },
                        mask: 1 << 4,
                        operation,
                    };
                    assert!(migrate(&mut failed, options(), &mut [0; 64], &mut [0; 64]).is_err());
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                        verify_v1(&mut image);
                        let mut retry = BadBlocks {
                            inner: Fault {
                                image: &mut image,
                                call: 0,
                                fail: usize::MAX,
                                mode: 0,
                            },
                            mask: 1 << 4,
                            operation,
                        };
                        migrate(&mut retry, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                    }
                    verify_two_directories(&mut image);
                    oracle(&image, "check-two-dirs");
                }
            }
        }
    }

    #[test]
    fn low_space_directory_reuse_matches_c_and_survives_interruptions() {
        let input = two_directories_with_two_free_blocks();
        let mut image = input;
        let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
        migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        verify_two_directories(&mut image);
        if oracle(&image, "check-two-dirs").is_some() {
            oracle(&image, "check-two-dirs-write").unwrap();
            let mut larger = input.to_vec();
            larger.resize(20 * 512, 0xff);
            for block in 0..2 {
                larger[block * 512 + 32..block * 512 + 36].copy_from_slice(&20u32.to_le_bytes());
                rewrite_crc(&mut larger, block);
            }
            let mut c_image = oracle(&larger, "migrate").unwrap();
            verify_two_directories(&mut c_image);
            oracle(&c_image, "check-two-dirs").unwrap();
        }
        let mut baseline = input;
        let mut complete = Fault {
            image: &mut baseline,
            call: 0,
            fail: usize::MAX,
            mode: 0,
        };
        migrate(&mut complete, options(), &mut [0; 64], &mut [0; 64]).unwrap();
        let calls = complete.call;
        for mode in 0..3 {
            for cut in 0..calls {
                let mut image = input;
                let mut fault = Fault {
                    image: &mut image,
                    call: 0,
                    fail: cut,
                    mode,
                };
                assert!(migrate(&mut fault, options(), &mut [0; 64], &mut [0; 64]).is_err());
                let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                if lifecycle::mount(&mut dev, options(), &mut [0; 64], &mut [0; 64]).is_err() {
                    verify_v1(&mut image);
                    let mut dev = SliceBlockDevice::new(CFG, &mut image).unwrap();
                    migrate(&mut dev, options(), &mut [0; 64], &mut [0; 64]).unwrap();
                }
                verify_two_directories(&mut image);
                oracle(&image, "check-two-dirs");
            }
        }
    }
}
#[cfg(any(feature = "std", not(feature = "no-alloc")))]
#[test]
fn migrates_v1_fixture_without_touching_blocks_outside_filesystem() {
    use littlefs_rust::c_port::{
        lifecycle::{self, Limits, Options},
        migration,
    };
    let mut image = [0xacu8; 32 * 512];
    image[..16 * 512].copy_from_slice(include_bytes!("c_v1_7_2.img"));
    let mut device = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: 32,
        },
        &mut image,
    )
    .unwrap();
    let options = Options {
        geometry: GEOMETRY,
        disk_version: 0,
        limits: Limits::default(),
    };
    migration::migrate(&mut device, options, &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted =
        lifecycle::mount_with_block_count(&mut device, options, 0, &mut [0; 64], &mut [0; 64])
            .unwrap();
    assert_eq!(mounted.superblock.block_count, 16);
    assert_eq!(
        migration::migrate(&mut device, options, &mut [0; 64], &mut [0; 64]),
        Err(Error::AlreadyExists)
    );
    assert!(image[16 * 512..].iter().all(|&b| b == 0xac));
}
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
