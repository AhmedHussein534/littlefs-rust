#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

use littlefs_rust::{
    BlockDevice, Config, Error,
    c_port::{BlockIo, Geometry, config::Options},
};

struct Device([u8; 128]);

impl BlockDevice for Device {
    fn config(&self) -> Config {
        Config {
            block_size: 128,
            block_count: 1,
        }
    }

    fn read(&self, block: u32, off: usize, out: &mut [u8]) -> Result<(), Error> {
        if block != 0 {
            return Err(Error::OutOfBounds);
        }
        let bytes = self
            .0
            .get(off..off.checked_add(out.len()).ok_or(Error::OutOfBounds)?)
            .ok_or(Error::OutOfBounds)?;
        out.copy_from_slice(bytes);
        Ok(())
    }

    fn prog(&mut self, block: u32, off: usize, data: &[u8]) -> Result<(), Error> {
        if block != 0 {
            return Err(Error::OutOfBounds);
        }
        let bytes = self
            .0
            .get_mut(off..off.checked_add(data.len()).ok_or(Error::OutOfBounds)?)
            .ok_or(Error::OutOfBounds)?;
        for (dst, src) in bytes.iter_mut().zip(data) {
            *dst &= *src;
        }
        Ok(())
    }

    fn erase(&mut self, block: u32) -> Result<(), Error> {
        if block != 0 {
            return Err(Error::OutOfBounds);
        }
        self.0.fill(0xff);
        Ok(())
    }
}

fn exercise() -> Result<(), Error> {
    let geometry = Geometry {
        read_size: 16,
        prog_size: 16,
        cache_size: 32,
    };
    let mut device = Device([0xff; 128]);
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
    let mut read_buffer = [0; 32];
    let mut program_buffer = [0; 32];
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
