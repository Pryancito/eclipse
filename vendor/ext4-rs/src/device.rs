//! What the volume is on.

use crate::Result;
use alloc::sync::Arc;

/// Bytes at offsets: a partition, a device, an image.
pub trait BlockDevice: Send + Sync {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()>;
    fn sync(&self) -> Result<()>;
    fn size(&self) -> u64;
}

impl BlockDevice for Arc<dyn BlockDevice> {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        (**self).read_at(offset, buf)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        (**self).write_at(offset, buf)
    }
    fn sync(&self) -> Result<()> {
        (**self).sync()
    }
    fn size(&self) -> u64 {
        (**self).size()
    }
}

/// An image file (tests, host tools).
#[cfg(feature = "std")]
pub struct FileDevice {
    file: std::fs::File,
    size: u64,
}

#[cfg(feature = "std")]
impl FileDevice {
    pub fn open(file: std::fs::File) -> std::io::Result<Self> {
        let size = file.metadata()?.len();
        Ok(Self { file, size })
    }
}

#[cfg(feature = "std")]
impl BlockDevice for FileDevice {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        self.file
            .read_exact_at(buf, offset)
            .map_err(|_| crate::Error::Io)
    }
    fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        use std::os::unix::fs::FileExt;
        self.file
            .write_all_at(buf, offset)
            .map_err(|_| crate::Error::Io)
    }
    fn sync(&self) -> Result<()> {
        self.file.sync_data().map_err(|_| crate::Error::Io)
    }
    fn size(&self) -> u64 {
        self.size
    }
}
