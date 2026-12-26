use core::convert::TryFrom;

use crate::dir_entry::DirEntryEditor;
use crate::error::Error;
use crate::fs::{FileSystem, ReadWriteSeek};
use crate::io::{IoBase, Read, Seek, SeekFrom, Write};
use crate::time::{Date, DateTime, TimeProvider};

const MAX_FILE_SIZE: u32 = u32::MAX;

/// A FAT filesystem file object used for reading and writing data.
///
/// This struct is created by the `open_file` or `create_file` methods on `Dir`.
pub struct File<'a, IO: ReadWriteSeek, TP, OCC> {
    // Note first_cluster is None if file is empty
    first_cluster: Option<u32>,
    // Note: if offset points between clusters current_cluster is the previous cluster
    current_cluster: Option<u32>,
    // current position in this file
    offset: u32,
    // file dir entry editor - None for root dir
    entry: Option<DirEntryEditor>,
    // file-system reference
    fs: &'a FileSystem<IO, TP, OCC>,
}

/// An extent containing a file's data on disk.
///
/// This is created by the `extents` method on `File`, and represents
/// a byte range on the disk that contains a file's data. All values
/// are in bytes.
#[derive(Clone, Debug)]
pub struct Extent {
    pub offset: u64,
    pub size: u32,
}

impl<'a, IO: ReadWriteSeek, TP, OCC> File<'a, IO, TP, OCC> {
    pub(crate) fn new(
        first_cluster: Option<u32>,
        entry: Option<DirEntryEditor>,
        fs: &'a FileSystem<IO, TP, OCC>,
    ) -> Self {
        File {
            first_cluster,
            entry,
            fs,
            current_cluster: None, // cluster before first one
            offset: 0,
        }
    }

    /// Truncate file in current position.
    ///
    /// # Errors
    ///
    /// `Error::Io` will be returned if the underlying storage object returned an I/O error.
    ///
    /// # Panics
    ///
    /// Will panic if this is the root directory.
    pub fn truncate(&mut self) -> Result<(), Error<IO::Error>> {
        trace!("File::truncate");
        if let Some(ref mut e) = self.entry {
            e.set_size(self.offset);
            if self.offset == 0 {
                e.set_first_cluster(None, self.fs.fat_type());
            }
        } else {
            // Note: we cannot handle this case because there is no size field
            panic!("Trying to truncate a file without an entry");
        }
        if let Some(current_cluster) = self.current_cluster {
            // current cluster is none only if offset is 0
            debug_assert!(self.offset > 0);
            self.fs.truncate_cluster_chain(current_cluster)
        } else {
            debug_assert_eq!(self.offset, 0);
            if let Some(n) = self.first_cluster {
                self.fs.free_cluster_chain(n)?;
                self.first_cluster = None;
            }
            Ok(())
        }
    }

    /// Get the extents of a file on disk.
    ///
    /// This returns an iterator over the byte ranges on-disk occupied by
    /// this file.
    pub fn extents(&mut self) -> impl Iterator<Item = Result<Extent, Error<IO::Error>>> + 'a {
        let fs = self.fs;
        let cluster_size = fs.cluster_size();
        let Some(mut bytes_left) = self.size() else {
            return None.into_iter().flatten();
        };
        let Some(first) = self.first_cluster else {
            return None.into_iter().flatten();
        };

        // The file's size ends it, not the chain: a chain longer than the
        // file (or one that loops back into itself) is not followed past
        // the last byte, so its extents are as many as its size needs.
        Some(
            core::iter::once(Ok(first))
                .chain(fs.cluster_iter(first))
                .map_while(move |cluster_err| {
                    if bytes_left == 0 {
                        return None;
                    }
                    Some(match cluster_err {
                        Ok(cluster) => {
                            let size = cluster_size.min(bytes_left);
                            bytes_left -= size;
                            Ok(Extent {
                                offset: fs.offset_from_cluster(cluster),
                                size,
                            })
                        }
                        Err(e) => Err(e),
                    })
                }),
        )
        .into_iter()
        .flatten()
    }

    pub(crate) fn abs_pos(&self) -> Option<u64> {
        // Returns current position relative to filesystem start
        // Note: when between clusters it returns position after previous cluster
        match self.current_cluster {
            Some(n) => {
                let cluster_size = self.fs.cluster_size();
                let offset_mod_cluster_size = self.offset % cluster_size;
                let offset_in_cluster = if offset_mod_cluster_size == 0 {
                    // position points between clusters - we are returning previous cluster so
                    // offset must be set to the cluster size
                    cluster_size
                } else {
                    offset_mod_cluster_size
                };
                let offset_in_fs = self.fs.offset_from_cluster(n) + u64::from(offset_in_cluster);
                Some(offset_in_fs)
            }
            None => None,
        }
    }

    fn flush_dir_entry(&mut self) -> Result<(), Error<IO::Error>> {
        if let Some(ref mut e) = self.entry {
            e.flush(self.fs)?;
        }
        Ok(())
    }

    /// Sets date and time of creation for this file.
    ///
    /// Note: it is set to a value from the `TimeProvider` when creating a file.
    pub fn set_created(&mut self, date_time: DateTime) {
        if let Some(ref mut e) = self.entry {
            e.set_created(date_time);
        }
    }

    /// Sets date of last access for this file.
    ///
    /// Note: it is overwritten by a value from the `TimeProvider` on every file read operation.
    pub fn set_accessed(&mut self, date: Date) {
        if let Some(ref mut e) = self.entry {
            e.set_accessed(date);
        }
    }

    /// Sets date and time of last modification for this file.
    ///
    /// Note: it is overwritten by a value from the `TimeProvider` on every file write operation.
    pub fn set_modified(&mut self, date_time: DateTime) {
        if let Some(ref mut e) = self.entry {
            e.set_modified(date_time);
        }
    }

    fn size(&self) -> Option<u32> {
        match self.entry {
            Some(ref e) => e.inner().size(),
            None => None,
        }
    }

    fn is_dir(&self) -> bool {
        match self.entry {
            Some(ref e) => e.inner().is_dir(),
            None => true, // root directory
        }
    }

    fn bytes_left_in_file(&self) -> Option<usize> {
        // Note: seeking beyond end of file is not allowed so overflow is impossible
        self.size().map(|s| (s - self.offset) as usize)
    }

    fn set_first_cluster(&mut self, cluster: u32) {
        self.first_cluster = Some(cluster);
        if let Some(ref mut e) = self.entry {
            e.set_first_cluster(self.first_cluster, self.fs.fat_type());
        }
    }

    pub(crate) fn first_cluster(&self) -> Option<u32> {
        self.first_cluster
    }

    fn flush(&mut self) -> Result<(), Error<IO::Error>> {
        self.flush_dir_entry()?;
        let mut disk = self.fs.disk.borrow_mut();
        disk.flush()?;
        Ok(())
    }

    pub(crate) fn is_root_dir(&self) -> bool {
        self.entry.is_none()
    }
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> File<'_, IO, TP, OCC> {
    fn update_dir_entry_after_write(&mut self) {
        let offset = self.offset;
        if let Some(ref mut e) = self.entry {
            let now = self.fs.options.time_provider.get_current_date_time();
            e.set_modified(now);
            if e.inner().size().map_or(false, |s| offset > s) {
                e.set_size(offset);
            }
        }
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Drop for File<'_, IO, TP, OCC> {
    fn drop(&mut self) {
        if let Err(err) = self.flush() {
            error!("flush failed {:?}", err);
        }
    }
}

// Note: derive cannot be used because of invalid bounds. See: https://github.com/rust-lang/rust/issues/26925
impl<IO: ReadWriteSeek, TP, OCC> Clone for File<'_, IO, TP, OCC> {
    fn clone(&self) -> Self {
        File {
            first_cluster: self.first_cluster,
            current_cluster: self.current_cluster,
            offset: self.offset,
            entry: self.entry.clone(),
            fs: self.fs,
        }
    }
}

impl<IO: ReadWriteSeek, TP, OCC> IoBase for File<'_, IO, TP, OCC> {
    type Error = Error<IO::Error>;
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> Read for File<'_, IO, TP, OCC> {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        trace!("File::read");
        let cluster_size = self.fs.cluster_size();
        let current_cluster_opt = if self.offset % cluster_size == 0 {
            // next cluster
            match self.current_cluster {
                None => self.first_cluster,
                Some(n) => {
                    let r = self.fs.cluster_iter(n).next();
                    match r {
                        Some(Err(err)) => return Err(err),
                        Some(Ok(n)) => Some(n),
                        None => None,
                    }
                }
            }
        } else {
            self.current_cluster
        };
        let Some(current_cluster) = current_cluster_opt else {
            return Ok(0);
        };
        let offset_in_cluster = self.offset % cluster_size;
        let bytes_left_in_cluster = (cluster_size - offset_in_cluster) as usize;
        let bytes_left_in_file = self.bytes_left_in_file().unwrap_or(bytes_left_in_cluster);
        let read_size = buf.len().min(bytes_left_in_cluster).min(bytes_left_in_file);
        if read_size == 0 {
            return Ok(0);
        }
        trace!("read {} bytes in cluster {}", read_size, current_cluster);
        let offset_in_fs = self.fs.offset_from_cluster(current_cluster) + u64::from(offset_in_cluster);
        let read_bytes = {
            let mut disk = self.fs.disk.borrow_mut();
            disk.seek(SeekFrom::Start(offset_in_fs))?;
            disk.read(&mut buf[..read_size])?
        };
        if read_bytes == 0 {
            return Ok(0);
        }
        self.offset += read_bytes as u32;
        self.current_cluster = Some(current_cluster);

        if let Some(ref mut e) = self.entry {
            if self.fs.options.update_accessed_date {
                let now = self.fs.options.time_provider.get_current_date();
                e.set_accessed(now);
            }
        }
        Ok(read_bytes)
    }
}

#[cfg(feature = "std")]
impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> std::io::Read for File<'_, IO, TP, OCC>
where
    std::io::Error: From<Error<IO::Error>>,
{
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Ok(Read::read(self, buf)?)
    }
}

impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> Write for File<'_, IO, TP, OCC> {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        trace!("File::write");
        let cluster_size = self.fs.cluster_size();
        let offset_in_cluster = self.offset % cluster_size;
        let bytes_left_in_cluster = (cluster_size - offset_in_cluster) as usize;
        let bytes_left_until_max_file_size = (MAX_FILE_SIZE - self.offset) as usize;
        let write_size = buf.len().min(bytes_left_in_cluster).min(bytes_left_until_max_file_size);
        // Exit early if we are going to write no data
        if write_size == 0 {
            return Ok(0);
        }
        // Mark the volume 'dirty'
        self.fs.set_dirty_flag(true)?;
        // Get cluster for write possibly allocating new one
        let current_cluster = if self.offset % cluster_size == 0 {
            // next cluster
            let next_cluster = match self.current_cluster {
                None => self.first_cluster,
                Some(n) => {
                    let r = self.fs.cluster_iter(n).next();
                    match r {
                        Some(Err(err)) => return Err(err),
                        Some(Ok(n)) => Some(n),
                        None => None,
                    }
                }
            };
            if let Some(n) = next_cluster {
                n
            } else {
                // end of chain reached - allocate new cluster
                let new_cluster = self.fs.alloc_cluster(self.current_cluster, self.is_dir())?;
                trace!("allocated cluster {}", new_cluster);
                if self.first_cluster.is_none() {
                    self.set_first_cluster(new_cluster);
                }
                new_cluster
            }
        } else {
            // self.current_cluster should be a valid cluster
            match self.current_cluster {
                Some(n) => n,
                None => panic!("Offset inside cluster but no cluster allocated"),
            }
        };
        trace!("write {} bytes in cluster {}", write_size, current_cluster);
        let offset_in_fs = self.fs.offset_from_cluster(current_cluster) + u64::from(offset_in_cluster);
        let written_bytes = {
            let mut disk = self.fs.disk.borrow_mut();
            disk.seek(SeekFrom::Start(offset_in_fs))?;
            disk.write(&buf[..write_size])?
        };
        if written_bytes == 0 {
            return Ok(0);
        }
        // some bytes were writter - update position and optionally size
        self.offset += written_bytes as u32;
        self.current_cluster = Some(current_cluster);
        self.update_dir_entry_after_write();
        Ok(written_bytes)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        Self::flush(self)
    }
}

#[cfg(feature = "std")]
impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> std::io::Write for File<'_, IO, TP, OCC>
where
    std::io::Error: From<Error<IO::Error>>,
{
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        Ok(Write::write(self, buf)?)
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        Ok(Write::write_all(self, buf)?)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(Write::flush(self)?)
    }
}

impl<IO: ReadWriteSeek, TP, OCC> Seek for File<'_, IO, TP, OCC> {
    fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        trace!("File::seek");
        let size_opt = self.size();
        let new_offset_opt: Option<u32> = match pos {
            SeekFrom::Current(x) => i64::from(self.offset)
                .checked_add(x)
                .and_then(|n| u32::try_from(n).ok()),
            SeekFrom::Start(x) => u32::try_from(x).ok(),
            SeekFrom::End(o) => size_opt
                .and_then(|s| i64::from(s).checked_add(o))
                .and_then(|n| u32::try_from(n).ok()),
        };
        let Some(mut new_offset) = new_offset_opt else {
            error!("Invalid seek offset");
            return Err(Error::InvalidInput);
        };
        if let Some(size) = size_opt {
            if new_offset > size {
                warn!("Seek beyond the end of the file");
                new_offset = size;
            }
        }
        trace!("file seek {} -> {} - entry {:?}", self.offset, new_offset, self.entry);
        if new_offset == self.offset {
            // position is the same - nothing to do
            return Ok(u64::from(self.offset));
        }
        let new_offset_in_clusters = self.fs.clusters_from_bytes(u64::from(new_offset));
        let old_offset_in_clusters = self.fs.clusters_from_bytes(u64::from(self.offset));
        let new_cluster = if new_offset == 0 {
            None
        } else if new_offset_in_clusters == old_offset_in_clusters {
            self.current_cluster
        } else if let Some(first_cluster) = self.first_cluster {
            // calculate number of clusters to skip
            // return the previous cluster if the offset points to the cluster boundary
            // Note: new_offset_in_clusters cannot be 0 here because new_offset is not 0
            debug_assert!(new_offset_in_clusters > 0);
            let clusters_to_skip = new_offset_in_clusters - 1;
            let mut cluster = first_cluster;
            let mut iter = self.fs.cluster_iter(first_cluster);
            for i in 0..clusters_to_skip {
                cluster = if let Some(r) = iter.next() {
                    r?
                } else {
                    // cluster chain ends before the new position - seek to the end of the last cluster
                    new_offset = self.fs.bytes_from_clusters(i + 1) as u32;
                    break;
                };
            }
            Some(cluster)
        } else {
            // empty file - always seek to 0
            new_offset = 0;
            None
        };
        self.offset = new_offset;
        self.current_cluster = new_cluster;
        Ok(u64::from(self.offset))
    }
}

#[cfg(feature = "std")]
impl<IO: ReadWriteSeek, TP: TimeProvider, OCC> std::io::Seek for File<'_, IO, TP, OCC>
where
    std::io::Error: From<Error<IO::Error>>,
{
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        Ok(Seek::seek(self, pos.into())?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{format_volume, FatType, FileSystem, FormatVolumeOptions, FsOptions};
    use crate::io::StdIoWrapper;
    use core::cell::RefCell;
    use std::io::Cursor;
    use std::rc::Rc;

    type Volume = StdIoWrapper<Cursor<Vec<u8>>>;

    /// A volume of `mib` mebibytes of the given FAT, formatted in memory:
    /// nothing in this file could be reached without one, which is why
    /// none of it had a test.
    fn volume(fat_type: FatType, mib: usize) -> Volume {
        let mut storage = StdIoWrapper::new(Cursor::new(vec![0_u8; mib * 1024 * 1024]));
        format_volume(
            &mut storage,
            FormatVolumeOptions::new().fat_type(fat_type).bytes_per_sector(512),
        )
        .expect("formatear el volumen");
        storage
    }

    /// A disk whose bytes the test can still read after unmounting: it
    /// behaves like **hardware** -- a flat array of sectors and a head --
    /// so what it measures is this file and not itself. It is the only
    /// way to mount the same volume twice, which is what a flag written
    /// into the boot sector needs, and the only way to hand the code a
    /// volume that no formatter would have written.
    #[derive(Clone)]
    struct Disco {
        datos: Rc<RefCell<Vec<u8>>>,
        pos: u64,
    }

    impl Disco {
        /// The same platters, with the head back at the start: mounting
        /// again, as after pulling the stick out.
        fn otra_vez(&self) -> Self {
            Disco {
                datos: Rc::clone(&self.datos),
                pos: 0,
            }
        }
    }

    impl IoBase for Disco {
        type Error = std::io::Error;
    }

    impl Read for Disco {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
            let datos = self.datos.borrow();
            let desde = usize::try_from(self.pos).unwrap().min(datos.len());
            let n = buf.len().min(datos.len() - desde);
            buf[..n].copy_from_slice(&datos[desde..desde + n]);
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Write for Disco {
        fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
            let mut datos = self.datos.borrow_mut();
            let desde = usize::try_from(self.pos).unwrap().min(datos.len());
            let n = buf.len().min(datos.len() - desde);
            datos[desde..desde + n].copy_from_slice(&buf[..n]);
            self.pos += n as u64;
            Ok(n)
        }

        fn flush(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    impl Seek for Disco {
        fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
            let largo = self.datos.borrow().len() as u64;
            self.pos = match pos {
                SeekFrom::Start(n) => n,
                SeekFrom::End(n) => largo.wrapping_add_signed(n),
                SeekFrom::Current(n) => self.pos.wrapping_add_signed(n),
            };
            Ok(self.pos)
        }
    }

    /// A formatted volume of `mib` mebibytes on one of those disks.
    fn disco(fat_type: FatType, mib: usize) -> Disco {
        let mut disco = Disco {
            datos: Rc::new(RefCell::new(vec![0_u8; mib * 1024 * 1024])),
            pos: 0,
        };
        format_volume(
            &mut disco,
            FormatVolumeOptions::new().fat_type(fat_type).bytes_per_sector(512),
        )
        .expect("formatear el volumen");
        disco.otra_vez()
    }

    #[test]
    fn un_fichero_se_escribe_se_lee_y_se_recorta() {
        for fat_type in [FatType::Fat12, FatType::Fat16, FatType::Fat32] {
            let storage = volume(fat_type, 64);
            let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
            assert_eq!(fs.fat_type(), fat_type);
            let root = fs.root_dir();

            // Two clusters' worth and a bit, so the write crosses a
            // cluster boundary and the chain has to grow.
            let cluster_size = fs.cluster_size() as usize;
            let payload: Vec<u8> = (0..cluster_size * 2 + 7).map(|i| (i % 251) as u8).collect();

            let mut file = root.create_file("datos.bin").unwrap();
            file.write_all(&payload).unwrap();
            file.flush().unwrap();
            assert_eq!(file.seek(SeekFrom::Current(0)).unwrap(), payload.len() as u64);

            // Read it back from the start, in one go.
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut back = vec![0_u8; payload.len()];
            file.read_exact(&mut back).unwrap();
            assert_eq!(back, payload, "{fat_type:?}");
            // And there is nothing after it.
            assert_eq!(file.read(&mut [0_u8; 16]).unwrap(), 0, "{fat_type:?}: el fichero acaba");

            // Seeking from the end lands on the last byte.
            assert_eq!(file.seek(SeekFrom::End(-1)).unwrap(), payload.len() as u64 - 1);
            let mut last = [0_u8; 1];
            file.read_exact(&mut last).unwrap();
            assert_eq!(last[0], payload[payload.len() - 1]);

            // Truncating at a cluster boundary gives back the rest of the
            // chain and leaves the length exactly there.
            file.seek(SeekFrom::Start(cluster_size as u64)).unwrap();
            file.truncate().unwrap();
            file.flush().unwrap();
            drop(file);
            let entry = root.iter().next().unwrap().unwrap();
            assert_eq!(entry.len(), cluster_size as u64, "{fat_type:?}: recortado al cluster");

            let mut file = root.open_file("datos.bin").unwrap();
            let mut back = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut back).unwrap();
            assert_eq!(back, payload[..cluster_size], "{fat_type:?}");
        }
    }

    /// Where a file's bytes are on the disk: one extent per cluster of
    /// the chain, in order, and they add up to the file's length -- the
    /// last one is cut at the last byte, not rounded up to the cluster.
    /// It is what a caller asks when it wants to read the file without
    /// going through this code at all.
    #[test]
    fn los_extents_de_un_fichero_cubren_sus_bytes_en_orden() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        let cluster_size = u64::from(fs.cluster_size());

        let mut file = root.create_file("trozos.bin").unwrap();
        // Three clusters and one byte, so the chain has four and the last
        // one holds a single byte.
        let payload = vec![7_u8; cluster_size as usize * 3 + 1];
        file.write_all(&payload).unwrap();
        file.flush().unwrap();

        let extents: Vec<Extent> = file.extents().map(Result::unwrap).collect();
        assert_eq!(extents.len(), 4, "cuatro clusters para tres clusters y un byte");
        let covered: u64 = extents.iter().map(|e| u64::from(e.size)).sum();
        assert_eq!(covered, payload.len() as u64, "los extents suman el tamano del fichero");
        let (last, full) = extents.split_last().unwrap();
        assert!(
            full.iter().all(|e| u64::from(e.size) == cluster_size),
            "todos menos el ultimo son un cluster entero"
        );
        assert_eq!(u64::from(last.size), 1, "y el ultimo se corta en el ultimo byte");
        assert!(
            extents.windows(2).all(|w| w[0].offset != w[1].offset),
            "y ninguno empieza donde otro"
        );

        // An empty file covers nothing at all.
        let mut empty = root.create_file("vacio.bin").unwrap();
        assert_eq!(empty.extents().count(), 0, "un fichero vacio no ocupa nada");
    }

    /// Seeking past the end of a file **does not** make it longer: the
    /// cursor is clamped to the last byte, so the file grows when
    /// something is written and never when the cursor is moved. Without
    /// the clamp a seek past the end followed by a write would leave a
    /// hole the file never had.
    #[test]
    fn buscar_mas_alla_del_final_no_alarga_el_fichero() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();

        let mut file = root.create_file("corto.bin").unwrap();
        file.write_all(b"doce bytes!!").unwrap();
        file.flush().unwrap();

        // Clamped to the end, and the end itself is reachable without
        // being clamped away from.
        assert_eq!(
            file.seek(SeekFrom::Start(1000)).unwrap(),
            12,
            "el cursor se pega al final"
        );
        assert_eq!(file.read(&mut [0_u8; 16]).unwrap(), 0, "ahi no hay nada que leer");
        assert_eq!(
            file.seek(SeekFrom::Start(12)).unwrap(),
            12,
            "el propio final no se mueve"
        );
        assert_eq!(file.seek(SeekFrom::Start(11)).unwrap(), 11);
        file.flush().unwrap();
        drop(file);
        let entry = root.iter().next().unwrap().unwrap();
        assert_eq!(entry.len(), 12, "mover el cursor no alarga el fichero");

        // And a seek to before the start is refused, not clamped.
        let mut file = root.open_file("corto.bin").unwrap();
        assert!(file.seek(SeekFrom::End(-13)).is_err(), "no hay byte antes del primero");
        assert_eq!(file.seek(SeekFrom::End(-12)).unwrap(), 0);
        assert!(file.seek(SeekFrom::Current(-1)).is_err(), "ni contando desde el cursor");
        // Counting from the end of a file lands on the end of that file,
        // not on the end of its last cluster.
        assert_eq!(file.seek(SeekFrom::End(0)).unwrap(), 12);
        assert_eq!(file.seek(SeekFrom::Current(-4)).unwrap(), 8);
    }

    /// Truncating to nothing gives the whole chain back and leaves the
    /// entry with no first cluster at all -- not with a cluster holding
    /// zero bytes, which would leak one cluster per emptied file.
    #[test]
    fn recortar_a_cero_devuelve_la_cadena_entera() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        let free_before = fs.stats().unwrap().free_clusters();

        let mut file = root.create_file("lleno.bin").unwrap();
        file.write_all(&vec![1_u8; fs.cluster_size() as usize * 3]).unwrap();
        file.flush().unwrap();
        assert!(fs.stats().unwrap().free_clusters() < free_before, "ocupa clusters");
        assert!(file.first_cluster().is_some());

        file.seek(SeekFrom::Start(0)).unwrap();
        file.truncate().unwrap();
        file.flush().unwrap();
        assert_eq!(file.first_cluster(), None, "sin un solo cluster");
        drop(file);

        assert_eq!(
            fs.stats().unwrap().free_clusters(),
            free_before,
            "y los clusters vuelven todos"
        );
        let entry = root.iter().next().unwrap().unwrap();
        assert_eq!(entry.len(), 0);
    }

    /// Truncating at the **first** byte leaves the file one byte long,
    /// so it still needs its first cluster: giving the cluster back here
    /// would leave an entry that claims a byte and points nowhere.
    #[test]
    fn recortar_en_el_primer_byte_no_le_quita_el_cluster() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();

        let mut file = root.create_file("uno.bin").unwrap();
        file.write_all(b"abcdef").unwrap();
        file.seek(SeekFrom::Start(1)).unwrap();
        file.truncate().unwrap();
        file.flush().unwrap();
        assert!(file.first_cluster().is_some(), "un byte sigue necesitando su cluster");
        drop(file);

        let entry = root.iter().next().unwrap().unwrap();
        assert_eq!(entry.len(), 1);
        let mut file = root.open_file("uno.bin").unwrap();
        let mut back = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut back).unwrap();
        assert_eq!(back, b"a", "y el byte se lee");
    }

    /// One `read` never crosses the end of its cluster, because the next
    /// cluster of the chain is not necessarily the next one on the disk.
    /// The file here is fragmented on purpose, so reading past the
    /// boundary would answer another file's bytes.
    #[test]
    fn una_lectura_no_pasa_del_final_de_su_cluster() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        let cluster_size = fs.cluster_size() as usize;

        // Interleave two files so that the first one's chain is not
        // contiguous: a gets a cluster, b gets the next one, and then a
        // grows into the one after that.
        let mut a = root.create_file("a.bin").unwrap();
        a.write_all(&vec![0xAA_u8; cluster_size]).unwrap();
        a.flush().unwrap();
        let mut b = root.create_file("b.bin").unwrap();
        b.write_all(&vec![0xBB_u8; cluster_size]).unwrap();
        b.flush().unwrap();
        a.write_all(&vec![0xCC_u8; cluster_size]).unwrap();
        a.flush().unwrap();
        let extents: Vec<Extent> = a.extents().map(Result::unwrap).collect();
        assert_eq!(extents.len(), 2);
        assert_ne!(
            extents[0].offset + u64::from(extents[0].size),
            extents[1].offset,
            "los dos clusters de a.bin no son vecinos"
        );

        // Halfway into the first cluster, asking for a whole cluster's
        // worth: what comes back is the rest of this cluster and nothing
        // more.
        a.seek(SeekFrom::Start(cluster_size as u64 / 2)).unwrap();
        let mut buf = vec![0_u8; cluster_size];
        let n = Read::read(&mut a, &mut buf).unwrap();
        assert_eq!(n, cluster_size / 2, "la lectura para en el borde del cluster");
        assert!(buf[..n].iter().all(|&b| b == 0xAA), "y son los bytes de a.bin");
        // The next read picks up the second cluster, which is elsewhere.
        let n = Read::read(&mut a, &mut buf).unwrap();
        assert_eq!(n, cluster_size);
        assert!(buf[..n].iter().all(|&b| b == 0xCC));
    }

    /// Seeking **forward** past the current cluster has to walk the chain
    /// to the cluster the new position falls in: staying on the old one
    /// reads the wrong part of the disk at the right offset, which is the
    /// quietest way to hand back someone else's bytes.
    #[test]
    fn buscar_hacia_delante_cambia_de_cluster() {
        let storage = volume(FatType::Fat16, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        let cluster_size = u64::from(fs.cluster_size());

        let mut file = root.create_file("largo.bin").unwrap();
        // One distinct byte per cluster, four clusters.
        for marca in [0x11_u8, 0x22, 0x33, 0x44] {
            file.write_all(&vec![marca; cluster_size as usize]).unwrap();
        }
        file.flush().unwrap();

        file.seek(SeekFrom::Start(0)).unwrap();
        let mut uno = [0_u8; 1];
        file.read_exact(&mut uno).unwrap();
        assert_eq!(uno[0], 0x11);

        // Forward over two whole clusters in one seek.
        file.seek(SeekFrom::Start(cluster_size * 3)).unwrap();
        file.read_exact(&mut uno).unwrap();
        assert_eq!(uno[0], 0x44, "el cuarto cluster");
        // And backwards again, which is the direction that already worked.
        file.seek(SeekFrom::Start(cluster_size)).unwrap();
        file.read_exact(&mut uno).unwrap();
        assert_eq!(uno[0], 0x22, "el segundo cluster");
    }

    /// Writing marks the volume dirty **before** touching it, which is
    /// what tells the next mount that it was pulled out mid-write. The
    /// mark lives in the boot sector and is read on the *next* mount, so
    /// while this one is alive only the disk itself can see it -- and a
    /// clean unmount takes it back off.
    #[test]
    fn escribir_marca_el_volumen_como_sucio() {
        let disco = disco(FatType::Fat16, 64);
        // Byte 0x25 of a FAT12/16 boot sector, bit 0: the dirty mark.
        let sucio = || disco.datos.borrow()[0x25] & 1 != 0;

        let fs = FileSystem::new(disco.otra_vez(), FsOptions::new()).unwrap();
        let mut file = fs.root_dir().create_file("sucio.bin").unwrap();
        file.write_all(b"algo").unwrap();
        file.flush().unwrap();
        drop(file);
        fs.unmount().unwrap();
        assert!(!sucio(), "un volumen desmontado a derechas queda limpio");

        // An overwrite in place: it allocates nothing, so it goes through
        // neither the FAT nor the directory, and the mark can only come
        // from the write itself.
        let fs = FileSystem::new(disco.otra_vez(), FsOptions::new()).unwrap();
        let mut file = fs.root_dir().open_file("sucio.bin").unwrap();
        assert!(!sucio(), "abrir no lo ensucia");
        file.write_all(b"OTRO").unwrap();
        assert!(sucio(), "escribir si, y antes de tocar el dato");
        file.flush().unwrap();
        drop(file);
        fs.unmount().unwrap();
        assert!(!sucio(), "y desmontar bien lo vuelve a dejar limpio");
    }

    /// An entry that claims **more bytes than its chain holds** -- which
    /// is what a volume with a torn write looks like -- does not walk off
    /// the end of the chain: the seek stops at the end of the last cluster
    /// the file really has, and counts that cluster in.
    #[test]
    fn un_tamano_mayor_que_su_cadena_para_en_el_ultimo_cluster() {
        let disco = disco(FatType::Fat16, 64);
        let cluster_size = {
            let fs = FileSystem::new(disco.otra_vez(), FsOptions::new()).unwrap();
            let mut file = fs.root_dir().create_file("TORCIDO.BIN").unwrap();
            let cs = fs.cluster_size();
            file.write_all(&vec![3_u8; cs as usize * 2]).unwrap();
            file.flush().unwrap();
            drop(file);
            fs.unmount().unwrap();
            cs
        };

        // Ten clusters' worth of size over a chain of two, written
        // straight into the entry's size field (bytes 28..32 of it).
        let falso = cluster_size * 10;
        {
            let mut datos = disco.datos.borrow_mut();
            let en = datos
                .windows(11)
                .position(|w| w == b"TORCIDO BIN")
                .expect("la entrada esta en el disco");
            datos[en + 28..en + 32].copy_from_slice(&falso.to_le_bytes());
        }

        let fs = FileSystem::new(disco.otra_vez(), FsOptions::new()).unwrap();
        let root = fs.root_dir();
        let entry = root.iter().next().unwrap().unwrap();
        assert_eq!(entry.len(), u64::from(falso), "la entrada miente, y se lee como es");

        let mut file = root.open_file("TORCIDO.BIN").unwrap();
        assert_eq!(
            file.seek(SeekFrom::End(0)).unwrap(),
            u64::from(cluster_size) * 2,
            "el final esta donde acaba la cadena, con su ultimo cluster dentro"
        );
        assert_eq!(file.read(&mut [0_u8; 16]).unwrap(), 0, "y ahi no hay nada que leer");
    }

    /// A directory that grows gets its new cluster **zeroed**: anything
    /// left there by whoever had the cluster before would be read back as
    /// directory entries. A file's new cluster is not zeroed, because its
    /// size says where its bytes end.
    #[test]
    fn un_directorio_que_crece_estrena_el_cluster_a_cero() {
        // A disk full of `A`, so a cluster that nobody zeroed shows: a
        // slot of 0x41s is neither the end-of-directory marker nor a
        // deleted entry, so it reads back as a file called AAAAAAAA.AAA.
        // (0xFF would not do: that one counts as a free slot and the
        // walk skips over it.)
        let mut disco = Disco {
            datos: Rc::new(RefCell::new(vec![b'A'; 64 * 1024 * 1024])),
            pos: 0,
        };
        format_volume(
            &mut disco,
            FormatVolumeOptions::new()
                .fat_type(FatType::Fat32)
                .bytes_per_sector(512),
        )
        .expect("formatear el volumen");
        let fs = FileSystem::new(disco.otra_vez(), FsOptions::new()).unwrap();
        let root = fs.root_dir();

        // Enough 8.3 names to spill the root directory into a second
        // cluster: a FAT32 root is a chain like any other directory.
        let por_cluster = fs.cluster_size() / 32;
        let cuantos = por_cluster + 5;
        for i in 0..cuantos {
            root.create_file(&format!("F{i:05}.BIN")).unwrap();
        }
        let leidos = root.iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(leidos.len(), cuantos as usize, "se leen todos y nada mas");
    }

    /// An entry that sits at the very **end** of a cluster is written
    /// back to the end of that cluster, not to the 32 bytes before it:
    /// the position of an entry comes from this file's `abs_pos`, which
    /// at a cluster boundary has to answer for the cluster it has just
    /// finished and not for the one it is about to start. Get it wrong
    /// and rewriting one entry quietly overwrites another, one cluster
    /// back.
    #[test]
    fn la_entrada_del_final_de_un_cluster_se_reescribe_en_su_sitio() {
        let storage = volume(FatType::Fat32, 64);
        let fs = FileSystem::new(storage, FsOptions::new()).unwrap();
        let root = fs.root_dir();
        // Each name takes two slots (a long one and a short one), so this
        // many files span several clusters whatever the cluster size.
        let cuantos = (fs.cluster_size() as usize / 32) + 2;
        let nombre = |i: usize| format!("F{i:05}.BIN");

        for i in 0..cuantos {
            root.create_file(&nombre(i)).unwrap();
        }
        // The one whose short entry falls on a cluster boundary: with
        // two slots per name, that is the file at `slots_per_cluster / 2
        // - 1`, whose short entry is the last slot of its cluster.
        let cual = (fs.cluster_size() as usize / 32 / 2) - 1;
        let ultima = nombre(cual);
        let mut file = root.open_file(&ultima).unwrap();
        file.write_all(b"siete!!").unwrap();
        file.flush().unwrap();
        drop(file);

        // The whole directory, name by name: a misplaced write shows up
        // as a name that went missing and another that came twice.
        let leidos: Vec<(String, u64)> = root
            .iter()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name(), e.len()))
            .collect();
        let esperados: Vec<(String, u64)> = (0..cuantos)
            .map(|i| (nombre(i), if i == cual { 7 } else { 0 }))
            .collect();
        assert_eq!(leidos, esperados, "el directorio entero, en orden y con sus tamanos");
    }
}
