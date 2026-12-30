//! `/proc/sys/net`: the directories and files of the network's knobs
//! (`crate::net::sysctl`).

use super::*;
use crate::net::sysctl;

/// `/proc/sys/net`'s own inode number; its directories follow it, and the
/// knobs come after [`KNOB_INODES`] by their place in the table.
const DIR_INODE: usize = 5000;
const KNOB_INODES: usize = 5100;

/// `/proc/sys/net`.
pub(super) struct ProcSysNetDirINode;

/// `/proc/sys/net/<dir>`.
struct NetDir(usize);

/// A knob's file.
struct NetKnob(usize);

macro_rules! dir_common {
    () => {
        fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
            Err(FsError::IsDir)
        }
        fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
            Err(FsError::IsDir)
        }
        fn poll(&self) -> Result<PollStatus> {
            Ok(PollStatus {
                read: true,
                write: false,
                error: false,
                hangup: false,
            })
        }
        fn as_any_ref(&self) -> &dyn Any {
            self
        }
        fn fs(&self) -> Arc<dyn FileSystem> {
            crate::fs::procfs::proc_fs()
        }
    };
}

impl INode for ProcSysNetDirINode {
    dir_common!();
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(DIR_INODE, sysctl::DIRS.len()))
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(ProcSysNetDirINode)),
            ".." => Ok(PROC_SYS_DIR.clone()),
            _ => sysctl::DIRS
                .iter()
                .position(|d| *d == name)
                .map(|i| Arc::new(NetDir(i)) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            _ => sysctl::DIRS
                .get(id - 2)
                .map(|d| String::from(*d))
                .ok_or(FsError::EntryNotFound),
        }
    }
}

impl INode for NetDir {
    dir_common!();
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(DIR_INODE + 1 + self.0, 0))
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        let dir = sysctl::DIRS[self.0];
        match name {
            "." => Ok(Arc::new(NetDir(self.0))),
            ".." => Ok(Arc::new(ProcSysNetDirINode)),
            _ => sysctl::find(dir, name)
                .map(|at| Arc::new(NetKnob(at)) as Arc<dyn INode>)
                .ok_or(FsError::EntryNotFound),
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            _ => sysctl::of(sysctl::DIRS[self.0])
                .nth(id - 2)
                .map(|at| String::from(sysctl::KNOBS[at].name))
                .ok_or(FsError::EntryNotFound),
        }
    }
}

impl INode for NetKnob {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> Result<usize> {
        let mut text = sysctl::value(self.0);
        text.push('\n');
        slice_read_at(text.as_bytes(), offset, buf)
    }
    fn seq_text(&self) -> Option<Result<Vec<u8>>> {
        let mut text = sysctl::value(self.0);
        text.push('\n');
        Some(Ok(text.into_bytes()))
    }
    fn write_at(&self, _offset: usize, buf: &[u8]) -> Result<usize> {
        let text = core::str::from_utf8(buf).map_err(|_| FsError::InvalidParam)?;
        sysctl::set(self.0, text).map_err(|why| match why {
            sysctl::Refused::Invalid => FsError::InvalidParam,
            sysctl::Refused::NoSuch => FsError::EntryNotFound,
            sysctl::Refused::ReadOnly => FsError::NotPermitted,
        })?;
        if sysctl::KNOBS[self.0].name == "tcp_fastopen_cookies" {
            crate::net::user_stack::forget_fastopen_cookies();
        }
        if sysctl::for_stack(self.0) {
            crate::net::user_stack::knobs(sysctl::stack_text());
        }
        Ok(buf.len())
    }
    fn resize(&self, _len: usize) -> Result<()> {
        Ok(())
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: true,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        let mode = if sysctl::KNOBS[self.0].kind == sysctl::Kind::Fixed {
            0o444
        } else {
            0o644
        };
        Ok(file_metadata(KNOB_INODES + self.0, mode))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_lists_and_finds_the_knobs() {
        let net = ProcSysNetDirINode;
        assert_eq!(net.get_entry(2).unwrap(), "core");
        let ipv4 = net.find("ipv4").unwrap();
        let names: Vec<String> = (2..).map_while(|i| ipv4.get_entry(i).ok()).collect();
        assert!(names.iter().any(|n| n == "tcp_sack"));
        let f = ipv4.find("tcp_rmem").unwrap();
        let mut buf = [0u8; 64];
        let n = f.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"4096\t131072\t6291456\n");
        assert!(ipv4.find("nonesuch").is_err());
        assert!(f.write_at(0, b"x\n").is_err());
    }
}
