use core::borrow::BorrowMut;
use core::marker::PhantomData;

use crate::error::{Error, IoError};
use crate::fs::{FatType, FsStatusFlags};
use crate::io::{self, Read, ReadLeExt, Seek, Write, WriteLeExt};

struct Fat<S> {
    phantom: PhantomData<S>,
}

type Fat12 = Fat<u8>;
type Fat16 = Fat<u16>;
type Fat32 = Fat<u32>;

pub const RESERVED_FAT_ENTRIES: u32 = 2;

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum FatValue {
    Free,
    Data(u32),
    Bad,
    EndOfChain,
}

trait FatTrait {
    fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>;

    fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>;

    fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>;

    fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>;

    fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>;

    fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>;
}

fn read_fat<S, E>(fat: &mut S, fat_type: FatType, cluster: u32) -> Result<FatValue, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    match fat_type {
        FatType::Fat12 => Fat12::get(fat, cluster),
        FatType::Fat16 => Fat16::get(fat, cluster),
        FatType::Fat32 => Fat32::get(fat, cluster),
    }
}

fn write_fat<S, E>(fat: &mut S, fat_type: FatType, cluster: u32, value: FatValue) -> Result<(), Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    trace!("write FAT - cluster {} value {:?}", cluster, value);
    match fat_type {
        FatType::Fat12 => Fat12::set(fat, cluster, value),
        FatType::Fat16 => Fat16::set(fat, cluster, value),
        FatType::Fat32 => Fat32::set(fat, cluster, value),
    }
}

fn get_next_cluster<S, E>(fat: &mut S, fat_type: FatType, cluster: u32) -> Result<Option<u32>, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    let val = read_fat(fat, fat_type, cluster)?;
    match val {
        FatValue::Data(n) => Ok(Some(n)),
        _ => Ok(None),
    }
}

fn find_free_cluster<S, E>(
    fat: &mut S,
    fat_type: FatType,
    start_cluster: u32,
    end_cluster: u32,
) -> Result<u32, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    match fat_type {
        FatType::Fat12 => Fat12::find_free(fat, start_cluster, end_cluster),
        FatType::Fat16 => Fat16::find_free(fat, start_cluster, end_cluster),
        FatType::Fat32 => Fat32::find_free(fat, start_cluster, end_cluster),
    }
}

pub(crate) fn alloc_cluster<S, E>(
    fat: &mut S,
    fat_type: FatType,
    prev_cluster: Option<u32>,
    hint: Option<u32>,
    total_clusters: u32,
) -> Result<u32, Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    let end_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    let start_cluster = match hint {
        Some(n) if n < end_cluster => n,
        _ => RESERVED_FAT_ENTRIES,
    };
    let new_cluster = match find_free_cluster(fat, fat_type, start_cluster, end_cluster) {
        Ok(n) => n,
        Err(_) if start_cluster > RESERVED_FAT_ENTRIES => {
            find_free_cluster(fat, fat_type, RESERVED_FAT_ENTRIES, start_cluster)?
        }
        Err(e) => return Err(e),
    };
    write_fat(fat, fat_type, new_cluster, FatValue::EndOfChain)?;
    if let Some(n) = prev_cluster {
        write_fat(fat, fat_type, n, FatValue::Data(new_cluster))?;
    }
    trace!("allocated cluster {}", new_cluster);
    Ok(new_cluster)
}

pub(crate) fn read_fat_flags<S, E>(fat: &mut S, fat_type: FatType) -> Result<FsStatusFlags, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    // check MSB (except in FAT12)
    let val = match fat_type {
        FatType::Fat12 => 0xFFF,
        FatType::Fat16 => Fat16::get_raw(fat, 1)?,
        FatType::Fat32 => Fat32::get_raw(fat, 1)?,
    };
    let dirty = match fat_type {
        FatType::Fat12 => false,
        FatType::Fat16 => val & (1 << 15) == 0,
        FatType::Fat32 => val & (1 << 27) == 0,
    };
    let io_error = match fat_type {
        FatType::Fat12 => false,
        FatType::Fat16 => val & (1 << 14) == 0,
        FatType::Fat32 => val & (1 << 26) == 0,
    };
    Ok(FsStatusFlags { dirty, io_error })
}

pub(crate) fn count_free_clusters<S, E>(fat: &mut S, fat_type: FatType, total_clusters: u32) -> Result<u32, Error<E>>
where
    S: Read + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    let end_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    match fat_type {
        FatType::Fat12 => Fat12::count_free(fat, end_cluster),
        FatType::Fat16 => Fat16::count_free(fat, end_cluster),
        FatType::Fat32 => Fat32::count_free(fat, end_cluster),
    }
}

pub(crate) fn format_fat<S, E>(
    fat: &mut S,
    fat_type: FatType,
    media: u8,
    bytes_per_fat: u64,
    total_clusters: u32,
) -> Result<(), Error<E>>
where
    S: Read + Write + Seek,
    E: IoError,
    Error<E>: From<S::Error>,
{
    const BITS_PER_BYTE: u64 = 8;
    // init first two reserved entries to FAT ID
    match fat_type {
        FatType::Fat12 => {
            fat.write_u8(media)?;
            fat.write_u16_le(0xFFFF)?;
        }
        FatType::Fat16 => {
            fat.write_u16_le(u16::from(media) | 0xFF00)?;
            fat.write_u16_le(0xFFFF)?;
        }
        FatType::Fat32 => {
            fat.write_u32_le(u32::from(media) | 0xFFF_FF00)?;
            fat.write_u32_le(0xFFFF_FFFF)?;
        }
    }
    // mark entries at the end of FAT as used (after FAT but before sector end)
    let start_cluster = total_clusters + RESERVED_FAT_ENTRIES;
    let end_cluster = (bytes_per_fat * BITS_PER_BYTE / u64::from(fat_type.bits_per_fat_entry())) as u32;
    for cluster in start_cluster..end_cluster {
        write_fat(fat, fat_type, cluster, FatValue::EndOfChain)?;
    }
    // mark special entries 0x0FFFFFF0 - 0x0FFFFFFF as BAD if they exists on FAT32 volume
    if end_cluster > 0x0FFF_FFF0 {
        let end_bad_cluster = (0x0FFF_FFFF + 1).min(end_cluster);
        for cluster in 0x0FFF_FFF0..end_bad_cluster {
            write_fat(fat, fat_type, cluster, FatValue::Bad)?;
        }
    }
    Ok(())
}

impl FatTrait for Fat12 {
    fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset)))?;
        let packed_val = fat.read_u16_le()?;
        Ok(u32::from(match cluster & 1 {
            0 => packed_val & 0x0FFF,
            _ => packed_val >> 4,
        }))
    }

    fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let val = Self::get_raw(fat, cluster)?;
        Ok(match val {
            0 => FatValue::Free,
            0xFF7 => FatValue::Bad,
            0xFF8..=0xFFF => FatValue::EndOfChain,
            n => FatValue::Data(n),
        })
    }

    fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let raw_val = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0xFF7,
            FatValue::EndOfChain => 0xFFF,
            FatValue::Data(n) => n,
        };
        Self::set_raw(fat, cluster, raw_val)
    }

    fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_val: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset)))?;
        let old_packed = fat.read_u16_le()?;
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset)))?;
        let new_packed = match cluster & 1 {
            0 => (old_packed & 0xF000) | raw_val as u16,
            _ => (old_packed & 0x000F) | ((raw_val as u16) << 4),
        };
        fat.write_u16_le(new_packed)?;
        Ok(())
    }

    fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut cluster = start_cluster;
        let fat_offset = cluster + (cluster / 2);
        fat.seek(io::SeekFrom::Start(u64::from(fat_offset)))?;
        let mut packed_val = fat.read_u16_le()?;
        loop {
            let val = match cluster & 1 {
                0 => packed_val & 0x0FFF,
                _ => packed_val >> 4,
            };
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
            if cluster == end_cluster {
                return Err(Error::NotEnoughSpace);
            }
            packed_val = if cluster & 1 == 0 {
                fat.read_u16_le()?
            } else {
                let next_byte = fat.read_u8()?;
                (packed_val >> 8) | (u16::from(next_byte) << 8)
            };
        }
    }

    fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut count = 0;
        let mut cluster = RESERVED_FAT_ENTRIES;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 3 / 2)))?;
        let mut prev_packed_val = 0_u16;
        while cluster < end_cluster {
            let res = match cluster & 1 {
                0 => fat.read_u16_le(),
                _ => fat.read_u8().map(u16::from),
            };
            let packed_val = res?;
            let val = match cluster & 1 {
                0 => packed_val & 0x0FFF,
                _ => (packed_val << 8) | (prev_packed_val >> 12),
            };
            prev_packed_val = packed_val;
            if val == 0 {
                count += 1;
            }
            cluster += 1;
        }
        Ok(count)
    }
}

impl FatTrait for Fat16 {
    fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2)))?;
        Ok(u32::from(fat.read_u16_le()?))
    }

    fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let val = Self::get_raw(fat, cluster)?;
        Ok(match val {
            0 => FatValue::Free,
            0xFFF7 => FatValue::Bad,
            0xFFF8..=0xFFFF => FatValue::EndOfChain,
            n => FatValue::Data(n),
        })
    }

    fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2)))?;
        fat.write_u16_le(raw_value as u16)?;
        Ok(())
    }

    fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let raw_value = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0xFFF7,
            FatValue::EndOfChain => 0xFFFF,
            FatValue::Data(n) => n,
        };
        Self::set_raw(fat, cluster, raw_value)
    }

    fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut cluster = start_cluster;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2)))?;
        while cluster < end_cluster {
            let val = fat.read_u16_le()?;
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
        }
        Err(Error::NotEnoughSpace)
    }

    fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut count = 0;
        let mut cluster = RESERVED_FAT_ENTRIES;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 2)))?;
        while cluster < end_cluster {
            let val = fat.read_u16_le()?;
            if val == 0 {
                count += 1;
            }
            cluster += 1;
        }
        Ok(count)
    }
}

impl FatTrait for Fat32 {
    fn get_raw<S, E>(fat: &mut S, cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4)))?;
        Ok(fat.read_u32_le()?)
    }

    fn get<S, E>(fat: &mut S, cluster: u32) -> Result<FatValue, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let val = Self::get_raw(fat, cluster)? & 0x0FFF_FFFF;
        Ok(match val {
            0 if (0x0FFF_FFF7..=0x0FFF_FFFF).contains(&cluster) => {
                let tmp = if cluster == 0x0FFF_FFF7 {
                    "BAD_CLUSTER"
                } else {
                    "end-of-chain"
                };
                warn!(
                    "cluster number {} is a special value in FAT to indicate {}; it should never be seen as free",
                    cluster, tmp
                );
                FatValue::Bad // avoid accidental use or allocation into a FAT chain
            }
            0 => FatValue::Free,
            0x0FFF_FFF7 => FatValue::Bad,
            0x0FFF_FFF8..=0x0FFF_FFFF => FatValue::EndOfChain,
            n if (0x0FFF_FFF7..=0x0FFF_FFFF).contains(&cluster) => {
                let tmp = if cluster == 0x0FFF_FFF7 {
                    "BAD_CLUSTER"
                } else {
                    "end-of-chain"
                };
                warn!("cluster number {} is a special value in FAT to indicate {}; hiding potential FAT chain value {} and instead reporting as a bad sector", cluster, tmp, n);
                FatValue::Bad // avoid accidental use or allocation into a FAT chain
            }
            n => FatValue::Data(n),
        })
    }

    fn set_raw<S, E>(fat: &mut S, cluster: u32, raw_value: u32) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4)))?;
        fat.write_u32_le(raw_value)?;
        Ok(())
    }

    fn set<S, E>(fat: &mut S, cluster: u32, value: FatValue) -> Result<(), Error<E>>
    where
        S: Read + Write + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let old_reserved_bits = Self::get_raw(fat, cluster)? & 0xF000_0000;

        if value == FatValue::Free && (0x0FFF_FFF7..=0x0FFF_FFFF).contains(&cluster) {
            // NOTE: it is technically allowed for them to store FAT chain loops,
            //       or even have them all store value '4' as their next cluster.
            //       Some believe only FatValue::Bad should be allowed for this edge case.
            let tmp = if cluster == 0x0FFF_FFF7 {
                "BAD_CLUSTER"
            } else {
                "end-of-chain"
            };
            panic!(
                "cluster number {} is a special value in FAT to indicate {}; it should never be set as free",
                cluster, tmp
            );
        }
        let raw_val = match value {
            FatValue::Free => 0,
            FatValue::Bad => 0x0FFF_FFF7,
            FatValue::EndOfChain => 0x0FFF_FFFF,
            FatValue::Data(n) => n,
        };
        let raw_val = raw_val | old_reserved_bits; // must preserve original reserved values
        Self::set_raw(fat, cluster, raw_val)
    }

    fn find_free<S, E>(fat: &mut S, start_cluster: u32, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut cluster = start_cluster;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4)))?;
        while cluster < end_cluster {
            let val = fat.read_u32_le()? & 0x0FFF_FFFF;
            if val == 0 {
                return Ok(cluster);
            }
            cluster += 1;
        }
        Err(Error::NotEnoughSpace)
    }

    fn count_free<S, E>(fat: &mut S, end_cluster: u32) -> Result<u32, Error<E>>
    where
        S: Read + Seek,
        E: IoError,
        Error<E>: From<S::Error>,
    {
        let mut count = 0;
        let mut cluster = RESERVED_FAT_ENTRIES;
        fat.seek(io::SeekFrom::Start(u64::from(cluster * 4)))?;
        while cluster < end_cluster {
            let val = fat.read_u32_le()? & 0x0FFF_FFFF;
            if val == 0 {
                count += 1;
            }
            cluster += 1;
        }
        Ok(count)
    }
}

pub(crate) struct ClusterIterator<B, E, S = B> {
    fat: B,
    fat_type: FatType,
    cluster: Option<u32>,
    err: bool,
    /// Links of the chain still allowed to be followed: a chain on the
    /// disk can point back into itself, and a loop is followed for ever
    /// unless something counts. See [`bounded`](Self::bounded).
    left: u32,
    // phantom is needed to add type bounds on the storage type
    phantom_s: PhantomData<S>,
    phantom_e: PhantomData<E>,
}

impl<B, E, S> ClusterIterator<B, E, S>
where
    B: BorrowMut<S>,
    E: IoError,
    S: Read + Write + Seek,
    Error<E>: From<S::Error>,
{
    pub(crate) fn new(fat: B, fat_type: FatType, cluster: u32) -> Self {
        Self {
            fat,
            fat_type,
            cluster: Some(cluster),
            err: false,
            left: u32::MAX,
            phantom_s: PhantomData,
            phantom_e: PhantomData,
        }
    }

    /// Follow at most `clusters` links: a chain longer than the volume has
    /// clusters visits one twice, so it is a loop, and the iterator ends
    /// with [`Error::CorruptedFileSystem`] instead of following it.
    pub(crate) fn bounded(mut self, clusters: u32) -> Self {
        self.left = clusters;
        self
    }

    pub(crate) fn truncate(&mut self) -> Result<u32, Error<E>> {
        if let Some(n) = self.cluster {
            // Move to the next cluster
            self.next();
            // Mark previous cluster as end of chain
            write_fat(self.fat.borrow_mut(), self.fat_type, n, FatValue::EndOfChain)?;
            // Free rest of chain
            self.free()
        } else {
            Ok(0)
        }
    }

    pub(crate) fn free(&mut self) -> Result<u32, Error<E>> {
        let mut num_free = 0;
        while let Some(n) = self.cluster {
            self.next();
            write_fat(self.fat.borrow_mut(), self.fat_type, n, FatValue::Free)?;
            num_free += 1;
        }
        Ok(num_free)
    }
}

impl<B, E, S> Iterator for ClusterIterator<B, E, S>
where
    B: BorrowMut<S>,
    E: IoError,
    S: Read + Write + Seek,
    Error<E>: From<S::Error>,
{
    type Item = Result<u32, Error<E>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.err {
            return None;
        }
        if let Some(current_cluster) = self.cluster {
            if self.left == 0 {
                self.err = true;
                self.cluster = None;
                return Some(Err(Error::CorruptedFileSystem));
            }
            self.left -= 1;
            self.cluster = match get_next_cluster(self.fat.borrow_mut(), self.fat_type, current_cluster) {
                Ok(next_cluster) => next_cluster,
                Err(err) => {
                    self.err = true;
                    return Some(Err(err));
                }
            }
        }
        self.cluster.map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use io::{IoBase, StdIoWrapper};
    use std::collections::BTreeMap;
    use std::io::Cursor;

    /// A FAT laid out sparsely: the bytes that were written, and zeros
    /// everywhere else. It is what a disk looks like, not what the table
    /// code decides, so it measures the code rather than repeating it --
    /// and it is the only way to reach the far end of a FAT32 table,
    /// whose last entries live a gigabyte into the stream and cannot be
    /// held in a `Vec`.
    #[derive(Default)]
    struct SparseFat {
        bytes: BTreeMap<u64, u8>,
        pos: u64,
    }

    impl SparseFat {
        fn get(&self, at: u64) -> u8 {
            self.bytes.get(&at).copied().unwrap_or(0)
        }

        fn entry32(&self, cluster: u32) -> u32 {
            let at = u64::from(cluster) * 4;
            u32::from_le_bytes([self.get(at), self.get(at + 1), self.get(at + 2), self.get(at + 3)])
        }

        fn entry16(&self, cluster: u32) -> u16 {
            let at = u64::from(cluster) * 2;
            u16::from_le_bytes([self.get(at), self.get(at + 1)])
        }
    }

    impl IoBase for SparseFat {
        type Error = ();
    }

    impl Read for SparseFat {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = self.get(self.pos + i as u64);
            }
            self.pos += buf.len() as u64;
            Ok(buf.len())
        }
    }

    impl Write for SparseFat {
        fn write(&mut self, buf: &[u8]) -> Result<usize, ()> {
            for (i, b) in buf.iter().enumerate() {
                self.bytes.insert(self.pos + i as u64, *b);
            }
            self.pos += buf.len() as u64;
            Ok(buf.len())
        }

        fn flush(&mut self) -> Result<(), ()> {
            Ok(())
        }
    }

    impl Seek for SparseFat {
        fn seek(&mut self, pos: io::SeekFrom) -> Result<u64, ()> {
            self.pos = match pos {
                io::SeekFrom::Start(n) => n,
                io::SeekFrom::Current(n) => self.pos.wrapping_add_signed(n),
                io::SeekFrom::End(_) => return Err(()),
            };
            Ok(self.pos)
        }
    }

    /// The dirty and the I/O-error flag of the volume live in the second
    /// FAT entry, in two bits that are **clear when the flag is set**, and
    /// nothing in this file read them. They are what tells a mount that
    /// the volume was pulled out without being unmounted, so reading the
    /// wrong bit -- or reading the bit the right way round, which is the
    /// easy mistake -- makes a dirty volume look clean.
    #[test]
    fn las_dos_banderas_de_estado_salen_de_la_segunda_entrada_de_la_fat() {
        // FAT16: bit 15 is the dirty flag and bit 14 the I/O error, in
        // entry 1, which is the word at offset 2.
        for (entry, dirty, io_error) in [
            (0xFFFF_u16, false, false),
            (0x7FFF, true, false),
            (0xBFFF, false, true),
            (0x3FFF, true, true),
        ] {
            let mut fat = SparseFat::default();
            Fat16::set_raw::<_, ()>(&mut fat, 1, u32::from(entry)).unwrap();
            let flags = read_fat_flags::<_, ()>(&mut fat, FatType::Fat16).unwrap();
            assert_eq!(flags.dirty(), dirty, "FAT16 entry 1 = {entry:#06x}");
            assert_eq!(flags.io_error(), io_error, "FAT16 entry 1 = {entry:#06x}");
        }

        // FAT32: bits 27 and 26 of the same entry, which is the double
        // word at offset 4. The four bits above them are reserved and say
        // nothing about the state.
        for (entry, dirty, io_error) in [
            (0x0FFF_FFFF_u32, false, false),
            (0x07FF_FFFF, true, false),
            (0x0BFF_FFFF, false, true),
            (0x03FF_FFFF, true, true),
            (0xF7FF_FFFF, true, false),
        ] {
            let mut fat = SparseFat::default();
            Fat32::set_raw::<_, ()>(&mut fat, 1, entry).unwrap();
            let flags = read_fat_flags::<_, ()>(&mut fat, FatType::Fat32).unwrap();
            assert_eq!(flags.dirty(), dirty, "FAT32 entry 1 = {entry:#010x}");
            assert_eq!(flags.io_error(), io_error, "FAT32 entry 1 = {entry:#010x}");
        }

        // FAT12 has no such bits and is always reported clean, whatever
        // the table holds.
        let mut fat = SparseFat::default();
        Fat12::set_raw::<_, ()>(&mut fat, 1, 0x000).unwrap();
        let flags = read_fat_flags::<_, ()>(&mut fat, FatType::Fat12).unwrap();
        assert!(!flags.dirty() && !flags.io_error(), "FAT12 no lleva esas banderas");
    }

    /// Reading the flags must come from entry **1**, not entry 0: entry 0
    /// is the FAT ID, whose top byte is `0xFF` on every volume there is,
    /// so an off-by-one there reports a clean volume no matter what.
    #[test]
    fn las_banderas_de_estado_salen_de_la_entrada_1_y_no_de_la_0() {
        let mut fat = SparseFat::default();
        // Entry 0: the FAT ID of a hard disk, with both flag bits set to
        // "clean". Entry 1: both bits clear, which is dirty and in error.
        Fat16::set_raw::<_, ()>(&mut fat, 0, 0xFFF8).unwrap();
        Fat16::set_raw::<_, ()>(&mut fat, 1, 0x3FFF).unwrap();
        let flags = read_fat_flags::<_, ()>(&mut fat, FatType::Fat16).unwrap();
        assert!(
            flags.dirty() && flags.io_error(),
            "la entrada 0 no dice nada del estado"
        );

        let mut fat = SparseFat::default();
        Fat32::set_raw::<_, ()>(&mut fat, 0, 0x0FFF_FFF8).unwrap();
        Fat32::set_raw::<_, ()>(&mut fat, 1, 0x03FF_FFFF).unwrap();
        let flags = read_fat_flags::<_, ()>(&mut fat, FatType::Fat32).unwrap();
        assert!(
            flags.dirty() && flags.io_error(),
            "la entrada 0 no dice nada del estado"
        );
    }

    /// What `format_fat` leaves on a fresh table, which nothing measured:
    /// the two reserved entries carry the media byte with its high bits
    /// set, and every entry past the volume's last cluster -- the tail of
    /// the last FAT sector, which no cluster answers for -- is marked as
    /// end of chain, so that nothing is ever allocated there.
    #[test]
    fn una_fat_recien_formateada_lleva_su_id_y_la_cola_marcada() {
        // 4 clusters of data in a FAT32 of one sector: 128 entries, of
        // which 2 are reserved and 4 are clusters, so 122 of tail.
        let mut fat = SparseFat::default();
        format_fat::<_, ()>(&mut fat, FatType::Fat32, 0xF8, 512, 4).unwrap();
        assert_eq!(fat.entry32(0), 0x0FFF_FFF8, "el FAT ID de un disco duro");
        assert_eq!(fat.entry32(1), 0xFFFF_FFFF);
        for cluster in 2..6 {
            assert_eq!(fat.entry32(cluster), 0, "el cluster {cluster} queda libre");
        }
        for cluster in 6..128 {
            assert_eq!(
                fat.entry32(cluster),
                0x0FFF_FFFF,
                "la entrada {cluster} esta detras del ultimo cluster"
            );
        }
        assert_eq!(fat.entry32(128), 0, "y la cola no se sale de la FAT");

        // The same on FAT16: 256 entries to the sector.
        let mut fat = SparseFat::default();
        format_fat::<_, ()>(&mut fat, FatType::Fat16, 0xF8, 512, 4).unwrap();
        assert_eq!(fat.entry16(0), 0xFFF8, "el media byte con el byte alto a 0xFF");
        assert_eq!(fat.entry16(1), 0xFFFF);
        for cluster in 2..6 {
            assert_eq!(fat.entry16(cluster), 0, "el cluster {cluster} queda libre");
        }
        for cluster in 6..256 {
            assert_eq!(
                fat.entry16(cluster),
                0xFFFF,
                "la entrada {cluster} esta detras del final"
            );
        }
        assert_eq!(fat.entry16(256), 0, "y la cola no se sale de la FAT");

        // And on FAT12, where the ID is a byte followed by a word.
        let mut fat = SparseFat::default();
        format_fat::<_, ()>(&mut fat, FatType::Fat12, 0xF0, 6, 1).unwrap();
        assert_eq!(fat.get(0), 0xF0, "el media byte, tal cual");
        // Entry 0 of a FAT12 is the media byte plus the low nibble of the
        // byte after it, which the word of entry 1 shares with it: the two
        // reserved entries of a FAT12 are three bytes, not four.
        assert_eq!(Fat12::get_raw::<_, ()>(&mut fat, 0).unwrap(), 0xFF0);
        assert_eq!(Fat12::get_raw::<_, ()>(&mut fat, 1).unwrap(), 0xFFF);
        assert_eq!(
            Fat12::get_raw::<_, ()>(&mut fat, 2).unwrap(),
            0,
            "el unico cluster, libre"
        );
        assert_eq!(Fat12::get_raw::<_, ()>(&mut fat, 3).unwrap(), 0xFFF, "la cola");
    }

    /// The last sixteen entries of a FAT32 are the special values the
    /// specification reserves -- `0x0FFF_FFF7` is `BAD_CLUSTER` and the
    /// fifteen above it mean end of chain -- so a table long enough to
    /// have them has them marked BAD, and nothing allocates into them.
    /// They live past the gigabyte mark of the table, which is why no
    /// test had ever reached them.
    #[test]
    fn la_cola_especial_de_una_fat32_enorme_queda_marcada_como_mala() {
        // A FAT of 0x1000_0000 entries: exactly the 0x0FFF_FFF0 that the
        // check names, plus the sixteen special ones.
        const ENTRIES: u64 = 0x1000_0000;
        let mut fat = SparseFat::default();
        // All but the last eighteen are clusters, so the loop over the
        // tail is short and only the special range is left to mark.
        format_fat::<_, ()>(&mut fat, FatType::Fat32, 0xF8, ENTRIES * 4, 0x0FFF_FFEC).unwrap();

        assert_eq!(fat.entry32(0x0FFF_FFED), 0, "el ultimo cluster de datos, libre");
        assert_eq!(
            fat.entry32(0x0FFF_FFEE),
            0x0FFF_FFFF,
            "la primera entrada de la cola, fin de cadena"
        );
        for cluster in 0x0FFF_FFF0..0x1000_0000_u32 {
            assert_eq!(
                fat.entry32(cluster),
                0x0FFF_FFF7,
                "la entrada especial {cluster:#010x} va marcada como mala"
            );
        }
    }

    /// And the check that decides it is `> 0x0FFF_FFF0`, not `>=`: a table
    /// that stops exactly at `0x0FFF_FFF0` entries has no special entry in
    /// it, because the last entry it holds is `0x0FFF_FFEF`.
    #[test]
    fn una_fat32_que_acaba_justo_antes_de_la_cola_especial_no_la_marca() {
        const ENTRIES: u64 = 0x0FFF_FFF0;
        let mut fat = SparseFat::default();
        format_fat::<_, ()>(&mut fat, FatType::Fat32, 0xF8, ENTRIES * 4, 0x0FFF_FFEC).unwrap();
        assert_eq!(fat.entry32(0x0FFF_FFEF), 0x0FFF_FFFF, "la ultima entrada es de la cola");
        assert_eq!(fat.entry32(0x0FFF_FFF0), 0, "y no hay ninguna entrada mas");
    }

    fn test_fat<S: Read + Write + Seek>(fat_type: FatType, mut cur: S) {
        // based on cluster maps from Wikipedia:
        // https://en.wikipedia.org/wiki/Design_of_the_FAT_file_system#Cluster_map
        assert_eq!(read_fat(&mut cur, fat_type, 1).ok(), Some(FatValue::EndOfChain));
        assert_eq!(read_fat(&mut cur, fat_type, 4).ok(), Some(FatValue::Data(5)));
        assert_eq!(read_fat(&mut cur, fat_type, 5).ok(), Some(FatValue::Data(6)));
        assert_eq!(read_fat(&mut cur, fat_type, 8).ok(), Some(FatValue::EndOfChain));
        assert_eq!(read_fat(&mut cur, fat_type, 9).ok(), Some(FatValue::Data(0xA)));
        assert_eq!(read_fat(&mut cur, fat_type, 0xA).ok(), Some(FatValue::Data(0x14)));
        assert_eq!(read_fat(&mut cur, fat_type, 0x12).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x17).ok(), Some(FatValue::Bad));
        assert_eq!(read_fat(&mut cur, fat_type, 0x18).ok(), Some(FatValue::Bad));
        assert_eq!(read_fat(&mut cur, fat_type, 0x1B).ok(), Some(FatValue::Free));

        assert_eq!(find_free_cluster(&mut cur, fat_type, 2, 0x20).ok(), Some(0x12));
        assert_eq!(find_free_cluster(&mut cur, fat_type, 0x12, 0x20).ok(), Some(0x12));
        assert_eq!(find_free_cluster(&mut cur, fat_type, 0x13, 0x20).ok(), Some(0x1B));
        assert!(find_free_cluster(&mut cur, fat_type, 0x13, 0x14).is_err());

        assert_eq!(count_free_clusters(&mut cur, fat_type, 0x1E).ok(), Some(5));

        // test allocation
        assert_eq!(
            alloc_cluster(&mut cur, fat_type, None, Some(0x13), 0x1E).ok(),
            Some(0x1B)
        );
        assert_eq!(read_fat(&mut cur, fat_type, 0x1B).ok(), Some(FatValue::EndOfChain));
        assert_eq!(
            alloc_cluster(&mut cur, fat_type, Some(0x1B), None, 0x1E).ok(),
            Some(0x12)
        );
        assert_eq!(read_fat(&mut cur, fat_type, 0x1B).ok(), Some(FatValue::Data(0x12)));
        assert_eq!(read_fat(&mut cur, fat_type, 0x12).ok(), Some(FatValue::EndOfChain));
        assert_eq!(count_free_clusters(&mut cur, fat_type, 0x1E).ok(), Some(3));
        // test reading from iterator
        {
            let iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            let actual_cluster_numbers = iter.map(Result::ok).collect::<Vec<_>>();
            let expected_cluster_numbers = [0xA_u32, 0x14_u32, 0x15_u32, 0x16_u32, 0x19_u32, 0x1A_u32]
                .iter()
                .copied()
                .map(Some)
                .collect::<Vec<_>>();
            assert_eq!(actual_cluster_numbers, expected_cluster_numbers);
        }
        // test truncating a chain
        {
            let mut iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            assert_eq!(iter.nth(3).map(Result::ok), Some(Some(0x16)));
            assert!(iter.truncate().is_ok());
        }
        assert_eq!(read_fat(&mut cur, fat_type, 0x16).ok(), Some(FatValue::EndOfChain));
        assert_eq!(read_fat(&mut cur, fat_type, 0x19).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x1A).ok(), Some(FatValue::Free));
        // test freeing a chain
        {
            let mut iter = ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, fat_type, 0x9);
            assert!(iter.free().is_ok());
        }
        assert_eq!(read_fat(&mut cur, fat_type, 0x9).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0xA).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x14).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x15).ok(), Some(FatValue::Free));
        assert_eq!(read_fat(&mut cur, fat_type, 0x16).ok(), Some(FatValue::Free));
    }

    #[test]
    fn test_fat12() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0x03, 0x40, 0x00, 0x05, 0x60, 0x00, 0x07, 0x80, 0x00, 0xFF, 0xAF, 0x00, 0x14, 0xC0, 0x00,
            0x0D, 0xE0, 0x00, 0x0F, 0x00, 0x01, 0x11, 0xF0, 0xFF, 0x00, 0xF0, 0xFF, 0x15, 0x60, 0x01, 0x19, 0x70, 0xFF,
            0xF7, 0xAF, 0x01, 0xFF, 0x0F, 0x00, 0x00, 0x70, 0xFF, 0x00, 0x00, 0x00,
        ];
        test_fat(FatType::Fat12, StdIoWrapper::new(Cursor::<Vec<u8>>::new(fat)));
    }

    #[test]
    fn test_fat16() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0xFF, 0x03, 0x00, 0x04, 0x00, 0x05, 0x00, 0x06, 0x00, 0x07, 0x00, 0x08, 0x00, 0xFF, 0xFF,
            0x0A, 0x00, 0x14, 0x00, 0x0C, 0x00, 0x0D, 0x00, 0x0E, 0x00, 0x0F, 0x00, 0x10, 0x00, 0x11, 0x00, 0xFF, 0xFF,
            0x00, 0x00, 0xFF, 0xFF, 0x15, 0x00, 0x16, 0x00, 0x19, 0x00, 0xF7, 0xFF, 0xF7, 0xFF, 0x1A, 0x00, 0xFF, 0xFF,
            0x00, 0x00, 0x00, 0x00, 0xF7, 0xFF, 0x00, 0x00, 0x00, 0x00,
        ];
        test_fat(FatType::Fat16, StdIoWrapper::new(Cursor::<Vec<u8>>::new(fat)));
    }

    fn walk_loop<S: Read + Write + Seek>(mut cur: S, bound: u32) -> Vec<Result<u32, Error<S::Error>>>
    where
        S::Error: IoError,
        Error<S::Error>: From<S::Error>,
    {
        ClusterIterator::<&mut S, S::Error, S>::new(&mut cur, FatType::Fat16, 2)
            .bounded(bound)
            .take(100)
            .collect()
    }

    #[test]
    fn a_chain_that_loops_ends_at_its_bound_with_an_error() {
        // FAT16, clusters 2 -> 3 -> 2: no end of chain, ever. Bounded by a
        // volume of 4 clusters, the iterator follows 4 links and then says
        // the chain is corrupt, instead of following it for ever.
        let fat: Vec<u8> = vec![0xF8, 0xFF, 0xFF, 0xFF, 0x03, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00];
        let got = walk_loop(StdIoWrapper::new(Cursor::<Vec<u8>>::new(fat)), 4);
        let clusters: Vec<_> = got.iter().filter_map(|r| r.as_ref().ok().copied()).collect();
        assert_eq!(clusters, [3, 2, 3, 2]);
        assert_eq!(got.len(), 5, "one error after the bound, then nothing");
        assert!(matches!(got[4], Err(Error::CorruptedFileSystem)));
    }

    #[test]
    fn test_fat32() {
        let fat: Vec<u8> = vec![
            0xF0, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F, 0xFF, 0xFF, 0xFF, 0x0F, 0x04, 0x00, 0x00, 0x00, 0x05, 0x00,
            0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x0A, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0x0C, 0x00, 0x00, 0x00, 0x0D, 0x00, 0x00, 0x00, 0x0E, 0x00,
            0x00, 0x00, 0x0F, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x11, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F, 0x15, 0x00, 0x00, 0x00, 0x16, 0x00, 0x00, 0x00, 0x19, 0x00,
            0x00, 0x00, 0xF7, 0xFF, 0xFF, 0x0F, 0xF7, 0xFF, 0xFF, 0x0F, 0x1A, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x0F,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xF7, 0xFF, 0xFF, 0x0F, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        test_fat(FatType::Fat32, StdIoWrapper::new(Cursor::<Vec<u8>>::new(fat)));
    }
}
