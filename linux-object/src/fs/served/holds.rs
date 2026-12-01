//! Who holds a served file: what decides whether a removed file's bytes go
//! at once or wait, under a hidden name, for the last holder to let go.
//!
//! A holder is an open file ([`opened`](super::opened)) or a page source of
//! a mapping of it (`FileFrameFiller`, which reads the file's bytes on a page
//! fault for as long as its VMO lives). Counting open files only was not
//! enough: `ld.so` maps a library and closes its descriptor, and a package
//! upgrade that then removed the library, or renamed the new one over it,
//! removed its bytes from the server -- every page of it a running process
//! touched after that was zeros. Now a removed file that is still held is
//! renamed out of sight, as one with an open file already was, and its
//! hidden name goes when the last holder, open file or mapping, does.
//!
//! [`Node::holds`] counts the holders, and its [`REMOVING`] bit is set while
//! a file that had none is being removed outright: an open that finds the
//! node through a lookup made before the removal waits for it to be over and
//! is then of a removed file (`ENOENT`, see [`removed`]), as an open made
//! after the removal would have been.

use super::*;

/// [`Node::holds`]: a file with no holder is being removed.
pub(super) const REMOVING: u32 = 1 << 31;

/// What a removal of a file found it to be (see [`claim`]).
pub(super) enum Claim<'a> {
    /// Nobody holds it, and nobody will before the removal is over: it is
    /// removed outright. The claim clears [`REMOVING`] when it goes, after
    /// the node is marked gone if it was removed.
    Free(#[allow(dead_code)] Removing<'a>),
    /// Somebody holds it: it is hidden. The claim is one more holder until
    /// it goes, so that its last holder cannot let go of it, and have its
    /// hidden name removed, while the removal is still being made.
    Held(#[allow(dead_code)] Held<'a>),
}

/// See [`Claim::Free`].
pub(super) struct Removing<'a>(&'a Node);

impl Drop for Removing<'_> {
    fn drop(&mut self) {
        self.0.holds.fetch_and(!REMOVING, Ordering::SeqCst);
    }
}

/// See [`Claim::Held`].
pub(super) struct Held<'a>(&'a ServedFs, &'a Node);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        release(self.0, self.1);
    }
}

/// Claim `node`, a file being removed or replaced: [`Claim::Free`] when
/// nothing holds it. Its pages are let go of first when no open file has
/// them: the cache keeps a page source of its own, which is a holder only
/// while a mapping keeps the cache too.
pub(super) fn claim<'a>(fs: &'a ServedFs, node: &'a Arc<Node>) -> Claim<'a> {
    if node.opens.load(Ordering::SeqCst) == 0 {
        fs.forget_pages(node);
    }
    let mut now = node.holds.load(Ordering::SeqCst);
    loop {
        // Another removal of it under way: it is not this one's to free.
        let next = if now == 0 { REMOVING } else { now + 1 };
        match node
            .holds
            .compare_exchange(now, next, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) if now == 0 => return Claim::Free(Removing(node)),
            Ok(_) => return Claim::Held(Held(fs, node)),
            Err(was) => now = was,
        }
    }
}

/// One more holder of `node`. An open that comes while the file is being
/// removed outright waits until that is over.
pub(super) fn hold(node: &Node, waits: bool) {
    let was = node.holds.fetch_add(1, Ordering::SeqCst);
    if was & REMOVING == 0 || !waits {
        return;
    }
    let mut away = SyncWait::new();
    while node.holds.load(Ordering::SeqCst) & REMOVING != 0 {
        link::between_looks(&mut away);
    }
}

/// One holder of `node` let go. The last holder of a hidden file leaves
/// its hidden name to the server to remove, at the next change to a
/// directory: this may be anywhere, and a request from here could wait
/// under a lock.
pub(super) fn release(fs: &ServedFs, node: &Node) {
    let was = node.holds.fetch_sub(1, Ordering::SeqCst);
    if was & !REMOVING == 1
        && node.unlinked.load(Ordering::SeqCst)
        && !node.gone.swap(true, Ordering::SeqCst)
    {
        fs.reap.lock().push(node.path());
    }
}

/// The page source of a mapping of `inode` was made: if `inode` is a file
/// of a served filesystem, the source holds it until [`released`]. Whether
/// it does.
pub(crate) fn held(inode: &dyn INode) -> bool {
    match inode.downcast_ref::<ServedINode>() {
        Some(inode) if !inode.is_dir() => {
            hold(&inode.node, false);
            true
        }
        _ => false,
    }
}

/// That page source is gone.
pub(crate) fn released(inode: &dyn INode) {
    if let Some(inode) = inode.downcast_ref::<ServedINode>() {
        release(&inode.fs, &inode.node);
    }
}

/// Whether `inode` is a file of a served filesystem that was removed: what
/// an open that waited for the removal ([`hold`]) gets, as `ENOENT`.
pub fn removed(inode: &dyn INode) -> bool {
    inode
        .downcast_ref::<ServedINode>()
        .is_some_and(|inode| !inode.is_dir() && inode.node.is_gone())
}
