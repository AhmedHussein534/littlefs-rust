#![cfg(feature = "no-alloc")]

use littlefs_rust::{
    BlockDevice, Config, Error, ReadOnly, SliceBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        file::File,
        lifecycle::{self, Limits, Options},
        namespace::Namespace,
    },
};

#[test]
fn c_fixture_is_readable_without_alloc_through_write_rejecting_view() {
    let original = *include_bytes!("c_v2_9_3.img");
    let mut image = original;
    let config = Config {
        block_size: 512,
        block_count: 16,
    };
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    };
    let options = Options {
        geometry,
        disk_version: 0,
        limits: Limits::default(),
    };
    let mut device = SliceBlockDevice::new(config, &mut image).unwrap();
    let mut read = [0; 64];
    let mut prog = [0; 64];
    let mounted = lifecycle::mount(&mut device, options, &mut read, &mut prog).unwrap();
    let ns = Namespace {
        root: mounted.root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let device = mounted.unmount();
    let mut readonly = ReadOnly::new(&*device);
    assert_eq!(readonly.prog(0, 0, &[0; 16]), Err(Error::Unsupported));
    assert_eq!(readonly.erase(0), Err(Error::Unsupported));
    let mut io = BlockIo::new(&mut readonly, geometry).unwrap();
    let mut cache = Cache::new(&mut read);
    assert_eq!(
        ns.stat_into(&mut io, &mut cache, b"/dir/data", &mut 0, &mut [0; 2]),
        Err(Error::NoMemory)
    );
    let entry = ns
        .resolve(&mut io, &mut cache, b"/dir/data", &mut 0)
        .unwrap();
    let parent = entry.parent.unwrap();
    let file = File::open(&mut io, &mut cache, &parent, ns.global, entry.id).unwrap();
    let mut data = [0; 16];
    let len = file
        .read_at(&mut io, &mut cache, &parent, 0, &mut data)
        .unwrap();
    assert_eq!(&data[..len], b"oracle");
    drop(io);
    assert_eq!(image, original);
}
