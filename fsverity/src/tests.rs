use super::*;

/// The tree of `data`, built block by block, and its descriptor.
fn build(data: &[u8], alg: u32, log_bs: u32, salt: &[u8]) -> (Vec<u8>, Vec<u8>, Info) {
    let params = Params::new(alg, log_bs, salt, data.len() as u64, 12, 12).unwrap();
    let mut tree = vec![0u8; params.tree_size as usize];
    let bs = params.block_size;
    let mut b = TreeBuilder::new(params.clone());
    let mut write = |pos: u64, block: &[u8]| -> Result<(), ()> {
        tree[pos as usize..pos as usize + block.len()].copy_from_slice(block);
        Ok(())
    };
    for chunk in data.chunks(bs) {
        b.push(chunk, &mut write).unwrap();
    }
    let root = b.finish(&mut write).unwrap();
    let desc = descriptor(&params, salt, &root, &[]);
    let info = Info::from_descriptor(&desc, data.len() as u64, 12, 12).unwrap();
    (tree, desc, info)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

fn digest_of(size: usize, alg: u32, log_bs: u32, salt: &[u8]) -> String {
    let (_, _, info) = build(&vec![0u8; size], alg, log_bs, salt);
    let ds = info.params.digest_size;
    format!(
        "{}:{}",
        info.params.alg.name(),
        hex(&info.file_digest[..ds])
    )
}

const SALT: [u8; 16] = [
    0xf3, 0xc9, 0x3f, 0xa6, 0xfb, 0x82, 0x8c, 0x0e, 0x15, 0x87, 0xe5, 0x71, 0x4e, 0xcf, 0x6f, 0x56,
];

/// generic/575's expected digests: zero files of 0, 4096 and 65536 bytes,
/// the last with a 16-byte salt.
#[test]
fn the_digests_xfstests_expects() {
    let cases: [(u32, u32, [&str; 3]); 4] = [
        (1, 10, [
            "sha256:f2cca36b9b1b7f07814e4284b10121809133e7cb9c4528c8f6846e85fc624ffa",
            "sha256:ea08590a4fe9c3d6c9dafe0eedacd9dffff8f24e24f1865ee3af132a495ab087",
            "sha256:527496288d703686e31092f5cca7e1306b2467f00b247ad01056ee5ec35a4bb9",
        ]),
        (1, 12, [
            "sha256:3d248ca542a24fc62d1c43b916eae5016878e2533c88238480b26128a1f1af95",
            "sha256:babc284ee4ffe7f449377fbf6692715b43aec7bc39c094a95878904d34bac97e",
            "sha256:011e3f2b1dc89b75d78cddcc2a1b85cd8a64b2883e5f20f277ae4c0617e0404f",
        ]),
        (2, 10, [
            "sha512:8451664f25b2ad3f24391280e0c5681cb843389c180baa719f8fdfb063f5ddfa2d1c4433e55e2b6fbb3ba6aa2df8a4f41bf56cb7e0a3b617b6919a42c80f034c",
            "sha512:ab3c6444ab377bbe54c604c26cad241b146d85dc29727703a0d8134f70a8172fb3fa67d171355106b69cc0a9e7e9debb335f9461b3aba44093914867f7c73233",
            "sha512:e6a11353c24dd7b4603cb8ffa50a7041dbea7382d4698474ccbc2d8b34f3a83d8bf16df25c64ed31ee27213a8a3cbd001fb1ccde46384c23b81305c2393c1046",
        ]),
        (2, 12, [
            "sha512:ccf9e5aea1c2a64efa2f2354a6024b90dffde6bbc017825045dce374474e13d10adb9dadcc6ca8e17a3c075fbd31336e8f266ae6fa93a6c3bed66f9e784e5abf",
            "sha512:928922686c4caf32175f5236a7f964e9925d10a74dc6d8344a8bd08b23c228ff5792573987d7895f628f39c4f4ebe39a7367d7aeb16aaa0cd324ac1d53664e61",
            "sha512:eab7224ce374a0a4babcb2db25e24836247f38b87806ad9be9e5ba4daac2f5b814fc0cbdfd9f1f8499b3c9a6c1b38fe08974cce49883ab4ccd04462fd2f9507f",
        ]),
    ];
    for (alg, log_bs, want) in cases {
        assert_eq!(
            digest_of(0, alg, log_bs, &[]),
            want[0],
            "alg {alg} bs {log_bs} empty"
        );
        assert_eq!(
            digest_of(4096, alg, log_bs, &[]),
            want[1],
            "alg {alg} bs {log_bs} 4096"
        );
        // `--salt=` is no salt at all: the same digest.
        assert_eq!(
            digest_of(65536, alg, log_bs, &[]),
            want[2],
            "alg {alg} bs {log_bs} 65536"
        );
    }
}

/// generic/575's last case, a 100 MB zero file with a salt (three levels).
#[test]
#[ignore = "100 MB of SHA-2: run with --release --ignored"]
fn the_digest_of_a_big_salted_file() {
    assert_eq!(
        digest_of(100_000_000, 1, 12, &SALT),
        "sha256:9d33cab743468fcbe4edab91a275b30dd543c12dd5e6ce6f2f737f66a1558f06"
    );
    assert_eq!(
        digest_of(100_000_000, 1, 10, &SALT),
        "sha256:087818b23312acb15dff9ff6e2b4f601406d08bb36013542444cc15248f47016"
    );
}

/// A small salted file against `fsverity digest` (fsverity-utils 1.5):
/// `head -c 70000 </dev/zero | tr '\0' a`, `--salt=f3c9...6f56`.
#[test]
fn a_salted_file_matches_fsverity_utils() {
    let data = vec![b'a'; 70000];
    let (tree, desc, info) = build(&data, 1, 12, &SALT);
    assert_eq!(
        hex(&info.file_digest[..32]),
        "4c136d4adc041dcd4c838ee900a9bbd12b09a07c3861d6d1d7372c85eca9d2a6"
    );
    // `--out-merkle-tree`'s bytes.
    assert_eq!(
        hex(&Sha256::digest(&tree)),
        "3502bad137e2ecdf149ad11c606629570705f3a0e3eb365668f7680c8d81faaf"
    );
    // 18 data blocks, one level: one tree block.
    assert_eq!(tree.len(), 4096);
    assert_eq!(desc.len(), DESCRIPTOR_SIZE);
    assert_eq!(desc[3], 16);
}

#[test]
fn the_levels_are_stored_root_first() {
    // 1024-byte blocks of SHA-256 take 32 hashes: 33 data blocks need two
    // level-0 blocks under one root block.
    let p = Params::new(1, 10, &[], 33 * 1024, 12, 12).unwrap();
    assert_eq!(p.num_levels, 2);
    assert_eq!(p.level_start[1], 0);
    assert_eq!(p.level_start[0], 1);
    assert_eq!(p.tree_size, 3 * 1024);
    let one = Params::new(1, 12, &[], 4096, 12, 12).unwrap();
    assert_eq!((one.num_levels, one.tree_size), (0, 0));
}

#[test]
fn every_block_of_a_file_verifies_and_a_changed_one_does_not() {
    let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 + i / 1000) as u8).collect();
    for log_bs in [10, 12] {
        let (mut tree, _, info) = build(&data, 1, log_bs, b"salt");
        let bs = 1usize << log_bs;
        let mut v = VerifiedBlocks::new(1 << 20);
        for (i, chunk) in data.chunks(bs).enumerate() {
            let mut read = |pos: u64, buf: &mut [u8]| -> Result<(), ()> {
                buf.copy_from_slice(&tree[pos as usize..pos as usize + buf.len()]);
                Ok(())
            };
            info.verify_block(&mut v, i as u64, chunk, &mut read)
                .unwrap();
        }
        assert!(!v.is_empty());
        // One byte changed in the data.
        let mut bad = data[..bs].to_vec();
        bad[5] ^= 1;
        let mut v = VerifiedBlocks::new(1 << 20);
        let mut read = |pos: u64, buf: &mut [u8]| -> Result<(), ()> {
            buf.copy_from_slice(&tree[pos as usize..pos as usize + buf.len()]);
            Ok(())
        };
        assert_eq!(
            info.verify_block(&mut v, 0, &bad, &mut read),
            Err(VerifyError::Mismatch)
        );
        // One byte changed in the tree: no block under it verifies.
        tree[100] ^= 0x40;
        let mut v = VerifiedBlocks::new(1 << 20);
        let mut read = |pos: u64, buf: &mut [u8]| -> Result<(), ()> {
            buf.copy_from_slice(&tree[pos as usize..pos as usize + buf.len()]);
            Ok(())
        };
        assert_eq!(
            info.verify_block(&mut v, 0, &data[..bs], &mut read),
            Err(VerifyError::Mismatch)
        );
    }
}

#[test]
fn a_bound_on_kept_blocks_still_verifies() {
    let data = vec![3u8; 600 * 1024];
    let (tree, _, info) = build(&data, 1, 10, &[]);
    let mut v = VerifiedBlocks::new(1024);
    for (i, chunk) in data.chunks(1024).enumerate() {
        let mut read = |pos: u64, buf: &mut [u8]| -> Result<(), ()> {
            buf.copy_from_slice(&tree[pos as usize..pos as usize + buf.len()]);
            Ok(())
        };
        info.verify_block(&mut v, i as u64, chunk, &mut read)
            .unwrap();
        assert!(v.len() <= 1);
    }
}

#[test]
fn the_enable_argument_is_checked_in_linux_order() {
    let mut raw = [0u8; ENABLE_ARG_SIZE];
    raw[0] = 1;
    raw[4] = 1;
    raw[8..12].copy_from_slice(&4096u32.to_le_bytes());
    assert!(EnableArg::parse(&raw).is_ok());
    let mut v2 = raw;
    v2[0] = 2;
    assert_eq!(EnableArg::parse(&v2), Err(Error::Invalid));
    let mut odd = raw;
    odd[8..12].copy_from_slice(&1000u32.to_le_bytes());
    assert_eq!(EnableArg::parse(&odd), Err(Error::Invalid));
    let mut salt = raw;
    salt[12] = 33;
    assert_eq!(EnableArg::parse(&salt), Err(Error::MsgSize));
    let mut reserved = raw;
    reserved[100] = 1;
    assert_eq!(EnableArg::parse(&reserved), Err(Error::Invalid));
    // An unknown algorithm passes here and is EINVAL in the parameters.
    assert_eq!(Params::new(257, 12, &[], 1, 12, 12), Err(Error::Invalid));
    // A block of 1 byte, of 2 KiB on a 1 KiB filesystem, of 64 KiB.
    assert_eq!(Params::new(1, 0, &[], 1, 12, 12), Err(Error::Invalid));
    assert_eq!(Params::new(1, 11, &[], 1, 10, 12), Err(Error::Invalid));
    assert_eq!(Params::new(1, 16, &[], 1, 12, 12), Err(Error::Invalid));
}

#[test]
fn a_descriptor_that_does_not_fit_the_file_is_refused() {
    let (_, desc, _) = build(&[1u8; 5000], 1, 12, &[]);
    assert!(Info::from_descriptor(&desc, 5000, 12, 12).is_ok());
    assert_eq!(
        Info::from_descriptor(&desc, 5001, 12, 12).unwrap_err(),
        Error::BadDescriptor
    );
    let mut bad = desc.clone();
    bad[200] = 1;
    assert_eq!(
        Info::from_descriptor(&bad, 5000, 12, 12).unwrap_err(),
        Error::BadDescriptor
    );
    let mut sig = desc.clone();
    sig[4] = 1;
    assert_eq!(
        Info::from_descriptor(&sig, 5000, 12, 12).unwrap_err(),
        Error::BadDescriptor
    );
}

#[test]
fn measure_answers_the_digest_or_eoverflow() {
    let (_, _, info) = build(&[0u8; 4096], 1, 12, &[]);
    let m = info.measure(64).unwrap();
    assert_eq!(&m[..4], &[1, 0, 32, 0]);
    assert_eq!(&m[4..], &info.file_digest[..32]);
    assert_eq!(info.measure(31), Err(Error::Overflow));
}

/// Built-in signatures, against what `fsverity sign` (fsverity-utils 1.5,
/// OpenSSL) and `openssl cms -sign` made for a file of 100000 zero bytes
/// (`tests/data`): two self-signed RSA-2048 certificates, `ca` and `cb`.
mod signatures {
    use crate::sig::{verify_pkcs7, Cert, SigError};

    const CA: &[u8] = include_bytes!("../tests/data/ca.der");
    const CB: &[u8] = include_bytes!("../tests/data/cb.der");
    /// `fsverity sign f` with `ca`.
    const F_SIG: &[u8] = include_bytes!("../tests/data/f.sig");
    /// The same with `cb`.
    const FB_SIG: &[u8] = include_bytes!("../tests/data/fb.sig");
    /// `fsverity sign g` (100000 'X') with `ca`.
    const G_SIG: &[u8] = include_bytes!("../tests/data/g.sig");
    /// `fsverity sign --hash-alg=sha512 f` with `ca`.
    const F512_SIG: &[u8] = include_bytes!("../tests/data/f512.sig");
    /// `openssl cms -sign` of f's formatted digest: with signed attributes.
    const FATTR_SIG: &[u8] = include_bytes!("../tests/data/fattr.sig");

    fn formatted(alg: u16, hex: &str) -> Vec<u8> {
        let d: Vec<u8> = (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
            .collect();
        let mut v = b"FSVerity".to_vec();
        v.extend_from_slice(&alg.to_le_bytes());
        v.extend_from_slice(&(d.len() as u16).to_le_bytes());
        v.extend_from_slice(&d);
        v
    }

    fn f256() -> Vec<u8> {
        formatted(
            1,
            "ecabbfca4efd69a721be824965da10d27900b109549f96687b35a4d91d810dac",
        )
    }

    #[test]
    fn a_certificate_loads_with_linux_s_description() {
        let a = Cert::from_der(CA).unwrap();
        assert_eq!(a.bits(), 2048);
        assert!(
            a.description.starts_with("Internet Widgits Pty Ltd: "),
            "{}",
            a.description
        );
        assert_eq!(
            Cert::from_der(b"foobarbaz\n").unwrap_err(),
            SigError::BadMessage
        );
    }

    #[test]
    fn signatures_verify_as_generic_577_expects() {
        let a = Cert::from_der(CA).unwrap();
        let b = Cert::from_der(CB).unwrap();
        let data = f256();
        // A valid signature.
        assert_eq!(verify_pkcs7(&data, F_SIG, [&a]), Ok(()));
        assert_eq!(verify_pkcs7(&data, F_SIG, [&b, &a]), Ok(()));
        // Untrusted: ENOKEY.
        assert_eq!(verify_pkcs7(&data, FB_SIG, [&a]), Err(SigError::NoKey));
        // Another file's: EKEYREJECTED.
        assert_eq!(verify_pkcs7(&data, G_SIG, [&a]), Err(SigError::Rejected));
        // Malformed: EBADMSG.
        assert_eq!(
            verify_pkcs7(&data, b"foobarbaz\n", [&a]),
            Err(SigError::BadMessage)
        );
        // The SHA-512 file digest.
        let d512 = formatted(
            2,
            "4671e8c5b20a5077e47a165880d60e57984022f694a8648fd6d3a68c4838d9e1\
             2664e0920e7a48f23e1b742451e3411f54cc7ee25bd7339c36ef9098bfcce071",
        );
        assert_eq!(verify_pkcs7(&d512, F512_SIG, [&a]), Ok(()));
        assert_eq!(verify_pkcs7(&data, F512_SIG, [&a]), Err(SigError::Rejected));
        // Signed attributes carry the digest.
        assert_eq!(verify_pkcs7(&data, FATTR_SIG, [&a]), Ok(()));
        assert_eq!(
            verify_pkcs7(&d512, FATTR_SIG, [&a]),
            Err(SigError::Rejected)
        );
    }
}
