use super::*;
use alloc::vec;

fn creds(uid: u32, gid: u32) -> Credentials {
    let mut c = Credentials::default();
    c.ruid = uid;
    c.euid = uid;
    c.suid = uid;
    c.fsuid = uid;
    c.rgid = gid;
    c.egid = gid;
    c.sgid = gid;
    c.fsgid = gid;
    c.groups = Vec::new().into();
    if uid != 0 {
        c.caps.effective = 0;
        c.caps.permitted = 0;
    }
    c
}

fn caller(uid: u32) -> Caller {
    Caller {
        creds: creds(uid, uid),
        keys: ThreadKeys::default(),
    }
}

fn user() -> &'static dyn KeyType {
    type_lookup("user").unwrap()
}

/// A key added the way `add_key` adds it, to the caller's process keyring.
fn add(c: &mut Caller, ty: &str, desc: &str, data: &[u8]) -> LxResult<Arc<Key>> {
    let (ring, p) = c.lookup(KEY_SPEC_PROCESS_KEYRING, CREATE, Some(KeyNeed::Write))?;
    let t = type_lookup(ty).map_err(|_| LxError::ENODEV)?;
    c.add_key(t, Some(desc), data, &ring, p)
}

#[test]
fn a_new_session_keyring_has_linux_default_permissions() {
    let me = creds(1000, 1000);
    let anon = join_session_keyring(&me, None).unwrap();
    assert_eq!(anon.perm(), 0x3f03_0000);
    assert_eq!(anon.describe(), "keyring;1000;1000;3f030000;_ses");
    let named = join_session_keyring(&me, Some("keys_test_default")).unwrap();
    assert_eq!(named.perm(), 0x3f13_0000);
    assert!(find_key(named.serial()).is_some());
}

#[test]
fn a_named_keyring_is_joined_only_when_searchable() {
    let me = creds(1001, 1001);
    let first = join_session_keyring(&me, Some("keys_test_join")).unwrap();
    let second = join_session_keyring(&me, Some("keys_test_join")).unwrap();
    assert_ne!(first.serial(), second.serial(), "not searchable: a new one");
    second
        .set_perm(&me, second.perm() | KEY_USR_SEARCH)
        .unwrap();
    let third = join_session_keyring(&me, Some("keys_test_join")).unwrap();
    assert_eq!(third.serial(), second.serial());
}

#[test]
fn a_kernel_keyring_name_cannot_be_joined() {
    // keyctl08, CVE-2016-9604.
    let me = creds(0, 0);
    let _ = system_keyring(".builtin_trusted_keys", 0x1f03_0000);
    assert_eq!(
        join_session_keyring(&me, Some(".builtin_trusted_keys")).err(),
        Some(LxError::EPERM)
    );
}

#[test]
fn the_permission_byte_follows_owner_then_group_then_other() {
    let owner = creds(1002, 50);
    let key = join_session_keyring(&owner, None).unwrap();
    key.set_perm(&owner, 0x0000_0808).unwrap(); // group and other search
    assert!(
        !key.permits(&owner, false, KeyNeed::Search),
        "owner uses its own byte"
    );
    assert!(key.permits(&creds(7, 50), false, KeyNeed::Search));
    key.set_perm(&owner, 0x0000_0108).unwrap(); // group view, other search
    assert!(!key.permits(&creds(7, 50), false, KeyNeed::Search));
    assert!(key.permits(&creds(7, 51), false, KeyNeed::Search));
    key.set_perm(&owner, 0x0800_0000).unwrap();
    assert!(
        key.permits(&creds(7, 51), true, KeyNeed::Search),
        "possessor adds"
    );
    assert_eq!(key.set_perm(&creds(7, 51), 0), Err(LxError::EACCES));
    assert_eq!(key.set_perm(&owner, 0x4000_0000), Err(LxError::EINVAL));
}

#[test]
fn a_user_key_reads_back_updates_and_has_linux_permissions() {
    let mut c = caller(2000);
    let k = add(&mut c, "user", "ukey", b"foo").unwrap();
    assert_eq!(k.perm(), 0x3f01_0000);
    assert_eq!(k.read(64, &c).unwrap(), b"foo");
    // Adding the same type and description again updates it in place.
    let again = add(&mut c, "user", "ukey", b"barbaz").unwrap();
    assert_eq!(again.serial(), k.serial());
    assert_eq!(k.read(64, &c).unwrap(), b"barbaz");
    assert_eq!(
        add(&mut c, "user", "empty", b"").err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        add(&mut c, "user", "big", &vec![0; 32768]).err(),
        Some(LxError::EINVAL)
    );
    // The largest one fits within root's quota, not within a user's.
    assert_eq!(
        add(&mut c, "user", "max", &vec![0; 32767]).err(),
        Some(LxError::EDQUOT)
    );
    assert!(add(&mut caller(0), "user", "max", &vec![0; 32767]).is_ok());
}

#[test]
fn types_have_their_own_rules() {
    let mut c = caller(2001);
    // logon: described <subtype>:<name>, never read, updatable.
    assert_eq!(
        add(&mut c, "logon", "nocolon", b"x").err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        add(&mut c, "logon", ":x", b"x").err(),
        Some(LxError::EINVAL)
    );
    let l = add(&mut c, "logon", "svc:x", b"secret").unwrap();
    assert_eq!(l.perm(), 0x3d01_0000);
    assert_eq!(l.read(64, &c).err(), Some(LxError::EOPNOTSUPP));
    // keyring: no payload.
    assert_eq!(
        add(&mut c, "keyring", "kr", b"x").err(),
        Some(LxError::EINVAL)
    );
    // big_key: up to 1 MiB.
    let mut root = caller(0);
    assert!(add(&mut root, "big_key", "bk", &vec![1; (1 << 20) - 1]).is_ok());
    assert_eq!(
        add(&mut root, "big_key", "bk2", &vec![1; (1 << 20) + 1]).err(),
        Some(LxError::EINVAL)
    );
    // dns_resolver: cannot be updated.
    let d = add(&mut c, "dns_resolver", "desc", &[0, 0, 1, 0xff, 1, 0]).unwrap();
    assert_eq!(d.update(b"x", &c).err(), Some(LxError::EOPNOTSUPP));
    assert_eq!(
        add(&mut c, "dns_resolver", "bad", &[0, 0, 1]).err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        add(&mut c, "nosuchtype", "x", b"x").err(),
        Some(LxError::ENODEV)
    );
}

#[test]
fn a_keyring_with_the_same_description_takes_the_old_ones_place() {
    let mut c = caller(2002);
    let a = add(&mut c, "keyring", "same", b"").unwrap();
    let b = add(&mut c, "keyring", "same", b"").unwrap();
    assert_ne!(a.serial(), b.serial());
    let ring = c.keys.process_keyring().unwrap();
    let serials: Vec<i32> = ring.links().iter().map(|k| k.serial()).collect();
    assert_eq!(serials, vec![b.serial()]);
    let gone = a.serial();
    drop(a);
    assert!(find_key(gone).is_none(), "unlinked and unheld: collected");
}

#[test]
fn a_revoked_key_answers_ekeyrevoked_until_it_is_replaced() {
    // keyctl02: the revoked key's serial becomes ENOKEY once a new key of
    // the same type and description takes its place.
    let mut c = caller(2003);
    let k = add(&mut c, "user", "ltptestkey", b"foo").unwrap();
    let serial = k.serial();
    k.revoke();
    k.revoke();
    assert_eq!(k.read(4, &c).err(), Some(LxError::EKEYREVOKED));
    assert_eq!(k.update(b"x", &c).err(), Some(LxError::EKEYREVOKED));
    drop(k);
    assert!(find_key(serial).is_some(), "still linked");
    let n = add(&mut c, "user", "ltptestkey", b"foo").unwrap();
    assert_ne!(n.serial(), serial, "a revoked key is not updated");
    assert!(find_key(serial).is_none());
    n.invalidate();
    assert!(find_key(n.serial()).is_none(), "invalidated: gone at once");
    let ring = c.keys.process_keyring().unwrap();
    assert!(ring.links().is_empty());
}

#[test]
fn special_keyrings_are_made_on_demand_and_kept() {
    let mut c = caller(2004);
    assert_eq!(
        c.lookup(KEY_SPEC_THREAD_KEYRING, PLAIN, None).err(),
        Some(LxError::ENOKEY)
    );
    let (t, possessed) = c.lookup(KEY_SPEC_THREAD_KEYRING, CREATE, None).unwrap();
    assert!(possessed);
    // keyctl04: asking for the thread keyring as request_key's default
    // keeps the one there.
    c.set_reqkey_keyring(KEY_REQKEY_DEFL_THREAD_KEYRING)
        .unwrap();
    assert_eq!(c.keys.thread.as_ref().unwrap().serial(), t.serial());
    assert_eq!(c.set_reqkey_keyring(KEY_REQKEY_DEFL_NO_CHANGE), Ok(1));
    assert_eq!(
        c.set_reqkey_keyring(KEY_REQKEY_DEFL_GROUP_KEYRING),
        Err(LxError::EINVAL)
    );
    assert_eq!(
        c.lookup(KEY_SPEC_GROUP_KEYRING, CREATE, None).err(),
        Some(LxError::EINVAL)
    );
    // A fork keeps the session keyring only; a new thread the process one.
    c.lookup(KEY_SPEC_PROCESS_KEYRING, CREATE, None).unwrap();
    c.lookup(KEY_SPEC_SESSION_KEYRING, CREATE, None).unwrap();
    let thread = c.keys.for_new_thread();
    assert!(thread.thread.is_none());
    assert!(thread.process_keyring().is_some());
    let child = c.keys.for_fork();
    assert!(child.process_keyring().is_none());
    assert_eq!(
        child.session.as_ref().unwrap().serial(),
        c.keys.session.as_ref().unwrap().serial()
    );
}

#[test]
fn another_users_keyring_names_are_not_their_keyrings() {
    // add_key03: root makes keyrings called `_uid.N` and `_uid_ses.N`; user
    // N's own are others.
    let mut root = caller(0);
    let fake = add(&mut root, "keyring", "_uid.4242", b"").unwrap();
    let fake_ses = add(&mut root, "keyring", "_uid_ses.4242", b"").unwrap();
    let mut n = caller(4242);
    let (u, _) = n
        .lookup(KEY_SPEC_USER_KEYRING, CREATE, Some(KeyNeed::Search))
        .unwrap();
    let (us, _) = n
        .lookup(KEY_SPEC_USER_SESSION_KEYRING, CREATE, Some(KeyNeed::Search))
        .unwrap();
    assert_ne!(u.serial(), fake.serial());
    assert_ne!(us.serial(), fake_ses.serial());
}

#[test]
fn a_search_reports_revoked_and_expired_and_negative() {
    let mut c = caller(2005);
    let (t, _) = c.lookup(KEY_SPEC_THREAD_KEYRING, CREATE, None).unwrap();
    let kr = type_lookup("keyring").unwrap();
    let r2 = c.add_key(kr, Some("ltp2"), b"", &t, true).unwrap();
    r2.revoke();
    let r3 = c.add_key(kr, Some("ltp3"), b"", &t, true).unwrap();
    // Expired just now: still linked, not yet collected.
    r3.state.lock().expiry = Some(now_secs());
    let r1 = c.add_key(kr, Some("ltp"), b"", &t, true).unwrap();
    assert_eq!(
        c.request_key(kr, "ltp", None, None).unwrap().serial(),
        r1.serial()
    );
    assert_eq!(
        c.request_key(kr, "ltp1", None, None).err(),
        Some(LxError::ENOKEY)
    );
    assert_eq!(
        c.request_key(kr, "ltp2", None, None).err(),
        Some(LxError::EKEYREVOKED)
    );
    assert_eq!(
        c.request_key(kr, "ltp3", None, None).err(),
        Some(LxError::EKEYEXPIRED)
    );
}

#[test]
fn request_key_with_a_callout_leaves_a_negative_key() {
    // keyctl07: no upcall, so the key is made negative, linked, ENOKEY.
    let mut c = caller(2006);
    let (p, _) = c.lookup(KEY_SPEC_PROCESS_KEYRING, CREATE, None).unwrap();
    let r = c.request_key(
        user(),
        "description",
        Some(b"callout_info"),
        Some(p.clone()),
    );
    assert_eq!(r.err(), Some(LxError::ENOKEY));
    let links = p.links();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].negative(), Some(LxError::ENOKEY));
    let (_, _) = c.lookup(links[0].serial(), PLAIN, None).unwrap();
    assert_eq!(
        c.lookup(links[0].serial(), PLAIN, Some(KeyNeed::Read))
            .err(),
        Some(LxError::ENOKEY)
    );
    // The same search finds the negative key now.
    assert_eq!(
        c.request_key(user(), "description", Some(b"x"), None).err(),
        Some(LxError::ENOKEY)
    );
    // keyctl03: a keyring cannot be asked for with a callout.
    let kr = type_lookup("keyring").unwrap();
    assert_eq!(
        c.request_key(kr, "foo", Some(b"bar"), None).err(),
        Some(LxError::EPERM)
    );
}

#[test]
fn request_key_needs_write_on_its_default_keyring() {
    // request_key04, CVE-2017-17807.
    let mut c = caller(2007);
    let (s, _) = c.lookup(KEY_SPEC_SESSION_KEYRING, CREATE, None).unwrap();
    s.set_perm(&c.creds, KEY_POS_SEARCH | KEY_POS_READ | KEY_POS_VIEW)
        .unwrap();
    c.set_reqkey_keyring(KEY_REQKEY_DEFL_SESSION_KEYRING)
        .unwrap();
    assert_eq!(
        c.request_key(user(), "desc", Some(b"x"), None).err(),
        Some(LxError::EACCES)
    );
    assert!(s.links().is_empty());
}

#[test]
fn moving_a_key_follows_linux_errors() {
    let mut c = caller(2008);
    let kr = type_lookup("keyring").unwrap();
    let a = add(&mut c, "keyring", "ring_a", b"").unwrap();
    let b = add(&mut c, "keyring", "ring_b", b"").unwrap();
    let ring_c = c.add_key(kr, Some("ring_c"), b"", &b, true).unwrap();
    let ka = c.add_key(user(), Some("ka"), b"p", &a, true).unwrap();
    let kb = c.add_key(user(), Some("kb"), b"p", &b, true).unwrap();
    let excl = c.add_key(user(), Some("ka"), b"p", &b, true).unwrap();
    assert_eq!(ka.move_to(&a, &b, true), Err(LxError::EEXIST));
    assert_eq!(ka.move_to(&kb, &b, false), Err(LxError::ENOTDIR));
    assert_eq!(ka.move_to(&a, &kb, false), Err(LxError::ENOTDIR));
    assert_eq!(kb.move_to(&a, &b, false), Err(LxError::ENOENT));
    assert_eq!(ring_c.move_to(&b, &ring_c, false), Err(LxError::EDEADLK));
    assert_eq!(ka.move_to(&a, &a, false), Ok(()));
    ka.move_to(&a, &b, false).unwrap();
    assert!(a.links().is_empty());
    let in_b: Vec<i32> = b.links().iter().map(|k| k.serial()).collect();
    assert!(
        in_b.contains(&ka.serial()) && !in_b.contains(&excl.serial()),
        "displaced"
    );
    assert_eq!(
        c.search(&b, true, "user", "ka").unwrap().serial(),
        ka.serial()
    );
    assert_eq!(
        c.search(&a, true, "user", "ka").err(),
        Some(LxError::EAGAIN)
    );
}

#[test]
fn a_restricted_keyring_refuses_links() {
    let mut c = caller(2009);
    let r = add(&mut c, "keyring", "reject", b"").unwrap();
    let k = add(&mut c, "user", "k", b"p").unwrap();
    r.restrict(Restriction::RejectAll).unwrap();
    assert_eq!(r.restrict(Restriction::RejectAll), Err(LxError::EEXIST));
    assert_eq!(r.link(k), Err(LxError::EPERM));
    assert_eq!(
        c.add_key(user(), Some("k_rej"), b"p", &r, true).err(),
        Some(LxError::EPERM)
    );
    assert_eq!(
        type_lookup("user")
            .unwrap()
            .lookup_restriction(Some("builtin_trusted"))
            .err(),
        Some(LxError::ENOENT)
    );
}

#[test]
fn a_user_cannot_hold_more_than_its_quota() {
    // add_key05: the ceilings are reached exactly, and then EDQUOT.
    let mut c = caller(3000);
    add(&mut c, "user", "test1", &[0; 64]).unwrap();
    let u = key_user(3000);
    let (maxkeys, maxbytes) = u.limits();
    let used = || *u.quota.lock();
    let (_, bytes) = used();
    let room = maxbytes - bytes - "test_max".len() - 1;
    assert_eq!(
        add(&mut c, "user", "test_inv", &vec![0; room + 1]).err(),
        Some(LxError::EDQUOT)
    );
    add(&mut c, "user", "test_max", &vec![0; room]).unwrap();
    assert_eq!(used().1, maxbytes);
    // Freeing it gives the bytes back.
    c.keys.process_keyring().unwrap().clear().unwrap();
    assert_eq!(used().1, maxbytes - room - "test_max".len() - 1 - 70);
    let (keys_now, _) = used();
    for i in keys_now..maxkeys {
        add(&mut c, "user", &alloc::format!("k{}", i), &[0; 1]).unwrap();
    }
    assert_eq!(used().0, maxkeys);
    assert_eq!(
        add(&mut c, "user", "one_more", &[0; 1]).err(),
        Some(LxError::EDQUOT)
    );
}

#[test]
fn chown_needs_cap_sys_admin_to_give_a_key_away() {
    let mut c = caller(3001);
    let k = add(&mut c, "user", "mine", b"p").unwrap();
    assert_eq!(k.chown(&c.creds, Some(5), None), Err(LxError::EACCES));
    assert_eq!(k.chown(&c.creds, None, Some(77)), Err(LxError::EACCES));
    k.chown(&c.creds, Some(3001), Some(3001)).unwrap();
    let root = creds(0, 0);
    k.chown(&root, Some(3002), Some(9)).unwrap();
    assert_eq!((k.uid(), k.gid()), (3002, 9));
}

#[test]
fn possession_comes_from_the_keyrings_a_thread_can_search() {
    let mut c = caller(3003);
    let ring = add(&mut c, "keyring", "inner", b"").unwrap();
    let k = c.add_key(user(), Some("deep"), b"p", &ring, true).unwrap();
    let (_, possessed) = c.lookup(k.serial(), PLAIN, None).unwrap();
    assert!(possessed);
    let stranger = caller(3004);
    assert!(!stranger.possesses(&k));
    // A keyring the thread may not search hides what is under it.
    ring.set_perm(&c.creds, KEY_POS_VIEW | KEY_USR_VIEW)
        .unwrap();
    assert!(!c.possesses(&k));
}

#[test]
fn a_keyring_reads_as_its_serials() {
    let mut c = caller(3005);
    let k1 = add(&mut c, "user", "key1", b"payload").unwrap();
    let k2 = add(&mut c, "user", "key2", b"payload").unwrap();
    let ring = c.keys.process_keyring().unwrap();
    let mut want = k1.serial().to_ne_bytes().to_vec();
    want.extend_from_slice(&k2.serial().to_ne_bytes());
    assert_eq!(ring.read(4, &c).unwrap(), want);
}

#[test]
fn an_encrypted_key_is_made_read_and_loaded_like_linux() {
    let mut c = caller(3006);
    add(
        &mut c,
        "user",
        "masterkey",
        b"0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    let data = "abcdefABCDEF1234567890aaaaaaaaaaabcdefABCDEF1234567890aaaaaaaaaa";
    let k = add(
        &mut c,
        "encrypted",
        "e1",
        alloc::format!("new enc32 user:masterkey 32 {}", data).as_bytes(),
    )
    .unwrap();
    // Too small a buffer: only the length, no master key needed.
    let short = k.read(128, &c).unwrap();
    assert!(short.len() > 128);
    let blob = k.read(4096, &c).unwrap();
    assert_eq!(blob.len(), short.len());
    let text = core::str::from_utf8(&blob).unwrap();
    assert!(text.starts_with("enc32 user:masterkey 32 "));
    // `load` of that blob gives the same secret back.
    let loaded = add(
        &mut c,
        "encrypted",
        "e2",
        alloc::format!("load {}", text).as_bytes(),
    )
    .unwrap();
    let secret = |k: &Key| {
        k.with_payload(|p| match p {
            Payload::Other(o) => o.downcast_ref::<encrypted::Enc>().unwrap().data.clone(),
            _ => panic!(),
        })
    };
    assert_eq!(secret(&loaded), secret(&k));
    assert_eq!(&secret(&k)[..3], &[0xab, 0xcd, 0xef]);
    // A tampered blob fails its HMAC.
    let mut bad = String::from(text);
    let last = bad.pop().unwrap();
    bad.push(if last == '0' { '1' } else { '0' });
    assert_eq!(
        add(
            &mut c,
            "encrypted",
            "e3",
            alloc::format!("load {}", bad).as_bytes()
        )
        .err(),
        Some(LxError::EINVAL)
    );
    let invalid = "new enc32 user:masterkey 32 plaintext123@123!123@123!123@123plaintext123@123!123@123!123@123";
    assert_eq!(
        add(&mut c, "encrypted", "e4", invalid.as_bytes()).err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        add(&mut c, "encrypted", "e5", b"update user:foo 32").err(),
        Some(LxError::EINVAL)
    );
    // An update moves it to another master of the same kind.
    k.update(b"update user:other", &c).unwrap();
    assert_eq!(
        k.update(b"update trusted:x", &c).err(),
        Some(LxError::EINVAL)
    );
}

/// What `keyctl padd asymmetric '' %keyring:.fs-verity < cert.der` and
/// `keyctl clear %keyring:.fs-verity` do (xfstests' common/verity).
#[test]
fn a_certificate_goes_into_the_fs_verity_keyring_and_out() {
    let mut root = caller(0);
    let ring = fs_verity_keyring();
    assert_eq!(ring.describe(), "keyring;0;0;082f0000;.fs-verity");
    assert!(ring.permits(&root.creds, false, KeyNeed::Write));
    assert!(!ring.permits(&creds(1000, 1000), false, KeyNeed::View));
    assert!(all_keys().iter().any(|k| k.serial() == ring.serial()));
    let asym = type_lookup("asymmetric").unwrap();
    let der = include_bytes!("../../../../fsverity/tests/data/ca.der");
    assert_eq!(
        root.add_key(asym, None, b"foobarbaz", &ring, false).err(),
        Some(LxError::EBADMSG)
    );
    let key = root.add_key(asym, None, der, &ring, false).unwrap();
    assert!(key.description().starts_with("Internet Widgits Pty Ltd: "));
    assert!(key.describe().starts_with("asymmetric;0;0;39010000;"));
    assert_eq!(ring.certificates().len(), 1);
    // keyctl05: an asymmetric key cannot be updated.
    assert_eq!(key.update(der, &root), Err(LxError::EOPNOTSUPP));
    // The same certificate again takes the old one's place.
    root.add_key(asym, None, der, &ring, false).unwrap();
    assert_eq!(ring.certificates().len(), 1);
    ring.clear().unwrap();
    assert!(ring.certificates().is_empty());
}

#[test]
fn pkey_query_answers_for_a_certificate_and_a_private_key() {
    // keyctl29 and keyctl30.
    let mut c = caller(2020);
    let der = include_bytes!("../../../../fsverity/tests/data/ca.der");
    let cert = add(&mut c, "asymmetric", "cert", der).unwrap();
    let q = asymmetric::pkey_query(&cert).unwrap();
    assert_eq!(
        q.supported_ops,
        asymmetric::SUPPORTS_ENCRYPT | asymmetric::SUPPORTS_VERIFY
    );
    assert_eq!(q.max_sig_size as u32 * 8, q.key_size);
    let pk8 = include_bytes!("testdata/rsa2048.pk8");
    let private = add(&mut c, "asymmetric", "priv", pk8).unwrap();
    let q = asymmetric::pkey_query(&private).unwrap();
    assert_eq!(q.key_size, 2048);
    assert_eq!(q.max_dec_size, 256);
    assert!(q.supported_ops & asymmetric::SUPPORTS_DECRYPT != 0);
    assert!(q.supported_ops & asymmetric::SUPPORTS_SIGN != 0);
    let u = add(&mut c, "user", "u", b"x").unwrap();
    assert_eq!(asymmetric::pkey_query(&u).err(), Some(LxError::EOPNOTSUPP));
}

#[test]
fn asymmetric_restrictions_follow_keyctl23_and_keyctl24() {
    let mut c = caller(0);
    let asym = type_lookup("asymmetric").unwrap();
    assert_eq!(
        asym.lookup_restriction(Some("bogus")).err(),
        Some(LxError::EINVAL)
    );
    assert_eq!(
        asym.lookup_restriction(Some("key_or_keyring:2147483647"))
            .err(),
        Some(LxError::ENOKEY)
    );
    let ring = add(&mut c, "keyring", "builtin", b"").unwrap();
    ring.restrict(asym.lookup_restriction(Some("builtin_trusted")).unwrap())
        .unwrap();
    let u = add(&mut c, "user", "k", b"p").unwrap();
    assert_eq!(ring.link(u), Err(LxError::EOPNOTSUPP));
    let der = include_bytes!("../../../../fsverity/tests/data/ca.der");
    assert_eq!(
        c.add_key(asym, Some("cert"), der, &ring, true).err(),
        Some(LxError::ENOKEY)
    );
    // A keyring restricted by a chain through itself.
    let fresh = add(&mut c, "keyring", "fresh", b"").unwrap();
    let r = asym
        .lookup_restriction(Some(&alloc::format!(
            "key_or_keyring:{}:chain",
            fresh.serial()
        )))
        .unwrap();
    assert_eq!(fresh.restrict(r), Err(LxError::EDEADLK));
}
/// keyctl05's certificate: 512-bit RSA, passed with the NUL that ends
/// its C string, as Linux's parser takes it.
#[test]
fn a_small_certificate_with_a_trailing_nul_is_an_asymmetric_key() {
    let mut c = caller(2021);
    let mut der = include_bytes!("testdata/rsa512-ltp.der").to_vec();
    der.push(0);
    let k = add(&mut c, "asymmetric", "desc", &der).unwrap();
    assert_eq!(asymmetric::pkey_query(&k).unwrap().key_size, 512);
    assert_eq!(k.update(&der, &c), Err(LxError::EOPNOTSUPP));
}

/// The ceilings are `/proc/sys/kernel/keys`' (keyctl02 raises
/// root_maxkeys there).
#[test]
fn the_quota_is_read_from_proc_sys_kernel_keys() {
    for (i, f) in crate::sysctl::KEYS_FILES.iter().enumerate() {
        let v = crate::sysctl::keys_value(i);
        match *f {
            "root_maxkeys" => assert_eq!(quota_limits(0).0, v),
            "root_maxbytes" => assert_eq!(quota_limits(0).1, v),
            "maxkeys" => assert_eq!(quota_limits(1000).0, v),
            "maxbytes" => assert_eq!(quota_limits(1000).1, v),
            "gc_delay" => assert_eq!(gc_delay(), v as u64),
            _ => assert_eq!(persistent_keyring_expiry(), v as u64),
        }
    }
}
