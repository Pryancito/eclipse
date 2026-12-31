#![cfg(feature = "std")]
//! The blocks `mke2fs -m` keeps back go only to `s_def_resuid`,
//! `s_def_resgid` and the privileged (xfstests ext4/309). Skipped without
//! mkfs.ext4.

use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use ext4::device::{BlockDevice, FileDevice};
use ext4::{Error, Ext4, FileKind};

/// The caller's group, as the check sees it.
static GID: AtomicU32 = AtomicU32::new(0);

fn caller_may(_resuid: u32, resgid: u32) -> bool {
    GID.load(Ordering::Relaxed) == resgid
}

#[test]
fn reserved_blocks_go_only_to_the_reserved_group() {
    if Command::new("mkfs.ext4").arg("-V").output().is_err() {
        return;
    }
    let p = std::env::temp_dir().join(format!("ext4-reserve-{}.img", std::process::id()));
    fs::File::create(&p).unwrap().set_len(16 << 20).unwrap();
    let out = Command::new("mkfs.ext4")
        .args([
            "-q", "-F", "-r", "1", "-b", "4096", "-m", "10", "-N", "1024",
        ])
        .args(["-O", "^has_journal", "-g", "8192"])
        .args(["-E", "root_owner=0:0"])
        .arg(&p)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let t = Command::new("tune2fs")
        .args(["-g", "4242"])
        .arg(&p)
        .output();
    if !t.is_ok_and(|o| o.status.success()) {
        let _ = fs::remove_file(&p);
        return;
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p)
        .unwrap();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(f).unwrap());
    let mut fs = Ext4::mount(dev, false).unwrap();
    fs.set_reserve_check(caller_may);
    let root = fs.root_ino();
    let file = fs
        .create_as(root, "fill", FileKind::Regular, 0o666, 1000, 1000, 0)
        .unwrap();
    GID.store(1000, Ordering::Relaxed);
    let chunk = vec![1u8; 1 << 20];
    let mut at = 0u64;
    let err = loop {
        match fs.write(file, at, &chunk) {
            Ok(n) if n == chunk.len() => at += n as u64,
            Ok(n) => at += n as u64,
            Err(e) => break e,
        }
        assert!(at < 16 << 20, "wrote past the volume");
    };
    assert!(matches!(err, Error::NoSpace), "{err:?}");
    let st = fs.fsinfo();
    // What is left is the reserve: about a tenth of the volume.
    assert!(st.free_blocks * 10 >= st.blocks * 9 / 10 && st.avail_blocks == 0);
    assert!(fs.fallocate(file, at, 4096, false).is_err());
    GID.store(4242, Ordering::Relaxed);
    fs.fallocate(file, at, 4096, false).unwrap();
    drop(fs);
    let _ = fs::remove_file(&p);
}
