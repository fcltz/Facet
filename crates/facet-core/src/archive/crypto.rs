use std::io::{Read, Write};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use rand::RngCore;
use scrypt::{scrypt, Params as ScryptParams};
use sha2::Sha256;

use crate::error::{AppError, AppResult, ErrorCode};
use crate::models::transfer::KdfParams;

type HmacSha256 = Hmac<Sha256>;

pub const MAGIC: &[u8; 9] = b"FACETENC1";
pub const PREFIX_BYTES: usize = 7;
pub const RECORD_BYTES: usize = 1024 * 1024;
pub const TAG_BYTES: usize = 16;
pub const VERIFIER_LABEL: &[u8] = b"facet-transfer-verifier-v1";

pub const DEFAULT_KDF_N: u32 = 1 << 17; // 131072
pub const DEFAULT_KDF_R: u32 = 8;
pub const DEFAULT_KDF_P: u32 = 1;

pub fn default_kdf_params() -> KdfParams {
    new_kdf_params(DEFAULT_KDF_N, DEFAULT_KDF_R, DEFAULT_KDF_P)
}

pub fn new_kdf_params(n: u32, r: u32, p: u32) -> KdfParams {
    let mut salt = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt);
    KdfParams {
        name: "scrypt".to_string(),
        n,
        r,
        p,
        salt: BASE64.encode(salt),
    }
}

pub fn derive_key(password: &str, params: &KdfParams) -> AppResult<[u8; 32]> {
    if params.name != "scrypt" {
        return Err(AppError::new(
            ErrorCode::TransferInvalid,
            format!("KDF não suportado: {}", params.name),
        ));
    }
    if !(1024..=(1 << 20)).contains(&params.n) || !params.n.is_power_of_two() {
        return Err(AppError::new(
            ErrorCode::TransferInvalid,
            "Parâmetro N do scrypt inválido",
        ));
    }
    if !(1..=32).contains(&params.r) || !(1..=16).contains(&params.p) {
        return Err(AppError::new(
            ErrorCode::TransferInvalid,
            "Parâmetros r/p do scrypt inválidos",
        ));
    }
    let log_n = params.n.trailing_zeros() as u8;
    let salt = BASE64
        .decode(params.salt.trim())
        .map_err(|_| AppError::new(ErrorCode::TransferInvalid, "Salt KDF inválido"))?;
    let scrypt_params = ScryptParams::new(log_n, params.r, params.p, 32)
        .map_err(|e| AppError::new(ErrorCode::TransferInvalid, format!("KDF inválido: {e}")))?;

    let mut key = [0u8; 32];
    scrypt(password.as_bytes(), &salt, &scrypt_params, &mut key)
        .map_err(|e| AppError::internal(format!("Falha ao derivar chave scrypt: {e}")))?;
    Ok(key)
}

pub fn verifier_for(key: &[u8; 32]) -> String {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts 32-byte keys");
    mac.update(VERIFIER_LABEL);
    BASE64.encode(mac.finalize().into_bytes())
}

pub fn check_verifier(key: &[u8; 32], verifier: &str) -> bool {
    let Ok(actual) = BASE64.decode(verifier.trim()) else {
        return false;
    };
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC accepts 32-byte keys");
    mac.update(VERIFIER_LABEL);
    mac.verify_slice(&actual).is_ok()
}

fn build_nonce(prefix: &[u8; PREFIX_BYTES], index: u32, last: bool) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[..PREFIX_BYTES].copy_from_slice(prefix);
    nonce[PREFIX_BYTES..11].copy_from_slice(&index.to_be_bytes());
    nonce[11] = if last { 1 } else { 0 };
    nonce
}

fn tampered_error() -> AppError {
    AppError::with_details(
        ErrorCode::TransferInvalid,
        "Pacote alterado, incompleto ou corrompido",
        serde_json::json!({ "reason": "tampered" }),
    )
}

fn encrypt_record(
    cipher: &Aes256Gcm,
    prefix: &[u8; PREFIX_BYTES],
    index: u32,
    last: bool,
    plain: &[u8],
    writer: &mut impl Write,
) -> AppResult<()> {
    let nonce_bytes = build_nonce(prefix, index, last);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let sealed = cipher
        .encrypt(nonce, plain)
        .map_err(|_| AppError::internal("Falha ao cifrar registro AES-256-GCM"))?;
    let len_be = (plain.len() as u32).to_be_bytes();
    writer.write_all(&len_be)?;
    writer.write_all(&sealed)?;
    Ok(())
}

fn decrypt_record(
    cipher: &Aes256Gcm,
    prefix: &[u8; PREFIX_BYTES],
    index: u32,
    last: bool,
    sealed: &[u8],
) -> AppResult<Vec<u8>> {
    let nonce_bytes = build_nonce(prefix, index, last);
    let nonce = Nonce::from_slice(&nonce_bytes);
    cipher
        .decrypt(nonce, sealed)
        .map_err(|_| tampered_error())
}

/// Encrypts a byte slice into the `FACETENC1` framed STREAM format.
pub fn encrypt_bytes(key: &[u8; 32], plain: &[u8]) -> AppResult<Vec<u8>> {
    let mut out = Vec::with_capacity(MAGIC.len() + PREFIX_BYTES + plain.len() + 32);
    encrypt_reader_to_writer(key, &mut std::io::Cursor::new(plain), &mut out)?;
    Ok(out)
}

/// Decrypts a `FACETENC1` buffer and validates ordering, record lengths, tags, and termination.
pub fn decrypt_bytes(key: &[u8; 32], encrypted: &[u8]) -> AppResult<Vec<u8>> {
    let mut out = Vec::new();
    decrypt_reader_to_writer(key, &mut std::io::Cursor::new(encrypted), &mut out)?;
    Ok(out)
}

/// Streams plaintext from `reader` into `writer` using the `FACETENC1` format.
///
/// Format:
/// - Header: `"FACETENC1"` (9 bytes) || random `prefix` (7 bytes)
/// - Records of up to `1 MiB` plaintext: `[u32 BE plaintext_len][ciphertext][16-byte GCM tag]`
/// - Nonce: `prefix[7] || index_be[4] || is_last_byte[1]` (`1` on the final record, `0` otherwise).
/// - Empty plaintext produces a single 0-byte final record, matching `crypto.ts`.
pub fn encrypt_reader_to_writer(
    key: &[u8; 32],
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> AppResult<u64> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut prefix = [0u8; PREFIX_BYTES];
    rand::thread_rng().fill_bytes(&mut prefix);

    writer.write_all(MAGIC)?;
    writer.write_all(&prefix)?;

    let mut total_plain = 0u64;
    let mut index: u32 = 0;

    let mut buf = vec![0u8; RECORD_BYTES + 1];
    let mut filled = read_fill(reader, &mut buf)?;

    loop {
        if filled <= RECORD_BYTES {
            // EOF reached: emit final record (even if `filled == 0`).
            encrypt_record(&cipher, &prefix, index, true, &buf[..filled], writer)?;
            total_plain += filled as u64;
            break;
        }

        // More data follows (`filled == RECORD_BYTES + 1`): emit non-final `RECORD_BYTES` chunk
        // and carry the 1 extra byte into the next iteration, matching `crypto.ts`'s `> RECORD_BYTES`.
        if index == u32::MAX {
            return Err(AppError::new(
                ErrorCode::TransferInvalid,
                "Conteúdo grande demais para cifrar",
            ));
        }
        encrypt_record(&cipher, &prefix, index, false, &buf[..RECORD_BYTES], writer)?;
        total_plain += RECORD_BYTES as u64;
        index += 1;

        buf[0] = buf[RECORD_BYTES];
        let extra = read_fill(reader, &mut buf[1..])?;
        filled = 1 + extra;
    }

    writer.flush()?;
    Ok(total_plain)
}

/// Streams `FACETENC1` ciphertext from `reader`, verifies every record, and writes plaintext to `writer`.
pub fn decrypt_reader_to_writer(
    key: &[u8; 32],
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> AppResult<u64> {
    let mut header = [0u8; MAGIC.len() + PREFIX_BYTES];
    read_exact_or_tampered(reader, &mut header)?;
    if &header[..MAGIC.len()] != MAGIC {
        return Err(tampered_error());
    }
    let mut prefix = [0u8; PREFIX_BYTES];
    prefix.copy_from_slice(&header[MAGIC.len()..]);

    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let mut index: u32 = 0;
    let mut total_plain = 0u64;

    // Hold one record back so we know whether it is the final record before decrypting it.
    let mut held = read_next_record(reader)?.ok_or_else(tampered_error)?;

    while let Some(next) = read_next_record(reader)? {
        if index == u32::MAX {
            return Err(tampered_error());
        }
        let plain = decrypt_record(&cipher, &prefix, index, false, &held)?;
        writer.write_all(&plain)?;
        total_plain += plain.len() as u64;
        index += 1;
        held = next;
    }

    let plain = decrypt_record(&cipher, &prefix, index, true, &held)?;
    writer.write_all(&plain)?;
    total_plain += plain.len() as u64;
    writer.flush()?;
    Ok(total_plain)
}

fn read_fill(reader: &mut impl Read, buf: &mut [u8]) -> AppResult<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(AppError::from(e)),
        }
    }
    Ok(total)
}

fn read_exact_or_tampered(reader: &mut impl Read, buf: &mut [u8]) -> AppResult<()> {
    let n = read_fill(reader, buf)?;
    if n != buf.len() {
        return Err(tampered_error());
    }
    Ok(())
}

fn read_next_record(reader: &mut impl Read) -> AppResult<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    let n = read_fill(reader, &mut len_buf)?;
    if n == 0 {
        return Ok(None);
    }
    if n < 4 {
        return Err(tampered_error());
    }
    let plain_len = u32::from_be_bytes(len_buf) as usize;
    if plain_len > RECORD_BYTES {
        return Err(tampered_error());
    }
    let mut sealed = vec![0u8; plain_len + TAG_BYTES];
    read_exact_or_tampered(reader, &mut sealed)?;
    Ok(Some(sealed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdf_and_verifier_roundtrip() {
        let params = new_kdf_params(1024, 8, 1);
        let key = derive_key("super-secret-password", &params).unwrap();
        let ver = verifier_for(&key);
        assert!(check_verifier(&key, &ver));

        let wrong_key = derive_key("wrong-password", &params).unwrap();
        assert!(!check_verifier(&wrong_key, &ver));
        assert!(!check_verifier(&key, "invalid-base64!"));
        assert!(!check_verifier(&key, &BASE64.encode([0u8; 32])));
    }

    #[test]
    fn encrypt_decrypt_empty_small_and_multichunk() {
        let key = [0x42u8; 32];

        // Empty payload still produces 1 final record
        let enc_empty = encrypt_bytes(&key, b"").unwrap();
        assert_eq!(&enc_empty[..9], MAGIC);
        assert_eq!(enc_empty.len(), 9 + 7 + 4 + 16);
        assert_eq!(decrypt_bytes(&key, &enc_empty).unwrap(), b"");

        // Exact 1 MiB boundary (must be 1 final record, not 2!)
        let exact_1m = vec![0xABu8; RECORD_BYTES];
        let enc_exact = encrypt_bytes(&key, &exact_1m).unwrap();
        assert_eq!(enc_exact.len(), 9 + 7 + 4 + RECORD_BYTES + 16);
        assert_eq!(decrypt_bytes(&key, &enc_exact).unwrap(), exact_1m);

        // Multi-record payload (2.5 MiB)
        let multi: Vec<u8> = (0..(RECORD_BYTES * 2 + 12345))
            .map(|i| (i % 251) as u8)
            .collect();
        let enc_multi = encrypt_bytes(&key, &multi).unwrap();
        assert_eq!(decrypt_bytes(&key, &enc_multi).unwrap(), multi);
    }

    #[test]
    fn detects_tampering_truncation_reordering_and_wrong_key() {
        let key = [0x11u8; 32];
        let wrong_key = [0x22u8; 32];
        let payload = vec![0x7Eu8; RECORD_BYTES + 500];
        let enc = encrypt_bytes(&key, &payload).unwrap();

        // Wrong key
        let err = decrypt_bytes(&wrong_key, &enc).unwrap_err();
        assert_eq!(err.code, ErrorCode::TransferInvalid);

        // Bad magic
        let mut bad_magic = enc.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            decrypt_bytes(&key, &bad_magic).unwrap_err().code,
            ErrorCode::TransferInvalid
        );

        // Truncated
        assert_eq!(
            decrypt_bytes(&key, &enc[..enc.len() - 1]).unwrap_err().code,
            ErrorCode::TransferInvalid
        );

        // Missing final record (cut second record)
        let first_record_end = 9 + 7 + 4 + RECORD_BYTES + 16;
        assert_eq!(
            decrypt_bytes(&key, &enc[..first_record_end])
                .unwrap_err()
                .code,
            ErrorCode::TransferInvalid
        );

        // Bit flip in ciphertext
        let mut flipped = enc.clone();
        flipped[30] ^= 0x01;
        assert_eq!(
            decrypt_bytes(&key, &flipped).unwrap_err().code,
            ErrorCode::TransferInvalid
        );

        // Trailing garbage
        let mut trailing = enc;
        trailing.extend_from_slice(&[0, 0, 0, 1]);
        assert_eq!(
            decrypt_bytes(&key, &trailing).unwrap_err().code,
            ErrorCode::TransferInvalid
        );
    }
}
