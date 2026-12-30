//! The masks and the scoping rules, without a kernel.

use super::*;

fn ruleset(fs: u32, scope: u32) -> Arc<Ruleset> {
    Ruleset::new(
        Masks {
            fs,
            net: 0,
            scope,
            perm: 0,
        },
        Masks::default(),
    )
    .unwrap()
}

#[test]
fn an_empty_ruleset_is_enomsg() {
    assert_eq!(
        Ruleset::new(Masks::default(), Masks::default()).err(),
        Some(LxError::ENOMSG)
    );
}

#[test]
fn layers_stack_up_to_sixteen() {
    let r = ruleset(access_fs::READ_FILE, 0);
    let mut d: Option<Domain> = None;
    for _ in 0..MAX_LAYERS {
        d = Some(Domain::with(d.as_ref(), &r, LogConfig::default()).unwrap());
    }
    assert_eq!(
        Domain::with(d.as_ref(), &r, LogConfig::default()).err(),
        Some(LxError::E2BIG)
    );
}

#[test]
fn handling_fs_denies_refer_too() {
    let r = ruleset(access_fs::READ_FILE, 0);
    let d = Domain::with(None, &r, LogConfig::default()).unwrap();
    assert_eq!(
        d.layers[0].handled.fs,
        access_fs::READ_FILE | access_fs::REFER
    );
}

#[test]
fn a_scope_keeps_out_whoever_is_not_in_the_layer() {
    let r = ruleset(0, scope::SIGNAL);
    let outer = Domain::with(None, &r, LogConfig::default()).unwrap();
    let inner = Domain::with(Some(&outer), &r, LogConfig::default()).unwrap();
    // The inner one may not reach the outer one, nor somebody with none.
    assert!(is_scoped(&inner, Some(&outer), scope::SIGNAL));
    assert!(is_scoped(&inner, None, scope::SIGNAL));
    // The outer one reaches the inner one, which is in its layer.
    assert!(!is_scoped(&outer, Some(&inner), scope::SIGNAL));
    // A scope that is not handled scopes nothing.
    assert!(!is_scoped(&inner, None, scope::ABSTRACT_UNIX_SOCKET));
}

#[test]
fn a_tracer_must_be_an_ancestor_domain() {
    let r = ruleset(access_fs::READ_FILE, 0);
    let a = Domain::with(None, &r, LogConfig::default()).unwrap();
    let b = Domain::with(Some(&a), &r, LogConfig::default()).unwrap();
    let c = Domain::with(None, &r, LogConfig::default()).unwrap();
    assert!(may_ptrace(None, Some(&a)));
    assert!(may_ptrace(Some(&a), Some(&b)));
    assert!(!may_ptrace(Some(&b), Some(&a)));
    assert!(!may_ptrace(Some(&a), Some(&c)));
    assert!(!may_ptrace(Some(&a), None));
    assert!(may_ptrace(Some(&a), Some(&a)));
}

#[test]
fn every_layer_must_allow() {
    let key: NodeKey = (1, 2);
    let r1 = ruleset(access_fs::READ_FILE | access_fs::WRITE_FILE, 0);
    let mut inner = r1.inner.lock();
    inner.fs.insert(
        key,
        Grant {
            access: access_fs::READ_FILE
                | !(access_fs::READ_FILE | access_fs::WRITE_FILE)
                    & access_fs::MASK
                    & !access_fs::REFER,
            quiet: false,
        },
    );
    drop(inner);
    let d = Domain::with(None, &r1, LogConfig::default()).unwrap();
    let walk = fs::Walk {
        nodes: vec![fs::Node {
            key: Some(key),
            mount_root: true,
            is_dir: true,
        }],
        nouser: false,
    };
    assert!(fs::check(&d, &walk, access_fs::READ_FILE).is_ok());
    assert!(fs::check(&d, &walk, access_fs::WRITE_FILE).is_err());
    // Not handled: allowed.
    assert!(fs::check(&d, &walk, access_fs::EXECUTE).is_ok());
}
