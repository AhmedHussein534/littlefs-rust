#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

use littlefs_rust::{
    BlockDevice, Config, Error, SliceBlockDevice,
    c_port::{
        BlockIo, Cache, Geometry,
        allocator::{BufferedFilesystemTraversal, TraversalPair, count_live_blocks},
        config::Options,
        lifecycle::{self, Limits},
        namespace::Namespace,
    },
};

fn exercise() -> Result<(), Error> {
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 64,
    };
    let mut image = [0xff; 2048];
    let mut device = SliceBlockDevice::new(
        Config {
            block_size: 512,
            block_count: 4,
        },
        &mut image,
    )?;
    let options = Options {
        geometry,
        lookahead_size: 1,
        block_cycles: -1,
        compact_thresh: 0,
        name_max: 0,
        file_max: 0,
        attr_max: 0,
        metadata_max: 0,
        inline_max: 0,
        disk_version: 0,
    };
    let config = options.resolve(device.config())?;
    let mut read_buffer = [0; 64];
    let mut program_buffer = [0; 64];
    let mut bitmap_buffer = [0; 1];
    let (mut read, mut program, mut bitmap) =
        config.buffers(&mut read_buffer, &mut program_buffer, &mut bitmap_buffer, 0)?;
    let block = bitmap.allocate(|_| Ok(()))?;
    let mut io = BlockIo::new(&mut device, geometry)?;
    io.prog(&mut program, &mut read, true, block, 0, b"littlefs")?;
    io.sync(&mut program, &mut read, true)?;
    let mut result = [0; 8];
    io.read(None, &mut read, 8, block, 0, &mut result)?;
    if result != *b"littlefs" {
        return Err(Error::Corrupt);
    }
    let lifecycle_options = lifecycle::Options {
        geometry,
        disk_version: lifecycle::DISK_VERSION,
        limits: Limits::default(),
    };
    lifecycle::format(
        &mut device,
        lifecycle_options,
        &mut read_buffer,
        &mut program_buffer,
    )?;
    let mounted = lifecycle::mount(
        &mut device,
        lifecycle_options,
        &mut read_buffer,
        &mut program_buffer,
    )?;
    if mounted.superblock.block_count != 4 {
        return Err(Error::Corrupt);
    }
    let root = mounted.root;
    let ns = Namespace {
        root: root.pair,
        disk_version: mounted.superblock.version,
        global: Some(mounted.global_state),
    };
    let device = mounted.unmount();
    let mut io = BlockIo::new(device, geometry)?;
    let mut cache = Cache::new(&mut read_buffer);
    let mut seed = 0;
    let mut name = [0; 8];
    if ns
        .stat_into(&mut io, &mut cache, b"/", &mut seed, &mut name)?
        .name
        != b"/"
    {
        return Err(Error::Corrupt);
    }
    let mut bitmap = [0; 1];
    let mut pairs = [TraversalPair::default(); 2];
    let mut traversal = BufferedFilesystemTraversal {
        disk_version: lifecycle::DISK_VERSION,
        in_flight: &[],
        reserved: &[],
        bitmap: &mut bitmap,
        pairs: &mut pairs,
    };
    if count_live_blocks(&mut traversal, &mut io, &mut cache, &root)? != 2 {
        return Err(Error::Corrupt);
    }
    Ok(())
}

#[cfg(not(target_os = "none"))]
fn main() {
    exercise().unwrap();
}

#[cfg(target_os = "none")]
#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let _ = core::hint::black_box(exercise());
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(target_os = "none")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    loop {
        core::hint::spin_loop();
    }
}
