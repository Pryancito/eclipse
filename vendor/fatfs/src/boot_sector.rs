use core::slice;

use crate::dir_entry::DIR_ENTRY_SIZE;
use crate::error::{Error, IoError};
use crate::fs::{FatType, FormatVolumeOptions, FsStatusFlags};
use crate::io::{Read, ReadLeExt, Write, WriteLeExt};
use crate::table::RESERVED_FAT_ENTRIES;

const BITS_PER_BYTE: u32 = 8;
const KB_32: u32 = 1024;
const KB_64: u64 = 1024;
const MB_64: u64 = KB_64 * 1024;
const GB_64: u64 = MB_64 * 1024;

#[derive(Default, Debug, Clone)]
pub(crate) struct BiosParameterBlock {
    pub(crate) bytes_per_sector: u16,
    pub(crate) sectors_per_cluster: u8,
    pub(crate) reserved_sectors: u16,
    pub(crate) fats: u8,
    pub(crate) root_entries: u16,
    pub(crate) total_sectors_16: u16,
    pub(crate) media: u8,
    pub(crate) sectors_per_fat_16: u16,
    pub(crate) sectors_per_track: u16,
    pub(crate) heads: u16,
    pub(crate) hidden_sectors: u32,
    pub(crate) total_sectors_32: u32,

    // Extended BIOS Parameter Block
    pub(crate) sectors_per_fat_32: u32,
    pub(crate) extended_flags: u16,
    pub(crate) fs_version: u16,
    pub(crate) root_dir_first_cluster: u32,
    pub(crate) fs_info_sector: u16,
    pub(crate) backup_boot_sector: u16,
    pub(crate) reserved_0: [u8; 12],
    pub(crate) drive_num: u8,
    pub(crate) reserved_1: u8,
    pub(crate) ext_sig: u8,
    pub(crate) volume_id: u32,
    pub(crate) volume_label: [u8; 11],
    pub(crate) fs_type_label: [u8; 8],
}

impl BiosParameterBlock {
    fn deserialize<R: Read>(rdr: &mut R) -> Result<Self, R::Error> {
        let mut bpb = Self {
            bytes_per_sector: rdr.read_u16_le()?,
            sectors_per_cluster: rdr.read_u8()?,
            reserved_sectors: rdr.read_u16_le()?,
            fats: rdr.read_u8()?,
            root_entries: rdr.read_u16_le()?,
            total_sectors_16: rdr.read_u16_le()?,
            media: rdr.read_u8()?,
            sectors_per_fat_16: rdr.read_u16_le()?,
            sectors_per_track: rdr.read_u16_le()?,
            heads: rdr.read_u16_le()?,
            hidden_sectors: rdr.read_u32_le()?,
            total_sectors_32: rdr.read_u32_le()?,
            ..Self::default()
        };

        if bpb.is_fat32() {
            bpb.sectors_per_fat_32 = rdr.read_u32_le()?;
            bpb.extended_flags = rdr.read_u16_le()?;
            bpb.fs_version = rdr.read_u16_le()?;
            bpb.root_dir_first_cluster = rdr.read_u32_le()?;
            bpb.fs_info_sector = rdr.read_u16_le()?;
            bpb.backup_boot_sector = rdr.read_u16_le()?;
            rdr.read_exact(&mut bpb.reserved_0)?;
        }

        bpb.drive_num = rdr.read_u8()?;
        bpb.reserved_1 = rdr.read_u8()?;
        bpb.ext_sig = rdr.read_u8()?; // 0x29
        bpb.volume_id = rdr.read_u32_le()?;
        rdr.read_exact(&mut bpb.volume_label)?;
        rdr.read_exact(&mut bpb.fs_type_label)?;

        // when the extended boot signature is anything other than 0x29, the fields are invalid
        if bpb.ext_sig != 0x29 {
            // fields after ext_sig are not used - clean them
            bpb.volume_id = 0;
            bpb.volume_label = [0; 11];
            bpb.fs_type_label = [0; 8];
        }

        Ok(bpb)
    }

    fn serialize<W: Write>(&self, wrt: &mut W) -> Result<(), W::Error> {
        wrt.write_u16_le(self.bytes_per_sector)?;
        wrt.write_u8(self.sectors_per_cluster)?;
        wrt.write_u16_le(self.reserved_sectors)?;
        wrt.write_u8(self.fats)?;
        wrt.write_u16_le(self.root_entries)?;
        wrt.write_u16_le(self.total_sectors_16)?;
        wrt.write_u8(self.media)?;
        wrt.write_u16_le(self.sectors_per_fat_16)?;
        wrt.write_u16_le(self.sectors_per_track)?;
        wrt.write_u16_le(self.heads)?;
        wrt.write_u32_le(self.hidden_sectors)?;
        wrt.write_u32_le(self.total_sectors_32)?;

        if self.is_fat32() {
            wrt.write_u32_le(self.sectors_per_fat_32)?;
            wrt.write_u16_le(self.extended_flags)?;
            wrt.write_u16_le(self.fs_version)?;
            wrt.write_u32_le(self.root_dir_first_cluster)?;
            wrt.write_u16_le(self.fs_info_sector)?;
            wrt.write_u16_le(self.backup_boot_sector)?;
            wrt.write_all(&self.reserved_0)?;
        }

        wrt.write_u8(self.drive_num)?;
        wrt.write_u8(self.reserved_1)?;
        wrt.write_u8(self.ext_sig)?; // 0x29
        wrt.write_u32_le(self.volume_id)?;
        wrt.write_all(&self.volume_label)?;
        wrt.write_all(&self.fs_type_label)?;
        Ok(())
    }

    fn validate_bytes_per_sector<E: IoError>(&self) -> Result<(), Error<E>> {
        if !self.bytes_per_sector.is_power_of_two() {
            error!(
                "invalid bytes_per_sector value in BPB: expected a power of two but got {}",
                self.bytes_per_sector
            );
            return Err(Error::CorruptedFileSystem);
        }
        if self.bytes_per_sector < 512 || self.bytes_per_sector > 4096 {
            error!(
                "invalid bytes_per_sector value in BPB: expected value in range [512, 4096] but got {}",
                self.bytes_per_sector
            );
            return Err(Error::CorruptedFileSystem);
        }
        Ok(())
    }

    fn validate_sectors_per_cluster<E: IoError>(&self) -> Result<(), Error<E>> {
        if !self.sectors_per_cluster.is_power_of_two() {
            error!(
                "invalid sectors_per_cluster value in BPB: expected a power of two but got {}",
                self.sectors_per_cluster
            );
            return Err(Error::CorruptedFileSystem);
        }

        // bytes per sector is u16, sectors per cluster is u8, so guaranteed no overflow in multiplication
        let bytes_per_cluster = u32::from(self.bytes_per_sector) * u32::from(self.sectors_per_cluster);
        let maximum_compatibility_bytes_per_cluster: u32 = 32 * 1024;

        if bytes_per_cluster > maximum_compatibility_bytes_per_cluster {
            // 32k is the largest value to maintain greatest compatibility
            // Many implementations appear to support 64k per cluster, and some may support 128k or larger
            // However, >32k is not as thoroughly tested...
            warn!("fs compatibility: bytes_per_cluster value '{}' in BPB exceeds '{}', and thus may be incompatible with some implementations",
                bytes_per_cluster, maximum_compatibility_bytes_per_cluster);
        }
        Ok(())
    }

    fn validate_reserved_sectors<E: IoError>(&self) -> Result<(), Error<E>> {
        let is_fat32 = self.is_fat32();
        if self.reserved_sectors < 1 {
            error!("invalid reserved_sectors value in BPB: {}", self.reserved_sectors);
            return Err(Error::CorruptedFileSystem);
        }
        if !is_fat32 && self.reserved_sectors != 1 {
            // Microsoft document indicates fat12 and fat16 code exists that presume this value is 1
            warn!(
                "fs compatibility: reserved_sectors value '{}' in BPB is not '1', and thus is incompatible with some implementations",
                self.reserved_sectors
            );
        }
        if is_fat32 && self.backup_boot_sector >= self.reserved_sectors {
            error!(
                "Invalid BPB: expected backup boot-sector to be in the reserved region (sector < {}) but got sector {}",
                self.reserved_sectors, self.backup_boot_sector
            );
            return Err(Error::CorruptedFileSystem);
        }
        if is_fat32 && self.fs_info_sector >= self.reserved_sectors {
            error!(
                "Invalid BPB: expected FSInfo sector to be in the reserved region (sector < {}) but got sector {}",
                self.reserved_sectors, self.fs_info_sector
            );
            return Err(Error::CorruptedFileSystem);
        }
        Ok(())
    }

    fn validate_fats<E: IoError>(&self) -> Result<(), Error<E>> {
        if self.fats == 0 {
            error!("invalid fats value in BPB: {}", self.fats);
            return Err(Error::CorruptedFileSystem);
        }
        if self.fats > 2 {
            // Microsoft document indicates that few implementations support any values other than 1 or 2
            warn!(
                "fs compatibility: numbers of FATs '{}' in BPB is greater than '2', and thus is incompatible with some implementations",
                self.fats
            );
        }
        Ok(())
    }

    fn validate_root_entries<E: IoError>(&self) -> Result<(), Error<E>> {
        let is_fat32 = self.is_fat32();
        if is_fat32 && self.root_entries != 0 {
            error!(
                "Invalid root_entries value in FAT32 BPB: expected 0 but got {}",
                self.root_entries
            );
            return Err(Error::CorruptedFileSystem);
        }
        if !is_fat32 && self.root_entries == 0 {
            error!(
                "Invalid root_entries value in FAT12/FAT16 BPB: expected non-zero value but got {}",
                self.root_entries
            );
            return Err(Error::CorruptedFileSystem);
        }
        if (u32::from(self.root_entries) * DIR_ENTRY_SIZE) % u32::from(self.bytes_per_sector) != 0 {
            warn!("Root entries should fill sectors fully");
        }
        Ok(())
    }

    fn validate_total_sectors<E: IoError>(&self) -> Result<(), Error<E>> {
        if self.is_fat32() && self.total_sectors_16 != 0 {
            // The Microsoft note has this field zero on FAT32, and
            // `mkfs.vfat -F 32` writes it anyway whenever the count fits
            // in 16 bits -- which is every volume up to 32 MiB. Linux
            // takes whichever of the two is non-zero
            // (`total_sectors`, as `fat_fill_super` does) and mounts it,
            // so refusing it here left a FAT32 of 24 MiB unmountable.
            // What cannot be is the two disagreeing, which is checked
            // below.
            warn!(
                "fs compatibility: total_sectors_16 is {} on a FAT32 volume, where the specification has zero",
                self.total_sectors_16
            );
        }
        if self.total_sectors_16 == 0 && self.total_sectors_32 == 0 {
            error!("Invalid BPB: total_sectors_16 or total_sectors_32 should be non-zero");
            return Err(Error::CorruptedFileSystem);
        }
        if self.total_sectors_16 != 0
            && self.total_sectors_32 != 0
            && u32::from(self.total_sectors_16) != self.total_sectors_32
        {
            error!("Invalid BPB: total_sectors_16 and total_sectors_32 are non-zero and have conflicting values");
            return Err(Error::CorruptedFileSystem);
        }
        let total_sectors = self.total_sectors();
        let first_data_sector = self.first_data_sector();
        if total_sectors <= first_data_sector {
            error!(
                "Invalid total_sectors value in BPB: expected value > {} but got {}",
                first_data_sector, total_sectors
            );
            return Err(Error::CorruptedFileSystem);
        }
        Ok(())
    }

    fn validate_sectors_per_fat<E: IoError>(&self) -> Result<(), Error<E>> {
        let is_fat32 = self.is_fat32();
        if is_fat32 && self.sectors_per_fat_32 == 0 {
            error!(
                "Invalid sectors_per_fat_32 value in FAT32 BPB: expected non-zero value but got {}",
                self.sectors_per_fat_32
            );
            return Err(Error::CorruptedFileSystem);
        }
        Ok(())
    }

    fn validate_total_clusters<E: IoError>(&self) -> Result<(), Error<E>> {
        let is_fat32 = self.is_fat32();
        let total_clusters = self.total_clusters();
        let fat_type = self.fat_type();
        // What cannot be: a 16 bit FAT with more clusters than 16 bits
        // name. Linux refuses exactly this one (`total_clusters` over
        // `max_fat(sb)` in `fat_fill_super`) and nothing else about the
        // cluster count.
        if !is_fat32 && total_clusters >= FatType::Fat32.min_clusters() {
            error!(
                "Invalid BPB: {} clusters with a non-zero sectors_per_fat_16, which a 16 bit FAT cannot address",
                total_clusters
            );
            return Err(Error::CorruptedFileSystem);
        }
        // What CAN be, and what this used to refuse: a FAT32 volume
        // below the 65525 clusters the Microsoft note gives FAT32 as its
        // minimum. `mkfs.vfat -F 32` makes them, Linux mounts them, and
        // so does this: the type comes from the BPB, not from here.
        if is_fat32 && total_clusters < FatType::Fat32.min_clusters() {
            warn!(
                "fs compatibility: FAT32 volume with only {} clusters, fewer than the {} FAT32 is specified from; some implementations refuse it",
                total_clusters,
                FatType::Fat32.min_clusters()
            );
        }
        if fat_type == FatType::Fat32 && total_clusters > 0x0FFF_FFFF {
            error!("Invalid BPB: too many clusters {}", total_clusters);
            return Err(Error::CorruptedFileSystem);
        }

        let bits_per_fat_entry = fat_type.bits_per_fat_entry();
        // In 64 bits: the number of bits one FAT holds overflows a `u32`
        // as soon as the FAT passes 512 MiB, which is a FAT32 of about
        // 134 million clusters -- well inside the 0x0FFF_FFFF the check
        // above allows. In 32 bits this multiplication panicked in a
        // debug build and wrapped in a release one, turning the warning
        // below into "FAT is too small" on the largest volumes there are.
        let fat_bits = self.bytes_from_sectors(self.sectors_per_fat()) * u64::from(BITS_PER_BYTE);
        let total_fat_entries = u32::try_from(fat_bits / u64::from(bits_per_fat_entry)).unwrap_or(u32::MAX);
        // And a FAT too small to hold even its two reserved entries
        // allows nothing, rather than wrapping round to four billion.
        let usable_fat_entries = total_fat_entries.saturating_sub(RESERVED_FAT_ENTRIES);
        if usable_fat_entries < total_clusters {
            warn!(
                "FAT is too small (allows allocation of {} clusters) compared to the total number of clusters ({})",
                usable_fat_entries, total_clusters
            );
        }
        Ok(())
    }

    fn validate<E: IoError>(&self) -> Result<(), Error<E>> {
        if self.fs_version != 0 {
            error!("Unsupported filesystem version: expected 0 but got {}", self.fs_version);
            return Err(Error::CorruptedFileSystem);
        }
        self.validate_bytes_per_sector()?;
        self.validate_sectors_per_cluster()?;
        self.validate_reserved_sectors()?;
        self.validate_fats()?;
        self.validate_root_entries()?;
        self.validate_total_sectors()?;
        self.validate_sectors_per_fat()?;
        self.validate_total_clusters()?;
        Ok(())
    }

    pub(crate) fn mirroring_enabled(&self) -> bool {
        self.extended_flags & 0x80 == 0
    }

    pub(crate) fn active_fat(&self) -> u16 {
        // The zero-based number of the active FAT is only valid if mirroring is disabled.
        if self.mirroring_enabled() {
            0
        } else {
            self.extended_flags & 0x0F
        }
    }

    pub(crate) fn status_flags(&self) -> FsStatusFlags {
        FsStatusFlags::decode(self.reserved_1)
    }

    pub(crate) fn is_fat32(&self) -> bool {
        // because this field must be zero on FAT32, and
        // because it must be non-zero on FAT12/FAT16,
        // this provides a simple way to detect FAT32
        self.sectors_per_fat_16 == 0
    }

    /// The FAT type this volume is, decided the way Linux's
    /// `fat_fill_super` decides it: **FAT32 is what the BPB says** --
    /// `sectors_per_fat_16` zero, which [`is_fat32`](Self::is_fat32)
    /// reads -- and the number of clusters only tells FAT12 from FAT16.
    ///
    /// It is NOT `FatType::from_clusters` alone: a FAT32 volume below
    /// 65525 clusters is still a FAT32 volume, with 32 bit FAT entries,
    /// no root directory region and a root that is a cluster chain.
    /// `mkfs.vfat -F 32` makes one out of any volume it is told to, and
    /// of a small volume it makes nothing else, so reading its type from
    /// the cluster count turns, for example, a FAT32 of 24 MiB into a
    /// FAT16 that then fails every check a FAT16 has.
    pub(crate) fn fat_type(&self) -> FatType {
        if self.is_fat32() {
            FatType::Fat32
        } else {
            // Below FAT32: `validate_total_clusters` has refused a
            // 16 bit FAT that would need more clusters than it can
            // address, so this is Fat12 or Fat16.
            FatType::from_clusters(self.total_clusters())
        }
    }

    pub(crate) fn sectors_per_fat(&self) -> u32 {
        if self.is_fat32() {
            self.sectors_per_fat_32
        } else {
            u32::from(self.sectors_per_fat_16)
        }
    }

    pub(crate) fn total_sectors(&self) -> u32 {
        if self.total_sectors_16 == 0 {
            self.total_sectors_32
        } else {
            u32::from(self.total_sectors_16)
        }
    }

    pub(crate) fn reserved_sectors(&self) -> u32 {
        u32::from(self.reserved_sectors)
    }

    pub(crate) fn root_dir_sectors(&self) -> u32 {
        let root_dir_bytes = u32::from(self.root_entries) * DIR_ENTRY_SIZE;
        (root_dir_bytes + u32::from(self.bytes_per_sector) - 1) / u32::from(self.bytes_per_sector)
    }

    pub(crate) fn sectors_per_all_fats(&self) -> u32 {
        // Saturating: these come straight off the disk, and `fats` times
        // `sectors_per_fat_32` overflows a `u32` long before either field
        // runs out of range. A boot sector that overflows it is refused
        // by `validate_total_sectors`, which cannot run until this has
        // answered something.
        u32::from(self.fats).saturating_mul(self.sectors_per_fat())
    }

    pub(crate) fn first_data_sector(&self) -> u32 {
        let root_dir_sectors = self.root_dir_sectors();
        let fat_sectors = self.sectors_per_all_fats();
        self.reserved_sectors()
            .saturating_add(fat_sectors)
            .saturating_add(root_dir_sectors)
    }

    pub(crate) fn total_clusters(&self) -> u32 {
        let total_sectors = self.total_sectors();
        let first_data_sector = self.first_data_sector();
        // Saturating for the same reason: a volume whose data region
        // starts past its last sector has no clusters, and saying so is
        // what lets `validate_total_sectors` refuse it instead of
        // panicking here first.
        let data_sectors = total_sectors.saturating_sub(first_data_sector);
        data_sectors / u32::from(self.sectors_per_cluster)
    }

    pub(crate) fn bytes_from_sectors(&self, sectors: u32) -> u64 {
        // Note: total number of sectors is a 32 bit number so offsets have to be 64 bit
        u64::from(sectors) * u64::from(self.bytes_per_sector)
    }

    pub(crate) fn sectors_from_clusters(&self, clusters: u32) -> u32 {
        // Note: total number of sectors is a 32 bit number so it should not overflow
        clusters * u32::from(self.sectors_per_cluster)
    }

    pub(crate) fn cluster_size(&self) -> u32 {
        u32::from(self.sectors_per_cluster) * u32::from(self.bytes_per_sector)
    }

    pub(crate) fn clusters_from_bytes(&self, bytes: u64) -> u32 {
        let cluster_size = u64::from(self.cluster_size());
        ((bytes + cluster_size - 1) / cluster_size) as u32
    }

    pub(crate) fn fs_info_sector(&self) -> u32 {
        u32::from(self.fs_info_sector)
    }

    pub(crate) fn backup_boot_sector(&self) -> u32 {
        u32::from(self.backup_boot_sector)
    }
}

pub(crate) struct BootSector {
    bootjmp: [u8; 3],
    oem_name: [u8; 8],
    pub(crate) bpb: BiosParameterBlock,
    boot_code: [u8; 448],
    boot_sig: [u8; 2],
}

impl BootSector {
    pub(crate) fn deserialize<R: Read>(rdr: &mut R) -> Result<Self, R::Error> {
        let mut boot = Self::default();
        rdr.read_exact(&mut boot.bootjmp)?;
        rdr.read_exact(&mut boot.oem_name)?;
        boot.bpb = BiosParameterBlock::deserialize(rdr)?;

        if boot.bpb.is_fat32() {
            rdr.read_exact(&mut boot.boot_code[0..420])?;
        } else {
            rdr.read_exact(&mut boot.boot_code[0..448])?;
        }
        rdr.read_exact(&mut boot.boot_sig)?;
        Ok(boot)
    }

    pub(crate) fn serialize<W: Write>(&self, wrt: &mut W) -> Result<(), W::Error> {
        wrt.write_all(&self.bootjmp)?;
        wrt.write_all(&self.oem_name)?;
        self.bpb.serialize(&mut *wrt)?;

        if self.bpb.is_fat32() {
            wrt.write_all(&self.boot_code[0..420])?;
        } else {
            wrt.write_all(&self.boot_code[0..448])?;
        }
        wrt.write_all(&self.boot_sig)?;
        Ok(())
    }

    pub(crate) fn validate<E: IoError>(&self, strict: bool) -> Result<(), Error<E>> {
        if strict && self.boot_sig != [0x55, 0xAA] {
            error!(
                "Invalid boot sector signature: expected [0x55, 0xAA] but got {:?}",
                self.boot_sig
            );
            return Err(Error::CorruptedFileSystem);
        }
        if strict && self.bootjmp[0] != 0xEB && self.bootjmp[0] != 0xE9 {
            warn!("Unknown opcode {:x} in bootjmp boot sector field", self.bootjmp[0]);
        }
        self.bpb.validate()?;
        Ok(())
    }
}

impl Default for BootSector {
    fn default() -> Self {
        Self {
            bootjmp: Default::default(),
            oem_name: Default::default(),
            bpb: BiosParameterBlock::default(),
            boot_code: [0; 448],
            boot_sig: Default::default(),
        }
    }
}

pub(crate) fn estimate_fat_type(total_bytes: u64) -> FatType {
    // Used only to select cluster size if FAT type has not been overriden in options
    if total_bytes < 4200 * KB_64 {
        FatType::Fat12
    } else if total_bytes < 512 * MB_64 {
        FatType::Fat16
    } else {
        FatType::Fat32
    }
}

fn determine_bytes_per_cluster(total_bytes: u64, bytes_per_sector: u16, fat_type: Option<FatType>) -> u32 {
    const MAX_CLUSTER_SIZE: u32 = 32 * KB_32;

    let fat_type = fat_type.unwrap_or_else(|| estimate_fat_type(total_bytes));
    let bytes_per_cluster = match fat_type {
        FatType::Fat12 => {
            // approximate cluster count: (1024, 2048]
            (total_bytes.next_power_of_two() / MB_64 * 512) as u32
        }
        FatType::Fat16 => {
            if total_bytes <= 16 * MB_64 {
                // cluster size: 1 KB
                // approximate cluster count: (4096, 16384]
                KB_32
            } else if total_bytes <= 128 * MB_64 {
                // cluster size: 2 KB
                // approximate cluster count: (8192, 65536]
                2 * KB_32
            } else {
                // cluster size: 4 KB or more
                // approximate cluster count: (32768, 65536]
                ((total_bytes.next_power_of_two() / (64 * MB_64)) as u32) * KB_32
            }
        }
        FatType::Fat32 => {
            if total_bytes <= 260 * MB_64 {
                // cluster size: 512 B
                // approximate cluster count: (65_536, 532_480]
                512
            } else if total_bytes <= 8 * GB_64 {
                // cluster size: 4 KB
                // approximate cluster count: (66_560, 2_097_152]
                // Note: for minimal volume size (260 MB + 1 sector) it always results in enough cluster for this FAT type
                // unless there is more than ~7000 reserved sectors
                4 * KB_32
            } else {
                // cluster size: 8 KB or more
                // approximate cluster count: (1_048_576, 2_097_152]
                // at 32 GB it already uses maximal cluster size and then cluster count goes out of the above range
                ((total_bytes.next_power_of_two() / (2 * GB_64)) as u32) * KB_32
            }
        }
    };
    let bytes_per_cluster_clamped = bytes_per_cluster.clamp(bytes_per_sector.into(), MAX_CLUSTER_SIZE);
    debug_assert!(bytes_per_cluster_clamped.is_power_of_two());
    bytes_per_cluster_clamped
}

fn determine_sectors_per_fat(
    total_sectors: u32,
    bytes_per_sector: u16,
    sectors_per_cluster: u8,
    fat_type: FatType,
    reserved_sectors: u16,
    root_dir_sectors: u32,
    fats: u8,
) -> u32 {
    //
    // FAT size formula transformations:
    //
    // Initial basic formula:
    // size of FAT in bits >= (total number of clusters + 2) * bits per FAT entry
    //
    // Note: when computing number of clusters from number of sectors rounding down is used because partial clusters
    // are not allowed
    // Note: in those transformations '/' is a floating-point division (not a rounding towards zero division)
    //
    // data_sectors = total_sectors - reserved_sectors - fats * sectors_per_fat - root_dir_sectors
    // total_clusters = floor(data_sectors / sectors_per_cluster)
    // bits_per_sector = bytes_per_sector * 8
    // sectors_per_fat * bits_per_sector >= (total_clusters + 2) * bits_per_fat_entry
    // sectors_per_fat * bits_per_sector >= (floor(data_sectors / sectors_per_cluster) + 2) * bits_per_fat_entry
    //
    // Note: omitting the floor function can cause the FAT to be bigger by 1 entry - negligible
    //
    // sectors_per_fat * bits_per_sector >= (data_sectors / sectors_per_cluster + 2) * bits_per_fat_entry
    // t0 = total_sectors - reserved_sectors - root_dir_sectors
    // sectors_per_fat * bits_per_sector >= ((t0 - fats * sectors_per_fat) / sectors_per_cluster + 2) * bits_per_fat_entry
    // sectors_per_fat * bits_per_sector / bits_per_fat_entry >= (t0 - fats * sectors_per_fat) / sectors_per_cluster + 2
    // sectors_per_fat * bits_per_sector / bits_per_fat_entry >= t0 / sectors_per_cluster + 2 - fats * sectors_per_fat / sectors_per_cluster
    // sectors_per_fat * bits_per_sector / bits_per_fat_entry + fats * sectors_per_fat / sectors_per_cluster >= t0 / sectors_per_cluster + 2
    // sectors_per_fat * (bits_per_sector / bits_per_fat_entry + fats / sectors_per_cluster) >= t0 / sectors_per_cluster + 2
    // sectors_per_fat >= (t0 / sectors_per_cluster + 2) / (bits_per_sector / bits_per_fat_entry + fats / sectors_per_cluster)
    //
    // Note: MS specification omits the constant 2 in calculations. This library is taking a better approach...
    //
    // sectors_per_fat >= ((t0 + 2 * sectors_per_cluster) / sectors_per_cluster) / (bits_per_sector / bits_per_fat_entry + fats / sectors_per_cluster)
    // sectors_per_fat >= (t0 + 2 * sectors_per_cluster) / (sectors_per_cluster * bits_per_sector / bits_per_fat_entry + fats)
    //
    // Note: compared to MS formula this one can suffer from an overflow problem if u32 type is used
    //
    // When converting formula to integer types round towards a bigger FAT:
    // * first division towards infinity
    // * second division towards zero (it is in a denominator of the first division)

    let t0: u32 = total_sectors - u32::from(reserved_sectors) - root_dir_sectors;
    let t1: u64 = u64::from(t0) + u64::from(2 * u32::from(sectors_per_cluster));
    let bits_per_cluster = u32::from(sectors_per_cluster) * u32::from(bytes_per_sector) * BITS_PER_BYTE;
    let t2 = u64::from(bits_per_cluster / fat_type.bits_per_fat_entry() + u32::from(fats));
    let sectors_per_fat = (t1 + t2 - 1) / t2;
    // Note: casting is safe here because number of sectors per FAT cannot be bigger than total sectors number
    sectors_per_fat as u32
}

fn try_fs_layout(
    total_sectors: u32,
    bytes_per_sector: u16,
    sectors_per_cluster: u8,
    fat_type: FatType,
    root_dir_sectors: u32,
    fats: u8,
) -> Result<(u16, u32), Error<()>> {
    // Note: most of implementations use 32 reserved sectors for FAT32 but it's wasting of space
    // This implementation uses only 8. This is enough to fit in two boot sectors (main and backup) with additional
    // bootstrap code and one FSInfo sector. It also makes FAT alligned to 4096 which is a nice number.
    let reserved_sectors: u16 = if fat_type == FatType::Fat32 { 8 } else { 1 };

    // Check if volume has enough space to accomodate reserved sectors, FAT, root directory and some data space
    // Having less than 8 sectors for FAT and data would make a little sense
    if total_sectors <= u32::from(reserved_sectors) + root_dir_sectors + 8 {
        error!("Volume is too small");
        return Err(Error::InvalidInput);
    }

    // calculate File Allocation Table size
    let sectors_per_fat = determine_sectors_per_fat(
        total_sectors,
        bytes_per_sector,
        sectors_per_cluster,
        fat_type,
        reserved_sectors,
        root_dir_sectors,
        fats,
    );

    let data_sectors =
        total_sectors - u32::from(reserved_sectors) - root_dir_sectors - sectors_per_fat * u32::from(fats);
    let total_clusters = data_sectors / u32::from(sectors_per_cluster);
    if fat_type != FatType::from_clusters(total_clusters) {
        error!(
            "Invalid FAT type (expect {:?} due to {} clusters",
            FatType::from_clusters(total_clusters),
            total_clusters
        );
        return Err(Error::InvalidInput);
    }
    debug_assert!(total_clusters >= fat_type.min_clusters());
    if total_clusters > fat_type.max_clusters() {
        // Note: it can happen for FAT32
        error!("Too many clusters");
        return Err(Error::InvalidInput);
    }

    Ok((reserved_sectors, sectors_per_fat))
}

fn determine_root_dir_sectors(root_dir_entries: u16, bytes_per_sector: u16, fat_type: FatType) -> u32 {
    if fat_type == FatType::Fat32 {
        0
    } else {
        let root_dir_bytes = u32::from(root_dir_entries) * DIR_ENTRY_SIZE;
        (root_dir_bytes + u32::from(bytes_per_sector) - 1) / u32::from(bytes_per_sector)
    }
}

struct FsLayout {
    fat_type: FatType,
    reserved_sectors: u16,
    sectors_per_fat: u32,
    sectors_per_cluster: u8,
}

fn determine_fs_layout<E: IoError>(options: &FormatVolumeOptions, total_sectors: u32) -> Result<FsLayout, Error<E>> {
    let bytes_per_cluster = options.bytes_per_cluster.unwrap_or_else(|| {
        let total_bytes = u64::from(total_sectors) * u64::from(options.bytes_per_sector);
        determine_bytes_per_cluster(total_bytes, options.bytes_per_sector, options.fat_type)
    });

    let sectors_per_cluster_32 = bytes_per_cluster / u32::from(options.bytes_per_sector);
    let Ok(sectors_per_cluster) = sectors_per_cluster_32.try_into() else {
        error!("Too many sectors per cluster, please try a different volume size");
        return Err(Error::InvalidInput);
    };

    let allowed_fat_types: &[FatType] = options
        .fat_type
        .as_ref()
        .map_or(&[FatType::Fat32, FatType::Fat16, FatType::Fat12], slice::from_ref);

    // Note: this loop is needed because in case of user-provided cluster size it is hard to reliably determine
    // a proper FAT type. In case of automatic cluster size actual FAT type is determined in `estimate_fat_type`
    for &fat_type in allowed_fat_types {
        let root_dir_sectors =
            determine_root_dir_sectors(options.max_root_dir_entries, options.bytes_per_sector, fat_type);
        let result = try_fs_layout(
            total_sectors,
            options.bytes_per_sector,
            sectors_per_cluster,
            fat_type,
            root_dir_sectors,
            options.fats,
        );
        if let Ok((reserved_sectors, sectors_per_fat)) = result {
            return Ok(FsLayout {
                fat_type,
                reserved_sectors,
                sectors_per_fat,
                sectors_per_cluster,
            });
        }
    }

    error!("Cannot select FAT type - unfortunate storage size");
    Err(Error::InvalidInput)
}

fn format_bpb<E: IoError>(
    options: &FormatVolumeOptions,
    total_sectors: u32,
) -> Result<(BiosParameterBlock, FatType), Error<E>> {
    let layout = determine_fs_layout(options, total_sectors)?;

    // drive_num should be 0 for floppy disks and 0x80 for hard disks - determine it using FAT type
    let drive_num = options
        .drive_num
        .unwrap_or_else(|| if layout.fat_type == FatType::Fat12 { 0 } else { 0x80 });

    // setup volume label
    let volume_label = options.volume_label.unwrap_or(*b"NO NAME    ");

    // setup fs_type_label field
    let fs_type_label = *match layout.fat_type {
        FatType::Fat12 => b"FAT12   ",
        FatType::Fat16 => b"FAT16   ",
        FatType::Fat32 => b"FAT32   ",
    };

    // create Bios Parameter Block struct
    let is_fat32 = layout.fat_type == FatType::Fat32;
    let sectors_per_fat_16 = if is_fat32 {
        0
    } else {
        let Ok(sectors_per_fat_16) = layout.sectors_per_fat.try_into() else {
            error!("FAT is too big, please try a different volume size");
            return Err(Error::InvalidInput);
        };
        sectors_per_fat_16
    };
    let sectors_per_fat_32 = if is_fat32 { layout.sectors_per_fat } else { 0 };

    let root_entries = if is_fat32 { 0 } else { options.max_root_dir_entries };

    let total_sectors_16 = if is_fat32 {
        0
    } else {
        total_sectors.try_into().unwrap_or(0)
    };
    let total_sectors_32 = if total_sectors_16 == 0 { total_sectors } else { 0 };

    let bpb = BiosParameterBlock {
        bytes_per_sector: options.bytes_per_sector,
        sectors_per_cluster: layout.sectors_per_cluster,
        reserved_sectors: layout.reserved_sectors,
        fats: options.fats,
        root_entries,
        total_sectors_16,
        media: options.media,
        sectors_per_fat_16,
        sectors_per_track: options.sectors_per_track,
        heads: options.heads,
        hidden_sectors: 0,
        total_sectors_32,
        // FAT32 fields start
        sectors_per_fat_32,
        extended_flags: 0, // mirroring enabled
        fs_version: 0,
        root_dir_first_cluster: if is_fat32 { 2 } else { 0 },
        fs_info_sector: if is_fat32 { 1 } else { 0 },
        backup_boot_sector: if is_fat32 { 6 } else { 0 },
        reserved_0: [0_u8; 12],
        // FAT32 fields end
        drive_num,
        reserved_1: 0,
        ext_sig: 0x29,
        volume_id: options.volume_id,
        volume_label,
        fs_type_label,
    };

    // Check if number of clusters is proper for used FAT type
    if FatType::from_clusters(bpb.total_clusters()) != layout.fat_type {
        error!("Total number of clusters and FAT type does not match, please try a different volume size");
        return Err(Error::InvalidInput);
    }

    Ok((bpb, layout.fat_type))
}

pub(crate) fn format_boot_sector<E: IoError>(
    options: &FormatVolumeOptions,
    total_sectors: u32,
) -> Result<(BootSector, FatType), Error<E>> {
    let mut boot = BootSector::default();
    let (bpb, fat_type) = format_bpb(options, total_sectors)?;
    boot.bpb = bpb;
    boot.oem_name.copy_from_slice(b"MSWIN4.1");
    // Boot code copied from FAT32 boot sector initialized by mkfs.fat
    boot.bootjmp = [0xEB, 0x58, 0x90];
    let boot_code: [u8; 129] = [
        0x0E, 0x1F, 0xBE, 0x77, 0x7C, 0xAC, 0x22, 0xC0, 0x74, 0x0B, 0x56, 0xB4, 0x0E, 0xBB, 0x07, 0x00, 0xCD, 0x10,
        0x5E, 0xEB, 0xF0, 0x32, 0xE4, 0xCD, 0x16, 0xCD, 0x19, 0xEB, 0xFE, 0x54, 0x68, 0x69, 0x73, 0x20, 0x69, 0x73,
        0x20, 0x6E, 0x6F, 0x74, 0x20, 0x61, 0x20, 0x62, 0x6F, 0x6F, 0x74, 0x61, 0x62, 0x6C, 0x65, 0x20, 0x64, 0x69,
        0x73, 0x6B, 0x2E, 0x20, 0x20, 0x50, 0x6C, 0x65, 0x61, 0x73, 0x65, 0x20, 0x69, 0x6E, 0x73, 0x65, 0x72, 0x74,
        0x20, 0x61, 0x20, 0x62, 0x6F, 0x6F, 0x74, 0x61, 0x62, 0x6C, 0x65, 0x20, 0x66, 0x6C, 0x6F, 0x70, 0x70, 0x79,
        0x20, 0x61, 0x6E, 0x64, 0x0D, 0x0A, 0x70, 0x72, 0x65, 0x73, 0x73, 0x20, 0x61, 0x6E, 0x79, 0x20, 0x6B, 0x65,
        0x79, 0x20, 0x74, 0x6F, 0x20, 0x74, 0x72, 0x79, 0x20, 0x61, 0x67, 0x61, 0x69, 0x6E, 0x20, 0x2E, 0x2E, 0x2E,
        0x20, 0x0D, 0x0A,
    ];
    boot.boot_code[..boot_code.len()].copy_from_slice(&boot_code);
    boot.boot_sig = [0x55, 0xAA];

    // fix offsets in bootjmp and boot code for non-FAT32 filesystems (bootcode is on a different offset)
    if fat_type != FatType::Fat32 {
        // offset of boot code
        const BOOT_CODE_OFFSET: u8 = 0x36 + 8;
        // offset of message
        const MESSAGE_OFFSET: u16 = 29;
        boot.bootjmp[1] = BOOT_CODE_OFFSET - 2;
        let message_offset_in_sector = u16::from(BOOT_CODE_OFFSET) + MESSAGE_OFFSET + 0x7c00;
        boot.boot_code[3] = (message_offset_in_sector & 0xff) as u8;
        boot.boot_code[4] = (message_offset_in_sector >> 8) as u8;
    }

    Ok((boot, fat_type))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init() {
        let _ = env_logger::builder().is_test(true).try_init();
    }

    /// The boot sector `mkfs.vfat -F 32` writes for a volume of
    /// `total_sectors` sectors of 512 bytes, one sector to the cluster:
    /// what dosfstools puts there, field by field.
    fn mkfs_vfat_f32(total_sectors: u32) -> BootSector {
        const RESERVED: u32 = 32;
        const FATS: u32 = 2;
        // The size of one FAT, resolved by iterating as dosfstools does.
        let mut sectors_per_fat = 1;
        loop {
            let clusters = total_sectors - RESERVED - FATS * sectors_per_fat;
            let need = ((clusters + 2) * 4).div_ceil(512);
            if need <= sectors_per_fat {
                break;
            }
            sectors_per_fat = need;
        }
        let mut boot = BootSector {
            bootjmp: [0xEB, 0x58, 0x90],
            oem_name: *b"mkfs.fat",
            boot_sig: [0x55, 0xAA],
            ..BootSector::default()
        };
        boot.bpb = BiosParameterBlock {
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            reserved_sectors: RESERVED as u16,
            fats: FATS as u8,
            // Zero on FAT32, both of them, whatever the volume holds.
            root_entries: 0,
            sectors_per_fat_16: 0,
            media: 0xF8,
            // And this one dosfstools writes whenever the count fits in
            // 16 bits -- every volume up to 32 MiB -- although the
            // specification has it zero on FAT32.
            total_sectors_16: u16::try_from(total_sectors).unwrap_or(0),
            total_sectors_32: if total_sectors > u32::from(u16::MAX) {
                total_sectors
            } else {
                0
            },
            sectors_per_fat_32: sectors_per_fat,
            fs_version: 0,
            root_dir_first_cluster: 2,
            fs_info_sector: 1,
            backup_boot_sector: 6,
            ..BiosParameterBlock::default()
        };
        boot
    }

    /// A FAT32 volume of 24 MiB -- 48352 clusters, well under the 65525
    /// the Microsoft note gives FAT32 as its minimum -- is a FAT32 volume
    /// and opens as one. `mkfs.vfat -F 32` makes exactly this, Linux
    /// mounts it, and reading the type off the cluster count instead made
    /// it a FAT16 whose every FAT16 check then failed: that was the
    /// EINVAL of `mount -t vfat` on a small volume.
    #[test]
    fn fat32_pequena_es_fat32() {
        init();

        let boot = mkfs_vfat_f32(24 * 1024 * 1024 / 512);
        assert_eq!(boot.bpb.total_clusters(), 48_352);
        assert!(boot.bpb.total_clusters() < FatType::Fat32.min_clusters());
        assert_eq!(FatType::from_clusters(boot.bpb.total_clusters()), FatType::Fat16);
        // What the volume is comes from the BPB, as in Linux.
        assert_eq!(boot.bpb.fat_type(), FatType::Fat32);
        boot.validate::<()>(true).expect("una FAT32 de 24 MiB es valida");
    }

    /// The same, over the sizes `mkfs.vfat -F 32` is given in practice,
    /// from a floppy to a volume above the 65525 clusters.
    #[test]
    fn fat32_de_cualquier_tamano_es_fat32() {
        init();

        for mib in [2, 4, 8, 16, 24, 32, 33, 40, 64, 128, 512, 1024] {
            let boot = mkfs_vfat_f32(mib * 1024 * 1024 / 512);
            assert_eq!(boot.bpb.fat_type(), FatType::Fat32, "{mib} MiB");
            boot.validate::<()>(true).unwrap_or_else(|e| panic!("{mib} MiB: {e:?}"));
        }
    }

    /// The second half of the same EINVAL: `mkfs.vfat -F 32` writes the
    /// sector count in `total_sectors_16` whenever it fits there, which
    /// is every volume up to 32 MiB, and the FAT32 specification has that
    /// field zero. Linux takes whichever of the two is non-zero and
    /// mounts the volume; refusing it made every FAT32 under 32 MiB
    /// unmountable on its own, cluster count aside.
    #[test]
    fn una_fat32_con_total_sectors_16_se_acepta() {
        init();

        let boot = mkfs_vfat_f32(24 * 1024 * 1024 / 512);
        assert_eq!(boot.bpb.total_sectors_16, 49_152, "como lo escribe dosfstools");
        assert_eq!(boot.bpb.total_sectors_32, 0);
        assert_eq!(boot.bpb.total_sectors(), 49_152);
        boot.validate::<()>(true)
            .expect("total_sectors_16 en FAT32 no es un volumen roto");

        // The two disagreeing is still a broken boot sector.
        let mut broken = boot;
        broken.bpb.total_sectors_32 = 49_153;
        assert!(matches!(broken.validate::<()>(true), Err(Error::CorruptedFileSystem)));
    }

    /// The other side, which is what Linux does refuse: a 16 bit FAT
    /// (`sectors_per_fat_16` non-zero) with more clusters than 16 bits
    /// name.
    #[test]
    fn una_fat16_con_demasiados_clusters_se_rechaza() {
        init();

        let mut boot = mkfs_vfat_f32(512 * 1024 * 1024 / 512);
        // Say FAT16 on a volume of 1046496 clusters.
        boot.bpb.sectors_per_fat_16 = boot.bpb.sectors_per_fat_32 as u16;
        boot.bpb.sectors_per_fat_32 = 0;
        boot.bpb.root_entries = 512;
        assert!(boot.bpb.total_clusters() >= FatType::Fat32.min_clusters());
        assert!(matches!(boot.validate::<()>(true), Err(Error::CorruptedFileSystem)));
    }

    /// A FAT16 boot sector as `mkfs.vfat -F 16` writes one: a 16 bit FAT
    /// (`sectors_per_fat_16` non-zero), a root directory region of
    /// `root_entries` entries and one reserved sector. Every other test in
    /// this file builds a FAT32, where `root_entries` is zero, so the whole
    /// root directory region -- `root_dir_sectors` and the term it
    /// contributes to `first_data_sector` -- had nothing measuring it.
    fn mkfs_vfat_f16(total_sectors: u32, root_entries: u16, sectors_per_fat_16: u16) -> BootSector {
        let mut boot = BootSector {
            bootjmp: [0xEB, 0x3C, 0x90],
            oem_name: *b"mkfs.fat",
            boot_sig: [0x55, 0xAA],
            ..BootSector::default()
        };
        boot.bpb = BiosParameterBlock {
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            // "fat12 and fat16 code exists that presume this value is 1"
            reserved_sectors: 1,
            fats: 2,
            root_entries,
            sectors_per_fat_16,
            media: 0xF8,
            total_sectors_16: u16::try_from(total_sectors).unwrap_or(0),
            total_sectors_32: if total_sectors > u32::from(u16::MAX) {
                total_sectors
            } else {
                0
            },
            sectors_per_fat_32: 0,
            fs_version: 0,
            ..BiosParameterBlock::default()
        };
        boot
    }

    /// `bytes_per_sector` is accepted in `[512, 4096]`, and the test has to
    /// attack each end on its own: 256 and 8192 are both powers of two, so
    /// the power-of-two guard lets them through and only this range has
    /// anything to say about them. With one end dropped, a sector size of
    /// 8192 -- or of 256, which is what a 2048-byte-sector volume read as
    /// 512 becomes -- walks straight into the cluster arithmetic.
    #[test]
    fn el_rango_de_bytes_por_sector_tiene_dos_extremos() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        for accepted in [512_u16, 1024, 2048, 4096] {
            bpb.bytes_per_sector = accepted;
            bpb.validate_bytes_per_sector::<()>()
                .unwrap_or_else(|_| panic!("{accepted} bytes por sector esta dentro del rango"));
        }
        for refused in [256_u16, 8192, 16384] {
            assert!(refused.is_power_of_two(), "{refused} pasa la guarda de potencia de dos");
            bpb.bytes_per_sector = refused;
            assert!(
                matches!(bpb.validate_bytes_per_sector::<()>(), Err(Error::CorruptedFileSystem)),
                "{refused} bytes por sector esta fuera del rango"
            );
        }
    }

    /// On FAT32 the backup boot sector and the `FSInfo` sector have to be
    /// inside the reserved region, and that region is `sector <
    /// reserved_sectors`: sector `reserved_sectors` itself is already the
    /// first FAT. With `>` in place of `>=` the backup boot sector lands on
    /// top of the FAT, and nothing here noticed, because `mkfs.vfat` puts
    /// them at 6 and 1 of 32.
    #[test]
    fn el_respaldo_y_el_fsinfo_van_dentro_de_la_region_reservada() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        assert_eq!(bpb.reserved_sectors, 32, "como lo escribe dosfstools");
        assert!(bpb.is_fat32());

        // Sector 31 is the last one inside a region of 32.
        bpb.backup_boot_sector = 31;
        bpb.validate_reserved_sectors::<()>()
            .expect("el sector 31 de 32 reservados esta dentro");
        bpb.backup_boot_sector = 32;
        assert!(
            matches!(bpb.validate_reserved_sectors::<()>(), Err(Error::CorruptedFileSystem)),
            "el sector 32 de 32 reservados ya es la primera FAT"
        );

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        bpb.fs_info_sector = 31;
        bpb.validate_reserved_sectors::<()>()
            .expect("el FSInfo en el sector 31 de 32 reservados esta dentro");
        bpb.fs_info_sector = 32;
        assert!(
            matches!(bpb.validate_reserved_sectors::<()>(), Err(Error::CorruptedFileSystem)),
            "el FSInfo en el sector 32 de 32 reservados ya es la primera FAT"
        );
    }

    /// Zero FATs is a broken boot sector and one FAT is not. The test says
    /// both halves, because only the count of zero is refused here:
    /// refusing one breaks every volume made with `mkfs.vfat -f 1`, and
    /// accepting zero makes `sectors_per_all_fats` zero and puts the data
    /// region on top of the reserved one.
    #[test]
    fn cero_fats_no_es_un_volumen_y_una_sola_si_lo_es() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        bpb.fats = 0;
        assert!(
            matches!(bpb.validate_fats::<()>(), Err(Error::CorruptedFileSystem)),
            "un volumen sin ninguna FAT esta roto"
        );
        for accepted in [1_u8, 2, 4] {
            bpb.fats = accepted;
            bpb.validate_fats::<()>()
                .unwrap_or_else(|_| panic!("{accepted} FATs es un volumen valido"));
        }
    }

    /// The data region begins at `first_data_sector`, so a volume whose
    /// sector count stops exactly there holds no cluster at all: the bound
    /// is `<=`, and with `<` that volume walks on into `total_clusters`
    /// with zero clusters to allocate from.
    #[test]
    fn un_volumen_que_acaba_donde_empiezan_los_datos_se_rechaza() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        let first_data_sector = bpb.first_data_sector();
        assert_eq!(first_data_sector, 800, "32 reservados y dos FAT de 384");
        bpb.total_sectors_16 = 0;

        bpb.total_sectors_32 = first_data_sector;
        assert_eq!(bpb.total_sectors(), first_data_sector);
        assert!(
            matches!(bpb.validate_total_sectors::<()>(), Err(Error::CorruptedFileSystem)),
            "un volumen de {first_data_sector} sectores no tiene ni un cluster"
        );

        bpb.total_sectors_32 = first_data_sector + 1;
        bpb.validate_total_sectors::<()>()
            .expect("un sector mas ya es un sector de datos");
    }

    /// What Linux refuses, and the only thing it refuses about the cluster
    /// count, is a 16 bit FAT with more clusters than 16 bits name, and
    /// that bound is `>= 65525`: 65525 clusters is already a FAT32 volume's
    /// count and a 16 bit FAT cannot address it, while 65524 is the largest
    /// a FAT16 holds. The existing test comes in with a million clusters,
    /// so it says nothing about which side of 65525 the cut falls on.
    #[test]
    fn el_tope_de_una_fat_de_16_bits_cae_justo_en_65525() {
        init();

        // 1 reserved + 2 FATs of 256 + 32 sectors of root directory.
        let first_data_sector = 1 + 2 * 256 + 32;
        for (clusters, refused) in [(65_524_u32, false), (65_525, true), (65_526, true)] {
            let boot = mkfs_vfat_f16(clusters + first_data_sector, 512, 256);
            let bpb = &boot.bpb;
            assert!(!bpb.is_fat32());
            assert_eq!(bpb.first_data_sector(), first_data_sector);
            assert_eq!(bpb.total_clusters(), clusters);
            assert_eq!(
                matches!(bpb.validate_total_clusters::<()>(), Err(Error::CorruptedFileSystem)),
                refused,
                "{clusters} clusters en una FAT de 16 bits"
            );
        }
    }

    /// And the other end of the same count: a FAT32 holds up to
    /// `0x0FFF_FFFF` clusters, which is the largest accepted and not the
    /// first refused. 28 bits is what a FAT32 entry has, the top four being
    /// reserved, so an off-by-one here cuts the last cluster off the
    /// largest volume there is.
    #[test]
    fn el_tope_de_una_fat32_es_el_propio_0x0fffffff() {
        const SECTORS_PER_FAT: u32 = 2_097_152;
        const FIRST_DATA_SECTOR: u32 = 32 + SECTORS_PER_FAT;

        init();
        for (clusters, refused) in [(0x0FFF_FFFE_u32, false), (0x0FFF_FFFF, false), (0x1000_0000, true)] {
            let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
            bpb.fats = 1;
            bpb.sectors_per_fat_32 = SECTORS_PER_FAT;
            bpb.total_sectors_16 = 0;
            bpb.total_sectors_32 = clusters + FIRST_DATA_SECTOR;
            assert_eq!(bpb.first_data_sector(), FIRST_DATA_SECTOR);
            assert_eq!(bpb.total_clusters(), clusters);
            assert_eq!(bpb.fat_type(), FatType::Fat32);
            assert_eq!(
                matches!(bpb.validate_total_clusters::<()>(), Err(Error::CorruptedFileSystem)),
                refused,
                "{clusters} clusters en una FAT32"
            );
        }
    }

    /// The root directory region is measured in whole sectors, so its size
    /// rounds **up**: 500 entries of 32 bytes are 16000 bytes, which is
    /// 31.25 sectors of 512 and therefore 32. Losing that rounding loses
    /// the last sector of the root directory and shifts
    /// `first_data_sector`, and with it every cluster of the volume, by
    /// one. The numbers are written out, not derived from the fields.
    #[test]
    fn la_region_del_directorio_raiz_se_redondea_hacia_arriba() {
        init();

        // 500 * 32 = 16000 bytes = 31.25 sectors of 512.
        let bpb = mkfs_vfat_f16(65_536, 500, 256).bpb;
        assert_eq!(bpb.root_dir_sectors(), 32, "16000 bytes son 32 sectores, no 31");
        // 1 reserved + 2 FATs of 256 + those 32.
        assert_eq!(bpb.first_data_sector(), 545);

        // And one that does fill its sectors exactly, so the rounding is
        // measured on both sides of its boundary.
        let bpb = mkfs_vfat_f16(65_536, 512, 256).bpb;
        assert_eq!(bpb.root_dir_sectors(), 32, "16384 bytes son 32 sectores justos");
        assert_eq!(bpb.first_data_sector(), 545);

        // A FAT32 has no root directory region at all.
        let bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        assert_eq!(bpb.root_entries, 0);
        assert_eq!(bpb.root_dir_sectors(), 0);
    }

    /// `clusters_from_bytes` answers how many clusters a size needs, so it
    /// rounds **up** too: one byte needs one cluster. It is what sizes
    /// every file allocation, and rounding down hands back a chain one
    /// cluster short of what was asked for.
    #[test]
    fn el_numero_de_clusters_de_un_tamano_se_redondea_hacia_arriba() {
        init();

        let bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        assert_eq!(bpb.cluster_size(), 512, "un sector de 512 por cluster");
        assert_eq!(bpb.clusters_from_bytes(0), 0);
        assert_eq!(bpb.clusters_from_bytes(1), 1);
        assert_eq!(bpb.clusters_from_bytes(511), 1);
        assert_eq!(bpb.clusters_from_bytes(512), 1);
        assert_eq!(bpb.clusters_from_bytes(513), 2);
        assert_eq!(bpb.clusters_from_bytes(1024), 2);
    }

    /// Which FAT the volume is really using: mirroring is off when bit 7 of
    /// `extended_flags` is set, and only then do the low four bits name the
    /// active FAT. Reading the wrong bit sends every FAT write to the
    /// wrong copy, which is the kind of damage that only shows up on the
    /// next mount.
    #[test]
    fn la_fat_activa_sale_del_bit_7_y_de_los_cuatro_de_abajo() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        for (flags, mirroring, active) in [
            (0x0000_u16, true, 0_u16),
            (0x0003, true, 0),
            (0x0040, true, 0),
            (0x0080, false, 0),
            (0x0083, false, 3),
            (0x008F, false, 15),
            (0x00C3, false, 3),
        ] {
            bpb.extended_flags = flags;
            assert_eq!(bpb.mirroring_enabled(), mirroring, "flags {flags:#06x}");
            assert_eq!(bpb.active_fat(), active, "flags {flags:#06x}");
        }
    }

    /// A boot sector read off a disk can say anything, and `fats` times
    /// `sectors_per_fat_32` is two fields of the disk multiplied
    /// together: at `0xFFFF_FFF0` sectors to the FAT the sum that gives
    /// `first_data_sector` leaves a `u32` behind. It used to panic there
    /// in a debug build -- before any check had a chance to refuse the
    /// volume -- and in a release build it wrapped round to a small
    /// number, so the boot sector passed validation and every read
    /// afterwards went to the wrong sector. Now it saturates and the
    /// volume is refused, which is the answer.
    #[test]
    fn un_sector_de_arranque_con_una_fat_imposible_se_rechaza_sin_desbordar() {
        init();

        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        bpb.fats = 2;
        bpb.sectors_per_fat_32 = 0xFFFF_FFF0;
        bpb.total_sectors_16 = 0;
        // Strictly fewer sectors than the data region starts at, so the
        // subtraction in `total_clusters` goes the wrong way too.
        bpb.total_sectors_32 = 0xFFFF_FF00;

        assert_eq!(bpb.sectors_per_all_fats(), u32::MAX, "dos FAT de 0xFFFF_FFF0 no caben");
        assert_eq!(bpb.first_data_sector(), u32::MAX);
        assert!(bpb.first_data_sector() > bpb.total_sectors());
        assert_eq!(bpb.total_clusters(), 0, "no queda un solo sector de datos");
        assert!(
            matches!(bpb.validate_total_sectors::<()>(), Err(Error::CorruptedFileSystem)),
            "un volumen cuyos datos empiezan despues de su ultimo sector esta roto"
        );
        assert!(matches!(bpb.validate::<()>(), Err(Error::CorruptedFileSystem)));
    }

    /// And the FAT that is merely very large rather than impossible: one
    /// of 512 MiB has 134217728 entries of 32 bits, and the count of its
    /// *bits* -- 4294967296 -- is the first number that does not fit in a
    /// `u32`. Counted in 32 bits this panicked in a debug build and
    /// wrapped to zero in a release one, which turned the warning into
    /// "this FAT allows zero clusters" on the largest FAT32 volumes
    /// there are.
    #[test]
    fn una_fat_de_512_mib_se_cuenta_en_64_bits() {
        const SECTORS_PER_FAT: u32 = 512 * 1024 * 1024 / 512;

        init();
        let mut bpb = mkfs_vfat_f32(24 * 1024 * 1024 / 512).bpb;
        bpb.fats = 1;
        bpb.sectors_per_fat_32 = SECTORS_PER_FAT;
        bpb.total_sectors_16 = 0;
        // One cluster of data past the end of the FAT.
        bpb.total_sectors_32 = 32 + SECTORS_PER_FAT + 1;

        assert_eq!(
            u64::from(SECTORS_PER_FAT) * 512 * 8,
            4_294_967_296,
            "un bit mas de lo que cabe"
        );
        assert_eq!(bpb.total_clusters(), 1);
        bpb.validate_total_clusters::<()>()
            .expect("una FAT de 512 MiB es grande, no invalida");
    }

    /// The `0x55 0xAA` signature is checked only in strict mode: that is
    /// what the flag is for, and a volume without it still opens when the
    /// caller asked not to be strict. Both halves have to be said, because
    /// the guard reads the flag and the signature in one line.
    #[test]
    fn la_firma_del_sector_de_arranque_solo_se_exige_en_estricto() {
        init();

        let mut boot = mkfs_vfat_f32(24 * 1024 * 1024 / 512);
        boot.validate::<()>(true).expect("con firma y en estricto");

        boot.boot_sig = [0x00, 0x00];
        assert!(
            matches!(boot.validate::<()>(true), Err(Error::CorruptedFileSystem)),
            "sin firma y en estricto se rechaza"
        );
        boot.validate::<()>(false).expect("sin firma y sin estricto se acepta");
    }

    #[test]
    fn test_estimate_fat_type() {
        assert_eq!(estimate_fat_type(4 * MB_64), FatType::Fat12);
        assert_eq!(estimate_fat_type(5 * MB_64), FatType::Fat16);
        assert_eq!(estimate_fat_type(511 * MB_64), FatType::Fat16);
        assert_eq!(estimate_fat_type(512 * MB_64), FatType::Fat32);
    }

    /// The two cuts of `estimate_fat_type`, on the byte: 4200 KiB and
    /// 512 MiB are the first size of the *next* type, not the last of the
    /// one before. The sizes above are megabytes apart from either cut and
    /// say nothing about which side it falls on, and this is what picks
    /// the cluster size of every volume formatted without an explicit FAT
    /// type. The numbers are written out.
    #[test]
    fn los_dos_cortes_de_estimate_fat_type_van_al_byte() {
        assert_eq!(estimate_fat_type(4_300_799), FatType::Fat12, "4200 KiB menos un byte");
        assert_eq!(estimate_fat_type(4_300_800), FatType::Fat16, "4200 KiB justos");
        assert_eq!(estimate_fat_type(536_870_911), FatType::Fat16, "512 MiB menos un byte");
        assert_eq!(estimate_fat_type(536_870_912), FatType::Fat32, "512 MiB justos");
    }

    #[test]
    fn test_determine_bytes_per_cluster_fat12() {
        assert_eq!(determine_bytes_per_cluster(128 * KB_64, 512, Some(FatType::Fat12)), 512);
        assert_eq!(determine_bytes_per_cluster(MB_64, 512, Some(FatType::Fat12)), 512);
        assert_eq!(determine_bytes_per_cluster(MB_64 + 1, 512, Some(FatType::Fat12)), 1024);
        assert_eq!(determine_bytes_per_cluster(MB_64, 4096, Some(FatType::Fat12)), 4096);
    }

    #[test]
    #[rustfmt::skip]
    fn test_determine_bytes_per_cluster_fat16() {
        assert_eq!(determine_bytes_per_cluster(MB_64,            512, Some(FatType::Fat16)), KB_32);
        assert_eq!(determine_bytes_per_cluster(MB_64,            4096, Some(FatType::Fat16)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(16 * MB_64,       512, Some(FatType::Fat16)), KB_32);
        assert_eq!(determine_bytes_per_cluster(16 * MB_64 + 1,   512, Some(FatType::Fat16)), 2 * KB_32);
        assert_eq!(determine_bytes_per_cluster(128 * MB_64,      512, Some(FatType::Fat16)), 2 * KB_32);
        assert_eq!(determine_bytes_per_cluster(128 * MB_64 + 1,  512, Some(FatType::Fat16)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(256 * MB_64,      512, Some(FatType::Fat16)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(256 * MB_64 + 1,  512, Some(FatType::Fat16)), 8 * KB_32);
        assert_eq!(determine_bytes_per_cluster(512 * MB_64,      512, Some(FatType::Fat16)), 8 * KB_32);
        assert_eq!(determine_bytes_per_cluster(512 * MB_64 + 1,  512, Some(FatType::Fat16)), 16 * KB_32);
        assert_eq!(determine_bytes_per_cluster(1024 * MB_64,     512, Some(FatType::Fat16)), 16 * KB_32);
        assert_eq!(determine_bytes_per_cluster(1024 * MB_64 + 1, 512, Some(FatType::Fat16)), 32 * KB_32);
        assert_eq!(determine_bytes_per_cluster(99999 * MB_64,    512, Some(FatType::Fat16)), 32 * KB_32);
    }

    #[test]
    #[rustfmt::skip]
    fn test_determine_bytes_per_cluster_fat32() {
        assert_eq!(determine_bytes_per_cluster(260 * MB_64,     512, Some(FatType::Fat32)), 512);
        assert_eq!(determine_bytes_per_cluster(260 * MB_64,     4096, Some(FatType::Fat32)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(260 * MB_64 + 1, 512, Some(FatType::Fat32)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(8   * GB_64,     512, Some(FatType::Fat32)), 4 * KB_32);
        assert_eq!(determine_bytes_per_cluster(8   * GB_64 + 1, 512, Some(FatType::Fat32)), 8 * KB_32);
        assert_eq!(determine_bytes_per_cluster(16  * GB_64,     512, Some(FatType::Fat32)), 8 * KB_32);
        assert_eq!(determine_bytes_per_cluster(16  * GB_64 + 1, 512, Some(FatType::Fat32)), 16 * KB_32);
        assert_eq!(determine_bytes_per_cluster(32  * GB_64,     512, Some(FatType::Fat32)), 16 * KB_32);
        assert_eq!(determine_bytes_per_cluster(32  * GB_64 + 1, 512, Some(FatType::Fat32)), 32 * KB_32);
        assert_eq!(determine_bytes_per_cluster(999 * GB_64,     512, Some(FatType::Fat32)), 32 * KB_32);
    }

    fn test_determine_sectors_per_fat_single(
        total_bytes: u64,
        bytes_per_sector: u16,
        bytes_per_cluster: u32,
        fat_type: FatType,
        reserved_sectors: u16,
        fats: u8,
        root_dir_entries: u32,
    ) {
        let total_sectors = total_bytes / u64::from(bytes_per_sector);
        debug_assert!(total_sectors <= u64::from(u32::MAX), "{:x}", total_sectors);
        let total_sectors = total_sectors as u32;

        let sectors_per_cluster = (bytes_per_cluster / u32::from(bytes_per_sector)) as u8;
        let root_dir_size = root_dir_entries * DIR_ENTRY_SIZE;
        let root_dir_sectors = (root_dir_size + u32::from(bytes_per_sector) - 1) / u32::from(bytes_per_sector);
        let sectors_per_fat = determine_sectors_per_fat(
            total_sectors,
            bytes_per_sector,
            sectors_per_cluster,
            fat_type,
            reserved_sectors,
            root_dir_sectors,
            fats,
        );

        let sectors_per_all_fats = u32::from(fats) * sectors_per_fat;
        let total_data_sectors = total_sectors - u32::from(reserved_sectors) - sectors_per_all_fats - root_dir_sectors;
        let total_clusters = total_data_sectors / u32::from(sectors_per_cluster);
        if FatType::from_clusters(total_clusters) != fat_type {
            // Skip impossible FAT configurations
            return;
        }
        let bits_per_sector = u32::from(bytes_per_sector) * BITS_PER_BYTE;
        let bits_per_fat = u64::from(sectors_per_fat) * u64::from(bits_per_sector);
        let total_fat_entries = (bits_per_fat / u64::from(fat_type.bits_per_fat_entry())) as u32;
        let fat_clusters = total_fat_entries - RESERVED_FAT_ENTRIES;
        // Note: fat_entries_per_sector is rounded down for FAT12
        let fat_entries_per_sector = bits_per_sector / fat_type.bits_per_fat_entry();
        let desc = format!("total_clusters {}, fat_clusters {}, total_sectors {}, bytes/sector {}, sectors/cluster {}, fat_type {:?}, reserved_sectors {}, root_dir_sectors {}, sectors_per_fat {}",
            total_clusters, fat_clusters, total_sectors, bytes_per_sector, sectors_per_cluster, fat_type, reserved_sectors, root_dir_sectors, sectors_per_fat);
        assert!(fat_clusters >= total_clusters, "Too small FAT: {}", desc);
        let expected_max_fat_clusters = total_clusters + 2 * fat_entries_per_sector;
        assert!(fat_clusters <= expected_max_fat_clusters, "Too big FAT: {}", desc);
    }

    fn test_determine_sectors_per_fat_for_multiple_sizes(
        bytes_per_sector: u16,
        fat_type: FatType,
        reserved_sectors: u16,
        fats: u8,
        root_dir_entries: u32,
    ) {
        let mut bytes_per_cluster = u32::from(bytes_per_sector);
        while bytes_per_cluster <= 64 * KB_32 {
            let mut size: u64 = MB_64;
            while size < 2048 * GB_64 {
                test_determine_sectors_per_fat_single(
                    size,
                    bytes_per_sector,
                    bytes_per_cluster,
                    fat_type,
                    reserved_sectors,
                    fats,
                    root_dir_entries,
                );
                size = size + size / 7;
            }
            size = 2048 * GB_64 - 1;
            test_determine_sectors_per_fat_single(
                size,
                bytes_per_sector,
                bytes_per_cluster,
                fat_type,
                reserved_sectors,
                fats,
                root_dir_entries,
            );
            bytes_per_cluster *= 2;
        }
    }

    #[test]
    fn test_determine_sectors_per_fat() {
        init();

        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat12, 1, 2, 512);
        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat12, 1, 1, 512);
        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat12, 1, 2, 8192);
        test_determine_sectors_per_fat_for_multiple_sizes(4096, FatType::Fat12, 1, 2, 512);

        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat16, 1, 2, 512);
        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat16, 1, 1, 512);
        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat16, 1, 2, 8192);
        test_determine_sectors_per_fat_for_multiple_sizes(4096, FatType::Fat16, 1, 2, 512);

        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat32, 32, 2, 0);
        test_determine_sectors_per_fat_for_multiple_sizes(512, FatType::Fat32, 32, 1, 0);
        test_determine_sectors_per_fat_for_multiple_sizes(4096, FatType::Fat32, 32, 2, 0);
    }

    #[test]
    fn test_format_boot_sector() {
        init();

        let bytes_per_sector = 512_u16;
        // test all partition sizes from 1MB to 2TB (u32::MAX sectors is 2TB - 1 for 512 byte sectors)
        let mut total_sectors_vec = Vec::new();
        let mut size = MB_64;
        while size < 2048 * GB_64 {
            total_sectors_vec.push((size / u64::from(bytes_per_sector)) as u32);
            size = size + size / 7;
        }
        total_sectors_vec.push(u32::MAX);
        total_sectors_vec.push(8227);
        for total_sectors in total_sectors_vec {
            let (boot, _) = format_boot_sector::<()>(&FormatVolumeOptions::new(), total_sectors)
                .unwrap_or_else(|_| panic!("format_boot_sector total_sectors: {}", total_sectors));
            boot.validate::<()>(true).expect("validate");
        }
    }

    fn test_determine_fs_layout(fat_type: FatType, min_size: u64, max_size: u64) {
        init();

        let bytes_per_sector = 512_u16;
        // test all partition sizes from 24 KB to 127 MB
        let mut total_sectors_vec = Vec::new();
        let mut size = min_size;
        while size < max_size {
            total_sectors_vec.push((size / u64::from(bytes_per_sector)).try_into().unwrap());
            size += size / 7;
        }
        total_sectors_vec.push((max_size / u64::from(bytes_per_sector)).try_into().unwrap());
        for total_sectors in total_sectors_vec {
            let options = FormatVolumeOptions::new().fat_type(fat_type);
            let layout = determine_fs_layout::<()>(&options, total_sectors)
                .unwrap_or_else(|e| panic!("determine_fs_layout(total_sectors={}): {:?}", total_sectors, e));
            assert_eq!(layout.fat_type, fat_type);
        }
    }

    #[test]
    fn test_determine_fs_layout_fat12() {
        // approximately: 21 KB - 127 MB
        test_determine_fs_layout(FatType::Fat12, 21 * KB_64, 127 * MB_64);
    }

    #[test]
    fn test_determine_fs_layout_fat16() {
        // approximately: 4.1 MB - 1.9 GB
        test_determine_fs_layout(FatType::Fat16, 4120 * KB_64, 2047 * MB_64);
    }

    #[test]
    fn test_determine_fs_layout_fat32() {
        // approximately: 33 MB - 1.9 TB
        test_determine_fs_layout(FatType::Fat32, 33 * MB_64, 2048 * GB_64 - 1);
    }
}
