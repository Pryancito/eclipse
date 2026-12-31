//! Every mode, key derivation and IV format, checked against xfstests'
//! `fscrypt-crypt-util` (the reference the ciphertext tests generic/548,
//! 549, 550, 582-584, 592, 602, 693 and 739 compare a filesystem with).
//!
//! The program is `$FSCRYPT_CRYPT_UTIL`, or `fscrypt-crypt-util` in an
//! xfstests tree at `$XFSTESTS` (default `/home/user/xfstests`); without
//! it the tests say so and pass.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use fscrypt::names;
use fscrypt::policy::{Context, Policy};
use fscrypt::*;

fn util() -> Option<PathBuf> {
    let p = std::env::var_os("FSCRYPT_CRYPT_UTIL")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let x = std::env::var_os("XFSTESTS").unwrap_or_else(|| "/home/user/xfstests".into());
            PathBuf::from(x).join("src/fscrypt-crypt-util")
        });
    if p.exists() {
        Some(p)
    } else {
        eprintln!("no fscrypt-crypt-util at {}: not checked", p.display());
        None
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn run(args: &[String], input: &[u8]) -> Vec<u8> {
    let mut c = Command::new(util().unwrap())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(input).unwrap();
    let o = c.wait_with_output().unwrap();
    assert!(o.status.success(), "fscrypt-crypt-util {args:?} failed");
    o.stdout
}

/// Bytes that are not all alike (a pattern that shows misplaced blocks).
fn data(n: usize, seed: u8) -> Vec<u8> {
    let mut x = seed as u32 | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

const UUID: [u8; 16] = *b"\x11\x22\x33\x44\x55\x66\x77\x88\x99\xaa\xbb\xcc\xdd\xee\xff\x01";
const INO: u64 = 12345;

fn mode_name(m: u8) -> &'static str {
    match m {
        MODE_AES_256_XTS => "AES-256-XTS",
        MODE_AES_256_CTS => "AES-256-CTS-CBC",
        MODE_AES_128_CBC => "AES-128-CBC-ESSIV",
        MODE_AES_128_CTS => "AES-128-CTS-CBC",
        MODE_ADIANTUM => "Adiantum",
        MODE_AES_256_HCTR2 => "AES-256-HCTR2",
        _ => unreachable!(),
    }
}

struct Case {
    v2: bool,
    contents: u8,
    filenames: u8,
    flags: u8,
    du_bits: u8,
}

impl Case {
    fn ctx(&self, master: &[u8], nonce: [u8; 16]) -> Context {
        let policy = if self.v2 {
            Policy::V2 {
                contents: self.contents,
                filenames: self.filenames,
                flags: self.flags,
                log2_data_unit_size: if self.du_bits == 12 { 0 } else { self.du_bits },
                identifier: key_identifier(master),
            }
        } else {
            Policy::V1 {
                contents: self.contents,
                filenames: self.filenames,
                flags: self.flags,
                descriptor: [1, 2, 3, 4, 5, 6, 7, 8],
            }
        };
        Context { policy, nonce }
    }

    /// The program's options for this case, `mode` being the one used.
    fn args(&self, mode: u8, master: &[u8], nonce: &[u8; 16]) -> Vec<String> {
        let mut a = vec![mode_name(mode).to_string(), hex(master)];
        let direct = self.flags & FLAG_DIRECT_KEY != 0;
        a.push(format!("--file-nonce={}", hex(nonce)));
        if self.v2 {
            a.push("--kdf=HKDF-SHA512".into());
            a.push(format!("--mode-num={mode}"));
        } else if direct {
            a.push("--kdf=none".into());
        } else {
            a.push("--kdf=AES-128-ECB".into());
        }
        if direct {
            a.push("--direct-key".into());
        }
        if self.flags & (FLAG_IV_INO_LBLK_64 | FLAG_IV_INO_LBLK_32) != 0 {
            a.push(if self.flags & FLAG_IV_INO_LBLK_64 != 0 {
                "--iv-ino-lblk-64".into()
            } else {
                "--iv-ino-lblk-32".into()
            });
            a.push(format!("--fs-uuid={}", hex(&UUID)));
            a.push(format!("--inode-number={INO}"));
        }
        a
    }

    fn check(&self) {
        if util().is_none() {
            return;
        }
        let master = data(64, self.contents ^ (self.flags << 3) ^ self.v2 as u8);
        let nonce: [u8; 16] = data(16, 77 ^ self.du_bits).try_into().unwrap();
        let ctx = self.ctx(&master, nonce);

        // Contents: 5 data units from unit 3.
        let key = InodeKey::new(&master, &ctx, KeyRole::Contents, INO, &UUID, 12).unwrap();
        let du = 1usize << self.du_bits;
        let plain = data(du * 5, 9);
        let mut mine = plain.clone();
        assert!(key.encrypt_units(3, &mut mine));
        let mut a = self.args(self.contents, &master, &nonce);
        a.push(format!("--data-unit-size={du}"));
        a.push("--data-unit-index=3".into());
        assert!(run(&a, &plain) == mine, "contents differ: {a:?}");
        assert!(key.decrypt_units(3, &mut mine));
        assert!(mine == plain);

        // Names, of lengths around the paddings.
        let key = InodeKey::new(&master, &ctx, KeyRole::Names, INO, &UUID, 12).unwrap();
        let pad = ctx.policy.name_padding();
        for len in [1, 15, 16, 17, 31, 33, 100, 200, 255] {
            let name: Vec<u8> = data(len, len as u8).iter().map(|b| b | 1).collect();
            let ct = names::encrypt(&key, &name, pad, 255).unwrap();
            let mut a = self.args(self.filenames, &master, &nonce);
            a.push(format!("--padding={pad}"));
            a.push("--data-unit-size=255".into());
            assert!(run(&a, &name) == ct, "name of {len} differs: {a:?}");
            assert_eq!(names::decrypt(&key, &ct).unwrap(), name);
        }
    }
}

fn case(v2: bool, contents: u8, filenames: u8, flags: u8) -> Case {
    Case {
        v2,
        contents,
        filenames,
        flags,
        du_bits: 12,
    }
}

#[test]
fn aes_256_xts_and_cts() {
    case(false, MODE_AES_256_XTS, MODE_AES_256_CTS, 0).check();
    case(true, MODE_AES_256_XTS, MODE_AES_256_CTS, 0).check();
    case(true, MODE_AES_256_XTS, MODE_AES_256_CTS, 2).check();
    case(true, MODE_AES_256_XTS, MODE_AES_256_CTS, 3).check();
}

#[test]
fn aes_128_cbc_essiv_and_cts() {
    case(false, MODE_AES_128_CBC, MODE_AES_128_CTS, 0).check();
    case(true, MODE_AES_128_CBC, MODE_AES_128_CTS, 1).check();
}

#[test]
fn adiantum() {
    case(false, MODE_ADIANTUM, MODE_ADIANTUM, 0).check();
    case(false, MODE_ADIANTUM, MODE_ADIANTUM, FLAG_DIRECT_KEY).check();
    case(true, MODE_ADIANTUM, MODE_ADIANTUM, 0).check();
    case(true, MODE_ADIANTUM, MODE_ADIANTUM, FLAG_DIRECT_KEY).check();
}

#[test]
fn aes_256_hctr2() {
    case(true, MODE_AES_256_XTS, MODE_AES_256_HCTR2, 0).check();
}

#[test]
fn iv_ino_lblk() {
    case(
        true,
        MODE_AES_256_XTS,
        MODE_AES_256_CTS,
        FLAG_IV_INO_LBLK_64,
    )
    .check();
    case(
        true,
        MODE_AES_256_XTS,
        MODE_AES_256_CTS,
        FLAG_IV_INO_LBLK_32,
    )
    .check();
}

#[test]
fn data_units_smaller_than_a_block() {
    Case {
        v2: true,
        contents: MODE_AES_256_XTS,
        filenames: MODE_AES_256_CTS,
        flags: 0,
        du_bits: 9,
    }
    .check();
    Case {
        v2: true,
        contents: MODE_AES_256_XTS,
        filenames: MODE_AES_256_CTS,
        flags: 0,
        du_bits: 10,
    }
    .check();
}

#[test]
fn key_identifiers() {
    if util().is_none() {
        return;
    }
    for n in [16, 32, 64] {
        let master = data(n, n as u8);
        let out = run(
            &[
                "--dump-key-identifier".into(),
                "--kdf=HKDF-SHA512".into(),
                hex(&master),
            ],
            b"",
        );
        let want = String::from_utf8(out).unwrap();
        assert_eq!(want.trim(), hex(&key_identifier(&master)));
    }
}

#[test]
fn policies_linux_refuses_are_refused() {
    let fs = FsLimits {
        block_bits: 12,
        stable_32bit_inodes: true,
        lblk_bits: 32,
        subblock_data_units: true,
    };
    let v2 = |c, f, flags, du| Policy::V2 {
        contents: c,
        filenames: f,
        flags,
        log2_data_unit_size: du,
        identifier: [0; 16],
    };
    assert!(v2(MODE_AES_256_XTS, MODE_AES_256_CTS, 0, 0).supported(&fs));
    assert!(!v2(MODE_AES_256_XTS, MODE_AES_128_CTS, 0, 0).supported(&fs));
    assert!(!v2(MODE_AES_256_XTS, MODE_AES_256_CTS, FLAG_DIRECT_KEY, 0).supported(&fs));
    assert!(v2(MODE_ADIANTUM, MODE_ADIANTUM, FLAG_DIRECT_KEY, 0).supported(&fs));
    assert!(!v2(MODE_ADIANTUM, MODE_ADIANTUM, FLAG_IV_INO_LBLK_64, 0).supported(&fs));
    assert!(!v2(
        MODE_AES_256_XTS,
        MODE_AES_256_CTS,
        FLAG_IV_INO_LBLK_64 | FLAG_IV_INO_LBLK_32,
        0
    )
    .supported(&fs));
    assert!(!v2(MODE_AES_256_XTS, MODE_AES_256_CTS, FLAG_IV_INO_LBLK_32, 10).supported(&fs));
    assert!(v2(MODE_AES_256_XTS, MODE_AES_256_CTS, 0, 9).supported(&fs));
    assert!(!v2(MODE_AES_256_XTS, MODE_AES_256_CTS, 0, 13).supported(&fs));
    assert!(!v2(MODE_AES_256_XTS, MODE_AES_256_CTS, 0x20, 0).supported(&fs));
    let v1 = |c, f, flags| Policy::V1 {
        contents: c,
        filenames: f,
        flags,
        descriptor: [0; 8],
    };
    assert!(v1(MODE_AES_256_XTS, MODE_AES_256_CTS, 0).supported(&fs));
    assert!(!v1(MODE_AES_256_XTS, MODE_AES_256_HCTR2, 0).supported(&fs));
    assert!(!v1(MODE_AES_256_XTS, MODE_AES_256_CTS, FLAG_IV_INO_LBLK_64).supported(&fs));

    // Round trips of the ioctl and on-disk forms.
    for p in [v1(1, 4, 2), v2(1, 10, 3, 9)] {
        assert_eq!(Policy::from_user(&p.to_user()), Ok(p));
        let c = Context {
            policy: p,
            nonce: [5; 16],
        };
        assert_eq!(Context::parse(&c.to_bytes()), Some(c));
    }
    assert_eq!(
        Context {
            policy: v1(1, 4, 0),
            nonce: [0; 16]
        }
        .to_bytes()[0],
        1
    );
}
