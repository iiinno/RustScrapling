//! Standard security handler (ISO 32000-2 §7.6.4) for PDFs that open with the
//! empty user password: RC4 and AES-128 (revisions 2–4) and AES-256
//! (revisions 5 and 6). Government PDFs are often encrypted only to restrict
//! editing or printing; any viewer opens them without asking for a password.

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use md5::{Digest, Md5};
use sha2::{Sha256, Sha384, Sha512};

/// Algorithm 2, step a: the padding that stands in for a short password.
const PASSWORD_PAD: [u8; 32] = [
    0x28, 0xBF, 0x4E, 0x5E, 0x4E, 0x75, 0x8A, 0x41, 0x64, 0x00, 0x4E, 0x56, 0xFF, 0xFA, 0x01, 0x08,
    0x2E, 0x2E, 0x00, 0xB6, 0xD0, 0x68, 0x3E, 0x80, 0x2F, 0x0C, 0xA9, 0xFE, 0x64, 0x53, 0x69, 0x7A,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cipher {
    Rc4,
    /// AES-CBC with the IV in the first 16 bytes; AES-128 or AES-256 by key length.
    Aes,
}

/// The `/Encrypt` dictionary entries the key derivation reads.
pub(super) struct StandardHandler<'a> {
    pub revision: i64,
    pub key_bits: usize,
    pub owner: &'a [u8],
    pub user: &'a [u8],
    pub user_key: Option<&'a [u8]>,
    pub permissions: i64,
    pub id0: &'a [u8],
    pub encrypt_metadata: bool,
}

/// The file key, when the empty user password opens the document.
pub(super) fn file_key(handler: &StandardHandler<'_>) -> Option<Vec<u8>> {
    match handler.revision {
        2..=4 => file_key_r4(handler),
        5 | 6 => file_key_r6(handler),
        _ => None,
    }
}

/// Algorithms 2 and 4/5 with the empty password.
fn file_key_r4(handler: &StandardHandler<'_>) -> Option<Vec<u8>> {
    let revision = handler.revision;
    let len = if revision == 2 {
        5
    } else {
        (handler.key_bits / 8).clamp(5, 16)
    };
    if handler.owner.len() < 32 || handler.user.len() < if revision == 2 { 32 } else { 16 } {
        return None;
    }
    let key = algorithm2(handler, len);

    let opens = if revision == 2 {
        rc4(&key, &PASSWORD_PAD) == handler.user[..32]
    } else {
        let mut md = Md5::new();
        md.update(PASSWORD_PAD);
        md.update(handler.id0);
        let mut check = md.finalize().to_vec();
        for round in 0..20u8 {
            let round_key: Vec<u8> = key.iter().map(|b| b ^ round).collect();
            check = rc4(&round_key, &check);
        }
        check[..16] == handler.user[..16]
    };
    opens.then_some(key)
}

/// Algorithm 2 with the empty password: the `len`-byte file key.
fn algorithm2(handler: &StandardHandler<'_>, len: usize) -> Vec<u8> {
    let mut md = Md5::new();
    md.update(PASSWORD_PAD);
    md.update(&handler.owner[..32]);
    md.update((handler.permissions as i32).to_le_bytes());
    md.update(handler.id0);
    if handler.revision >= 4 && !handler.encrypt_metadata {
        md.update([0xFF; 4]);
    }
    let mut hash = md.finalize().to_vec();
    if handler.revision >= 3 {
        for _ in 0..50 {
            hash = Md5::digest(&hash[..len]).to_vec();
        }
    }
    hash.truncate(len);
    hash
}

fn sha256(data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(data));
    out
}

/// Algorithms 2.A and 11 with the empty password: `/U` holds the password
/// hash, then an 8-byte validation salt and an 8-byte key salt.
fn file_key_r6(handler: &StandardHandler<'_>) -> Option<Vec<u8>> {
    let user = handler.user;
    let user_key = handler.user_key?;
    if user.len() < 48 || user_key.len() < 32 {
        return None;
    }
    let hash = |salt: &[u8]| -> [u8; 32] {
        if handler.revision == 5 {
            sha256(salt)
        } else {
            hash_r6(&[], salt)
        }
    };
    if hash(&user[32..40]) != user[..32] {
        return None;
    }
    let kek = hash(&user[40..48]);
    let mut key = user_key[..32].to_vec();
    cbc_decrypt(
        &Aes256::new(GenericArray::from_slice(&kek)),
        &[0; 16],
        &mut key,
    );
    Some(key)
}

/// Algorithm 2.B for the user password (no `/U` data mixed in). The loop
/// ends by round 288 at the latest: it stops once the last byte of `E`,
/// at most 255, is no more than the round number minus 32.
fn hash_r6(password: &[u8], salt: &[u8]) -> [u8; 32] {
    let mut k: Vec<u8> = [password, salt].concat();
    k = sha256(&k).to_vec();
    let mut round = 0usize;
    loop {
        let mut e = Vec::with_capacity(64 * (password.len() + k.len()));
        for _ in 0..64 {
            e.extend_from_slice(password);
            e.extend_from_slice(&k);
        }
        cbc_encrypt(
            &Aes128::new(GenericArray::from_slice(&k[..16])),
            &k[16..32],
            &mut e,
        );
        let sum: u32 = e[..16].iter().map(|&b| u32::from(b)).sum();
        k = match sum % 3 {
            0 => Sha256::digest(&e).to_vec(),
            1 => Sha384::digest(&e).to_vec(),
            _ => Sha512::digest(&e).to_vec(),
        };
        round += 1;
        let last = usize::from(e[e.len() - 1]);
        if round >= 64 && last + 32 <= round {
            break;
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&k[..32]);
    out
}

/// Algorithm 1: revisions 5 and 6 use the file key itself.
pub(super) fn object_key(
    file_key: &[u8],
    revision: i64,
    cipher: Cipher,
    num: u32,
    gen: u16,
) -> Vec<u8> {
    if revision >= 5 {
        return file_key.to_vec();
    }
    let mut md = Md5::new();
    md.update(file_key);
    md.update(&num.to_le_bytes()[..3]);
    md.update(gen.to_le_bytes());
    if cipher == Cipher::Aes {
        md.update(b"sAlT");
    }
    let hash = md.finalize();
    hash[..(file_key.len() + 5).min(16)].to_vec()
}

pub(super) fn decrypt(cipher: Cipher, key: &[u8], data: &[u8]) -> Vec<u8> {
    match cipher {
        Cipher::Rc4 => rc4(key, data),
        Cipher::Aes => aes_cbc_decrypt(key, data),
    }
}

fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    if key.is_empty() {
        return data.to_vec();
    }
    let mut s: [u8; 256] = std::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, usize::from(j));
    }
    let (mut i, mut j) = (0u8, 0u8);
    data.iter()
        .map(|&byte| {
            i = i.wrapping_add(1);
            j = j.wrapping_add(s[usize::from(i)]);
            s.swap(usize::from(i), usize::from(j));
            byte ^ s[usize::from(s[usize::from(i)].wrapping_add(s[usize::from(j)]))]
        })
        .collect()
}

/// The first 16 bytes are the IV; a valid PKCS#7 padding is removed. Data
/// too short for an IV decrypts to nothing, and a trailing partial block is
/// dropped.
fn aes_cbc_decrypt(key: &[u8], data: &[u8]) -> Vec<u8> {
    if data.len() < 16 {
        return Vec::new();
    }
    let (iv, body) = data.split_at(16);
    let mut out = body[..body.len() / 16 * 16].to_vec();
    match key.len() {
        16 => cbc_decrypt(&Aes128::new(GenericArray::from_slice(key)), iv, &mut out),
        32 => cbc_decrypt(&Aes256::new(GenericArray::from_slice(key)), iv, &mut out),
        _ => return Vec::new(),
    }
    if let Some(&pad) = out.last() {
        let pad = usize::from(pad);
        if (1..=16).contains(&pad)
            && pad <= out.len()
            && out[out.len() - pad..]
                .iter()
                .all(|&b| usize::from(b) == pad)
        {
            out.truncate(out.len() - pad);
        }
    }
    out
}

fn cbc_decrypt<C: BlockDecrypt>(cipher: &C, iv: &[u8], buf: &mut [u8]) {
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&iv[..16]);
    for block in buf.chunks_exact_mut(16) {
        let mut stored = [0u8; 16];
        stored.copy_from_slice(block);
        cipher.decrypt_block(GenericArray::from_mut_slice(block));
        for (byte, p) in block.iter_mut().zip(prev) {
            *byte ^= p;
        }
        prev = stored;
    }
}

fn cbc_encrypt<C: BlockEncrypt>(cipher: &C, iv: &[u8], buf: &mut [u8]) {
    let mut prev = [0u8; 16];
    prev.copy_from_slice(&iv[..16]);
    for block in buf.chunks_exact_mut(16) {
        for (byte, p) in block.iter_mut().zip(prev) {
            *byte ^= p;
        }
        cipher.encrypt_block(GenericArray::from_mut_slice(block));
        prev.copy_from_slice(block);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Inverse of [`decrypt`] for building fixtures: RC4 is its own inverse;
    /// AES pads with PKCS#7 behind the given IV.
    pub(in crate::pdf) fn encrypt(
        cipher: Cipher,
        key: &[u8],
        iv: [u8; 16],
        data: &[u8],
    ) -> Vec<u8> {
        match cipher {
            Cipher::Rc4 => rc4(key, data),
            Cipher::Aes => {
                let pad = 16 - data.len() % 16;
                let mut buf = data.to_vec();
                buf.extend(std::iter::repeat_n(pad as u8, pad));
                match key.len() {
                    16 => cbc_encrypt(&Aes128::new(GenericArray::from_slice(key)), &iv, &mut buf),
                    _ => cbc_encrypt(&Aes256::new(GenericArray::from_slice(key)), &iv, &mut buf),
                }
                let mut out = iv.to_vec();
                out.extend(buf);
                out
            }
        }
    }

    /// The file key revisions 2–4 derive from these `/Encrypt` entries.
    pub(in crate::pdf) fn key_r4(handler: &StandardHandler<'_>) -> Vec<u8> {
        algorithm2(handler, handler.key_bits / 8)
    }

    /// `/U` for revision 3 or 4 that the empty password opens.
    pub(in crate::pdf) fn user_entry_r4(key: &[u8], id0: &[u8]) -> Vec<u8> {
        let mut md = Md5::new();
        md.update(PASSWORD_PAD);
        md.update(id0);
        let mut check = md.finalize().to_vec();
        for round in 0..20u8 {
            let round_key: Vec<u8> = key.iter().map(|b| b ^ round).collect();
            check = rc4(&round_key, &check);
        }
        check.resize(32, 0);
        check
    }

    /// `/U` and `/UE` for revision 6 that the empty password opens.
    pub(in crate::pdf) fn user_entries_r6(file_key: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
        let (validation_salt, key_salt) = (*b"vsaltvsa", *b"ksaltksa");
        let mut user = hash_r6(&[], &validation_salt).to_vec();
        user.extend(validation_salt);
        user.extend(key_salt);
        let kek = hash_r6(&[], &key_salt);
        let mut user_key = file_key.to_vec();
        cbc_encrypt(
            &Aes256::new(GenericArray::from_slice(&kek)),
            &[0; 16],
            &mut user_key,
        );
        (user, user_key)
    }

    #[test]
    fn rc4_matches_a_published_vector() {
        // RFC 6229 is for longer keys; this is the classic "Key"/"Plaintext" vector.
        assert_eq!(
            rc4(b"Key", b"Plaintext"),
            [0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]
        );
    }

    #[test]
    fn aes_round_trips_and_strips_padding() {
        for key in [&[7u8; 16][..], &[9u8; 32][..]] {
            let sealed = encrypt(Cipher::Aes, key, [3; 16], b"hello, encrypted pdf");
            assert_eq!(aes_cbc_decrypt(key, &sealed), b"hello, encrypted pdf");
        }
        assert!(aes_cbc_decrypt(&[0; 16], b"short").is_empty());
    }
}
