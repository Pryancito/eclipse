#[cfg(all(not(feature = "std"), feature = "alloc"))]
use alloc::string::String;
use bitflags::bitflags;
use core::char;
use core::fmt;
#[cfg(not(feature = "unicode"))]
use core::iter;

#[cfg(feature = "lfn")]
use crate::dir::LfnBuffer;
use crate::dir::{Dir, DirRawStream};
use crate::error::{Error, IoError};
use crate::file::File;
use crate::fs::{FatType, FileSystem, OemCpConverter, ReadWriteSeek};
use crate::io::{self, Read, Write};
use crate::time::{Date, DateTime};

bitflags! {
    /// A FAT file attributes.
    #[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FileAttributes: u8 {
        const READ_ONLY  = 0x01;
        const HIDDEN     = 0x02;
        const SYSTEM     = 0x04;
        const VOLUME_ID  = 0x08;
        const DIRECTORY  = 0x10;
        const ARCHIVE    = 0x20;
        const LFN        = Self::READ_ONLY.bits() | Self::HIDDEN.bits()
                         | Self::SYSTEM.bits() | Self::VOLUME_ID.bits();
    }
}

// Size of single directory entry in bytes
pub(crate) const DIR_ENTRY_SIZE: u32 = 32;

// Directory entry flags available in first byte of the short name
pub(crate) const DIR_ENTRY_DELETED_FLAG: u8 = 0xE5;
pub(crate) const DIR_ENTRY_REALLY_E5_FLAG: u8 = 0x05;

// Short file name field size in bytes (besically 8 + 3)
pub(crate) const SFN_SIZE: usize = 11;

// Byte used for short name padding
pub(crate) const SFN_PADDING: u8 = b' ';

// Length in characters of a LFN fragment packed in one directory entry
pub(crate) const LFN_PART_LEN: usize = 13;

// Bit used in order field to mark last LFN entry
#[cfg(feature = "lfn")]
pub(crate) const LFN_ENTRY_LAST_FLAG: u8 = 0x40;

// Character to upper case conversion which supports Unicode only if `unicode` feature is enabled
#[cfg(feature = "unicode")]
fn char_to_uppercase(c: char) -> char::ToUppercase {
    c.to_uppercase()
}
#[cfg(not(feature = "unicode"))]
fn char_to_uppercase(c: char) -> iter::Once<char> {
    iter::once(c.to_ascii_uppercase())
}

/// Decoded file short name
#[derive(Clone, Debug, Default)]
pub(crate) struct ShortName {
    name: [u8; 12],
    len: u8,
}

impl ShortName {
    pub(crate) fn new(raw_name: &[u8; SFN_SIZE]) -> Self {
        // get name components length by looking for space character
        let name_len = raw_name[0..8]
            .iter()
            .rposition(|x| *x != SFN_PADDING)
            .map_or(0, |p| p + 1);
        let ext_len = raw_name[8..11]
            .iter()
            .rposition(|x| *x != SFN_PADDING)
            .map_or(0, |p| p + 1);
        let mut name = [SFN_PADDING; 12];
        name[..name_len].copy_from_slice(&raw_name[..name_len]);
        let total_len = if ext_len > 0 {
            name[name_len] = b'.';
            name[name_len + 1..name_len + 1 + ext_len].copy_from_slice(&raw_name[8..8 + ext_len]);
            // Return total name length
            name_len + 1 + ext_len
        } else {
            // No extension - return length of name part
            name_len
        };
        // FAT encodes character 0xE5 as 0x05 because 0xE5 marks deleted files
        if name[0] == DIR_ENTRY_REALLY_E5_FLAG {
            name[0] = 0xE5;
        }
        // Short names in FAT filesystem are encoded in OEM code-page
        Self {
            name,
            len: total_len as u8,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.name[..usize::from(self.len)]
    }

    #[cfg(feature = "alloc")]
    fn to_string<OCC: OemCpConverter>(&self, oem_cp_converter: &OCC) -> String {
        // Strip non-ascii characters from short name
        self.as_bytes()
            .iter()
            .copied()
            .map(|c| oem_cp_converter.decode(c))
            .collect()
    }

    fn eq_ignore_case<OCC: OemCpConverter>(&self, name: &str, oem_cp_converter: &OCC) -> bool {
        // Convert name to UTF-8 character iterator
        let byte_iter = self.as_bytes().iter().copied();
        let char_iter = byte_iter.map(|c| oem_cp_converter.decode(c));
        // Compare interators ignoring case
        let uppercase_char_iter = char_iter.flat_map(char_to_uppercase);
        uppercase_char_iter.eq(name.chars().flat_map(char_to_uppercase))
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct DirFileEntryData {
    name: [u8; SFN_SIZE],
    attrs: FileAttributes,
    reserved_0: u8,
    create_time_0: u8,
    create_time_1: u16,
    create_date: u16,
    access_date: u16,
    first_cluster_hi: u16,
    modify_time: u16,
    modify_date: u16,
    first_cluster_lo: u16,
    size: u32,
}

impl DirFileEntryData {
    pub(crate) fn new(name: [u8; SFN_SIZE], attrs: FileAttributes) -> Self {
        Self {
            name,
            attrs,
            ..Self::default()
        }
    }

    pub(crate) fn renamed(&self, new_name: [u8; SFN_SIZE]) -> Self {
        let mut sfn_entry = self.clone();
        sfn_entry.name = new_name;
        sfn_entry
    }

    pub(crate) fn name(&self) -> &[u8; SFN_SIZE] {
        &self.name
    }

    #[cfg(feature = "alloc")]
    fn lowercase_name(&self) -> ShortName {
        let mut name_copy: [u8; SFN_SIZE] = self.name;
        if self.lowercase_basename() {
            name_copy[..8].make_ascii_lowercase();
        }
        if self.lowercase_ext() {
            name_copy[8..].make_ascii_lowercase();
        }
        ShortName::new(&name_copy)
    }

    pub(crate) fn first_cluster(&self, fat_type: FatType) -> Option<u32> {
        let first_cluster_hi = if fat_type == FatType::Fat32 {
            self.first_cluster_hi
        } else {
            0
        };
        let n = (u32::from(first_cluster_hi) << 16) | u32::from(self.first_cluster_lo);
        if n == 0 {
            None
        } else {
            Some(n)
        }
    }

    pub(crate) fn set_first_cluster(&mut self, cluster: Option<u32>, fat_type: FatType) {
        let n = cluster.unwrap_or(0);
        if fat_type == FatType::Fat32 {
            self.first_cluster_hi = (n >> 16) as u16;
        }
        self.first_cluster_lo = (n & 0xFFFF) as u16;
    }

    pub(crate) fn size(&self) -> Option<u32> {
        if self.is_file() {
            Some(self.size)
        } else {
            None
        }
    }

    fn set_size(&mut self, size: u32) {
        self.size = size;
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.attrs.contains(FileAttributes::DIRECTORY)
    }

    fn is_file(&self) -> bool {
        !self.is_dir()
    }

    fn lowercase_basename(&self) -> bool {
        self.reserved_0 & (1 << 3) != 0
    }

    fn lowercase_ext(&self) -> bool {
        self.reserved_0 & (1 << 4) != 0
    }

    fn created(&self) -> DateTime {
        DateTime::decode(self.create_date, self.create_time_1, self.create_time_0)
    }

    fn accessed(&self) -> Date {
        Date::decode(self.access_date)
    }

    fn modified(&self) -> DateTime {
        DateTime::decode(self.modify_date, self.modify_time, 0)
    }

    pub(crate) fn set_created(&mut self, date_time: DateTime) {
        self.create_date = date_time.date.encode();
        let encoded_time = date_time.time.encode();
        self.create_time_1 = encoded_time.0;
        self.create_time_0 = encoded_time.1;
    }

    pub(crate) fn set_accessed(&mut self, date: Date) {
        self.access_date = date.encode();
    }

    pub(crate) fn set_modified(&mut self, date_time: DateTime) {
        self.modify_date = date_time.date.encode();
        self.modify_time = date_time.time.encode().0;
    }

    /// The entry as it is on the disk.
    fn to_bytes(&self) -> [u8; DIR_ENTRY_SIZE as usize] {
        let mut raw = [0; DIR_ENTRY_SIZE as usize];
        raw[..SFN_SIZE].copy_from_slice(&self.name);
        raw[11] = self.attrs.bits();
        raw[12] = self.reserved_0;
        raw[13] = self.create_time_0;
        raw[14..16].copy_from_slice(&self.create_time_1.to_le_bytes());
        raw[16..18].copy_from_slice(&self.create_date.to_le_bytes());
        raw[18..20].copy_from_slice(&self.access_date.to_le_bytes());
        raw[20..22].copy_from_slice(&self.first_cluster_hi.to_le_bytes());
        raw[22..24].copy_from_slice(&self.modify_time.to_le_bytes());
        raw[24..26].copy_from_slice(&self.modify_date.to_le_bytes());
        raw[26..28].copy_from_slice(&self.first_cluster_lo.to_le_bytes());
        raw[28..32].copy_from_slice(&self.size.to_le_bytes());
        raw
    }

    fn from_bytes(raw: &[u8; DIR_ENTRY_SIZE as usize]) -> Self {
        let u16_at = |at: usize| u16::from_le_bytes([raw[at], raw[at + 1]]);
        let mut name = [0; SFN_SIZE];
        name.copy_from_slice(&raw[..SFN_SIZE]);
        Self {
            name,
            attrs: FileAttributes::from_bits_truncate(raw[11]),
            reserved_0: raw[12],
            create_time_0: raw[13],
            create_time_1: u16_at(14),
            create_date: u16_at(16),
            access_date: u16_at(18),
            first_cluster_hi: u16_at(20),
            modify_time: u16_at(22),
            modify_date: u16_at(24),
            first_cluster_lo: u16_at(26),
            size: u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]),
        }
    }

    // Eclipse: one write of the whole entry. Upstream wrote it a field at
    // a time, a dozen writes of the device stream for each entry.
    pub(crate) fn serialize<W: Write>(&self, wrt: &mut W) -> Result<(), W::Error> {
        wrt.write_all(&self.to_bytes())
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.name[0] == DIR_ENTRY_DELETED_FLAG
    }

    pub(crate) fn set_deleted(&mut self) {
        self.name[0] = DIR_ENTRY_DELETED_FLAG;
    }

    pub(crate) fn is_end(&self) -> bool {
        self.name[0] == 0
    }

    pub(crate) fn is_volume(&self) -> bool {
        self.attrs.contains(FileAttributes::VOLUME_ID)
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct DirLfnEntryData {
    order: u8,
    name_0: [u16; 5],
    attrs: FileAttributes,
    entry_type: u8,
    checksum: u8,
    name_1: [u16; 6],
    reserved_0: u16,
    name_2: [u16; 2],
}

impl DirLfnEntryData {
    pub(crate) fn new(order: u8, checksum: u8) -> Self {
        Self {
            order,
            checksum,
            attrs: FileAttributes::LFN,
            ..Self::default()
        }
    }

    pub(crate) fn copy_name_from_slice(&mut self, lfn_part: &[u16; LFN_PART_LEN]) {
        self.name_0.copy_from_slice(&lfn_part[0..5]);
        self.name_1.copy_from_slice(&lfn_part[5..5 + 6]);
        self.name_2.copy_from_slice(&lfn_part[11..11 + 2]);
    }

    pub(crate) fn copy_name_to_slice(&self, lfn_part: &mut [u16]) {
        debug_assert_eq!(lfn_part.len(), LFN_PART_LEN);
        lfn_part[0..5].copy_from_slice(&self.name_0);
        lfn_part[5..11].copy_from_slice(&self.name_1);
        lfn_part[11..13].copy_from_slice(&self.name_2);
    }

    fn to_bytes(&self) -> [u8; DIR_ENTRY_SIZE as usize] {
        let mut raw = [0; DIR_ENTRY_SIZE as usize];
        raw[0] = self.order;
        for (dst, ch) in raw[1..11].chunks_exact_mut(2).zip(&self.name_0) {
            dst.copy_from_slice(&ch.to_le_bytes());
        }
        raw[11] = self.attrs.bits();
        raw[12] = self.entry_type;
        raw[13] = self.checksum;
        for (dst, ch) in raw[14..26].chunks_exact_mut(2).zip(&self.name_1) {
            dst.copy_from_slice(&ch.to_le_bytes());
        }
        raw[26..28].copy_from_slice(&self.reserved_0.to_le_bytes());
        for (dst, ch) in raw[28..32].chunks_exact_mut(2).zip(&self.name_2) {
            dst.copy_from_slice(&ch.to_le_bytes());
        }
        raw
    }

    fn from_bytes(raw: &[u8; DIR_ENTRY_SIZE as usize]) -> Self {
        let mut data = Self {
            order: raw[0],
            attrs: FileAttributes::from_bits_truncate(raw[11]),
            entry_type: raw[12],
            checksum: raw[13],
            reserved_0: u16::from_le_bytes([raw[26], raw[27]]),
            ..Self::default()
        };
        let words = |dst: &mut [u16], src: &[u8]| {
            for (dst, src) in dst.iter_mut().zip(src.chunks_exact(2)) {
                *dst = u16::from_le_bytes([src[0], src[1]]);
            }
        };
        words(&mut data.name_0, &raw[1..11]);
        words(&mut data.name_1, &raw[14..26]);
        words(&mut data.name_2, &raw[28..32]);
        data
    }

    // Eclipse: one write of the whole entry, as for a short one.
    pub(crate) fn serialize<W: Write>(&self, wrt: &mut W) -> Result<(), W::Error> {
        wrt.write_all(&self.to_bytes())
    }

    pub(crate) fn order(&self) -> u8 {
        self.order
    }

    pub(crate) fn checksum(&self) -> u8 {
        self.checksum
    }

    pub(crate) fn is_deleted(&self) -> bool {
        self.order == DIR_ENTRY_DELETED_FLAG
    }

    pub(crate) fn set_deleted(&mut self) {
        self.order = DIR_ENTRY_DELETED_FLAG;
    }

    pub(crate) fn is_end(&self) -> bool {
        self.order == 0
    }
}

#[derive(Clone, Debug)]
pub(crate) enum DirEntryData {
    File(DirFileEntryData),
    Lfn(DirLfnEntryData),
}

impl DirEntryData {
    pub(crate) fn serialize<E: IoError, W: Write<Error = Error<E>>>(&self, wrt: &mut W) -> Result<(), Error<E>> {
        trace!("DirEntryData::serialize");
        match self {
            DirEntryData::File(file) => file.serialize(wrt),
            DirEntryData::Lfn(lfn) => lfn.serialize(wrt),
        }
    }

    pub(crate) fn deserialize<E: IoError, R: Read<Error = Error<E>>>(rdr: &mut R) -> Result<Self, Error<E>> {
        trace!("DirEntryData::deserialize");
        // Eclipse: one read of the whole entry. Upstream read it a field
        // at a time -- a dozen reads of the device stream for each entry,
        // each of them a seek and a read of the disk under it -- and a
        // directory is looked through entry by entry for every name
        // opened, made, renamed or removed in it.
        let mut raw = [0; DIR_ENTRY_SIZE as usize];
        match rdr.read_exact(&mut raw) {
            Err(Error::UnexpectedEof) => {
                // entries can occupy all clusters of directory so there is no zero entry at the end
                // handle it here by returning non-existing empty entry
                return Ok(DirEntryData::File(DirFileEntryData::default()));
            }
            Err(err) => {
                return Err(err);
            }
            Ok(()) => {}
        }
        let attrs = FileAttributes::from_bits_truncate(raw[11]);
        if attrs & FileAttributes::LFN == FileAttributes::LFN {
            Ok(DirEntryData::Lfn(DirLfnEntryData::from_bytes(&raw)))
        } else {
            Ok(DirEntryData::File(DirFileEntryData::from_bytes(&raw)))
        }
    }

    pub(crate) fn is_deleted(&self) -> bool {
        match self {
            DirEntryData::File(file) => file.is_deleted(),
            DirEntryData::Lfn(lfn) => lfn.is_deleted(),
        }
    }

    pub(crate) fn set_deleted(&mut self) {
        match self {
            DirEntryData::File(file) => file.set_deleted(),
            DirEntryData::Lfn(lfn) => lfn.set_deleted(),
        }
    }

    pub(crate) fn is_end(&self) -> bool {
        match self {
            DirEntryData::File(file) => file.is_end(),
            DirEntryData::Lfn(lfn) => lfn.is_end(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct DirEntryEditor {
    data: DirFileEntryData,
    pos: u64,
    dirty: bool,
}

impl DirEntryEditor {
    fn new(data: DirFileEntryData, pos: u64) -> Self {
        Self {
            data,
            pos,
            dirty: false,
        }
    }

    pub(crate) fn inner(&self) -> &DirFileEntryData {
        &self.data
    }

    pub(crate) fn set_first_cluster(&mut self, first_cluster: Option<u32>, fat_type: FatType) {
        if first_cluster != self.data.first_cluster(fat_type) {
            self.data.set_first_cluster(first_cluster, fat_type);
            self.dirty = true;
        }
    }

    pub(crate) fn set_size(&mut self, size: u32) {
        match self.data.size() {
            Some(n) if size != n => {
                self.data.set_size(size);
                self.dirty = true;
            }
            _ => {}
        }
    }

    pub(crate) fn set_created(&mut self, date_time: DateTime) {
        if date_time != self.data.created() {
            self.data.set_created(date_time);
            self.dirty = true;
        }
    }

    pub(crate) fn set_accessed(&mut self, date: Date) {
        if date != self.data.accessed() {
            self.data.set_accessed(date);
            self.dirty = true;
        }
    }

    pub(crate) fn set_modified(&mut self, date_time: DateTime) {
        if date_time != self.data.modified() {
            self.data.set_modified(date_time);
            self.dirty = true;
        }
    }

    pub(crate) fn flush<IO: ReadWriteSeek, TP, OCC>(&mut self, fs: &FileSystem<IO, TP, OCC>) -> Result<(), IO::Error> {
        if self.dirty {
            self.write(fs)?;
            self.dirty = false;
        }
        Ok(())
    }

    fn write<IO: ReadWriteSeek, TP, OCC>(&self, fs: &FileSystem<IO, TP, OCC>) -> Result<(), IO::Error> {
        let mut disk = fs.disk.borrow_mut();
        disk.seek(io::SeekFrom::Start(self.pos))?;
        self.data.serialize(&mut *disk)
    }
}

/// A FAT directory entry.
///
/// `DirEntry` is returned by `DirIter` when reading a directory.
#[derive(Clone)]
pub struct DirEntry<'a, IO: ReadWriteSeek, TP, OCC> {
    pub(crate) data: DirFileEntryData,
    pub(crate) short_name: ShortName,
    #[cfg(feature = "lfn")]
    pub(crate) lfn_utf16: LfnBuffer,
    pub(crate) entry_pos: u64,
    pub(crate) offset_range: (u64, u64),
    pub(crate) fs: &'a FileSystem<IO, TP, OCC>,
}

#[allow(clippy::len_without_is_empty)]
impl<'a, IO: ReadWriteSeek, TP, OCC: OemCpConverter> DirEntry<'a, IO, TP, OCC> {
    /// Returns short file name.
    ///
    /// Non-ASCII characters are replaced by the replacement character (U+FFFD).
    #[cfg(feature = "alloc")]
    #[must_use]
    pub fn short_file_name(&self) -> String {
        self.short_name.to_string(&self.fs.options.oem_cp_converter)
    }

    /// Returns short file name as byte array slice.
    ///
    /// Characters are encoded in the OEM codepage.
    #[must_use]
    pub fn short_file_name_as_bytes(&self) -> &[u8] {
        self.short_name.as_bytes()
    }

    /// Returns long file name as u16 array slice.
    ///
    /// Characters are encoded in the UCS-2 encoding.
    #[cfg(feature = "lfn")]
    #[must_use]
    pub fn long_file_name_as_ucs2_units(&self) -> Option<&[u16]> {
        if self.lfn_utf16.len() > 0 {
            Some(self.lfn_utf16.as_ucs2_units())
        } else {
            None
        }
    }

    /// Returns long file name or if it doesn't exist fallbacks to short file name.
    #[cfg(feature = "alloc")]
    #[must_use]
    pub fn file_name(&self) -> String {
        #[cfg(feature = "lfn")]
        {
            let lfn_opt = self.long_file_name_as_ucs2_units();
            if let Some(lfn) = lfn_opt {
                return String::from_utf16_lossy(lfn);
            }
        }

        self.data.lowercase_name().to_string(&self.fs.options.oem_cp_converter)
    }

    /// Returns file attributes.
    #[must_use]
    pub fn attributes(&self) -> FileAttributes {
        self.data.attrs
    }

    /// Checks if entry belongs to directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.data.is_dir()
    }

    /// Checks if entry belongs to regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.data.is_file()
    }

    pub(crate) fn first_cluster(&self) -> Option<u32> {
        self.data.first_cluster(self.fs.fat_type())
    }

    fn editor(&self) -> DirEntryEditor {
        DirEntryEditor::new(self.data.clone(), self.entry_pos)
    }

    pub(crate) fn is_same_entry(&self, other: &DirEntry<IO, TP, OCC>) -> bool {
        self.entry_pos == other.entry_pos
    }

    /// Returns `File` struct for this entry.
    ///
    /// # Panics
    ///
    /// Will panic if this is not a file.
    #[must_use]
    pub fn to_file(&self) -> File<'a, IO, TP, OCC> {
        assert!(!self.is_dir(), "Not a file entry");
        File::new(self.first_cluster(), Some(self.editor()), self.fs)
    }

    /// Returns `Dir` struct for this entry.
    ///
    /// # Panics
    ///
    /// Will panic if this is not a directory.
    #[must_use]
    pub fn to_dir(&self) -> Dir<'a, IO, TP, OCC> {
        assert!(self.is_dir(), "Not a directory entry");
        match self.first_cluster() {
            Some(n) => {
                let file = File::new(Some(n), Some(self.editor()), self.fs);
                Dir::new(DirRawStream::File(file), self.fs)
            }
            None => self.fs.root_dir(),
        }
    }

    /// Returns file size or 0 for directory.
    #[must_use]
    pub fn len(&self) -> u64 {
        u64::from(self.data.size)
    }

    /// Returns file creation date and time.
    ///
    /// Resolution of the time field is 1/100s.
    #[must_use]
    pub fn created(&self) -> DateTime {
        self.data.created()
    }

    /// Returns file last access date.
    #[must_use]
    pub fn accessed(&self) -> Date {
        self.data.accessed()
    }

    /// Returns file last modification date and time.
    ///
    /// Resolution of the time field is 2s.
    #[must_use]
    pub fn modified(&self) -> DateTime {
        self.data.modified()
    }

    pub(crate) fn raw_short_name(&self) -> &[u8; SFN_SIZE] {
        &self.data.name
    }

    #[cfg(feature = "lfn")]
    fn eq_name_lfn(&self, name: &str) -> bool {
        if let Some(lfn) = self.long_file_name_as_ucs2_units() {
            let self_decode_iter = char::decode_utf16(lfn.iter().copied());
            let mut other_uppercase_iter = name.chars().flat_map(char_to_uppercase);
            for decode_result in self_decode_iter {
                if let Ok(self_char) = decode_result {
                    for self_uppercase_char in char_to_uppercase(self_char) {
                        // compare each character in uppercase
                        if Some(self_uppercase_char) != other_uppercase_iter.next() {
                            return false;
                        }
                    }
                } else {
                    // decoding failed
                    return false;
                }
            }
            // both iterators should be at the end here
            other_uppercase_iter.next().is_none()
        } else {
            // entry has no long name
            false
        }
    }

    pub(crate) fn eq_name(&self, name: &str) -> bool {
        #[cfg(feature = "lfn")]
        {
            if self.eq_name_lfn(name) {
                return true;
            }
        }

        self.short_name.eq_ignore_case(name, &self.fs.options.oem_cp_converter)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> fmt::Debug for DirEntry<'_, IO, TP, OCC> {
    fn fmt(&self, f: &mut fmt::Formatter) -> Result<(), fmt::Error> {
        self.data.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::LossyOemCpConverter;

    /// A reader that counts how many times it is read.
    struct Counted<'a>(&'a [u8], usize);

    impl io::IoBase for Counted<'_> {
        type Error = Error<()>;
    }

    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let n = buf.len().min(self.0.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            self.1 += 1;
            Ok(n)
        }
    }

    /// Where a file's data begins is written in **two halves**, sixteen
    /// bits apart in the entry -- the high half at offset 20 and the low
    /// at 26 -- and the high half only counts on FAT32, because on
    /// FAT12/FAT16 those two bytes are not the cluster at all. Nothing
    /// measured the join, nor the type, nor that writing it on a FAT16
    /// leaves the high half alone: a wrong shift or a swapped half sends
    /// every open to the wrong place on the disk.
    #[test]
    fn el_primer_cluster_se_junta_de_dos_mitades_y_solo_en_fat32() {
        let mut raw = [0_u8; 32];
        raw[11] = FileAttributes::ARCHIVE.bits();
        // High half 0x1234 at 20, low half 0x5678 at 26.
        raw[20..22].copy_from_slice(&0x1234_u16.to_le_bytes());
        raw[26..28].copy_from_slice(&0x5678_u16.to_le_bytes());
        let entry = DirFileEntryData::from_bytes(&raw);

        assert_eq!(
            entry.first_cluster(FatType::Fat32),
            Some(0x1234_5678),
            "en FAT32 la mitad alta son los 16 bits de arriba"
        );
        for fat_type in [FatType::Fat12, FatType::Fat16] {
            assert_eq!(
                entry.first_cluster(fat_type),
                Some(0x5678),
                "en {fat_type:?} la mitad alta no es parte del cluster"
            );
        }

        // Zero is "no cluster at all", not cluster zero.
        let mut empty = [0_u8; 32];
        empty[11] = FileAttributes::ARCHIVE.bits();
        assert_eq!(DirFileEntryData::from_bytes(&empty).first_cluster(FatType::Fat32), None);
        // And on a FAT16 whose high half holds junk -- which a formatter
        // is allowed to leave there -- the entry still has no cluster.
        let mut junk = empty;
        junk[20..22].copy_from_slice(&0xBEEF_u16.to_le_bytes());
        assert_eq!(DirFileEntryData::from_bytes(&junk).first_cluster(FatType::Fat16), None);
        assert_eq!(
            DirFileEntryData::from_bytes(&junk).first_cluster(FatType::Fat32),
            Some(0xBEEF_0000)
        );

        // Writing it: on FAT32 both halves, on FAT16 only the low one.
        let mut entry = DirFileEntryData::from_bytes(&raw);
        entry.set_first_cluster(Some(0x0ABC_DEF0), FatType::Fat32);
        assert_eq!(entry.to_bytes()[20..22], 0x0ABC_u16.to_le_bytes());
        assert_eq!(entry.to_bytes()[26..28], 0xDEF0_u16.to_le_bytes());

        let mut entry = DirFileEntryData::from_bytes(&raw);
        entry.set_first_cluster(Some(0x0ABC_DEF0), FatType::Fat16);
        assert_eq!(
            entry.to_bytes()[20..22],
            0x1234_u16.to_le_bytes(),
            "en FAT16 la mitad alta se queda como estaba"
        );
        assert_eq!(entry.to_bytes()[26..28], 0xDEF0_u16.to_le_bytes());
    }

    /// The first byte of an entry says three different things and they
    /// are not the same thing: `0xE5` is a deleted entry, zero is the end
    /// of the directory, and anything else is a name. Confusing them is
    /// how a scan stops at the first deleted file and hides every entry
    /// after it, or walks past the end of the directory into whatever the
    /// cluster holds. Both kinds of entry carry the marker, the long ones
    /// in their order byte.
    #[test]
    fn el_borrado_y_el_final_de_un_directorio_no_son_el_mismo_byte() {
        let mut raw = [0x41_u8; 32];
        raw[11] = FileAttributes::ARCHIVE.bits();

        let named = DirFileEntryData::from_bytes(&raw);
        assert!(!named.is_deleted() && !named.is_end(), "una entrada con nombre");

        let mut deleted = raw;
        deleted[0] = 0xE5;
        let deleted = DirFileEntryData::from_bytes(&deleted);
        assert!(deleted.is_deleted(), "0xE5 es una entrada borrada");
        assert!(!deleted.is_end(), "pero no es el final del directorio");

        let mut end = raw;
        end[0] = 0;
        let end = DirFileEntryData::from_bytes(&end);
        assert!(end.is_end(), "el cero es el final del directorio");
        assert!(!end.is_deleted(), "y no es una entrada borrada");

        // Marking one deleted writes 0xE5, which is not zero: an entry
        // marked with a zero would end the directory and hide the rest.
        let mut marked = DirFileEntryData::from_bytes(&raw);
        marked.set_deleted();
        assert_eq!(marked.to_bytes()[0], 0xE5);
        assert!(marked.is_deleted() && !marked.is_end());

        // And the same three answers on a long-name entry, in its order
        // byte.
        let mut lfn_raw = [0x41_u8; 32];
        lfn_raw[11] = FileAttributes::LFN.bits();
        lfn_raw[0] = 0xE5;
        let lfn = DirLfnEntryData::from_bytes(&lfn_raw);
        assert!(lfn.is_deleted() && !lfn.is_end());
        lfn_raw[0] = 0;
        let lfn = DirLfnEntryData::from_bytes(&lfn_raw);
        assert!(lfn.is_end() && !lfn.is_deleted());
        lfn_raw[0] = 0x43;
        let mut lfn = DirLfnEntryData::from_bytes(&lfn_raw);
        assert!(!lfn.is_end() && !lfn.is_deleted());
        lfn.set_deleted();
        assert_eq!(lfn.to_bytes()[0], 0xE5);
        assert!(lfn.is_deleted() && !lfn.is_end());
    }

    /// Three different things live in the attribute byte and two of them
    /// were read by nothing: a directory, and the volume label. They are
    /// different bits, and a volume label read as a directory is a
    /// directory whose first cluster is zero -- the root -- so opening it
    /// walks the root directory again. A directory also has **no size**:
    /// the size field of a directory entry is zero on the disk and means
    /// nothing, so reading it as a length gives every directory a length
    /// of zero bytes.
    #[test]
    fn el_directorio_la_etiqueta_de_volumen_y_el_tamano() {
        let mut raw = [0x41_u8; 32];
        raw[28..32].copy_from_slice(&1234_u32.to_le_bytes());

        raw[11] = FileAttributes::ARCHIVE.bits();
        let file = DirFileEntryData::from_bytes(&raw);
        assert!(!file.is_dir() && !file.is_volume());
        assert_eq!(file.size(), Some(1234), "un fichero si tiene tamano");

        raw[11] = FileAttributes::DIRECTORY.bits();
        let dir = DirFileEntryData::from_bytes(&raw);
        assert!(dir.is_dir() && !dir.is_volume());
        assert_eq!(dir.size(), None, "un directorio no tiene tamano");

        raw[11] = FileAttributes::VOLUME_ID.bits();
        let volume = DirFileEntryData::from_bytes(&raw);
        assert!(volume.is_volume(), "la etiqueta de volumen es su propio bit");
        assert!(!volume.is_dir(), "y no es un directorio");
        assert_eq!(volume.size(), Some(1234));
    }

    /// A long name is thirteen UCS-2 units per entry, and they are **not
    /// contiguous**: five of them, then the attribute, type and checksum
    /// bytes, then six more, then the reserved word, then the last two.
    /// Nothing measured that split, in either direction, so a name put
    /// together one unit out of place -- which is every file with a long
    /// name on the volume -- went unnoticed.
    #[test]
    fn un_nombre_largo_va_partido_en_cinco_seis_y_dos() {
        let part: [u16; 13] = core::array::from_fn(|i| 0x0041 + i as u16);
        let mut lfn = DirLfnEntryData::new(0x43, 0x5A);
        lfn.copy_name_from_slice(&part);

        // Written out: the three groups at their three offsets.
        let raw = lfn.to_bytes();
        assert_eq!(raw[0], 0x43, "el byte de orden");
        assert_eq!(raw[11], FileAttributes::LFN.bits(), "una entrada de nombre largo");
        assert_eq!(raw[13], 0x5A, "la suma de comprobacion del nombre corto");
        for (i, unit) in part.iter().enumerate() {
            let at = match i {
                0..=4 => 1 + i * 2,
                5..=10 => 14 + (i - 5) * 2,
                _ => 28 + (i - 11) * 2,
            };
            assert_eq!(
                u16::from_le_bytes([raw[at], raw[at + 1]]),
                *unit,
                "la unidad {i} del nombre va en el byte {at}"
            );
        }

        // And back: the whole thirteen, in order, from those offsets.
        let mut back = [0_u16; 13];
        DirLfnEntryData::from_bytes(&raw).copy_name_to_slice(&mut back);
        assert_eq!(back, part);
        assert_eq!(DirLfnEntryData::from_bytes(&raw).order(), 0x43);
        assert_eq!(DirLfnEntryData::from_bytes(&raw).checksum(), 0x5A);
    }

    /// The order byte of a long-name entry carries its sequence number
    /// **and** the flag that marks the last entry of the name, in the top
    /// bits, and [`order`](DirLfnEntryData::order) hands back the byte
    /// whole: masking the flag off here would lose the only thing that
    /// says where a name ends.
    #[test]
    fn el_byte_de_orden_de_un_nombre_largo_se_devuelve_entero() {
        let lfn = DirLfnEntryData::new(0x41, 0);
        assert_eq!(lfn.order(), 0x41, "el numero 1 con el bit de ultima entrada");
        let lfn = DirLfnEntryData::new(0x02, 0);
        assert_eq!(lfn.order(), 0x02, "y el numero 2 sin el");
    }

    /// The flag that says a short name is to be shown with its extension
    /// in lower case covers the **extension**, bytes 8 to 11, and the
    /// other flag covers the first eight. Taking one byte too many lowers
    /// the last letter of the base name as well, which is a different
    /// name on screen from the one on the disk.
    #[test]
    fn la_minuscula_de_la_extension_empieza_en_el_byte_8() {
        let mut raw = [b' '; 32];
        raw[..8].copy_from_slice(b"ABCDEFGH");
        raw[8..11].copy_from_slice(b"TXT");
        raw[11] = FileAttributes::ARCHIVE.bits();
        // Only the extension flag, bit 4.
        raw[12] = 1 << 4;
        let entry = DirFileEntryData::from_bytes(&raw);
        assert_eq!(
            entry.lowercase_name().to_string(&LossyOemCpConverter::new()),
            "ABCDEFGH.txt",
            "la extension en minuscula, el nombre no"
        );

        // Only the base-name flag, bit 3.
        raw[12] = 1 << 3;
        let entry = DirFileEntryData::from_bytes(&raw);
        assert_eq!(
            entry.lowercase_name().to_string(&LossyOemCpConverter::new()),
            "abcdefgh.TXT",
            "el nombre en minuscula, la extension no"
        );

        // Both.
        raw[12] = (1 << 3) | (1 << 4);
        let entry = DirFileEntryData::from_bytes(&raw);
        assert_eq!(
            entry.lowercase_name().to_string(&LossyOemCpConverter::new()),
            "abcdefgh.txt"
        );
    }

    #[test]
    fn an_entry_is_read_in_one_piece_and_written_back_as_it_was() {
        // A short entry and a long-name one, every byte different.
        let mut short: [u8; 32] = core::array::from_fn(|i| 0x41 + i as u8);
        short[11] = FileAttributes::ARCHIVE.bits();
        let mut long: [u8; 32] = core::array::from_fn(|i| 0x80 + i as u8);
        long[11] = FileAttributes::LFN.bits();
        for (raw, is_long) in [(short, false), (long, true)] {
            let mut rdr = Counted(&raw, 0);
            let entry = DirEntryData::deserialize(&mut rdr).unwrap();
            assert_eq!(rdr.1, 1);
            assert_eq!(matches!(entry, DirEntryData::Lfn(_)), is_long);
            let written = match &entry {
                DirEntryData::File(file) => file.to_bytes(),
                DirEntryData::Lfn(lfn) => lfn.to_bytes(),
            };
            assert_eq!(written, raw);
        }
        // The fields are where they were.
        let DirEntryData::File(file) = DirEntryData::deserialize(&mut Counted(&short, 0)).unwrap() else {
            panic!("a short entry");
        };
        assert_eq!(file.name, short[..11]);
        assert_eq!(
            file.size,
            u32::from_le_bytes([short[28], short[29], short[30], short[31]])
        );
        assert_eq!(file.first_cluster_lo, u16::from_le_bytes([short[26], short[27]]));
        assert_eq!(file.first_cluster_hi, u16::from_le_bytes([short[20], short[21]]));
        // A directory that ends without an end entry reads as one.
        let end = DirEntryData::deserialize(&mut Counted(&[], 0)).unwrap();
        assert!(end.is_end());
    }

    #[test]
    fn short_name_with_ext() {
        let oem_cp_conv = LossyOemCpConverter::new();
        assert_eq!(ShortName::new(b"FOO     BAR").to_string(&oem_cp_conv), "FOO.BAR");
        assert_eq!(ShortName::new(b"LOOK AT M E").to_string(&oem_cp_conv), "LOOK AT.M E");
        assert_eq!(
            ShortName::new(b"\x99OOK AT M \x99").to_string(&oem_cp_conv),
            "\u{FFFD}OOK AT.M \u{FFFD}"
        );
        assert!(ShortName::new(b"\x99OOK AT M \x99").eq_ignore_case("\u{FFFD}OOK AT.M \u{FFFD}", &oem_cp_conv));
    }

    #[test]
    fn short_name_without_ext() {
        let oem_cp_conv = LossyOemCpConverter::new();
        assert_eq!(ShortName::new(b"FOO        ").to_string(&oem_cp_conv), "FOO");
        assert_eq!(ShortName::new(b"LOOK AT    ").to_string(&oem_cp_conv), "LOOK AT");
    }

    #[test]
    fn short_name_eq_ignore_case() {
        let oem_cp_conv = LossyOemCpConverter::new();
        let raw_short_name: &[u8; SFN_SIZE] = b"\x99OOK AT M \x99";
        assert!(ShortName::new(raw_short_name).eq_ignore_case("\u{FFFD}OOK AT.M \u{FFFD}", &oem_cp_conv));
        assert!(ShortName::new(raw_short_name).eq_ignore_case("\u{FFFD}ook AT.m \u{FFFD}", &oem_cp_conv));
    }

    #[test]
    fn short_name_05_changed_to_e5() {
        let raw_short_name = [0x05; SFN_SIZE];
        assert_eq!(
            ShortName::new(&raw_short_name).as_bytes(),
            [0xE5, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, 0x05, b'.', 0x05, 0x05, 0x05]
        );
    }

    #[test]
    fn lowercase_short_name() {
        let oem_cp_conv = LossyOemCpConverter::new();
        let raw_short_name: &[u8; SFN_SIZE] = b"FOO     RS ";
        let mut raw_entry = DirFileEntryData {
            name: *raw_short_name,
            reserved_0: (1 << 3) | (1 << 4),
            ..DirFileEntryData::default()
        };
        assert_eq!(raw_entry.lowercase_name().to_string(&oem_cp_conv), "foo.rs");
        raw_entry.reserved_0 = 1 << 3;
        assert_eq!(raw_entry.lowercase_name().to_string(&oem_cp_conv), "foo.RS");
        raw_entry.reserved_0 = 1 << 4;
        assert_eq!(raw_entry.lowercase_name().to_string(&oem_cp_conv), "FOO.rs");
        raw_entry.reserved_0 = 0;
        assert_eq!(raw_entry.lowercase_name().to_string(&oem_cp_conv), "FOO.RS");
    }
}
