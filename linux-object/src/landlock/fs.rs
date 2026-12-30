//! Landlock's file system half: which nodes a path goes through, and
//! whether the rules on them allow an access (`security/landlock/fs.c`).
//!
//! A rule is tied to a node ([`super::node_key`]) and covers everything
//! beneath it, so a check walks from the accessed node up to the root, and
//! each layer must meet, somewhere on the way, rules that between them allow
//! all it handles of the request. Here the way up is the path the access was
//! made by, read back down from the root ([`Walk::of`]): a bind mount is
//! climbed out of to where it is mounted, as Linux's `follow_up` does.

use super::*;
use alloc::string::ToString;
use rcore_fs::vfs::FileType;
use rcore_fs_mountfs::MNode;

/// One node of a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// What rules on it are found by, `None` for a node that has no name.
    pub key: Option<NodeKey>,
    /// It is the root of the mount the walk reached it through.
    pub mount_root: bool,
    /// It is a directory.
    pub is_dir: bool,
}

impl Node {
    /// The node `inode` is.
    pub fn of(inode: &dyn INode) -> Node {
        let mount_root = (inode as &dyn core::any::Any)
            .downcast_ref::<MNode>()
            .is_some_and(MNode::is_mount_root);
        let is_dir = inode.metadata().is_ok_and(|m| m.type_ == FileType::Dir);
        Node {
            key: node_key(inode),
            mount_root,
            is_dir,
        }
    }
}

/// The nodes from an accessed one up to the root, that one first.
#[derive(Debug, Clone, Default)]
pub struct Walk {
    pub nodes: Vec<Node>,
    /// The node is of no file system anyone can mount (a pipe, a socket, an
    /// anonymous inode reached through `/proc/<pid>/fd`): Landlock lets
    /// those be (`is_nouser_or_private`).
    pub nouser: bool,
}

impl Walk {
    /// The walk of the node at `path` (absolute, as the walk that found it
    /// named it), from `root`. `leaf`, when given, is the node itself: what
    /// the access is to, if the name no longer leads to it.
    pub fn of(root: &Arc<dyn INode>, path: &str, leaf: Option<&Arc<dyn INode>>) -> Walk {
        let mut nodes = Vec::new();
        nodes.push(Node::of(&**root));
        let mut at = root.clone();
        let mut whole = true;
        for name in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            match at.find(name) {
                Ok(next) => {
                    nodes.push(Node::of(&*next));
                    at = next;
                }
                Err(_) => {
                    whole = false;
                    break;
                }
            }
        }
        let mut nouser = false;
        if let Some(leaf) = leaf {
            let mine = Node::of(&**leaf);
            let named = matches!(nodes.last(), Some(last) if whole && last.key == mine.key);
            // Of no file system, and not what its name leads to: an
            // anonymous inode (a pipe or a socket through
            // `/proc/<pid>/fd`). A device node of devfs is of no file
            // system here either, but its name is its own.
            nouser = rcore_fs::vfs::is_no_fs(&leaf.fs()) && !named;
            match nodes.last() {
                Some(_) if named => {}
                _ => {
                    // The name no longer leads to it (it was moved, out
                    // from under a bind mount too): its own ancestors, as
                    // Linux walks them.
                    if let Some(m) = (&**leaf as &dyn core::any::Any).downcast_ref::<MNode>() {
                        return Walk {
                            nodes: Self::up_from(m),
                            nouser,
                        };
                    }
                    nodes.push(mine)
                }
            }
        }
        nodes.reverse();
        // Above a `chroot`: the rules of the directories the process can no
        // longer name still apply (the walk goes to the real root).
        let mut up = root.clone();
        for _ in 0..4096 {
            let Ok(parent) = up.find("..") else { break };
            let pk = node_key(&*parent);
            if pk == node_key(&*up) {
                break;
            }
            nodes.push(Node::of(&*parent));
            up = parent;
        }
        Walk { nodes, nouser }
    }

    /// [`Walk::of`] the node `leaf` at `path`, found in the directory
    /// `parent`: when the name no longer leads to it, the walk goes by
    /// `parent`'s parents (a file has no `..` of its own to climb).
    pub fn of_child(
        root: &Arc<dyn INode>,
        path: &str,
        leaf: &Arc<dyn INode>,
        parent: Option<&Arc<dyn INode>>,
    ) -> Walk {
        let walk = Walk::of(root, path, Some(leaf));
        let Some(parent) = parent else { return walk };
        let Some(m) = (&**parent as &dyn core::any::Any).downcast_ref::<MNode>() else {
            return walk;
        };
        // Only a walk that had to climb from the leaf alone needs it.
        if walk.nouser || walk.nodes.len() != 1 {
            return walk;
        }
        let mut nodes = walk.nodes;
        nodes.extend(Self::up_from(m));
        Walk {
            nodes,
            nouser: false,
        }
    }

    /// `is_access_to_paths_allowed`'s walk from `leaf` by its parents: the
    /// root of a mount is followed by the parent of where it is mounted (the
    /// mount point itself is hidden), and the top of a file system reached
    /// without going through the root of the mount (a directory moved out
    /// from under a bind) by that mount's root.
    fn up_from(leaf: &MNode) -> Vec<Node> {
        let mut nodes = Vec::new();
        let Some(mut at) = leaf.this() else {
            return alloc::vec![Node::of(leaf)];
        };
        for _ in 0..4096 {
            nodes.push(Node::of(&*at));
            // `jump_up`: from the root of a mount to where it is mounted,
            // over mounts stacked on the same point.
            let mut hops = 0;
            while at.is_mount_root() {
                match at.vfs().mountpoint() {
                    Some(point) if hops < 64 => {
                        at = point;
                        hops += 1;
                    }
                    _ => return nodes,
                }
            }
            let Ok(parent) = at.backing_find("..") else {
                return nodes;
            };
            let here = at.backing_inode().node_identity();
            if here.is_some() && parent.backing_inode().node_identity() == here {
                // `IS_ROOT`: a disconnected top. Linux carries on from the
                // root of the mount it was reached through.
                let root = at.vfs().mountpoint_root_inode();
                if root.backing_inode().node_identity() == here {
                    return nodes;
                }
                at = root;
            } else {
                at = parent;
            }
        }
        nodes
    }

    /// The walk of `path`'s parent directory, for the accesses that make or
    /// remove a name in it.
    pub fn of_parent(root: &Arc<dyn INode>, path: &str) -> Walk {
        let (dir, _) = crate::fs::split_path(path);
        let dir = if dir.is_empty() { "/" } else { dir };
        Walk::of(root, dir, None)
    }

    /// The part of this walk from its mount root up.
    fn split_at_mount_root(&self) -> (&[Node], &[Node]) {
        match self.nodes.iter().position(|n| n.mount_root) {
            Some(i) => (&self.nodes[..=i], &self.nodes[i..]),
            None => (
                &self.nodes[..],
                &self.nodes[self.nodes.len().saturating_sub(1)..],
            ),
        }
    }
}

/// What a refused access was, for the log.
#[derive(Debug, Clone, Default)]
pub struct Denial {
    /// The accesses that were refused.
    pub access: u32,
    /// What each layer still refused.
    pub masks: LayerMasks,
}

/// `is_access_to_paths_allowed` for a single request: whether `request` to
/// the node `walk` starts at is allowed by every layer of `domain`.
pub fn check(domain: &Domain, walk: &Walk, request: u32) -> Result<(), Denial> {
    if walk.nouser {
        return Ok(());
    }
    let mut masks = LayerMasks::default();
    let request = domain.init_masks(request, KeyKind::Fs, &mut masks);
    if request == 0 {
        return Ok(());
    }
    for node in &walk.nodes {
        if let Some(key) = &node.key {
            if domain.unmask_fs(key, &mut masks) {
                return Ok(());
            }
        }
    }
    if masks.allowed() {
        return Ok(());
    }
    Err(Denial {
        access: request,
        masks,
    })
}

/// What `request` leaves unfulfilled at the node `walk` starts at, layer by
/// layer: [`check`] that keeps the answer, for the accesses an open file
/// remembers (`TRUNCATE`, `IOCTL_DEV`).
pub fn unfulfilled(domain: &Domain, walk: &Walk, request: u32) -> LayerMasks {
    let mut masks = LayerMasks::default();
    if walk.nouser {
        return masks;
    }
    if domain.init_masks(request, KeyKind::Fs, &mut masks) == 0 {
        return masks;
    }
    for node in &walk.nodes {
        if let Some(key) = &node.key {
            if domain.unmask_fs(key, &mut masks) {
                break;
            }
        }
    }
    masks
}

/// `get_mode_access`: the right that makes a node of type `type_`.
pub fn make_access(type_: FileType) -> u32 {
    match type_ {
        FileType::SymLink => access_fs::MAKE_SYM,
        FileType::Dir => access_fs::MAKE_DIR,
        FileType::CharDevice => access_fs::MAKE_CHAR,
        FileType::BlockDevice => access_fs::MAKE_BLOCK,
        FileType::NamedPipe => access_fs::MAKE_FIFO,
        FileType::Socket => access_fs::MAKE_SOCK,
        _ => access_fs::MAKE_REG,
    }
}

/// `maybe_remove`: the right that removes a node of type `type_`.
pub fn remove_access(type_: Option<FileType>) -> u32 {
    match type_ {
        None => 0,
        Some(FileType::Dir) => access_fs::REMOVE_DIR,
        Some(_) => access_fs::REMOVE_FILE,
    }
}

/// `may_refer`.
fn may_refer(
    src_parent: &LayerMasks,
    src_child: &LayerMasks,
    new_parent: &LayerMasks,
    child_is_dir: bool,
) -> bool {
    for i in 0..MAX_LAYERS {
        let mut child = src_parent.access[i] & src_child.access[i];
        let mut parent = new_parent.access[i];
        if !child_is_dir {
            child &= access_fs::FILE;
            parent &= access_fs::FILE;
        }
        if child & !parent != 0 {
            return false;
        }
    }
    true
}

/// `no_more_access`.
fn no_more_access(
    parent1: &LayerMasks,
    child1: &LayerMasks,
    child1_is_dir: bool,
    parent2: &LayerMasks,
    child2: Option<&LayerMasks>,
    child2_is_dir: bool,
) -> bool {
    if !may_refer(parent1, child1, parent2, child1_is_dir) {
        return false;
    }
    match child2 {
        None => true,
        Some(child2) => may_refer(parent2, child2, parent1, child2_is_dir),
    }
}

/// `collect_domain_accesses`: walk `nodes` (from a directory up to and
/// including the common mount root), clearing in `masks` all a domain
/// handles. Answers whether everything was allowed before the end.
fn collect(domain: &Domain, nodes: &[Node], masks: &mut LayerMasks) -> bool {
    if domain.init_masks(access_fs::MASK, KeyKind::Fs, masks) == 0 {
        return true;
    }
    for node in nodes {
        if let Some(key) = &node.key {
            if domain.unmask_fs(key, masks) {
                return true;
            }
        }
    }
    false
}

/// The masks of a child of a refer request: what its own rules leave.
fn child_masks(domain: &Domain, child: &Node) -> LayerMasks {
    let mut masks = LayerMasks::default();
    if domain.init_masks(access_fs::MASK, KeyKind::Fs, &mut masks) != 0 {
        if let Some(key) = &child.key {
            domain.unmask_fs(key, &mut masks);
        }
    }
    masks
}

/// What a link or rename is.
pub struct Refer<'a> {
    /// The walk of the source's parent directory.
    pub old_dir: &'a Walk,
    /// The source.
    pub old: Node,
    /// The type of the source.
    pub old_type: FileType,
    /// The walk of the destination directory.
    pub new_dir: &'a Walk,
    /// The type of what is at the destination name, if anything.
    pub new_type: Option<FileType>,
    /// What is at the destination name, if anything.
    pub new: Option<Node>,
    /// A rename (the source name goes away), not a link.
    pub removable: bool,
    /// `RENAME_EXCHANGE`.
    pub exchange: bool,
    /// `RENAME_WHITEOUT`.
    pub whiteout: bool,
    /// The source and the destination are in the same directory.
    pub same_dir: bool,
}

/// `current_check_refer_path`: `Ok` if `domain` allows the link or rename,
/// else `EACCES` or `EXDEV` (the source would gain rights by moving).
/// Each denial says whether it is of the old parent (`true`) or the new one,
/// in the order `is_access_to_paths_allowed` logs them: the old one first.
pub fn check_refer(domain: &Domain, r: &Refer) -> Result<(), (LxError, Vec<(bool, Denial)>)> {
    let mut parent1 = if r.exchange {
        make_access(r.new_type.unwrap_or(FileType::File))
    } else {
        0
    };
    let mut parent2 = make_access(r.old_type);
    if r.removable {
        parent1 |= remove_access(Some(r.old_type));
        parent2 |= remove_access(r.new_type);
    }
    if r.whiteout {
        parent1 |= access_fs::MAKE_REG;
    }
    if r.same_dir {
        // No reparenting: `REFER` is not needed.
        return check(domain, r.new_dir, parent1 | parent2)
            .map_err(|d| (LxError::EACCES, vec![(false, d)]));
    }
    parent1 |= access_fs::REFER;
    parent2 |= access_fs::REFER;

    let (new_to_root, mnt) = r.new_dir.split_at_mount_root();
    // The old parent's walk up to the same mount root.
    let old_to_root: &[Node] = {
        let nodes = &r.old_dir.nodes;
        let end = nodes
            .iter()
            .position(|n| n.mount_root)
            .map_or(nodes.len(), |i| i + 1);
        &nodes[..end]
    };
    let mut lm1 = LayerMasks::default();
    let mut lm2 = LayerMasks::default();
    let allow1 = collect(domain, old_to_root, &mut lm1);
    let allow2 = collect(domain, new_to_root, &mut lm2);
    if allow1 && allow2 {
        return Ok(());
    }
    // `is_access_to_paths_allowed` from the mount root up, with the
    // children.
    let child1 = child_masks(domain, &r.old);
    let child2 = if r.exchange {
        r.new.as_ref().map(|n| child_masks(domain, n))
    } else {
        None
    };
    let child1_dir = r.old.is_dir;
    let child2_dir = r.new.is_none_or(|n| n.is_dir);

    let mut allowed1 = lm1.allowed();
    let mut allowed2 = lm2.allowed();
    let mut dom_check = true;
    let union = domain.union().fs;
    let mut masked1 = union;
    let mut masked2 = union;
    // The mount root is the first node of `mnt`; it was already looked at
    // by `collect`, as Linux's walk looks at it again.
    for node in mnt.iter() {
        if dom_check && no_more_access(&lm1, &child1, child1_dir, &lm2, child2.as_ref(), child2_dir)
        {
            dom_check = false;
            masked1 = parent1;
            masked2 = parent2;
            allowed1 = allowed1 || lm1.scope_to(masked1);
            allowed2 = allowed2 || lm2.scope_to(masked2);
            if allowed1 && allowed2 {
                break;
            }
        }
        if let Some(key) = &node.key {
            allowed1 = allowed1 || domain.unmask_fs(key, &mut lm1);
            allowed2 = allowed2 || domain.unmask_fs(key, &mut lm2);
        }
        if allowed1 && allowed2 {
            break;
        }
    }
    let _ = (masked1, masked2);
    if allowed1 && allowed2 {
        return Ok(());
    }
    let eacces =
        |m: &LayerMasks, req: u32| m.access.iter().any(|a| a & req & !access_fs::REFER != 0);
    let refused = eacces(&lm1, parent1) || eacces(&lm2, parent2);
    let mut denials = Vec::new();
    if !allowed1 {
        denials.push((
            true,
            Denial {
                access: masked1,
                masks: lm1,
            },
        ));
    }
    if !allowed2 {
        denials.push((
            false,
            Denial {
                access: masked2,
                masks: lm2,
            },
        ));
    }
    if refused {
        Err((LxError::EACCES, denials))
    } else {
        Err((LxError::EXDEV, denials))
    }
}

/// A name for the log: the path, or a placeholder.
pub fn name_of(path: &str) -> String {
    if path.is_empty() {
        "/".to_string()
    } else {
        path.to_string()
    }
}

/// `hook_file_open`: whether the calling thread may open the node `inode`,
/// found at `path` from `root`, for `request` (`READ_FILE`, `WRITE_FILE`,
/// `READ_DIR`, `EXECUTE`). Answers what the open file keeps: the accesses
/// of the request and of `TRUNCATE` (and `IOCTL_DEV` for a device) that are
/// allowed. `None` when the thread is in no domain, so nothing is kept.
pub fn open_check(
    root: &Arc<dyn INode>,
    path: &str,
    inode: &Arc<dyn INode>,
    parent: Option<&Arc<dyn INode>>,
    request: u32,
    device: bool,
) -> LxResult<Option<OpenGrant>> {
    let Some(subject) = current() else {
        return Ok(None);
    };
    let Some((domain, _)) = subject.applicable(ANY_FS) else {
        return Ok(None);
    };
    let optional = access_fs::TRUNCATE | if device { access_fs::IOCTL_DEV } else { 0 };
    let full = request | optional;
    let walk = Walk::of_child(root, path, inode, parent);
    let masks = unfulfilled(domain, &walk, full);
    let mut allowed = full;
    for a in masks.access.iter() {
        allowed &= !a;
    }
    if request & !allowed == 0 {
        // `landlock_get_deny_masks` and `landlock_get_quiet_optional_accesses`:
        // the youngest layer refusing each optional access, and whether a
        // quiet rule was on its way.
        let by = |access: u32| {
            (full & !allowed & access != 0)
                .then(|| {
                    (0..crate::landlock::MAX_LAYERS)
                        .rev()
                        .find(|i| masks.access[*i] & access != 0)
                })
                .flatten()
                .map(|i| (i, masks.quiet[i]))
        };
        let (truncate, ioctl) = (by(access_fs::TRUNCATE), by(access_fs::IOCTL_DEV));
        let denied = (truncate.is_some() || ioctl.is_some()).then(|| {
            Arc::new(OptionalDenied {
                subject: subject.clone(),
                truncate,
                ioctl,
                node: node_of(inode),
            })
        });
        return Ok(Some(OpenGrant { allowed, denied }));
    }
    super::log::denied_fs(&subject, &masks, request & !allowed, path, node_of(inode));
    Err(LxError::EACCES)
}

/// What an open was granted, for the open file to keep.
pub struct OpenGrant {
    /// The accesses allowed (`landlock_file_security::allowed_access`).
    pub allowed: u32,
    /// Who refused the optional ones, when one was.
    pub denied: Option<Arc<OptionalDenied>>,
}

/// The opener of a file and the layers that refused it `TRUNCATE` and
/// `IOCTL_DEV` (and whether a quiet rule was on their way).
pub struct OptionalDenied {
    subject: Subject,
    truncate: Option<(usize, bool)>,
    ioctl: Option<(usize, bool)>,
    node: Option<(u64, u64)>,
}

impl OptionalDenied {
    /// Log the refusal of `access` to the file at `path`.
    pub fn log(&self, access: u32, path: &str, ioctl: Option<u32>) {
        let by = if access == access_fs::TRUNCATE {
            self.truncate
        } else {
            self.ioctl
        };
        let Some((layer, quiet)) = by else { return };
        super::log::denied_optional(&self.subject, layer, quiet, access, path, self.node, ioctl);
    }
}

/// `current_check_access_path`: whether the calling thread may make the
/// access `request` to the node at `path` (for the accesses that name a
/// directory: making and removing names in it, or the node itself for
/// `truncate`).
pub fn path_check(
    root: &Arc<dyn INode>,
    path: &str,
    leaf: Option<&Arc<dyn INode>>,
    request: u32,
) -> LxResult {
    let Some(subject) = current() else {
        return Ok(());
    };
    let Some((domain, _)) = subject.applicable(Masks::fs(request)) else {
        return Ok(());
    };
    let walk = Walk::of(root, path, leaf);
    match check(domain, &walk, request) {
        Ok(()) => Ok(()),
        Err(d) => {
            let node = match leaf {
                Some(l) => node_of(l),
                None => walk
                    .nodes
                    .first()
                    .and_then(|n| n.key)
                    .map(|k| (0, k.1 as u64)),
            };
            super::log::denied_fs(&subject, &d.masks, d.access, path, node);
            Err(LxError::EACCES)
        }
    }
}

/// `hook_unix_find`: whether the calling thread may connect or send to the
/// pathname socket at `path` (the node `leaf`), made by a thread of domain
/// `server`. A layer the server is in (or under) asks nothing
/// (`unmask_scoped_access`); the others need `RESOLVE_UNIX` on the path.
pub fn unix_find(
    root: &Arc<dyn INode>,
    path: &str,
    leaf: &Arc<dyn INode>,
    server: Option<&Domain>,
) -> LxResult {
    let request = access_fs::RESOLVE_UNIX;
    let Some(subject) = current() else {
        return Ok(());
    };
    let Some((domain, _)) = subject.applicable(Masks::fs(request)) else {
        return Ok(());
    };
    let mut masks = LayerMasks::default();
    if domain.init_masks(request, KeyKind::Fs, &mut masks) == 0 {
        return Ok(());
    }
    if let Some(server) = server {
        let n = domain.layers.len().min(server.layers.len());
        for i in 0..n {
            if Arc::ptr_eq(&domain.layers[i], &server.layers[i]) {
                masks.access[i] &= !request;
            }
        }
    }
    if masks.allowed() {
        return Ok(());
    }
    let walk = Walk::of(root, path, Some(leaf));
    for node in &walk.nodes {
        if let Some(key) = &node.key {
            if domain.unmask_fs(key, &mut masks) {
                return Ok(());
            }
        }
    }
    if masks.allowed() {
        return Ok(());
    }
    super::log::denied_fs(&subject, &masks, request, path, node_of(leaf));
    Err(LxError::EACCES)
}

/// `hook_path_link` and `hook_path_rename`: whether the calling thread may
/// link or move the node `old` (of type `old_type`, named in the directory
/// at `old_dir`) into the directory at `new_dir`, over `new` when there is
/// something at that name. `EXDEV` when the node would gain rights by the
/// move, `EACCES` when making or removing the names is refused.
#[allow(clippy::too_many_arguments)]
pub fn refer_check(
    root: &Arc<dyn INode>,
    (old_dir, old_dir_node): (&str, Option<&Arc<dyn INode>>),
    old: &Arc<dyn INode>,
    (new_dir, new_dir_node): (&str, Option<&Arc<dyn INode>>),
    new: Option<&Arc<dyn INode>>,
    removable: bool,
    exchange: bool,
    whiteout: bool,
) -> LxResult {
    let Some(subject) = current() else {
        return Ok(());
    };
    let Some((domain, _)) = subject.applicable(ANY_FS) else {
        return Ok(());
    };
    let old_walk = Walk::of(root, old_dir, old_dir_node);
    let new_walk = Walk::of(root, new_dir, new_dir_node);
    // `get_mode_access`: a whiteout (character 0:0) is guarded as a
    // regular file.
    let kind = |m: rcore_fs::vfs::Metadata| match m.type_ {
        FileType::CharDevice if m.rdev == 0 => FileType::File,
        t => t,
    };
    let old_type = kind(old.metadata()?);
    let new_type = match new {
        Some(n) => Some(kind(n.metadata()?)),
        None => None,
    };
    let same_dir = match (old_walk.nodes.first(), new_walk.nodes.first()) {
        (Some(a), Some(b)) => a.key.is_some() && a.key == b.key,
        _ => false,
    };
    let r = Refer {
        old_dir: &old_walk,
        old: Node::of(&**old),
        old_type,
        new_dir: &new_walk,
        new_type,
        new: new.map(|n| Node::of(&**n)),
        removable,
        exchange,
        whiteout,
        same_dir,
    };
    match check_refer(domain, &r) {
        Ok(()) => Ok(()),
        Err((e, denials)) => {
            for (old_side, d) in &denials {
                let (walk, dir) = if *old_side {
                    (&old_walk, old_dir)
                } else {
                    (&new_walk, new_dir)
                };
                let node = walk
                    .nodes
                    .first()
                    .and_then(|n| n.key)
                    .map(|k| (0, k.1 as u64));
                super::log::denied_fs(&subject, &d.masks, d.access, dir, node);
            }
            Err(e)
        }
    }
}

/// What [`topology_check`] names: a path, its node when there is one, and
/// whether it is the dentry of the mount that goes.
pub type TopologyAt<'a> = (&'a str, Option<&'a Arc<dyn INode>>, bool);

/// `hook_sb_mount` and the rest of the mount-topology hooks: a thread in a
/// domain that handles any file system access may not change what is
/// mounted where.
///
/// `at` is the path the log names and its node, when there is one:
/// `dentry` for an unmount, which names the root of the mount that goes.
pub fn topology_check(at: Option<TopologyAt<'_>>) -> LxResult {
    let Some(subject) = current() else {
        return Ok(());
    };
    match subject.applicable(ANY_FS) {
        Some(_) => {
            let topo = at.map(|(path, inode, dentry)| super::log::Topo {
                path: if dentry {
                    path.rsplit('/').find(|c| !c.is_empty()).unwrap_or("/")
                } else if path.is_empty() {
                    "/"
                } else {
                    path
                },
                node: inode.and_then(node_of),
                dentry,
            });
            super::log::denied_topology(&subject, topo);
            Err(LxError::EPERM)
        }
        None => Ok(()),
    }
}

/// The device and inode number of `inode`, for the log.
fn node_of(inode: &Arc<dyn INode>) -> Option<(u64, u64)> {
    inode
        .metadata()
        .ok()
        .map(|m| (m.dev as u64, m.inode as u64))
}
