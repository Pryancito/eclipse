//! The char-device side of SFS, and `link_inodeimpl`: the three corners of
//! this crate that no test named. A char device inode holds no blocks of
//! its own -- every read and write of it goes to the device registered
//! under its number -- so none of this path is reachable without
//! registering one, which is why none of it was measured.

extern crate std;

use crate::structs::{DiskINode, FileType as DiskFileType, NODEVICE};
use crate::*;
use rcore_fs::vfs::{FileType, PollStatus, Result};
use std::{
    sync::{Arc, Mutex},
    vec::Vec,
};

fn _create_new_sfs() -> Arc<SimpleFileSystem> {
    let file = tempfile::tempfile().expect("failed to create file");
    SimpleFileSystem::create(Arc::new(Mutex::new(file)), 32 * 4096 * 4096)
        .expect("failed to create SFS")
}

/// A device, not a filesystem: a flat array of bytes that writes down the
/// offset it was asked for. It answers like hardware, so what the tests
/// measure is SFS and not this.
struct Aparato {
    bytes: Mutex<Vec<u8>>,
    ultimo_offset: Mutex<Vec<usize>>,
}

impl Aparato {
    fn nuevo() -> Arc<Self> {
        Arc::new(Aparato {
            bytes: Mutex::new(std::vec![0_u8; 64]),
            ultimo_offset: Mutex::new(Vec::new()),
        })
    }

    fn offsets(&self) -> Vec<usize> {
        self.ultimo_offset.lock().unwrap().clone()
    }
}

impl vfs::INode for Aparato {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        self.ultimo_offset.lock().unwrap().push(offset);
        let bytes = self.bytes.lock().unwrap();
        let n = buf.len().min(bytes.len() - offset.min(bytes.len()));
        buf[..n].copy_from_slice(&bytes[offset..offset + n]);
        Ok(n)
    }

    fn write_at(&self, offset: usize, buf: &[u8]) -> Result<usize> {
        self.ultimo_offset.lock().unwrap().push(offset);
        let mut bytes = self.bytes.lock().unwrap();
        let n = buf.len().min(bytes.len() - offset.min(bytes.len()));
        bytes[offset..offset + n].copy_from_slice(&buf[..n]);
        Ok(n)
    }

    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }

    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
}

/// What each of the three constructors writes down, field by field: the
/// type is what every later decision is taken on, and `device_inode_id`
/// is the number a read of this inode is sent to. The numbers are written
/// out, not read from the constants, so that a mutant cannot move both
/// sides at once.
#[test]
fn cada_clase_de_inodo_nace_con_su_tipo_y_sin_dispositivo() {
    let dir = DiskINode::new_dir();
    assert_eq!(dir.type_, DiskFileType::Dir);
    let enlace = DiskINode::new_symlink();
    assert_eq!(enlace.type_, DiskFileType::SymLink);
    let fichero = DiskINode::new_file();
    assert_eq!(fichero.type_, DiskFileType::File);
    // A fresh inode is empty and nobody links it yet: `nlinks` counts the
    // names it has, and it has none until someone puts it in a directory.
    for inodo in [&dir, &enlace, &fichero] {
        assert_eq!(inodo.size, 0);
        assert_eq!(inodo.blocks, 0);
        assert_eq!(inodo.nlinks, 0);
        assert_eq!(inodo.direct, [0; NDIRECT]);
        assert_eq!(inodo.indirect, 0);
        assert_eq!(inodo.db_indirect, 0);
        // 100 is NODEVICE: these three are not devices.
        assert_eq!(inodo.device_inode_id, 100);
    }

    // And the one that is a device keeps the number it was given, which is
    // the only thing that tells its reads where to go.
    let aparato = DiskINode::new_chardevice(7);
    assert_eq!(aparato.type_, DiskFileType::CharDevice);
    assert_eq!(aparato.device_inode_id, 7);
    assert_eq!(aparato.size, 0);
    assert_eq!(aparato.nlinks, 0);
    assert_eq!(
        NODEVICE, 100,
        "y el numero de «ningun dispositivo» es el 100"
    );
}

/// A char device inode holds no blocks: every read and write of it is
/// handed to the device registered under its number, at the same offset,
/// and nothing of it touches the disk.
#[test]
fn un_dispositivo_de_caracteres_lee_y_escribe_por_su_aparato() -> Result<()> {
    let sfs = _create_new_sfs();
    let aparato = Aparato::nuevo();
    sfs.new_device_inode(7, aparato.clone());
    let inodo = sfs.new_inode_chardevice(7)?;

    assert_eq!(inodo.metadata()?.type_, FileType::CharDevice);
    assert_eq!(inodo.metadata()?.size, 0, "un dispositivo no tiene tamano");

    // The offset goes through untouched, and the bytes end up in the
    // device and not in a block of the filesystem.
    assert_eq!(vfs::INode::write_at(&*inodo, 3, b"hola")?, 4);
    assert_eq!(&aparato.bytes.lock().unwrap()[3..7], b"hola");
    let mut buf = [0_u8; 4];
    assert_eq!(vfs::INode::read_at(&*inodo, 3, &mut buf)?, 4);
    assert_eq!(&buf, b"hola");
    assert_eq!(
        aparato.offsets(),
        std::vec![3, 3],
        "y el desfase llega entero las dos veces"
    );
    // Writing to it grew nothing: it has no blocks of its own.
    assert_eq!(inodo.metadata()?.size, 0);
    assert_eq!(inodo.metadata()?.blocks, 0);

    // A device inode whose number nobody registered answers an error, and
    // does not fall back to reading the disk.
    let huerfano = sfs.new_inode_chardevice(9)?;
    assert_eq!(
        vfs::INode::read_at(&*huerfano, 0, &mut buf),
        Err(FsError::DeviceError)
    );
    assert_eq!(
        vfs::INode::write_at(&*huerfano, 0, b"x"),
        Err(FsError::DeviceError)
    );

    // Registering it afterwards is enough: the number is looked up on
    // every call, not kept from when the inode was made.
    sfs.new_device_inode(9, Aparato::nuevo());
    assert_eq!(vfs::INode::read_at(&*huerfano, 0, &mut buf)?, 4);
    Ok(())
}

/// `link_inodeimpl` is `link` for a caller that already holds the inode:
/// the same ladder of guards, and the same count of names.
#[test]
fn enlazar_un_inodo_cuenta_su_nombre_y_rechaza_lo_que_no_vale() -> Result<()> {
    let sfs = _create_new_sfs();
    let root = sfs.get_inode(BLKN_ROOT);
    sfs.new_device_inode(7, Aparato::nuevo());
    let aparato = sfs.new_inode_chardevice(7)?;
    assert_eq!(
        aparato.metadata()?.nlinks,
        0,
        "recien hecho no tiene nombre"
    );

    root.link_inodeimpl("tty", &aparato)?;
    assert_eq!(aparato.metadata()?.nlinks, 1, "y ahora tiene uno");
    assert_eq!(
        root.find("tty")?.metadata()?.inode,
        aparato.metadata()?.inode,
        "el nombre lleva a ese inodo y no a otro"
    );
    // One entry, not a whole block of them: `append_direntry` growing the
    // directory by a block would leave fifteen slots of whatever that
    // block held.
    let mut nombres = Vec::new();
    for i in 0.. {
        match root.get_entry(i) {
            Ok(n) => nombres.push(n),
            Err(_) => break,
        }
    }
    assert_eq!(
        nombres.iter().filter(|n| n.as_str() == "tty").count(),
        1,
        "el nombre esta una sola vez"
    );
    assert_eq!(nombres.len(), 3, ". y .. y el nombre nuevo, y nada mas");

    // The same name twice is refused, and refusing it does not leave the
    // count one too high.
    assert_eq!(
        root.link_inodeimpl("tty", &aparato),
        Err(FsError::EntryExist)
    );
    assert_eq!(aparato.metadata()?.nlinks, 1, "sigue con uno solo");

    // A second name for the same inode is fine, and counts.
    root.link_inodeimpl("tty2", &aparato)?;
    assert_eq!(aparato.metadata()?.nlinks, 2);

    // Only a directory can hold a name...
    assert_eq!(aparato.link_inodeimpl("x", &aparato), Err(FsError::NotDir));
    // ...and a directory is not something you can give a second name to.
    let dir = root.create("dir", FileType::Dir, 0o777)?;
    let dir = dir
        .as_any_ref()
        .downcast_ref::<INodeImpl>()
        .expect("es un INodeImpl");
    let dir: Arc<INodeImpl> = sfs.get_inode(dir.metadata()?.inode);
    assert_eq!(root.link_inodeimpl("dir2", &dir), Err(FsError::IsDir));

    // A directory that has been removed holds no more names.
    root.unlink("dir")?;
    assert_eq!(dir.metadata()?.nlinks, 0, "la removieron");
    assert_eq!(dir.link_inodeimpl("x", &aparato), Err(FsError::DirRemoved));

    // And an inode of another filesystem is not ours to name.
    let otro = _create_new_sfs();
    otro.new_device_inode(7, Aparato::nuevo());
    let ajeno = otro.new_inode_chardevice(7)?;
    assert_eq!(
        root.link_inodeimpl("ajeno", &ajeno),
        Err(FsError::NotSameFs)
    );

    // The cut between a name that fits and one that does not falls
    // between 255 bytes and 256, and only the length is looked at.
    let apenas = std::string::String::from("x").repeat(255);
    root.link_inodeimpl(&apenas, &aparato)?;
    assert_eq!(aparato.metadata()?.nlinks, 3, "255 es un nombre");
    assert_eq!(
        root.link_inodeimpl(&std::string::String::from("x").repeat(256), &aparato),
        Err(FsError::NameTooLong)
    );
    assert_eq!(
        aparato.metadata()?.nlinks,
        3,
        "y el que no vale no conto un nombre"
    );
    Ok(())
}

/// A device node reaches the disk when it is made and not when something
/// syncs: the entry naming it is written through as it is appended, so an
/// inode that stayed in memory leaves a name on disk pointing at a block
/// nobody wrote.
#[test]
fn un_dispositivo_recien_hecho_sobrevive_a_un_apagon() -> Result<()> {
    let device: Arc<Mutex<std::fs::File>> = Arc::new(Mutex::new(
        tempfile::tempfile().expect("failed to create file"),
    ));
    let sfs =
        SimpleFileSystem::create(device.clone(), 32 * 4096 * 4096).expect("failed to create SFS");
    sfs.sync()?;
    let root = sfs.get_inode(BLKN_ROOT);
    sfs.new_device_inode(7, Aparato::nuevo());
    let inodo = sfs.new_inode_chardevice(7)?;
    root.link_inodeimpl("tty", &inodo)?;
    root.sync_all()?;
    // And one that nobody named: its block is taken out of the bitmap as
    // soon as it is made (that write goes through), so the next boot sees
    // a block in use. If what is in it was never written, that is an inode
    // of nothing -- which is what used to kill `get_inode` later on.
    let sin_nombre = sfs.new_inode_chardevice(7)?;
    let id_sin_nombre = sin_nombre.metadata()?.inode;
    std::mem::forget(sin_nombre);

    // No `drop`: that syncs, which is exactly what a machine that goes
    // away does not do.
    std::mem::forget((root, inodo));
    std::mem::forget(sfs);

    let sfs = SimpleFileSystem::open(device).expect("failed to reopen SFS");
    let root = sfs.root_inode();
    let tty = root.find("tty")?;
    assert_eq!(
        tty.metadata()?.type_,
        FileType::CharDevice,
        "el nodo del dispositivo esta en el disco, no solo en memoria"
    );
    assert_eq!(tty.metadata()?.nlinks, 1);

    let huerfano = sfs.get_inode(id_sin_nombre);
    assert_eq!(
        huerfano.metadata()?.type_,
        FileType::CharDevice,
        "y el que nadie nombro tambien, porque su bloque ya esta ocupado"
    );
    Ok(())
}

/// When the entry cannot be written -- the device is full -- the name the
/// child was given has to be taken back: a count left one too high keeps
/// the inode alive for ever, with no name that reaches it.
#[test]
fn un_enlace_que_no_cabe_no_deja_el_recuento_de_mas() -> Result<()> {
    // 64 blocks: enough for `create`'s floor and cheap to fill.
    let file = tempfile::tempfile().expect("failed to create file");
    let sfs = SimpleFileSystem::create(Arc::new(Mutex::new(file)), 64 * BLKSIZE)
        .expect("failed to create SFS");
    let root = sfs.get_inode(BLKN_ROOT);
    sfs.new_device_inode(7, Aparato::nuevo());
    let aparato = sfs.new_inode_chardevice(7)?;

    // Fill the device, one block at a time, so that what finally fails is
    // the growth of the root directory and nothing else.
    let relleno = root.create("relleno", FileType::File, 0o644)?;
    let mut bloques = 0;
    while relleno.resize((bloques + 1) * BLKSIZE).is_ok() {
        bloques += 1;
        assert!(bloques < 64, "un disco de 64 bloques se llena antes de 64");
    }

    let mut nombres = 0;
    loop {
        match root.link_inodeimpl(&std::format!("n{nombres}"), &aparato) {
            Ok(()) => nombres += 1,
            Err(e) => {
                assert_eq!(e, FsError::NoDeviceSpace, "lo unico que falta es sitio");
                break;
            }
        }
        assert!(nombres < 64, "un disco lleno no admite 64 nombres mas");
    }
    assert!(nombres < 64, "alguno no cupo, que es de lo que va el test");
    assert_eq!(
        aparato.metadata()?.nlinks,
        nombres,
        "tantos nombres como entraron, y el que no entro no conto"
    );
    Ok(())
}
