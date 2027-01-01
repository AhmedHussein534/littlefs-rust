use littlefs_rust::{BlockDevice, CError, Config, Error, SliceBlockDevice};

#[test]
fn c_error_codes_are_lossless_and_rust_specific_errors_are_not_invented() {
    let codes = [
        (-5, CError::Io),
        (-84, CError::Corrupt),
        (-2, CError::NotFound),
        (-17, CError::AlreadyExists),
        (-20, CError::NotDir),
        (-21, CError::IsDir),
        (-39, CError::NotEmpty),
        (-9, CError::BadFile),
        (-27, CError::FileTooLarge),
        (-22, CError::Invalid),
        (-28, CError::NoSpace),
        (-12, CError::NoMemory),
        (-61, CError::NoAttribute),
        (-36, CError::NameTooLong),
    ];
    for (number, code) in codes {
        assert_eq!(CError::try_from(number), Ok(code));
        assert_eq!(code.code(), number);
        let error = code.to_rust().expect("each C error has a Rust counterpart");
        assert_eq!(error.c_error(), Some(code));
    }
    assert_eq!(CError::try_from(0), Err(0));
    assert_eq!(CError::try_from(-1234), Err(-1234));
    assert_eq!(CError::NotEmpty.to_rust(), Some(Error::NotEmpty));
    assert_eq!(CError::Invalid.to_rust(), Some(Error::Invalid));
    for error in [
        Error::InvalidConfig,
        Error::InvalidPath,
        Error::OutOfBounds,
        Error::Unsupported,
    ] {
        assert_eq!(error.c_error(), None);
    }
}

#[test]
fn c_error_values_match_vendored_header() {
    let header = include_str!("c_oracle/littlefs/lfs.h");
    for (name, code) in [
        ("LFS_ERR_IO", CError::Io),
        ("LFS_ERR_CORRUPT", CError::Corrupt),
        ("LFS_ERR_NOENT", CError::NotFound),
        ("LFS_ERR_EXIST", CError::AlreadyExists),
        ("LFS_ERR_NOTDIR", CError::NotDir),
        ("LFS_ERR_ISDIR", CError::IsDir),
        ("LFS_ERR_NOTEMPTY", CError::NotEmpty),
        ("LFS_ERR_BADF", CError::BadFile),
        ("LFS_ERR_FBIG", CError::FileTooLarge),
        ("LFS_ERR_INVAL", CError::Invalid),
        ("LFS_ERR_NOSPC", CError::NoSpace),
        ("LFS_ERR_NOMEM", CError::NoMemory),
        ("LFS_ERR_NOATTR", CError::NoAttribute),
        ("LFS_ERR_NAMETOOLONG", CError::NameTooLong),
    ] {
        let line = header
            .lines()
            .find(|line| {
                line.trim_start()
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace))
            })
            .unwrap();
        let value: i32 = line
            .split_once('=')
            .unwrap()
            .1
            .split(',')
            .next()
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(code.code(), value, "{name}");
    }
}

#[test]
fn borrowed_device_preserves_data_enforces_bounds_and_nor_programming() {
    let cfg = Config {
        block_size: 4,
        block_count: 2,
    };
    let mut image = [0xff, 0x55, 0xff, 0xff, 1, 2, 3, 4];
    {
        let mut dev = SliceBlockDevice::new(cfg, &mut image).unwrap();
        let mut data = [0; 2];
        dev.read(0, 0, &mut data).unwrap();
        assert_eq!(data, [0xff, 0x55]);
        dev.prog(0, 0, &[0x0f, 0xff]).unwrap();
        assert_eq!(&dev.as_bytes()[..2], &[0x0f, 0x55]);
        assert_eq!(dev.prog(0, 3, &[0, 0]), Err(Error::OutOfBounds));
        assert_eq!(dev.read(0, usize::MAX, &mut data), Err(Error::OutOfBounds));
        assert_eq!(dev.erase(2), Err(Error::OutOfBounds));
        dev.erase(0).unwrap();
        assert_eq!(dev.as_bytes(), &[0xff, 0xff, 0xff, 0xff, 1, 2, 3, 4]);
    }
    assert_eq!(image[4..], [1, 2, 3, 4]);
}

#[test]
fn borrowed_device_rejects_bad_geometry_and_image_length() {
    let mut image = [0; 8];
    for cfg in [
        Config {
            block_size: 0,
            block_count: 1,
        },
        Config {
            block_size: 4,
            block_count: 0,
        },
        Config {
            block_size: usize::MAX,
            block_count: 2,
        },
        Config {
            block_size: 4,
            block_count: 3,
        },
    ] {
        assert!(matches!(
            SliceBlockDevice::new(cfg, &mut image),
            Err(Error::InvalidConfig)
        ));
    }
}

#[test]
fn borrowed_device_mounts_c_fixture_and_formats_without_alloc_api() {
    use littlefs_rust::c_port::{
        Geometry,
        lifecycle::{self, Limits, Options},
    };

    let cfg = Config {
        block_size: 512,
        block_count: 16,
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
    let mut image = *include_bytes!("c_v2_9_3.img");
    let mut device = SliceBlockDevice::new(cfg, &mut image).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mounted = lifecycle::mount(&mut device, options, &mut read, &mut prog).unwrap();
    assert_eq!(mounted.superblock.block_count, 16);
    mounted.unmount();
    lifecycle::format(&mut device, options, &mut read, &mut prog).unwrap();
    let mounted = lifecycle::mount(&mut device, options, &mut read, &mut prog).unwrap();
    assert_eq!(mounted.root.pair, [0, 1]);
}

#[test]
fn autodetected_count_is_bounded_by_physical_capacity_and_used_for_reads() {
    use littlefs_rust::c_port::{
        Geometry, config,
        lifecycle::{self, Limits},
    };

    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    };
    let options = config::Options {
        geometry,
        lookahead_size: 8,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 0,
        inline_max: 0,
        disk_version: 0,
    };
    let physical = Config {
        block_size: 512,
        block_count: 32,
    };
    let mut image = [0xff; 512 * 32];
    image[..512 * 16].copy_from_slice(include_bytes!("c_v2_9_3.img"));
    let mut device = SliceBlockDevice::new(physical, &mut image).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mut bitmap = [0; 8];
    for configured in [0, 16] {
        let mut mounted = lifecycle::mount_managed_with_block_count(
            &mut device,
            options,
            configured,
            &mut read,
            &mut prog,
            &mut bitmap,
        )
        .unwrap();
        assert_eq!(mounted.superblock().block_count, 16);
        let mut extra_read = [0; 64];
        let mut extra_prog = [0; 64];
        let mut extra_bitmap = [0; 8];
        let (_, _, mut detected) = mounted
            .config()
            .buffers(&mut extra_read, &mut extra_prog, &mut extra_bitmap, 0)
            .unwrap();
        for expected in 0..16 {
            assert_eq!(detected.allocate(|_| Ok(())), Ok(expected));
        }
        assert_eq!(detected.allocate(|_| Ok(())), Err(Error::NoSpace));
        mounted
            .with_read(|io, cache| {
                assert_eq!(
                    io.read(None, cache, 1, 16, 0, &mut [0]),
                    Err(Error::Corrupt)
                );
                Ok(())
            })
            .unwrap();
    }
    for configured in [1, 15, 17, 32, 33] {
        assert!(matches!(
            lifecycle::mount_managed_with_block_count(
                &mut device,
                options,
                configured,
                &mut read,
                &mut prog,
                &mut bitmap
            ),
            Err(Error::InvalidConfig)
        ));
    }
    let opts = lifecycle::Options {
        geometry,
        disk_version: lifecycle::DISK_VERSION,
        limits: Limits::default(),
    };
    assert!(matches!(
        lifecycle::mount(&mut device, opts, &mut read, &mut prog),
        Err(Error::InvalidConfig)
    ));

    let mut short_image = [0; 512 * 8];
    short_image.copy_from_slice(&include_bytes!("c_v2_9_3.img")[..512 * 8]);
    let mut short = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: 8,
        },
        &mut short_image,
    )
    .unwrap();
    assert!(matches!(
        lifecycle::mount_with_block_count(&mut short, opts, 0, &mut read, &mut prog),
        Err(Error::InvalidConfig)
    ));
}
