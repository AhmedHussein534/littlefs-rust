#![cfg(any(feature = "std", not(feature = "no-alloc")))]
//! Opt-in interoperability test with a separately built C oracle.
use std::io::Write;
use std::process::{Command, Stdio};

use littlefs_rust::{
    Config, MemoryBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        file::{File, FileConfig},
        metadata,
    },
};

const DISK_VERSION: u32 = 0x0002_0001;

#[test]
#[ignore = "requires LFS_C_ORACLE; see docs/parity.md"]
fn c_and_rust_read_each_others_images() {
    for (block_size, block_count) in [(256, 96), (512, 64), (1024, 32)] {
        exchange_images(block_size, block_count);
    }
}

fn exchange_images(block_size: usize, block_count: usize) {
    let oracle =
        std::env::var_os("LFS_C_ORACLE").expect("set LFS_C_ORACLE to the oracle executable");
    let seed_output = Command::new(&oracle)
        .arg("seed")
        .arg(block_size.to_string())
        .output()
        .expect("run C seed");
    assert!(
        seed_output.status.success(),
        "{}",
        String::from_utf8_lossy(&seed_output.stderr)
    );
    assert_eq!(
        seed_output.stdout.len(),
        block_count + block_count * block_size
    );
    let (live, image) = seed_output.stdout.split_at(block_count);
    let mut device = MemoryBlockDevice::from_bytes(
        Config {
            block_size,
            block_count,
        },
        image,
    )
    .unwrap();
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 128,
    };
    let config = FileConfig {
        disk_version: DISK_VERSION,
        file_max: i32::MAX as u32,
        name_max: 255,
        inline_max: if block_size == 256 { 32 } else { 64 },
        metadata_max: None,
        block_cycles: -1,
    };
    let mut read_buffer = [0; 128];
    let mut prog_buffer = [0; 128];
    let mut scratch = [0; 128];
    let mut rcache = Cache::new(&mut read_buffer);
    let mut pcache = Cache::new(&mut prog_buffer);
    let mut io = BlockIo::new(&mut device, geometry).unwrap();
    let mut seed = 0;
    let directory = metadata::fetch(&mut io, &mut rcache, [0, 1], DISK_VERSION, &mut seed).unwrap();
    assert_eq!(directory.count, 4); // superblock, alpha, bravo, charlie
    let alpha = File::open(&mut io, &mut rcache, &directory, None, 1).unwrap();
    let bravo = File::open(&mut io, &mut rcache, &directory, None, 2).unwrap();
    assert!(alpha.is_inline());
    assert!(!bravo.is_inline());
    let mut alpha_data = [0; 16];
    assert_eq!(
        alpha
            .read_at(&mut io, &mut rcache, &directory, 0, &mut alpha_data)
            .unwrap(),
        6
    );
    assert_eq!(&alpha_data[..6], b"from C");
    let expected: Vec<u8> = (0..1300).map(|i| ((i * 37 + 11) % 256) as u8).collect();
    let mut actual = vec![0; expected.len()];
    assert_eq!(
        bravo
            .read_at(&mut io, &mut rcache, &directory, 0, &mut actual)
            .unwrap(),
        expected.len()
    );
    assert_eq!(actual, expected);
    let mut partial = [0; 40];
    assert_eq!(
        bravo
            .read_at(&mut io, &mut rcache, &directory, 500, &mut partial)
            .unwrap(),
        40
    );
    assert_eq!(&partial, &expected[500..540]);
    assert_eq!(
        bravo
            .read_at(&mut io, &mut rcache, &directory, 1300, &mut partial)
            .unwrap(),
        0
    );
    let charlie = File::open(&mut io, &mut rcache, &directory, None, 3).unwrap();
    let mut sparse = [0xff; 8];
    assert_eq!(
        charlie
            .read_at(&mut io, &mut rcache, &directory, 0, &mut sparse)
            .unwrap(),
        8
    );
    assert_eq!(&sparse, b"a\0\0\0z\0\0\0");

    let (directory, _) = alpha
        .replace(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            b"from Rust",
            &mut scratch,
            config,
            seed,
            || panic!("inline replacement should not allocate"),
        )
        .unwrap();
    let (directory, yankee) = File::create(
        &mut io,
        &mut pcache,
        &mut rcache,
        &directory,
        b"yankee",
        b"a",
        &mut scratch,
        config,
        seed,
        || panic!("inline create should not allocate"),
    )
    .unwrap();
    let (directory, yankee) = yankee
        .write_at(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            4,
            b"z",
            &mut scratch,
            config,
            seed,
            || panic!("inline write should not allocate"),
        )
        .unwrap();
    let (directory, _) = yankee
        .truncate(
            &mut io,
            &mut pcache,
            &mut rcache,
            &directory,
            8,
            &mut scratch,
            config,
            seed,
            || panic!("inline truncate should not allocate"),
        )
        .unwrap();
    let mut available = (2..block_count).filter(|&block| live[block] == 0);
    let (directory, zulu) = File::create(
        &mut io,
        &mut pcache,
        &mut rcache,
        &directory,
        b"zulu",
        &expected,
        &mut scratch,
        config,
        seed,
        || Ok(available.next().expect("enough unused blocks") as u32),
    )
    .unwrap();
    assert!(!zulu.is_inline());
    assert_eq!(directory.count, 6);
    drop(io);

    let mut child = Command::new(&oracle)
        .arg("verify")
        .arg(block_size.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run C verify");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(device.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
