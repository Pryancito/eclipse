use super::*;
use alloc::string::ToString;

fn read(node: &Arc<dyn INode>) -> String {
    let mut buf = [0u8; 16];
    let n = node.read_at(0, &mut buf).unwrap();
    String::from_utf8_lossy(&buf[..n]).to_string()
}

fn iface(name: &str) -> SysNetIfaceINode {
    SysNetIfaceINode {
        name: name.to_string(),
    }
}

/// With no netdev registered --- every host test --- the answer is the one
/// these files always gave. An interface sysfs knows and the registry does
/// not must not read as unplugged: that would put every desktop that lists
/// interfaces into "sin cable" for a bookkeeping gap.
#[test]
fn an_interface_the_registry_does_not_know_still_reads_as_up() {
    assert!(net_iface_carrier("eth0"));
    assert_eq!(read(&iface("eth0").find("operstate").unwrap()), "up\n");
    assert_eq!(read(&iface("eth0").find("carrier").unwrap()), "1\n");
}

/// The two link files have to be answered when they are READ: a program
/// that opens `carrier` once and polls it is exactly how a cable is
/// watched, and a `Pseudo` would hand it the value frozen at `find` time
/// for ever.
#[test]
fn the_link_files_are_answered_at_read_time_and_not_at_lookup() {
    for attr in ["carrier", "operstate"] {
        let node = iface("eth0").find(attr).unwrap();
        assert!(
            node.as_any_ref()
                .downcast_ref::<NetLinkAttrINode>()
                .is_some(),
            "{} is a frozen snapshot again",
            attr
        );
        // Read-only, like Linux: a write must not look like it took.
        assert!(node.write_at(0, b"0\n").is_err());
        // And its size agrees with what a read gives, or `cat` truncates.
        assert_eq!(node.metadata().unwrap().size, read(&node).len());
    }
}

/// The loopback has no carrier of its own. Linux reports `unknown` for its
/// `operstate` and 1 for its `carrier`, and both names the kernel has used
/// for it answer the same.
#[test]
fn the_loopback_answers_unknown_under_either_name() {
    for name in ["lo", "loopback"] {
        assert_eq!(read(&iface(name).find("operstate").unwrap()), "unknown\n");
        assert_eq!(read(&iface(name).find("carrier").unwrap()), "1\n");
    }
}
