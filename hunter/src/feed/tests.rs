use super::*;
use alloc::string::ToString;
use ml_dsa::signature::{Keypair, Signer};
use ml_dsa::{Seed, SigningKey};
use sha2::Sha256;

fn reset() {
    policy::reset_for_test();
    av::reset_for_test();
    reset_for_test();
}

type KeyPair = SigningKey<MlDsa87>;

fn keypair(n: u8) -> KeyPair {
    KeyPair::from_seed(&Seed::from([n; 32]))
}

fn public(kp: &KeyPair) -> PublicKey {
    kp.verifying_key().encode().to_vec()
}

fn trust(name: &str, kp: &KeyPair) {
    assert!(add_key(name, public(kp)));
}

fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() {
                ABC[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// A `.sig` for `body`, signed by `kp` the way `hunter-feed-sign` does it.
fn sign(kp: &KeyPair, key: &str, feed: &str, serial: u64, body: &[u8]) -> String {
    let header = format!(
        "{}\nfeed {}\nserial {}\nkey {}\nsha384 {}\n",
        MAGIC,
        feed,
        serial,
        key,
        fingerprint(body)
    );
    let sig = kp.sign(header.as_bytes()).encode();
    format!("{}ml-dsa-87 {}\n", header, base64(&sig))
}

/// A feed line whose signature is the SHA-256 of `content`.
fn hash_line(content: &str, name: &str) -> String {
    let d: Digest = Sha256::digest(content.as_bytes()).into();
    format!("hash:{}:{}\n", hex(&d), name)
}

/// What the antivirus says about a file holding exactly `content`.
fn detects(content: &str) -> Option<String> {
    let bytes = content.as_bytes();
    av::scan(bytes.len(), &mut |off, buf| {
        buf.copy_from_slice(&bytes[off..off + buf.len()]);
        true
    })
    .unwrap()
}

/// Made by OpenSSL (through Python's `cryptography`), so the kernel's
/// verifier is checked against an independent signer, not only against the
/// same library signing.
#[test]
fn a_feed_signed_by_openssl_verifies() {
    let _g = crate::test_globals::lock();
    reset();
    let pk = parse_key(include_str!("openssl.pub")).unwrap();
    assert!(add_key("test-pub", pk.clone()));
    let body = b"# test feed\nbytes:0badc0de0badc0de:Test.Feed.OpenSSL\n";
    let sig = include_str!("openssl.sig");
    let r = install("Test.OpenSSL", body, Some(sig), Install::Update, 0).unwrap();
    assert_eq!(r.total, 1);
    assert!(render().contains("feed Test.OpenSSL serial=2026121701 key=test-pub signatures=1"));
    // One byte of the body changed, and nothing of it is believed.
    reset();
    assert!(add_key("test-pub", pk));
    let evil = b"# test feed\nbytes:0badc0de0badc0df:Test.Feed.OpenSSL\n";
    let e = install("Test.OpenSSL", evil, Some(sig), Install::Update, 0).unwrap_err();
    assert!(e.contains("SHA-384"), "{}", e);
    assert_eq!(av::stats().1, 0);
}

#[test]
fn a_key_is_2592_bytes_in_the_one_base64_there_is_for_them() {
    let good = base64(&public(&keypair(1)));
    assert_eq!(parse_key(&good).unwrap(), public(&keypair(1)));
    for bad in [
        "",
        &good[4..],
        &good.replace(&good[..1], "-"),
        &format!("{}AAAA", good),
        "e894b9801690dba2c365a9fa5f12e2b3a6fb788668ad34e48eb50265a8d41970",
    ] {
        assert!(parse_key(bad).is_err());
    }
    // With padding: one spelling only, the spare bits zero.
    assert_eq!(parse_base64("AAE=", 2), Some(alloc::vec![0, 1]));
    assert_eq!(parse_base64("AAF=", 2), None);
    assert_eq!(parse_base64("AA==", 2), None);
    assert_eq!(parse_base64("A=E=", 2), None);
}

#[test]
fn a_forged_misnamed_or_unknown_signature_installs_nothing() {
    let _g = crate::test_globals::lock();
    reset();
    let good = keypair(1);
    let other = keypair(2);
    trust("pub", &good);
    let body = hash_line("evil", "Evil");

    let by_stranger = sign(&other, "pub", "Main", 1, body.as_bytes());
    let e = install(
        "Main",
        body.as_bytes(),
        Some(&by_stranger),
        Install::Update,
        0,
    )
    .unwrap_err();
    assert!(e.contains("does not verify"), "{}", e);

    let unknown_key = sign(&other, "stranger", "Main", 1, body.as_bytes());
    let e = install(
        "Main",
        body.as_bytes(),
        Some(&unknown_key),
        Install::Update,
        0,
    )
    .unwrap_err();
    assert!(e.contains("not trusted"), "{}", e);

    let for_another_feed = sign(&good, "pub", "Tiny", 1, body.as_bytes());
    let e = install(
        "Main",
        body.as_bytes(),
        Some(&for_another_feed),
        Install::Update,
        0,
    )
    .unwrap_err();
    assert!(e.contains("for feed 'Tiny'"), "{}", e);

    // A header line edited after signing (a newer serial, to beat the
    // replay check) breaks the signature.
    let bumped = sign(&good, "pub", "Main", 1, body.as_bytes()).replace("serial 1\n", "serial 9\n");
    let e = install("Main", body.as_bytes(), Some(&bumped), Install::Update, 0).unwrap_err();
    assert!(e.contains("does not verify"), "{}", e);

    assert_eq!(detects("evil"), None);
    assert!(render().contains("REJECTED"));
    assert!(!render().contains("\nfeed Main "));
}

#[test]
fn an_older_serial_is_a_replay_unless_the_operator_rolls_back() {
    let _g = crate::test_globals::lock();
    reset();
    let kp = keypair(3);
    trust("pub", &kp);
    let v1 = hash_line("old-bad", "Old");
    let v2 = format!(
        "{}{}",
        hash_line("old-bad", "Old"),
        hash_line("new-bad", "New")
    );
    let s1 = sign(&kp, "pub", "Main", 100, v1.as_bytes());
    let s2 = sign(&kp, "pub", "Main", 200, v2.as_bytes());

    install("Main", v1.as_bytes(), Some(&s1), Install::Update, 0).unwrap();
    let r = install("Main", v2.as_bytes(), Some(&s2), Install::Update, 0).unwrap();
    assert_eq!((r.total, r.added, r.dropped), (2, 1, 0));
    assert_eq!(detects("new-bad").as_deref(), Some("New"));

    // The same feed again is not an error, and changes nothing.
    assert!(
        install("Main", v2.as_bytes(), Some(&s2), Install::Update, 0)
            .unwrap()
            .unchanged
    );

    // An attacker replaying the genuine, older v1 to take "New" back out.
    let e = install("Main", v1.as_bytes(), Some(&s1), Install::Update, 0).unwrap_err();
    assert!(e.contains("older"), "{}", e);
    assert_eq!(detects("new-bad").as_deref(), Some("New"));

    // Two different feeds under one serial: one of them is not the publisher's.
    let other = hash_line("other", "Other");
    let s2b = sign(&kp, "pub", "Main", 200, other.as_bytes());
    assert!(install("Main", other.as_bytes(), Some(&s2b), Install::Update, 0).is_err());

    // The operator, on purpose: v2 blocks something it should not.
    let r = install("Main", v1.as_bytes(), Some(&s1), Install::Rollback, 0).unwrap();
    assert_eq!((r.total, r.added, r.dropped, r.kept), (1, 0, 1, 0));
    assert_eq!(detects("new-bad"), None, "rolled back live, no reboot");
    assert_eq!(detects("old-bad").as_deref(), Some("Old"));
    assert!(render().contains("serial=100"));
}

#[test]
fn a_signed_feed_is_never_replaced_by_an_unsigned_one() {
    let _g = crate::test_globals::lock();
    reset();
    let kp = keypair(4);
    trust("pub", &kp);
    let body = hash_line("bad", "Bad");
    install(
        "Main",
        body.as_bytes(),
        Some(&sign(&kp, "pub", "Main", 1, body.as_bytes())),
        Install::Update,
        0,
    )
    .unwrap();
    let stripped = hash_line("harmless", "Harmless");
    for how in [Install::Update, Install::Rollback] {
        let e = install("Main", stripped.as_bytes(), None, how, 0).unwrap_err();
        assert!(e.contains("unsigned"), "{}", e);
    }
    assert_eq!(detects("bad").as_deref(), Some("Bad"));
}

#[test]
fn unsigned_feeds_are_taken_until_signatures_are_required() {
    let _g = crate::test_globals::lock();
    reset();
    let body = hash_line("bazaar-sample", "MalwareBazaar.Recent");
    install(
        "MalwareBazaar.Recent",
        body.as_bytes(),
        None,
        Install::Update,
        0,
    )
    .unwrap();
    assert!(render().contains("feed MalwareBazaar.Recent serial=- key=-"));

    set_require_signed(true);
    let next = hash_line("bazaar-sample-2", "MalwareBazaar.Recent");
    let e = install(
        "MalwareBazaar.Recent",
        next.as_bytes(),
        None,
        Install::Update,
        0,
    )
    .unwrap_err();
    assert!(e.contains("require-signed-feeds"), "{}", e);

    policy::seal_tighten_only();
    set_require_signed(false);
    assert!(require_signed(), "off is a relaxation, refused once sealed");
}

#[test]
fn a_replacement_drops_only_what_nothing_else_holds() {
    let _g = crate::test_globals::lock();
    reset();
    // "shared" is in both feeds, "mine" is also local; "only-a" is A's alone.
    add_local(
        av::parse_signature(&hash_line("mine", "Local"))
            .unwrap()
            .unwrap(),
    );
    let a1 = format!(
        "{}{}{}",
        hash_line("shared", "A"),
        hash_line("mine", "A"),
        hash_line("only-a", "A")
    );
    install("A", a1.as_bytes(), None, Install::Update, 0).unwrap();
    install(
        "B",
        hash_line("shared", "B").as_bytes(),
        None,
        Install::Update,
        0,
    )
    .unwrap();

    let a2 = hash_line("fresh", "A");
    let r = install("A", a2.as_bytes(), None, Install::Update, 0).unwrap();
    assert_eq!((r.added, r.dropped, r.kept), (1, 3, 2));
    assert!(detects("shared").is_some(), "feed B still holds it");
    assert!(detects("mine").is_some(), "the operator's own signature");
    assert_eq!(detects("only-a"), None);
    assert!(detects("fresh").is_some());
}

#[test]
fn once_sealed_no_signature_leaves() {
    let _g = crate::test_globals::lock();
    reset();
    install(
        "A",
        hash_line("v1", "A").as_bytes(),
        None,
        Install::Update,
        0,
    )
    .unwrap();
    policy::seal_tighten_only();
    let r = install(
        "A",
        hash_line("v2", "A").as_bytes(),
        None,
        Install::Update,
        0,
    )
    .unwrap();
    assert_eq!((r.added, r.dropped, r.kept), (1, 1, 1));
    assert!(detects("v1").is_some(), "kept until reboot");
    assert!(detects("v2").is_some());
    // And who is trusted is frozen too.
    assert!(!add_key("late", public(&keypair(5))));
}

#[test]
fn one_bad_line_rejects_the_whole_feed() {
    let _g = crate::test_globals::lock();
    reset();
    let body = format!("{}bytes:zz:Broken\n", hash_line("good", "Good"));
    let e = install("A", body.as_bytes(), None, Install::Update, 0).unwrap_err();
    assert!(e.starts_with("line 2:"), "{}", e);
    assert_eq!(detects("good"), None);
    assert!(install("A", b"# only comments\n\n", None, Install::Update, 0).is_err());
    assert!(install("../etc", b"x", None, Install::Update, 0).is_err());
}

#[test]
fn a_key_name_keeps_its_first_key() {
    let _g = crate::test_globals::lock();
    reset();
    trust("pub", &keypair(6));
    assert!(
        add_key("pub", public(&keypair(6))),
        "the same key again is fine"
    );
    assert!(!add_key("pub", public(&keypair(7))));
    assert!(render().contains(&format!("key pub {}", fingerprint(&public(&keypair(6))))));
}

#[test]
fn the_signature_file_is_read_one_way_only() {
    let kp = keypair(8);
    let good = sign(&kp, "pub", "Main", 7, b"x");
    let parsed = parse_feed_signature(&good).unwrap();
    assert_eq!(
        (parsed.feed.as_str(), parsed.serial, parsed.key.as_str()),
        ("Main", 7, "pub")
    );
    assert_eq!(parsed.signed_len, good.rfind("ml-dsa-87 ").unwrap());
    for bad in [
        good.replace("hunter-feed-signature 2", "hunter-feed-signature 1"),
        good.replace("serial 7", "serial +7"),
        good.replace("serial 7", "serial 7 "),
        good.replace("feed Main", "feed ../Main"),
        good.replacen("feed Main\nserial 7\n", "serial 7\nfeed Main\n", 1),
        good.trim_end().to_string(),
        format!("{}trust me\n", good),
        good.replace("\n", "\r\n"),
    ] {
        assert!(parse_feed_signature(&bad).is_err(), "accepted:\n{}", bad);
    }
    // Blank lines after the end are harmless (an editor's trailing newline).
    assert!(parse_feed_signature(&format!("{}\n", good)).is_ok());
}

#[test]
fn feed_names_are_plain_file_names() {
    for ok in ["MalwareBazaar.Recent", "eclipse-main", "a_b.1"] {
        assert!(valid_name(ok), "{}", ok);
    }
    for bad in ["", ".hidden", "x.sig", "a/b", "..", "a b", "ñ"] {
        assert!(!valid_name(bad), "{}", bad);
    }
}
