use bech32::{Bech32m, Hrp};
use bip39::Mnemonic;
use blst::min_pk::{AggregatePublicKey, PublicKey, SecretKey};
use blst::{blst_bendian_from_scalar, blst_scalar, blst_scalar_from_be_bytes, blst_sk_add_n_check};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::formatting::prep_hex_str;
use dg_xch_core::traits::SizedBytes;
use dg_xch_core::utils::hash_256;
use dg_xch_puzzles::p2_delegated_puzzle_or_hidden_puzzle::puzzle_hash_for_pk;
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use std::io::{Error, ErrorKind};
use std::mem::size_of;
use std::str::FromStr;
use zeroize::Zeroizing;

fn _version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
fn _pkg_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[must_use]
pub fn version() -> String {
    format!("{}: {}", _pkg_name(), _version())
}

#[test]
fn test_version() {
    println!("{}", version());
}

pub const BLS_SPEC_NUMBER: u32 = 12381;
pub const CHIA_BLOCKCHAIN_NUMBER: u32 = 8444;
pub const FARMER_PATH: u32 = 0;
pub const POOL_PATH: u32 = 1;
pub const WALLET_PATH: u32 = 2;
pub const LOCAL_PATH: u32 = 3;
pub const BACKUP_PATH: u32 = 4;
pub const SINGLETON_PATH: u32 = 5;
pub const POOL_AUTH_PATH: u32 = 6;

pub fn hmac_extract_expand<const N: usize>(
    key: &[u8],
    salt: &[u8],
    info: &[u8],
) -> Result<[u8; N], Error> {
    let hk = Hkdf::<Sha256>::new(Some(salt), key);
    let mut out: [u8; N] = [0; N];
    match hk.expand(info, &mut out) {
        Ok(()) => Ok(out),
        Err(e) => Err(Error::new(ErrorKind::InvalidInput, e.to_string())),
    }
}

fn ikm_to_lamport_sk(ikm: &[u8], salt: &[u8]) -> Result<[u8; 8160], Error> {
    // 32 * 255
    hmac_extract_expand::<8160>(ikm, salt, &[])
}

fn parent_sk_to_lamport_pk(parent_sk: &SecretKey, index: u32) -> Result<Bytes32, Error> {
    let salt = index.to_be_bytes();
    let ikm = parent_sk.to_bytes();
    let not_ikm = ikm.map(|byte| !byte);
    let mut lamport0 = ikm_to_lamport_sk(&ikm, &salt)?;
    let mut lamport1 = ikm_to_lamport_sk(&not_ikm, &salt)?;
    let mut lamport_pk = Sha256::new();
    for lamport in [&mut lamport0, &mut lamport1] {
        // Reuse the expansion buffers for their hashes instead of allocating a
        // separate 16 KiB concatenation of the Lamport public key.
        for chunk in lamport.as_chunks_mut::<32>().0 {
            *chunk = hash_256(*chunk);
        }
        lamport_pk.update(lamport);
    }
    Ok(Bytes32::new(lamport_pk.finalize().into()))
}

fn derive_child_sk(key: &SecretKey, index: u32) -> Result<SecretKey, Error> {
    let lamport_pk = parent_sk_to_lamport_pk(key, index)?;
    SecretKey::key_gen_v3(lamport_pk.as_ref(), &[])
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))
}

fn derive_child_sk_unhardened(key: &SecretKey, index: u32) -> Result<SecretKey, Error> {
    let mut buf = [0; 52];
    buf[..48].copy_from_slice(&key.sk_to_pk().to_bytes());
    buf[48..].copy_from_slice(&index.to_be_bytes());
    let hash = hash_256(buf);
    let kb = key.to_bytes();
    let mut out = [0u8; 32];
    let mut o = blst_scalar::default();
    let mut h = blst_scalar::default();
    let mut s = blst_scalar::default();
    let agg = unsafe {
        blst_scalar_from_be_bytes(&mut h, hash.as_ptr(), hash.len());
        blst_scalar_from_be_bytes(&mut s, kb.as_ptr(), kb.len());
        blst_sk_add_n_check(&mut o, &h, &s);
        blst_bendian_from_scalar(out.as_mut_ptr(), &o);
        out
    };
    SecretKey::from_bytes(&agg).map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))
}

pub fn derive_child_pk_unhardened(key: &PublicKey, index: u32) -> Result<PublicKey, Error> {
    key.validate()
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    let mut input = [0; 52];
    input[..48].copy_from_slice(&key.to_bytes());
    input[48..].copy_from_slice(&index.to_be_bytes());
    let hash = hash_256(input);
    let mut scalar = blst_scalar::default();
    let mut bytes = [0u8; 32];
    unsafe {
        blst_scalar_from_be_bytes(&mut scalar, hash.as_ptr(), hash.len());
        blst_bendian_from_scalar(bytes.as_mut_ptr(), &scalar);
    }
    if bytes == [0; 32] {
        return Ok(*key);
    }
    let offset = SecretKey::from_bytes(&bytes)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    let mut result = AggregatePublicKey::from_public_key(key);
    result
        .add_public_key(&offset.sk_to_pk(), false)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    Ok(result.to_public_key())
}

#[test]
fn public_derivation_matches_secret_derivation() {
    for seed in [0u8, 1, 42, 255] {
        let key = SecretKey::key_gen_v3(&[seed; 32], &[]).unwrap();
        for index in [0, 1, 12381, u32::MAX] {
            let expected = derive_child_sk_unhardened(&key, index).unwrap().sk_to_pk();
            assert_eq!(
                derive_child_pk_unhardened(&key.sk_to_pk(), index).unwrap(),
                expected
            );
        }
    }
}

pub fn derive_path(key: &SecretKey, paths: Vec<u32>) -> Result<SecretKey, Error> {
    derive_path_indices(key, &paths)
}

fn derive_path_indices(key: &SecretKey, paths: &[u32]) -> Result<SecretKey, Error> {
    let mut key: SecretKey = key.clone();
    for &index in paths {
        key = derive_child_sk(&key, index)?;
    }
    Ok(key)
}

pub fn derive_path_unhardened(key: &SecretKey, paths: Vec<u32>) -> Result<SecretKey, Error> {
    derive_path_unhardened_indices(key, &paths)
}

fn derive_path_unhardened_indices(key: &SecretKey, paths: &[u32]) -> Result<SecretKey, Error> {
    let mut key: SecretKey = key.clone();
    for &index in paths {
        key = derive_child_sk_unhardened(&key, index)?;
    }
    Ok(key)
}

pub fn master_sk_to_farmer_sk(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, FARMER_PATH, 0],
    )
}

pub fn master_sk_to_pool_sk(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, POOL_PATH, 0],
    )
}

fn master_sk_to_wallet_sk_intermediate(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_indices(key, &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, WALLET_PATH])
}

pub fn master_sk_to_wallet_sk(key: &SecretKey, index: u32) -> Result<SecretKey, Error> {
    let intermediate = master_sk_to_wallet_sk_intermediate(key)?;
    derive_child_sk(&intermediate, index)
}

pub fn master_sk_to_wallet_sk_unhardened_intermediate(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_unhardened_indices(key, &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, WALLET_PATH])
}

pub fn master_sk_to_wallet_sk_unhardened(key: &SecretKey, index: u32) -> Result<SecretKey, Error> {
    let intermediate = master_sk_to_wallet_sk_unhardened_intermediate(key)?;
    derive_child_sk_unhardened(&intermediate, index)
}

pub fn master_sk_to_local_sk(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, LOCAL_PATH, 0],
    )
}

pub fn master_sk_to_backup_sk(key: &SecretKey) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[BLS_SPEC_NUMBER, CHIA_BLOCKCHAIN_NUMBER, BACKUP_PATH, 0],
    )
}

pub fn master_sk_to_singleton_owner_sk(
    key: &SecretKey,
    pool_wallet_index: u32,
) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[
            BLS_SPEC_NUMBER,
            CHIA_BLOCKCHAIN_NUMBER,
            SINGLETON_PATH,
            pool_wallet_index,
        ],
    )
}

pub fn master_sk_to_pooling_authentication_sk(
    key: &SecretKey,
    pool_wallet_index: u32,
    index: u32,
) -> Result<SecretKey, Error> {
    derive_path_indices(
        key,
        &[
            BLS_SPEC_NUMBER,
            CHIA_BLOCKCHAIN_NUMBER,
            POOL_AUTH_PATH,
            pool_wallet_index * 10000 + index,
        ],
    )
}

#[cfg(test)]
mod derivation_tests {
    use super::*;

    fn master_key() -> SecretKey {
        SecretKey::from_bytes(
            &hex::decode("11da8b4a2874a49dc42984b6aa127b68ef73adddc333319c36fd0446705204a9")
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn child_derivation_matches_reference_vectors() {
        let key = master_key();
        // Captured from the original implementation; the hardened results were
        // also checked using an independent Python hashlib/hmac implementation.
        for (index, hardened, unhardened) in [
            (
                0,
                "28eaaeb25677c38fbbaa61adb0804efe1bddae420109702eca2dbd5dcaa8dffd",
                "25c9fe50c999c3d4fc57d3de21b6d7652dffb1070dbecc22537ce5c90d0d3fc8",
            ),
            (
                1,
                "323790b081ef1806d016becbedec850f7255f5934164d61d78cba91fbf6d9061",
                "6c28182d97ff786cbc2bf06f35e1ea617ecd955cf8dfda745e791eccd0d00f7d",
            ),
            (
                12381,
                "29d1da83d3b06a053dd7253ad58d244e4a6d4a28b4103c330204c89ab3fd3ce6",
                "6d0f9c677eab862bffa48700d70c34e22256ee09e48296bf8af165b21ddae78b",
            ),
            (
                u32::MAX,
                "31ead887e6fef699a9dbff734377219389999d4a4ba43801137fd1dde0ec7759",
                "119e51f7453135611014325a01a6a96b6f1e5db28abb559b402739cb0c90c426",
            ),
        ] {
            assert_eq!(
                hex::encode(derive_path(&key, vec![index]).unwrap().to_bytes()),
                hardened
            );
            assert_eq!(
                hex::encode(
                    derive_path_unhardened(&key, vec![index])
                        .unwrap()
                        .to_bytes()
                ),
                unhardened
            );
        }
        assert_eq!(
            derive_path(&key, vec![]).unwrap().to_bytes(),
            key.to_bytes()
        );
        assert_eq!(
            derive_path_unhardened(&key, vec![]).unwrap().to_bytes(),
            key.to_bytes()
        );
    }

    #[test]
    fn standard_paths_match_reference_vectors() {
        let key = master_key();
        for (derived, expected) in [
            (
                master_sk_to_farmer_sk(&key),
                "0513b3945dc02ff4b9dd50037b756ec40bed9580bdd478292936da02be64b0a2",
            ),
            (
                master_sk_to_pool_sk(&key),
                "058a79bc8db1684cfab5e5a1749d6753596fd22ead31b1382d578be97f6dce07",
            ),
            (
                master_sk_to_wallet_sk(&key, 42),
                "67837f5fa391c6b58479077915e257106f9a5b6e88551d0a62cde3f92868c66b",
            ),
            (
                master_sk_to_wallet_sk_unhardened(&key, 42),
                "3b31619715241e9a20654acc84205e4465b43f58a9f8ae09a55fc7d254677e4b",
            ),
            (
                master_sk_to_local_sk(&key),
                "49a5040171e6f44dada8f1369d0dd0dd8592f4c0333482687102681450b265e5",
            ),
            (
                master_sk_to_backup_sk(&key),
                "298cf5b32335d2f3bf03b899aa781bbe7208455b638241322976e5c205741da9",
            ),
            (
                master_sk_to_singleton_owner_sk(&key, 42),
                "13684975470c20fc4f5f02bbe47ce934c5e94399ba66993afe840ae18670e596",
            ),
            (
                master_sk_to_pooling_authentication_sk(&key, 42, 7),
                "3a163dbf62a06388c814c7686cd17119728314ba9334a83bc9d493e0fadf8d31",
            ),
        ] {
            assert_eq!(hex::encode(derived.unwrap().to_bytes()), expected);
        }
    }
}

/// Recover the BIP39 seed without deriving a signature-scheme-specific key.
pub fn mnemonic_seed(mnemonic: &str) -> Result<Zeroizing<[u8; 64]>, Error> {
    let mnemonic = Mnemonic::from_str(mnemonic)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    Ok(Zeroizing::new(mnemonic.to_seed("")))
}

pub fn key_from_mnemonic_str(mnemonic: &str) -> Result<SecretKey, Error> {
    let mnemonic = Mnemonic::from_str(mnemonic)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    key_from_mnemonic(&mnemonic)
}

pub fn key_from_mnemonic(mnemonic: &Mnemonic) -> Result<SecretKey, Error> {
    let seed = Zeroizing::new(mnemonic.to_seed(""));
    SecretKey::key_gen_v3(seed.as_ref(), &[])
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))
}

pub fn random_key() -> Result<SecretKey, Error> {
    let mnemonic = Mnemonic::generate(bip39::WordCount::Words24)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    key_from_mnemonic(&mnemonic)
}

#[must_use]
pub fn fingerprint(key: &PublicKey) -> u32 {
    let mut int_buf = [0; size_of::<u32>()];
    int_buf.copy_from_slice(&hash_256(key.to_bytes())[0..size_of::<u32>()]);
    u32::from_be_bytes(int_buf)
}

pub fn encode_puzzle_hash(puzzle_hash: &Bytes32, prefix: &str) -> Result<String, Error> {
    let prefix = Hrp::parse(prefix).map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
    bech32::encode::<Bech32m>(prefix, &puzzle_hash.bytes())
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))
}

pub fn convert_address(input: &str, prefix: &str) -> Result<(Bytes32, String), Error> {
    let input = input.trim();
    let hexadecimal = input.strip_prefix("0x").unwrap_or(input);
    let hash = if hexadecimal.len() == 64
        && hexadecimal.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        Bytes32::parse(&hex::decode(hexadecimal).map_err(Error::other)?)?
    } else {
        let checked = bech32::primitives::decode::CheckedHrpstring::new::<Bech32m>(input).map_err(
            |error| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!("Enter a 64-character puzzle hash or a valid Bech32m address: {error}"),
                )
            },
        )?;
        let bytes: Vec<_> = checked.byte_iter().collect();
        if bytes.len() != 32 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "address must contain exactly 32 bytes",
            ));
        }
        Bytes32::parse(&bytes)?
    };
    Ok((hash, encode_puzzle_hash(&hash, prefix)?))
}

#[test]
fn address_conversion_validates_checksum_length_and_prefix() {
    let hash = Bytes32::from([17; 32]);
    let address = encode_puzzle_hash(&hash, "xch").unwrap();
    assert_eq!(
        convert_address(&address, "txch").unwrap(),
        (hash, encode_puzzle_hash(&hash, "txch").unwrap())
    );
    assert_eq!(
        convert_address(&hex::encode(hash.bytes()), "xch")
            .unwrap()
            .1,
        address
    );
    let legacy =
        bech32::encode::<bech32::Bech32>(Hrp::parse("xch").unwrap(), &hash.bytes()).unwrap();
    assert!(convert_address(&legacy, "xch").is_err());
    assert!(convert_address("1234", "xch").is_err());
    assert!(convert_address(&address, "bad prefix").is_err());
    let short = bech32::encode::<Bech32m>(Hrp::parse("xch").unwrap(), &[0; 31]).unwrap();
    assert!(convert_address(&short, "xch").is_err());
}

pub fn decode_puzzle_hash(address: &str) -> Result<Bytes32, Error> {
    let (_, data) = bech32::decode(address).map_err(|e| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Error Decoding address: ({address}): {e:?}"),
        )
    })?;
    Bytes32::parse(&data).map_err(|e| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("Error Decoding address: ({address}): {e:?}"),
        )
    })
}
pub fn get_address(key: &SecretKey, index: u32, prefix: &str) -> Result<String, Error> {
    let wallet_sk = master_sk_to_wallet_sk(key, index)?;
    let address_hex = puzzle_hash_for_pk(wallet_sk.sk_to_pk().to_bytes().into())?;
    encode_puzzle_hash(&address_hex, prefix)
}

pub fn parse_payout_address(s: &str) -> Result<String, Error> {
    if let Ok(puzzle_hash) = decode_puzzle_hash(s) {
        return Ok(hex::encode(puzzle_hash));
    }
    let clean_hex = prep_hex_str(s);
    if clean_hex.len() == 64 {
        //Should be a pointless conversion, validates the string is hex
        let decoded = hex::decode(&clean_hex).map_err(|e| {
            Error::new(
                ErrorKind::InvalidInput,
                format!("Error Parsing Payout Address({s}): {e:?}"),
            )
        })?;
        Ok(hex::encode(decoded))
    } else {
        Err(Error::new(
            ErrorKind::InvalidInput,
            "String does not appear to be a valid payout address or puzzle hash",
        ))
    }
}

#[cfg(test)]
mod payout_tests {
    use super::*;

    #[test]
    fn payout_addresses_accept_chia_and_custom_prefixes() {
        let puzzle_hash = Bytes32::from([37; 32]);
        let expected = hex::encode(puzzle_hash);
        for prefix in ["xch", "txch", "dgx", "custom"] {
            let address = encode_puzzle_hash(&puzzle_hash, prefix).unwrap();
            assert_eq!(parse_payout_address(&address).unwrap(), expected);
        }
        assert_eq!(parse_payout_address(&expected).unwrap(), expected);
        assert_eq!(
            parse_payout_address(&format!("0x{expected}")).unwrap(),
            expected
        );
    }

    #[test]
    fn payout_addresses_reject_invalid_checksums_and_lengths() {
        let address = encode_puzzle_hash(&Bytes32::from([37; 32]), "dgx").unwrap();
        let mut invalid = address.into_bytes();
        let last = invalid.last_mut().unwrap();
        *last = if *last == b'q' { b'p' } else { b'q' };
        assert!(parse_payout_address(std::str::from_utf8(&invalid).unwrap()).is_err());
        for invalid in ["dgx1", "", "1234", &"z".repeat(64)] {
            assert!(parse_payout_address(invalid).is_err());
        }
    }
}

#[cfg(test)]
mod mnemonic_tests {
    use super::{key_from_mnemonic, key_from_mnemonic_str};
    use bip39::Mnemonic;
    use blst::min_pk::SecretKey;

    #[test]
    fn zeroized_seed_handling_preserves_key_derivation() {
        let phrase = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
        let mnemonic = phrase.parse::<Mnemonic>().unwrap();
        let expected = SecretKey::key_gen_v3(&mnemonic.to_seed(""), &[]).unwrap();
        assert_eq!(
            key_from_mnemonic(&mnemonic).unwrap().to_bytes(),
            expected.to_bytes()
        );
        assert_eq!(
            key_from_mnemonic_str(phrase).unwrap().to_bytes(),
            expected.to_bytes()
        );
    }

    #[test]
    fn mnemonic_objects_are_zeroized_on_drop() {
        fn requires_zeroize_on_drop<Secret: zeroize::ZeroizeOnDrop>() {}
        requires_zeroize_on_drop::<Mnemonic>();
    }
}
