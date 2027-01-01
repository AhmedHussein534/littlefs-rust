use littlefs_rust::{
    BlockDevice, Error,
    firmware::{FlashPartition, FlashStorage, ReadStorage},
};

struct Flash {
    bytes: Vec<u8>,
    fail: bool,
    syncs: usize,
}

impl ReadStorage for Flash {
    fn capacity(&self) -> usize {
        self.bytes.len()
    }
    fn read_at(&self, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        if self.fail {
            return Err(Error::Io);
        }
        let end = offset.checked_add(out.len()).ok_or(Error::OutOfBounds)?;
        out.copy_from_slice(self.bytes.get(offset..end).ok_or(Error::OutOfBounds)?);
        Ok(())
    }
}
impl FlashStorage for Flash {
    fn program_at(&mut self, offset: usize, data: &[u8]) -> Result<(), Error> {
        if self.fail {
            return Err(Error::Io);
        }
        let end = offset.checked_add(data.len()).ok_or(Error::OutOfBounds)?;
        let out = self.bytes.get_mut(offset..end).ok_or(Error::OutOfBounds)?;
        if out.iter().zip(data).any(|(old, new)| old & new != *new) {
            return Err(Error::Corrupt);
        }
        out.copy_from_slice(data);
        Ok(())
    }
    fn erase_at(&mut self, offset: usize, length: usize) -> Result<(), Error> {
        if self.fail {
            return Err(Error::Io);
        }
        let end = offset.checked_add(length).ok_or(Error::OutOfBounds)?;
        self.bytes
            .get_mut(offset..end)
            .ok_or(Error::OutOfBounds)?
            .fill(0xff);
        Ok(())
    }
    fn sync(&mut self) -> Result<(), Error> {
        if self.fail {
            return Err(Error::Io);
        }
        self.syncs += 1;
        Ok(())
    }
}
fn flash() -> Flash {
    Flash {
        bytes: vec![0x55; 2048],
        fail: false,
        syncs: 0,
    }
}

#[test]
fn writable_partition_checks_geometry_and_confines_program_and_erase() {
    assert!(FlashPartition::new(flash(), usize::MAX, 512, 512, 16, 16, 256).is_err());
    assert!(FlashPartition::new(flash(), 16, 512, 512, 16, 16, 256).is_err());
    assert!(FlashPartition::new(flash(), 256, 513, 512, 16, 16, 256).is_err());
    assert!(FlashPartition::new(flash(), 256, 512, 512, 0, 16, 256).is_err());
    assert!(FlashPartition::new(flash(), 256, 512, 512, 16, 0, 256).is_err());
    assert!(FlashPartition::new(flash(), 256, 512, 512, 16, 16, 0).is_err());
    let mut device = FlashPartition::new(flash(), 256, 1024, 512, 16, 32, 256).unwrap();
    assert_eq!(device.erase(2), Err(Error::OutOfBounds));
    assert_eq!(device.prog(1, 480, &[0; 64]), Err(Error::OutOfBounds));
    assert_eq!(device.prog(0, 16, &[0; 32]), Err(Error::InvalidConfig));
    assert_eq!(device.prog(0, 0, &[0; 31]), Err(Error::InvalidConfig));
    assert_eq!(device.read(0, 1, &mut [0; 16]), Err(Error::InvalidConfig));
    device.erase(0).unwrap();
    device.prog(0, 32, &[0x33; 32]).unwrap();
    assert_eq!(device.prog(0, 32, &[0xff; 32]), Err(Error::Corrupt));
    let mut actual = [0; 32];
    device.read(0, 32, &mut actual).unwrap();
    assert_eq!(actual, [0x33; 32]);
    device.sync().unwrap();
    let flash = device.into_inner();
    assert_eq!(flash.syncs, 1);
    assert_eq!(&flash.bytes[..256], &[0x55; 256]);
    assert_eq!(&flash.bytes[768..], &[0x55; 1280]);
}

#[test]
fn writable_partition_propagates_flash_errors() {
    let mut flash = flash();
    flash.fail = true;
    let mut device = FlashPartition::new(flash, 256, 512, 512, 16, 16, 256).unwrap();
    assert_eq!(device.read(0, 0, &mut [0; 16]), Err(Error::Io));
    assert_eq!(device.prog(0, 0, &[0; 16]), Err(Error::Io));
    assert_eq!(device.erase(0), Err(Error::Io));
    assert_eq!(device.sync(), Err(Error::Io));
}

#[test]
fn flash_partition_formats_and_remounts_without_touching_neighbors() {
    use littlefs_rust::c_port::{
        Geometry,
        lifecycle::{self, DISK_VERSION, Limits, Options},
    };
    let mut device = FlashPartition::new(flash(), 256, 1024, 512, 16, 16, 256).unwrap();
    let options = Options {
        geometry: Geometry {
            read_size: 16,
            prog_size: 16,
            cache_size: 64,
        },
        disk_version: DISK_VERSION,
        limits: Limits::default(),
    };
    lifecycle::format(&mut device, options, &mut [0; 64], &mut [0; 64]).unwrap();
    let mounted = lifecycle::mount(&mut device, options, &mut [0; 64], &mut [0; 64]).unwrap();
    assert_eq!(mounted.superblock.block_count, 2);
    mounted.unmount();
    let flash = device.into_inner();
    assert!(flash.syncs > 0);
    assert_eq!(&flash.bytes[..256], &[0x55; 256]);
    assert_eq!(&flash.bytes[1280..], &[0x55; 768]);
}
