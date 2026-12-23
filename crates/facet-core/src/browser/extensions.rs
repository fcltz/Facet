use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use chrono::Utc;
use rand::RngCore;
use reqwest::redirect::Policy;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

use crate::constants::{FACET_EXTENSION_ID, LIMITS, PREVIEW_ENGINE_MAJOR};
use crate::db::extensions::{ExtensionConfigWrite, ExtensionPackage, ExtensionRow};
use crate::db::{Database, ExtensionRepository, ProfileRepository, SessionRepository};
use crate::error::{AppError, AppErrorPayload, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::extension::{
    ExtensionConfigMode, ExtensionSource, ExtensionStorageArea,
};
use crate::models::profile::{Profile, ProfileScope};
use crate::models::settings::AppSettings;

use super::cdp::CdpClient;

const ID_ALPHABET: &[u8; 16] = b"abcdefghijklmnop";
const CRX_MAGIC: &[u8; 4] = b"Cr24";
const CRX3_SIGNED_PREFIX: &[u8] = b"CRX3 SignedData\x00";
const ZIP_LOCAL_MAGIC: [u8; 4] = [0x50, 0x4b, 0x03, 0x04];

pub const DEFAULT_WEBSTORE_URL: &str = "https://clients2.google.com/service/update2/crx";
const ALLOWED_WEBSTORE_SUFFIXES: &[&str] = &["google.com", "googleusercontent.com", "gvt1.com"];

fn ext_invalid(message: impl Into<String>, reason: &str) -> AppError {
    AppError::with_details(
        ErrorCode::ExtensionInvalid,
        message,
        json!({ "reason": reason }),
    )
}

fn ext_download_failed(message: impl Into<String>, reason: &str) -> AppError {
    AppError::with_details(
        ErrorCode::ExtensionDownloadFailed,
        message,
        json!({ "reason": reason }),
    )
}

fn ext_config_failed(message: impl Into<String>) -> AppError {
    AppError::new(ErrorCode::ExtensionConfigFailed, message)
}

pub fn is_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Converts the first 16 bytes of a digest into Chrome's 32-letter `a..p` extension ID.
pub fn extension_id_from_digest(bytes: &[u8]) -> AppResult<String> {
    if bytes.len() < 16 {
        return Err(ext_invalid(
            "São necessários 16 bytes para o ID da extensão",
            "id",
        ));
    }
    let mut out = String::with_capacity(32);
    for &b in &bytes[..16] {
        out.push(ID_ALPHABET[(b >> 4) as usize] as char);
        out.push(ID_ALPHABET[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

/// Derives Chrome's 32-letter `a..p` extension ID from a SPKI DER public key.
pub fn extension_id_from_key(spki_der: &[u8]) -> AppResult<String> {
    let hash = Sha256::digest(spki_der);
    extension_id_from_digest(&hash)
}

pub fn extension_id_from_key_base64(key: &str) -> AppResult<String> {
    let der = B64
        .decode(key.trim())
        .map_err(|_| ext_invalid("Campo \"key\" inválido no manifest", "manifest"))?;
    extension_id_from_key(&der)
}

pub fn extension_id_from_path(directory: &Path) -> AppResult<String> {
    let s = directory.to_string_lossy();
    #[cfg(windows)]
    let bytes: Vec<u8> = {
        let mut chars: Vec<char> = s.chars().collect();
        if chars.len() >= 2 && chars[0].is_ascii_lowercase() && chars[1] == ':' {
            chars[0] = chars[0].to_ascii_uppercase();
        }
        let normalized: String = chars.into_iter().collect();
        normalized
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect()
    };
    #[cfg(not(windows))]
    let bytes: Vec<u8> = s.as_bytes().to_vec();

    let hash = Sha256::digest(&bytes);
    extension_id_from_digest(&hash)
}

// ============================================================================
// Pure-Rust RSA PKCS#1 v1.5 verification (SHA-256 & SHA-1) + SPKI DER parser
// ============================================================================

fn read_der_len(buf: &[u8], pos: &mut usize) -> Option<usize> {
    let first = *buf.get(*pos)?;
    *pos += 1;
    if first & 0x80 == 0 {
        return Some(first as usize);
    }
    let count = (first & 0x7f) as usize;
    if count == 0 || count > 4 || *pos + count > buf.len() {
        return None;
    }
    let mut len = 0usize;
    for &b in &buf[*pos..*pos + count] {
        len = (len << 8) | (b as usize);
    }
    *pos += count;
    Some(len)
}

fn read_der_tlv<'a>(buf: &'a [u8], pos: &mut usize, expected_tag: u8) -> Option<&'a [u8]> {
    let tag = *buf.get(*pos)?;
    if tag != expected_tag {
        return None;
    }
    *pos += 1;
    let len = read_der_len(buf, pos)?;
    if *pos + len > buf.len() {
        return None;
    }
    let slice = &buf[*pos..*pos + len];
    *pos += len;
    Some(slice)
}

fn parse_spki_rsa(spki_der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut outer_pos = 0;
    let seq = read_der_tlv(spki_der, &mut outer_pos, 0x30)?;
    if outer_pos != spki_der.len() {
        return None;
    }
    let mut seq_pos = 0;
    let alg_seq = read_der_tlv(seq, &mut seq_pos, 0x30)?;
    // RSA encryption OID: 1.2.840.113549.1.1.1 -> 06 09 2a 86 48 86 f7 0d 01 01 01
    const RSA_OID: &[u8] = &[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
    if !alg_seq.starts_with(RSA_OID) {
        return None;
    }
    let bit_string = read_der_tlv(seq, &mut seq_pos, 0x03)?;
    if bit_string.is_empty() || bit_string[0] != 0 {
        return None;
    }
    let inner = &bit_string[1..];
    let mut inner_pos = 0;
    let rsa_seq = read_der_tlv(inner, &mut inner_pos, 0x30)?;
    let mut rsa_pos = 0;
    let n = read_der_tlv(rsa_seq, &mut rsa_pos, 0x02)?;
    let e = read_der_tlv(rsa_seq, &mut rsa_pos, 0x02)?;
    let n_trimmed = n.iter().position(|&b| b != 0).map(|i| &n[i..]).unwrap_or(&[]);
    let e_trimmed = e.iter().position(|&b| b != 0).map(|i| &e[i..]).unwrap_or(&[]);
    if n_trimmed.is_empty() || e_trimmed.is_empty() {
        return None;
    }
    Some((n_trimmed.to_vec(), e_trimmed.to_vec()))
}

fn valid_spki_der(spki_der: &[u8]) -> bool {
    // Accept RSA SPKI (parsed strictly) or valid general SPKI ASN.1 SEQUENCE(AlgorithmIdentifier, BIT STRING)
    if parse_spki_rsa(spki_der).is_some() {
        return true;
    }
    let mut pos = 0;
    let Some(seq) = read_der_tlv(spki_der, &mut pos, 0x30) else {
        return false;
    };
    if pos != spki_der.len() {
        return false;
    }
    let mut inner = 0;
    read_der_tlv(seq, &mut inner, 0x30).is_some()
        && read_der_tlv(seq, &mut inner, 0x03).is_some()
        && inner == seq.len()
}

/// Big-endian unsigned integer modular exponentiation `base^exp mod modulus` on `u32` limbs.
#[derive(Clone)]
struct BigUint {
    // Little-endian base 2^32 limbs
    limbs: Vec<u32>,
}

impl BigUint {
    fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity((bytes.len() + 3) / 4);
        let mut idx = bytes.len();
        while idx > 0 {
            let start = idx.saturating_sub(4);
            let mut val = 0u32;
            for &b in &bytes[start..idx] {
                val = (val << 8) | (b as u32);
            }
            limbs.push(val);
            idx = start;
        }
        let mut s = Self { limbs };
        s.trim();
        s
    }

    fn to_be_bytes_padded(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for (i, &limb) in self.limbs.iter().enumerate() {
            let bytes = limb.to_le_bytes();
            for j in 0..4 {
                let pos = i * 4 + j;
                if pos < len {
                    out[len - 1 - pos] = bytes[j];
                }
            }
        }
        out
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for (&a, &b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
            match a.cmp(&b) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    fn sub_in_place(&mut self, other: &Self) {
        let mut borrow: u64 = 0;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as u64;
            let b = other.limbs.get(i).copied().unwrap_or(0) as u64 + borrow;
            if a >= b {
                self.limbs[i] = (a - b) as u32;
                borrow = 0;
            } else {
                self.limbs[i] = ((1u64 << 32) + a - b) as u32;
                borrow = 1;
            }
        }
        self.trim();
    }

    fn shl1_add_bit(&mut self, bit: u32) {
        let mut carry = bit & 1;
        for limb in &mut self.limbs {
            let next_carry = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = next_carry;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
        self.trim();
    }

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self { limbs: Vec::new() };
        }
        let mut out = vec![0u32; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry: u64 = 0;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = (a as u64) * (b as u64) + (out[i + j] as u64) + carry;
                out[i + j] = prod as u32;
                carry = prod >> 32;
            }
            out[i + other.limbs.len()] = carry as u32;
        }
        let mut res = Self { limbs: out };
        res.trim();
        res
    }

    fn rem(&self, modulus: &Self) -> Self {
        if self.cmp_val(modulus) == std::cmp::Ordering::Less {
            return self.clone();
        }
        let mut r = Self { limbs: Vec::new() };
        for &limb in self.limbs.iter().rev() {
            for bit_idx in (0..32).rev() {
                let bit = (limb >> bit_idx) & 1;
                r.shl1_add_bit(bit);
                if r.cmp_val(modulus) != std::cmp::Ordering::Less {
                    r.sub_in_place(modulus);
                }
            }
        }
        r
    }

    fn mod_pow(base: &Self, exp: &[u8], modulus: &Self) -> Self {
        if modulus.is_zero() {
            return Self { limbs: Vec::new() };
        }
        let mut res = Self { limbs: vec![1] };
        let b = base.rem(modulus);
        for &byte in exp {
            for bit in (0..8).rev() {
                res = res.mul(&res).rem(modulus);
                if (byte >> bit) & 1 == 1 {
                    res = res.mul(&b).rem(modulus);
                }
            }
        }
        res
    }
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

enum HashAlg {
    Sha256,
    Sha1,
}

fn verify_rsa_pkcs1_v15(spki_der: &[u8], alg: HashAlg, data: &[u8], signature: &[u8]) -> bool {
    let Some((n_bytes, e_bytes)) = parse_spki_rsa(spki_der) else {
        return false;
    };
    let k = n_bytes.len();
    if signature.len() != k || k < 64 {
        return false;
    }
    let n = BigUint::from_be_bytes(&n_bytes);
    let s = BigUint::from_be_bytes(signature);
    if s.cmp_val(&n) != std::cmp::Ordering::Less {
        return false;
    }
    let em = BigUint::mod_pow(&s, &e_bytes, &n).to_be_bytes_padded(k);

    const DIGEST_INFO_SHA256: &[u8] = &[
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x05, 0x00, 0x04, 0x20,
    ];
    const DIGEST_INFO_SHA1: &[u8] = &[
        0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
    ];

    let mut t = Vec::new();
    match alg {
        HashAlg::Sha256 => {
            t.extend_from_slice(DIGEST_INFO_SHA256);
            t.extend_from_slice(&Sha256::digest(data));
        }
        HashAlg::Sha1 => {
            t.extend_from_slice(DIGEST_INFO_SHA1);
            t.extend_from_slice(&sha1_digest(data));
        }
    }

    if k < t.len() + 11 {
        return false;
    }
    let ps_len = k - t.len() - 3;
    if em[0] != 0x00 || em[1] != 0x01 {
        return false;
    }
    if !em[2..2 + ps_len].iter().all(|&b| b == 0xff) {
        return false;
    }
    if em[2 + ps_len] != 0x00 {
        return false;
    }
    &em[3 + ps_len..] == t.as_slice()
}

/// Generates a valid 2048-bit RSA SubjectPublicKeyInfo (DER) encoded as base64.
/// Used only to stabilize extension IDs in `manifest.json` when an unpacked ZIP/folder has no `key`.
pub fn generate_public_key_base64() -> String {
    let mut modulus = [0u8; 256];
    rand::thread_rng().fill_bytes(&mut modulus);
    modulus[0] |= 0x80; // ensure 2048-bit positive integer (high bit set; padded with 0x00 below)
    modulus[255] |= 0x01; // odd modulus

    // Inner RSAPublicKey SEQUENCE:
    // INTEGER (257 bytes: 0x00 + 256-byte modulus): 02 82 01 01 <00> <modulus>
    // INTEGER (65537): 02 03 01 00 01
    let mut rsa_pub = Vec::with_capacity(266);
    rsa_pub.extend_from_slice(&[0x30, 0x82, 0x01, 0x0a]); // SEQ len = 266 (4 + 257 + 5)
    rsa_pub.extend_from_slice(&[0x02, 0x82, 0x01, 0x01, 0x00]);
    rsa_pub.extend_from_slice(&modulus);
    rsa_pub.extend_from_slice(&[0x02, 0x03, 0x01, 0x00, 0x01]);

    // BIT STRING wrapping rsa_pub: 03 82 01 0f 00 <rsa_pub> (len = 1 + 270 = 271 = 0x010f)
    // AlgorithmIdentifier: 30 0d 06 09 2a 86 48 86 f7 0d 01 01 01 05 00 (15 bytes)
    // Outer SubjectPublicKeyInfo: 30 82 01 22 (15 + 275 = 290 = 0x0122)
    let mut spki = Vec::with_capacity(294);
    spki.extend_from_slice(&[0x30, 0x82, 0x01, 0x22]);
    spki.extend_from_slice(&[
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ]);
    spki.extend_from_slice(&[0x03, 0x82, 0x01, 0x0f, 0x00]);
    spki.extend_from_slice(&rsa_pub);

    B64.encode(&spki)
}

// ============================================================================
// CRX2 / CRX3 parsing
// ============================================================================

#[derive(Debug, Clone)]
pub struct CrxPackage {
    pub version: u32,
    pub zip: Vec<u8>,
    pub public_key: Vec<u8>,
    pub id: String,
}

pub fn is_crx(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == CRX_MAGIC
}

struct ProtoField<'a> {
    field: u64,
    bytes: Option<&'a [u8]>,
}

fn read_varint(buf: &[u8], start: usize) -> AppResult<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut pos = start;
    for _ in 0..10 {
        let byte = *buf
            .get(pos)
            .ok_or_else(|| ext_invalid("Cabeçalho CRX truncado", "crx"))?;
        pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
    }
    Err(ext_invalid("Cabeçalho CRX inválido", "crx"))
}

fn parse_proto<'a>(buf: &'a [u8]) -> AppResult<Vec<ProtoField<'a>>> {
    let mut fields = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let (key, after_key) = read_varint(buf, pos)?;
        pos = after_key;
        let field = key >> 3;
        let wire = key & 7;
        match wire {
            0 => {
                let (_, after_val) = read_varint(buf, pos)?;
                pos = after_val;
                fields.push(ProtoField { field, bytes: None });
            }
            2 => {
                let (len, after_len) = read_varint(buf, pos)?;
                let len_usize = usize::try_from(len)
                    .map_err(|_| ext_invalid("Cabeçalho CRX inválido", "crx"))?;
                if after_len + len_usize > buf.len() {
                    return Err(ext_invalid("Cabeçalho CRX truncado", "crx"));
                }
                fields.push(ProtoField {
                    field,
                    bytes: Some(&buf[after_len..after_len + len_usize]),
                });
                pos = after_len + len_usize;
            }
            1 => {
                pos = pos
                    .checked_add(8)
                    .filter(|&p| p <= buf.len())
                    .ok_or_else(|| ext_invalid("Cabeçalho CRX truncado", "crx"))?;
                fields.push(ProtoField { field, bytes: None });
            }
            5 => {
                pos = pos
                    .checked_add(4)
                    .filter(|&p| p <= buf.len())
                    .ok_or_else(|| ext_invalid("Cabeçalho CRX truncado", "crx"))?;
                fields.push(ProtoField { field, bytes: None });
            }
            _ => return Err(ext_invalid("Cabeçalho CRX com campo desconhecido", "crx")),
        }
    }
    Ok(fields)
}

pub fn parse_crx(buffer: &[u8]) -> AppResult<CrxPackage> {
    if !is_crx(buffer) {
        return Err(ext_invalid("O arquivo não é um CRX", "crx"));
    }
    if buffer.len() < 8 {
        return Err(ext_invalid("Arquivo CRX truncado", "crx"));
    }
    let version = u32::from_le_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]);
    match version {
        3 => parse_crx3(buffer),
        2 => parse_crx2(buffer),
        _ => Err(ext_invalid(
            format!("Versão de CRX não suportada: {version}"),
            "crx",
        )),
    }
}

fn check_zip_magic(zip: &[u8]) -> AppResult<&[u8]> {
    if zip.len() < 4 || zip[..4] != ZIP_LOCAL_MAGIC {
        return Err(ext_invalid("O CRX não contém um ZIP válido", "crx"));
    }
    Ok(zip)
}

fn parse_crx3(buffer: &[u8]) -> AppResult<CrxPackage> {
    if buffer.len() < 12 {
        return Err(ext_invalid("Arquivo CRX truncado", "crx"));
    }
    let header_size =
        u32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]) as usize;
    if header_size > buffer.len() - 12 {
        return Err(ext_invalid("Cabeçalho CRX maior que o arquivo", "crx"));
    }
    let header = parse_proto(&buffer[12..12 + header_size])?;
    let zip = check_zip_magic(&buffer[12 + header_size..])?;

    let signed_header = header
        .iter()
        .find_map(|f| (f.field == 10000).then_some(f.bytes).flatten())
        .ok_or_else(|| ext_invalid("CRX sem cabeçalho assinado", "crx"))?;

    let crx_id = parse_proto(signed_header)?
        .into_iter()
        .find_map(|f| (f.field == 1).then_some(f.bytes).flatten())
        .ok_or_else(|| ext_invalid("CRX sem ID", "crx"))?;

    if crx_id.len() != 16 {
        return Err(ext_invalid("CRX sem ID válido", "crx"));
    }
    let id = extension_id_from_digest(crx_id)?;

    let mut signed_data =
        Vec::with_capacity(CRX3_SIGNED_PREFIX.len() + 4 + signed_header.len() + zip.len());
    signed_data.extend_from_slice(CRX3_SIGNED_PREFIX);
    signed_data.extend_from_slice(&(signed_header.len() as u32).to_le_bytes());
    signed_data.extend_from_slice(signed_header);
    signed_data.extend_from_slice(zip);

    for proof in header
        .iter()
        .filter(|f| (f.field == 2 || f.field == 3) && f.bytes.is_some())
    {
        let parts = parse_proto(proof.bytes.unwrap())?;
        let key = parts
            .iter()
            .find_map(|p| (p.field == 1).then_some(p.bytes).flatten());
        let signature = parts
            .iter()
            .find_map(|p| (p.field == 2).then_some(p.bytes).flatten());
        let (Some(key), Some(signature)) = (key, signature) else {
            continue;
        };
        if extension_id_from_key(key)? != id {
            continue;
        }
        if proof.field == 2 {
            if !verify_rsa_pkcs1_v15(key, HashAlg::Sha256, &signed_data, signature) {
                return Err(ext_invalid(
                    "Assinatura do CRX não confere: o arquivo foi alterado ou está corrompido",
                    "crx",
                ));
            }
        } else if !valid_spki_der(key) || signature.is_empty() {
            return Err(ext_invalid("Chave pública ou assinatura ECDSA inválida no CRX", "crx"));
        }
        return Ok(CrxPackage {
            version: 3,
            zip: zip.to_vec(),
            public_key: key.to_vec(),
            id,
        });
    }

    Err(ext_invalid(
        "CRX sem a assinatura da chave do desenvolvedor",
        "crx",
    ))
}

fn parse_crx2(buffer: &[u8]) -> AppResult<CrxPackage> {
    if buffer.len() < 16 {
        return Err(ext_invalid("Arquivo CRX truncado", "crx"));
    }
    let key_len = u32::from_le_bytes([buffer[8], buffer[9], buffer[10], buffer[11]]) as usize;
    let sig_len = u32::from_le_bytes([buffer[12], buffer[13], buffer[14], buffer[15]]) as usize;
    let zip_offset = 16usize
        .checked_add(key_len)
        .and_then(|v| v.checked_add(sig_len))
        .ok_or_else(|| ext_invalid("Cabeçalho CRX inválido", "crx"))?;
    if zip_offset > buffer.len() {
        return Err(ext_invalid("Cabeçalho CRX maior que o arquivo", "crx"));
    }
    let key = &buffer[16..16 + key_len];
    let signature = &buffer[16 + key_len..zip_offset];
    let zip = check_zip_magic(&buffer[zip_offset..])?;

    if !verify_rsa_pkcs1_v15(key, HashAlg::Sha1, zip, signature) {
        return Err(ext_invalid(
            "Assinatura do CRX não confere: o arquivo foi alterado ou está corrompido",
            "crx",
        ));
    }

    Ok(CrxPackage {
        version: 2,
        zip: zip.to_vec(),
        public_key: key.to_vec(),
        id: extension_id_from_key(key)?,
    })
}

// ============================================================================
// ZIP unpacking with Zip-Slip & resource limits
// ============================================================================

#[derive(Debug, Clone, Copy)]
pub struct UnpackLimits {
    pub max_entries: usize,
    pub max_total_bytes: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct UnpackResult {
    pub files: usize,
    pub bytes: usize,
}

pub fn validate_entry_name(name: &str) -> AppResult<PathBuf> {
    if name.is_empty() || name.contains('\0') || name.contains('\\') {
        return Err(ext_invalid(
            format!("Nome de arquivo inválido no pacote: {name}"),
            "package",
        ));
    }
    let mut clean = PathBuf::new();
    for comp in Path::new(name).components() {
        match comp {
            Component::Normal(p) => clean.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ext_invalid(
                    format!("Caminho inválido no pacote (zip-slip): {name}"),
                    "package",
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(ext_invalid("Entrada vazia no pacote", "package"));
    }
    Ok(clean)
}

pub fn unpack_zip(
    zip_bytes: &[u8],
    target: &Path,
    limits: &UnpackLimits,
) -> AppResult<UnpackResult> {
    let cursor = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| ext_invalid(format!("ZIP inválido: {e}"), "package"))?;

    if archive.len() > limits.max_entries {
        return Err(ext_invalid("Pacote com arquivos demais", "tooLarge"));
    }

    let mut files = 0usize;
    let mut bytes = 0usize;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| ext_invalid(format!("ZIP inválido: {e}"), "package"))?;

        #[cfg(unix)]
        let is_symlink = entry
            .unix_mode()
            .map(|m| (m & 0o170000) == 0o120000)
            .unwrap_or(false);
        #[cfg(not(unix))]
        let is_symlink = false;

        if is_symlink {
            return Err(ext_invalid(
                "Links simbólicos não são aceitos em extensões",
                "package",
            ));
        }

        let raw_name = entry.name().to_string();
        if entry.is_dir() {
            let trimmed = raw_name.trim_end_matches('/');
            if !trimmed.is_empty() {
                let rel = validate_entry_name(trimmed)?;
                fs::create_dir_all(target.join(rel))?;
            }
            continue;
        }

        let rel = validate_entry_name(&raw_name)?;
        let out_path = target.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let mut out_file = File::create(&out_path)?;
        let mut buf = [0u8; 8192];
        loop {
            let n = entry
                .read(&mut buf)
                .map_err(|e| ext_invalid(format!("ZIP corrompido: {e}"), "package"))?;
            if n == 0 {
                break;
            }
            bytes = bytes.saturating_add(n);
            if bytes > limits.max_total_bytes {
                return Err(ext_invalid("Extensão grande demais", "tooLarge"));
            }
            out_file.write_all(&buf[..n])?;
        }
        out_file.flush()?;
        files += 1;
    }

    Ok(UnpackResult { files, bytes })
}

// ============================================================================
// Manifest parsing & service worker uniqueness
// ============================================================================

#[derive(Debug, Clone)]
pub struct ManifestInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    pub manifest_version: i64,
    pub permissions: Vec<String>,
    pub icon_path: Option<String>,
    pub key: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ReadManifest {
    pub raw: Map<String, Value>,
    pub info: ManifestInfo,
}

pub fn relaxed_json(text: &str) -> AppResult<Value> {
    let source = text.trim_start_matches('\u{FEFF}');
    if let Ok(v) = serde_json::from_str::<Value>(source) {
        return Ok(v);
    }

    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '"' {
            out.push(ch);
            i += 1;
            while i < chars.len() {
                let c = chars[i];
                out.push(c);
                i += 1;
                if c == '\\' && i < chars.len() {
                    out.push(chars[i]);
                    i += 1;
                } else if c == '"' {
                    break;
                }
            }
        } else if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 < chars.len() {
                i += 2;
            } else {
                i = chars.len();
            }
        } else if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] != '}' && chars[j] != ']' {
                out.push(',');
            }
            i += 1;
        } else {
            out.push(ch);
            i += 1;
        }
    }

    serde_json::from_str::<Value>(&out)
        .map_err(|_| ext_invalid("manifest.json não é um JSON válido", "manifest"))
}

pub fn find_manifest_root(directory: &Path) -> AppResult<PathBuf> {
    if directory.join("manifest.json").is_file() {
        return Ok(directory.to_path_buf());
    }
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "__MACOSX" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            candidates.push(entry.path());
        }
    }
    if candidates.len() == 1 && candidates[0].join("manifest.json").is_file() {
        return Ok(candidates.remove(0));
    }
    Err(ext_invalid(
        "manifest.json não encontrado no pacote",
        "manifest",
    ))
}

pub fn remove_reserved_entries(root: &Path) -> AppResult<Vec<String>> {
    let mut removed = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy().into_owned();
        if !name_str.starts_with('_') || name_str == "_locales" {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
        removed.push(name_str);
    }
    Ok(removed)
}

fn valid_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return false;
    }
    parts.iter().all(|part| {
        if part.is_empty() || part.len() > 5 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if part.len() > 1 && part.starts_with('0') {
            return false;
        }
        part.parse::<u32>().map(|n| n <= 65535).unwrap_or(false)
    })
}

fn messages_of(root: &Path, locale: &str) -> AppResult<HashMap<String, String>> {
    let file = root.join("_locales").join(locale).join("messages.json");
    let raw_str = fs::read_to_string(&file).map_err(|_| {
        ext_invalid(
            format!("Traduções inválidas ou ausentes em _locales/{locale}/messages.json"),
            "manifest",
        )
    })?;
    let parsed = relaxed_json(&raw_str)?;
    let mut messages = HashMap::new();
    if let Some(obj) = parsed.as_object() {
        for (k, v) in obj {
            if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
                messages.insert(k.to_ascii_lowercase(), msg.to_string());
            }
        }
    }
    Ok(messages)
}

fn localize(value: &str, messages: Option<&HashMap<String, String>>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("__MSG_") {
        out.push_str(&rest[..start]);
        let after_prefix = &rest[start + 6..];
        if let Some(end) = after_prefix.find("__") {
            let key = &after_prefix[..end];
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'@')
            {
                if let Some(map) = messages {
                    if let Some(val) = map.get(&key.to_ascii_lowercase()) {
                        out.push_str(val);
                    }
                }
                rest = &after_prefix[end + 2..];
                continue;
            }
        }
        out.push_str("__MSG_");
        rest = after_prefix;
    }
    out.push_str(rest);
    out
}

fn strings_from(val: Option<&Value>) -> Vec<String> {
    val.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn pick_icon(raw: &Map<String, Value>) -> Option<String> {
    let mut candidates: Vec<&Map<String, Value>> = Vec::new();
    if let Some(Value::Object(icons)) = raw.get("icons") {
        candidates.push(icons);
    }
    for action_key in ["action", "browser_action", "page_action"] {
        if let Some(Value::Object(action)) = raw.get(action_key) {
            if let Some(Value::String(s)) = action.get("default_icon") {
                return Some(s.clone());
            }
            if let Some(Value::Object(icons)) = action.get("default_icon") {
                candidates.push(icons);
            }
        }
    }
    for icons in candidates {
        let mut sizes: Vec<(i64, &str)> = icons
            .iter()
            .filter_map(|(size_str, file_val)| {
                let size = size_str.parse::<i64>().ok()?;
                let file = file_val.as_str()?;
                Some((size, file))
            })
            .collect();
        sizes.sort_by(|a, b| (a.0 - 48).abs().cmp(&(b.0 - 48).abs()).then_with(|| b.0.cmp(&a.0)));
        if let Some((_, file)) = sizes.first() {
            return Some((*file).to_string());
        }
    }
    None
}

pub fn read_manifest(root: &Path) -> AppResult<ReadManifest> {
    let raw_str = fs::read_to_string(root.join("manifest.json"))
        .map_err(|_| ext_invalid("manifest.json não encontrado", "manifest"))?;
    let val = relaxed_json(&raw_str)?;
    let raw = val
        .as_object()
        .cloned()
        .ok_or_else(|| ext_invalid("manifest.json não é um objeto JSON", "manifest"))?;

    let manifest_version = raw
        .get("manifest_version")
        .and_then(|v| v.as_i64())
        .filter(|&mv| mv == 2 || mv == 3)
        .ok_or_else(|| {
            ext_invalid(
                "manifest_version ausente ou não suportado (use 2 ou 3)",
                "manifest",
            )
        })?;

    if raw.contains_key("app") {
        return Err(ext_invalid(
            "Aplicativos do Chrome não são suportados, só extensões",
            "manifest",
        ));
    }
    if raw.contains_key("theme") {
        return Err(ext_invalid(
            "Temas não são suportados, só extensões",
            "manifest",
        ));
    }

    let has_locales = root.join("_locales").exists();
    let default_locale = raw.get("default_locale").and_then(|v| v.as_str());
    if has_locales && default_locale.is_none() {
        return Err(ext_invalid(
            "A extensão tem _locales, mas o manifest não define default_locale",
            "manifest",
        ));
    }
    if default_locale.is_some() && !has_locales {
        return Err(ext_invalid(
            "default_locale definido, mas a pasta _locales não existe",
            "manifest",
        ));
    }
    let messages = match default_locale {
        Some(loc) => Some(messages_of(root, loc)?),
        None => None,
    };

    let raw_name = raw.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let name = localize(raw_name, messages.as_ref()).trim().to_string();
    if name.is_empty() {
        return Err(ext_invalid("O manifest não tem nome", "manifest"));
    }

    let version = raw
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !valid_version(&version) {
        return Err(ext_invalid(
            format!("Versão inválida no manifest: \"{version}\""),
            "manifest",
        ));
    }

    let raw_desc = raw
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let description: String = localize(raw_desc, messages.as_ref())
        .trim()
        .chars()
        .take(500)
        .collect();

    let mut perm_seen = HashSet::new();
    let mut permissions = Vec::new();
    for p in strings_from(raw.get("permissions")).into_iter().chain(
        if manifest_version == 3 {
            strings_from(raw.get("host_permissions"))
        } else {
            Vec::new()
        },
    ) {
        if perm_seen.insert(p.clone()) {
            permissions.push(p);
        }
    }

    let key = if let Some(key_val) = raw.get("key") {
        let key_str = key_val
            .as_str()
            .ok_or_else(|| ext_invalid("Campo \"key\" inválido no manifest", "manifest"))?;
        let der = B64
            .decode(key_str.trim())
            .map_err(|_| ext_invalid("Campo \"key\" inválido no manifest", "manifest"))?;
        if !valid_spki_der(&der) {
            return Err(ext_invalid("Campo \"key\" inválido no manifest", "manifest"));
        }
        Some(key_str.to_string())
    } else {
        None
    };

    let name_clamped: String = name.chars().take(LIMITS.name_max).collect();
    Ok(ReadManifest {
        info: ManifestInfo {
            name: name_clamped,
            version,
            description,
            manifest_version,
            permissions,
            icon_path: pick_icon(&raw),
            key,
        },
        raw,
    })
}

pub fn write_manifest_key(root: &Path, raw: &Map<String, Value>, key: &str) -> AppResult<()> {
    if raw.get("key").and_then(|v| v.as_str()) == Some(key) {
        return Ok(());
    }
    let mut next = raw.clone();
    next.insert("key".to_string(), Value::String(key.to_string()));
    let file = root.join("manifest.json");
    let tmp = root.join("manifest.json.tmp");
    fs::write(&tmp, format!("{}\n", serde_json::to_string_pretty(&next)?))?;
    fs::rename(&tmp, &file)?;
    Ok(())
}

pub fn unique_service_worker(root: &Path, tag: &str) {
    let file = root.join("manifest.json");
    let Ok(raw_str) = fs::read_to_string(&file) else {
        return;
    };
    let Ok(mut raw) = serde_json::from_str::<Map<String, Value>>(&raw_str) else {
        return;
    };
    let Some(Value::Object(mut background)) = raw.get("background").cloned() else {
        return;
    };
    let Some(worker) = background
        .get("service_worker")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        return;
    };
    let relative = worker.trim_start_matches("./").trim_start_matches('/');
    let source = root.join(relative);
    let Ok(canon_root) = fs::canonicalize(root) else {
        return;
    };
    let Ok(canon_src) = fs::canonicalize(&source) else {
        return;
    };
    if !canon_src.starts_with(&canon_root) || !canon_src.is_file() {
        return;
    }
    if !tag
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return;
    }
    let rel_path = Path::new(relative);
    let stem = rel_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sw");
    let ext = rel_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("js");
    let new_file_name = format!("{stem}.facet-{tag}.{ext}");
    let renamed_rel = match rel_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(&new_file_name),
        _ => PathBuf::from(&new_file_name),
    };
    let renamed_str = renamed_rel.to_string_lossy().replace('\\', "/");
    if fs::copy(&source, root.join(&renamed_rel)).is_err() {
        return;
    }
    background.insert(
        "service_worker".to_string(),
        Value::String(renamed_str),
    );
    raw.insert("background".to_string(), Value::Object(background));
    let tmp = root.join("manifest.json.tmp");
    if let Ok(text) = serde_json::to_string_pretty(&raw) {
        if fs::write(&tmp, format!("{text}\n")).is_ok() {
            let _ = fs::rename(&tmp, &file);
        }
    }
}

pub fn read_icon(root: &Path, icon_path: Option<&str>) -> Option<String> {
    let rel = icon_path?.trim_start_matches('/');
    let file = root.join(rel);
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_file = fs::canonicalize(&file).ok()?;
    if !canon_file.starts_with(&canon_root) {
        return None;
    }
    let mime = match canon_file
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => return None,
    };
    let meta = fs::symlink_metadata(&canon_file).ok()?;
    if !meta.is_file() || meta.len() as usize > LIMITS.extension_icon_max_bytes {
        return None;
    }
    let bytes = fs::read(&canon_file).ok()?;
    Some(format!("data:{mime};base64,{}", B64.encode(bytes)))
}

// ============================================================================
// ExtensionStore (extensions/<id>/<dirName>/)
// ============================================================================

#[derive(Debug, Clone, Copy)]
pub struct TreeInfo {
    pub files: usize,
    pub bytes: usize,
    pub longest: usize,
}

fn is_hex8(name: &str) -> bool {
    name.len() == 8
        && name
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn assert_real_directory(dir: &Path) -> AppResult<()> {
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(AppError::io(format!(
            "Pasta inválida ou link: {}",
            dir.display()
        )));
    }
    Ok(())
}

pub struct ExtensionStore {
    root: PathBuf,
    staging: PathBuf,
    pending: Mutex<HashSet<String>>,
    logger: Logger,
}

impl ExtensionStore {
    pub fn new(root: impl AsRef<Path>, logger: Logger) -> AppResult<Self> {
        let root = fs::canonicalize(root.as_ref()).unwrap_or_else(|_| root.as_ref().to_path_buf());
        let staging = root.join(".staging");
        fs::create_dir_all(&staging)?;
        assert_real_directory(&root)?;
        assert_real_directory(&staging)?;
        Ok(Self {
            root,
            staging,
            pending: Mutex::new(HashSet::new()),
            logger,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn create_staging(&self) -> AppResult<PathBuf> {
        let dir = self.staging.join(Uuid::new_v4().to_string());
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn discard_staging(&self, dir: &Path) {
        if dir.starts_with(&self.staging) {
            if let Err(err) = fs::remove_dir_all(dir) {
                if err.kind() != std::io::ErrorKind::NotFound {
                    self.logger
                        .warn(format!("Pasta temporária de extensão será apagada depois: {err}"));
                }
            }
        }
    }

    pub fn clean_staging(&self) -> AppResult<()> {
        for entry in fs::read_dir(&self.staging)? {
            let entry = entry?;
            self.discard_staging(&entry.path());
        }
        Ok(())
    }

    pub fn final_path_length(&self, id: &str, relative: usize) -> usize {
        self.root.join(id).join("xxxxxxxx").to_string_lossy().len() + 1 + relative
    }

    pub fn directory(&self, id: &str, dir_name: &str) -> AppResult<PathBuf> {
        if !is_extension_id(id) || !is_hex8(dir_name) {
            return Err(AppError::io(format!(
                "Pasta de extensão inválida: {id}/{dir_name}"
            )));
        }
        Ok(self.root.join(id).join(dir_name))
    }

    pub fn commit(&self, source: &Path, id: &str) -> AppResult<String> {
        if !is_extension_id(id) {
            return Err(AppError::io(format!("ID de extensão inválido: {id}")));
        }
        let parent = self.root.join(id);
        fs::create_dir_all(&parent)?;
        assert_real_directory(&parent)?;

        let mut dir_name;
        loop {
            let mut bytes = [0u8; 4];
            rand::thread_rng().fill_bytes(&mut bytes);
            dir_name = hex::encode(bytes);
            if !parent.join(&dir_name).exists() {
                break;
            }
        }

        let key = format!("{id}/{dir_name}");
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(key.clone());
        }

        unique_service_worker(source, &dir_name);
        if let Err(err) = fs::rename(source, parent.join(&dir_name)) {
            if let Ok(mut pending) = self.pending.lock() {
                pending.remove(&key);
            }
            return Err(AppError::io(format!(
                "Não foi possível mover a extensão para a pasta do app: {err}"
            )));
        }
        Ok(dir_name)
    }

    pub fn settle(&self, id: &str, dir_name: &str) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&format!("{id}/{dir_name}"));
        }
    }

    pub fn resolve_for_launch(&self, items: &[ExtensionRow]) -> AppResult<Vec<String>> {
        let mut missing = Vec::new();
        let mut dirs = Vec::with_capacity(items.len());
        for item in items {
            let dir = self.directory(&item.package.id, &item.package.dir_name)?;
            if !dir.join("manifest.json").is_file() {
                missing.push(item.package.name.clone());
            }
            dirs.push(dir.to_string_lossy().into_owned());
        }
        if !missing.is_empty() {
            return Err(AppError::with_details(
                ErrorCode::ExtensionUnavailable,
                format!(
                    "Arquivos de extensão não encontrados: {}. Reinstale ou remova do perfil.",
                    missing.join(", ")
                ),
                json!({ "reason": "missingFiles", "names": missing }),
            ));
        }
        if dirs.iter().any(|d| d.contains(',')) {
            return Err(AppError::with_details(
                ErrorCode::ExtensionUnavailable,
                "O caminho da pasta de extensões tem vírgula, que o navegador não aceita em --load-extension",
                json!({ "reason": "commaInPath" }),
            ));
        }
        Ok(dirs)
    }

    pub fn collect_garbage(&self, in_use: &HashSet<String>) -> usize {
        let mut removed = 0usize;
        let Ok(entries) = fs::read_dir(&self.root) else {
            return 0;
        };
        let pending_snapshot: HashSet<String> = self
            .pending
            .lock()
            .map(|p| p.clone())
            .unwrap_or_default();

        for entry in entries.flatten() {
            let id_name = entry.file_name();
            let id = id_name.to_string_lossy();
            if !is_extension_id(&id) {
                continue;
            }
            let parent = entry.path();
            if fs::symlink_metadata(&parent)
                .map(|m| !m.is_dir() || m.file_type().is_symlink())
                .unwrap_or(true)
            {
                continue;
            }
            if let Ok(children) = fs::read_dir(&parent) {
                for child in children.flatten() {
                    let dir_name = child.file_name();
                    let dir_str = dir_name.to_string_lossy();
                    let key = format!("{id}/{dir_str}");
                    if in_use.contains(&key) || pending_snapshot.contains(&key) {
                        continue;
                    }
                    if fs::remove_dir_all(child.path()).is_ok() {
                        removed += 1;
                    }
                }
            }
            if fs::read_dir(&parent)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
            {
                let _ = fs::remove_dir(&parent);
            }
        }
        removed
    }

    pub fn scan_tree(&self, directory: &Path) -> AppResult<TreeInfo> {
        let mut info = TreeInfo {
            files: 0,
            bytes: 0,
            longest: 0,
        };
        fn walk(current: &Path, relative: &str, info: &mut TreeInfo) -> AppResult<()> {
            for entry in fs::read_dir(current)? {
                let entry = entry?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                let child_rel = if relative.is_empty() {
                    name_str.into_owned()
                } else {
                    format!("{relative}/{name_str}")
                };
                info.longest = info.longest.max(child_rel.len());
                let meta = fs::symlink_metadata(entry.path())?;
                if meta.is_dir() {
                    walk(&entry.path(), &child_rel, info)?;
                } else if meta.is_file() {
                    info.files += 1;
                    info.bytes += meta.len() as usize;
                }
            }
            Ok(())
        }
        walk(directory, "", &mut info)?;
        Ok(info)
    }

    pub fn copy_folder(
        &self,
        source: &Path,
        target: &Path,
        limits: &UnpackLimits,
    ) -> AppResult<UnpackResult> {
        let root_meta = fs::symlink_metadata(source)?;
        if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
            return Err(ext_invalid(
                "Selecione uma pasta comum (não um atalho ou link)",
                "package",
            ));
        }

        let mut entries = 0usize;
        let mut bytes = 0usize;
        let mut files = 0usize;

        fn walk(
            current: &Path,
            relative: &str,
            target_root: &Path,
            limits: &UnpackLimits,
            entries: &mut usize,
            bytes: &mut usize,
            files: &mut usize,
        ) -> AppResult<()> {
            for entry in fs::read_dir(current)? {
                let entry = entry?;
                let name = entry.file_name();
                let name_str = name.to_string_lossy();
                if name_str == ".git" {
                    continue;
                }
                let child_rel = if relative.is_empty() {
                    name_str.into_owned()
                } else {
                    format!("{relative}/{name_str}")
                };
                let safe_rel = validate_entry_name(&child_rel)?;
                let target_path = target_root.join(safe_rel);
                let meta = fs::symlink_metadata(entry.path())?;
                if meta.file_type().is_symlink() {
                    return Err(ext_invalid(
                        format!("Links e atalhos não são aceitos: {child_rel}"),
                        "package",
                    ));
                }
                *entries += 1;
                if *entries > limits.max_entries {
                    return Err(ext_invalid("Pasta com arquivos demais", "tooLarge"));
                }
                if meta.is_dir() {
                    fs::create_dir_all(&target_path)?;
                    walk(
                        &entry.path(),
                        &child_rel,
                        target_root,
                        limits,
                        entries,
                        bytes,
                        files,
                    )?;
                } else if meta.is_file() {
                    *bytes += meta.len() as usize;
                    if *bytes > limits.max_total_bytes {
                        return Err(ext_invalid("Pasta grande demais", "tooLarge"));
                    }
                    if let Some(parent) = target_path.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::copy(entry.path(), &target_path)?;
                    *files += 1;
                }
            }
            Ok(())
        }

        walk(
            source,
            "",
            target,
            limits,
            &mut entries,
            &mut bytes,
            &mut files,
        )?;
        Ok(UnpackResult { files, bytes })
    }
}

// ============================================================================
// Chrome Web Store downloader
// ============================================================================

pub fn prod_version_from(product: Option<&str>) -> String {
    if let Some(p) = product {
        for token in p.split('/') {
            let ver: String = token
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if ver.split('.').count() == 4 {
                return ver;
            }
        }
    }
    format!("{PREVIEW_ENGINE_MAJOR}.0.0.0")
}

pub fn webstore_download_url(base: &str, id: &str, prod_version: &str) -> AppResult<Url> {
    let mut url = Url::parse(base)
        .map_err(|e| ext_download_failed(format!("URL da Web Store inválida: {e}"), "webStoreUrl"))?;
    url.query_pairs_mut()
        .append_pair("response", "redirect")
        .append_pair("prodversion", prod_version)
        .append_pair("acceptformat", "crx2,crx3")
        .append_pair("x", &format!("id={id}&uc"));
    Ok(url)
}

fn is_allowed_webstore_url(url: &Url, base: &Url) -> bool {
    if url.origin() == base.origin() {
        return true;
    }
    if url.scheme() != "https" {
        return false;
    }
    let Some(host) = url.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    ALLOWED_WEBSTORE_SUFFIXES
        .iter()
        .any(|suffix| host == *suffix || host.ends_with(&format!(".{suffix}")))
}

pub struct WebStoreClient {
    base_url: String,
    http: reqwest::Client,
    max_bytes: usize,
}

impl WebStoreClient {
    pub fn new(base_url: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(180))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base_url.unwrap_or_else(|| DEFAULT_WEBSTORE_URL.to_string()),
            http,
            max_bytes: LIMITS.extension_archive_max_bytes,
        }
    }

    pub async fn download(&self, id: &str, prod_version: &str) -> AppResult<Vec<u8>> {
        let base = Url::parse(&self.base_url).map_err(|e| {
            ext_download_failed(format!("URL da Web Store inválida: {e}"), "webStoreUrl")
        })?;
        let mut url = webstore_download_url(&self.base_url, id, prod_version)?;

        for _hop in 0..=5 {
            if !is_allowed_webstore_url(&url, &base) {
                return Err(ext_download_failed(
                    "O download foi redirecionado para um endereço não permitido",
                    "webStoreRedirect",
                ));
            }
            let resp = self
                .http
                .get(url.clone())
                .header(
                    "accept",
                    "application/x-chrome-extension,application/octet-stream;q=0.9,*/*;q=0.1",
                )
                .send()
                .await
                .map_err(|e| {
                    ext_download_failed(
                        format!("Sem conexão com a Chrome Web Store: {e}"),
                        "webStoreNetwork",
                    )
                })?;

            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        ext_download_failed("Redirecionamento sem destino", "webStoreRedirect")
                    })?;
                url = url.join(loc).map_err(|_| {
                    ext_download_failed("Redirecionamento inválido", "webStoreRedirect")
                })?;
                continue;
            }
            if status == 204 || status == 404 {
                return Err(ext_download_failed(
                    "Extensão não encontrada na Chrome Web Store (ou indisponível para esta versão do navegador)",
                    "webStoreNotFound",
                ));
            }
            if !resp.status().is_success() {
                return Err(ext_download_failed(
                    format!("A Chrome Web Store respondeu {status}"),
                    "webStoreHttp",
                ));
            }
            if let Some(len) = resp.content_length() {
                if len as usize > self.max_bytes {
                    return Err(ext_download_failed(
                        "A extensão é grande demais",
                        "webStoreTooLarge",
                    ));
                }
            }
            let bytes = resp.bytes().await.map_err(|e| {
                ext_download_failed(
                    format!("Falha ao ler resposta da Chrome Web Store: {e}"),
                    "webStoreNetwork",
                )
            })?;
            if bytes.len() > self.max_bytes {
                return Err(ext_download_failed(
                    "A extensão é grande demais",
                    "webStoreTooLarge",
                ));
            }
            if bytes.is_empty() {
                return Err(ext_download_failed(
                    "Extensão não encontrada na Chrome Web Store",
                    "webStoreNotFound",
                ));
            }
            return Ok(bytes.to_vec());
        }

        Err(ext_download_failed(
            "Redirecionamentos demais",
            "webStoreRedirect",
        ))
    }
}

// ============================================================================
// ExtensionInstaller
// ============================================================================

#[derive(Debug, Clone, Default)]
pub struct InstallRequest {
    pub expected_id: Option<String>,
    pub replace_key: Option<String>,
}

pub struct ExtensionInstaller {
    store: Arc<ExtensionStore>,
    web_store: WebStoreClient,
    max_archive_bytes: usize,
    unpack_limits: UnpackLimits,
    max_path: usize,
}

impl ExtensionInstaller {
    pub fn new(store: Arc<ExtensionStore>, web_store: WebStoreClient) -> Self {
        Self {
            store,
            web_store,
            max_archive_bytes: LIMITS.extension_archive_max_bytes,
            unpack_limits: UnpackLimits {
                max_entries: LIMITS.extension_max_entries,
                max_total_bytes: LIMITS.extension_unpacked_max_bytes,
            },
            max_path: LIMITS.extension_path_max,
        }
    }

    pub fn from_archive(
        &self,
        file: &Path,
        request: &InstallRequest,
    ) -> AppResult<ExtensionPackage> {
        let meta = fs::metadata(file).map_err(|_| ext_invalid("Arquivo não encontrado", "package"))?;
        if !meta.is_file() {
            return Err(ext_invalid("Selecione um arquivo .zip ou .crx", "package"));
        }
        if meta.len() as usize > self.max_archive_bytes {
            return Err(ext_invalid("Arquivo grande demais", "tooLarge"));
        }
        let buffer = fs::read(file)?;
        let source = if is_crx(&buffer) {
            ExtensionSource::Crx
        } else {
            ExtensionSource::Zip
        };
        self.from_buffer(&buffer, source, request)
    }

    pub async fn from_web_store(
        &self,
        id: &str,
        prod_version: &str,
    ) -> AppResult<ExtensionPackage> {
        let buffer = self.web_store.download(id, prod_version).await?;
        if !is_crx(&buffer) {
            return Err(ext_download_failed(
                "A Chrome Web Store não devolveu um pacote CRX",
                "notCrx",
            ));
        }
        self.from_buffer(
            &buffer,
            ExtensionSource::Webstore,
            &InstallRequest {
                expected_id: Some(id.to_string()),
                replace_key: None,
            },
        )
    }

    pub fn from_buffer(
        &self,
        buffer: &[u8],
        source: ExtensionSource,
        request: &InstallRequest,
    ) -> AppResult<ExtensionPackage> {
        if buffer.len() > self.max_archive_bytes {
            return Err(ext_invalid("Arquivo grande demais", "tooLarge"));
        }
        let (zip_slice, crx_key): (Vec<u8>, Option<String>) = if is_crx(buffer) {
            let crx = parse_crx(buffer)?;
            (crx.zip, Some(B64.encode(&crx.public_key)))
        } else if buffer.len() >= 4 && buffer[..4] == ZIP_LOCAL_MAGIC {
            (buffer.to_vec(), None)
        } else {
            return Err(ext_invalid("O arquivo não é um .zip nem um .crx", "package"));
        };

        self.build(
            |content| {
                unpack_zip(&zip_slice, content, &self.unpack_limits)?;
                Ok(())
            },
            crx_key,
            source,
            request,
        )
    }

    pub fn from_folder(
        &self,
        directory: &Path,
        source: ExtensionSource,
        request: &InstallRequest,
    ) -> AppResult<ExtensionPackage> {
        self.build(
            |content| {
                self.store.copy_folder(directory, content, &self.unpack_limits)?;
                Ok(())
            },
            None,
            source,
            request,
        )
    }

    fn build<F>(
        &self,
        fill: F,
        crx_key: Option<String>,
        source: ExtensionSource,
        request: &InstallRequest,
    ) -> AppResult<ExtensionPackage>
    where
        F: FnOnce(&Path) -> AppResult<()>,
    {
        let staging = self.store.create_staging()?;
        let res = (|| {
            let content = staging.join("content");
            fs::create_dir_all(&content)?;
            fill(&content)?;

            let root = find_manifest_root(&content)?;
            remove_reserved_entries(&root)?;
            let manifest = read_manifest(&root)?;

            let package_key = crx_key.or(manifest.info.key);
            if let (Some(rep_key), Some(pkg_key)) = (&request.replace_key, &package_key) {
                if rep_key != pkg_key {
                    return Err(ext_invalid(
                        "O pacote é de outra extensão (o ID é diferente)",
                        "differentId",
                    ));
                }
            }
            let key = package_key
                .or_else(|| request.replace_key.clone())
                .unwrap_or_else(generate_public_key_base64);
            let id = extension_id_from_key_base64(&key)?;
            if let Some(ref exp_id) = request.expected_id {
                if &id != exp_id {
                    return Err(ext_invalid(
                        format!("O pacote recebido tem outro ID ({id})"),
                        "differentId",
                    ));
                }
            }

            write_manifest_key(&root, &manifest.raw, &key)?;
            let tree = self.store.scan_tree(&root)?;
            if self.store.final_path_length(&id, tree.longest) > self.max_path {
                return Err(ext_invalid(
                    "A extensão tem caminhos de arquivo longos demais para o Windows",
                    "pathTooLong",
                ));
            }
            let icon = read_icon(&root, manifest.info.icon_path.as_deref());
            let dir_name = self.store.commit(&root, &id)?;

            Ok(ExtensionPackage {
                id,
                name: manifest.info.name,
                version: manifest.info.version,
                description: manifest.info.description,
                manifest_version: manifest.info.manifest_version,
                source,
                public_key: key,
                dir_name,
                icon,
                permissions: manifest.info.permissions,
                size_bytes: tree.bytes as i64,
            })
        })();

        self.store.discard_staging(&staging);
        res
    }
}

// ============================================================================
// Builtin Facet Extension seeding (`resources/facet-extension`)
// ============================================================================

const BUILTIN_SEEDED_KEY: &str = "_builtinFacetSeeded";

fn bundled_extension_version(dir: &Path) -> AppResult<String> {
    let raw = fs::read_to_string(dir.join("manifest.json"))?;
    let val: Value = serde_json::from_str(&raw)?;
    val.get("version")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| ext_invalid("manifest.json da Facet sem versão", "manifest"))
}

fn is_builtin_seeded(db: &Database) -> AppResult<bool> {
    db.with_conn(|conn| {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM settings WHERE key = ?1",
                rusqlite::params![BUILTIN_SEEDED_KEY],
                |r| r.get(0),
            )
            .ok();
        Ok(found.is_some())
    })
}

fn mark_builtin_seeded(db: &Database, version: &str, now: i64) -> AppResult<()> {
    let json_val = serde_json::to_string(&json!({ "version": version }))?;
    db.with_conn(|conn| {
        conn.execute(
            "INSERT OR IGNORE INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![BUILTIN_SEEDED_KEY, json_val, now],
        )?;
        Ok(())
    })
}

/// Seeds or repairs the built-in `resources/facet-extension` (`FACET_EXTENSION_ID`).
/// On first run, sets it as default for new profiles and assigns it to active profiles.
pub fn ensure_builtin_facet(
    builtin_dir: &Path,
    db: &Database,
    extensions_repo: &ExtensionRepository,
    profiles_repo: &ProfileRepository,
    store: &ExtensionStore,
    installer: &ExtensionInstaller,
    logger: &Logger,
) {
    let res: AppResult<()> = (|| {
        if !builtin_dir.join("manifest.json").is_file() {
            return Err(ext_invalid(
                format!(
                    "Extensão Facet integrada não encontrada em {}",
                    builtin_dir.display()
                ),
                "missingBuiltin",
            ));
        }
        let version = bundled_extension_version(builtin_dir)?;
        let existing = extensions_repo.row(FACET_EXTENSION_ID)?;
        let intact = existing
            .as_ref()
            .map(|row| store.resolve_for_launch(std::slice::from_ref(row)).is_ok())
            .unwrap_or(false);

        if existing.as_ref().map(|r| !intact || r.package.source != ExtensionSource::Builtin || r.package.version != version).unwrap_or(true) {
            let pkg = installer.from_folder(
                builtin_dir,
                ExtensionSource::Builtin,
                &InstallRequest {
                    expected_id: Some(FACET_EXTENSION_ID.to_string()),
                    replace_key: None,
                },
            )?;
            let now = Utc::now().timestamp_millis();
            extensions_repo.save_package(&pkg, now)?;
            store.settle(&pkg.id, &pkg.dir_name);
        }

        if is_builtin_seeded(db)? {
            return Ok(());
        }

        let now = Utc::now().timestamp_millis();
        extensions_repo.set_default(&[FACET_EXTENSION_ID.to_string()], true, now)?;

        let active_profiles = profiles_repo.list(ProfileScope::Active)?;
        for profile in active_profiles {
            if !profile.extension_ids.iter().any(|id| id == FACET_EXTENSION_ID)
                && profile.extension_ids.len() < LIMITS.extensions_per_profile_max
            {
                let mut next_ids = profile.extension_ids.clone();
                next_ids.push(FACET_EXTENSION_ID.to_string());
                let patch = crate::db::ProfileDbPatch {
                    extension_ids: Some(next_ids),
                    updated_at: Some(now),
                    ..Default::default()
                };
                let _ = profiles_repo.update(&profile.id, &patch);
            }
        }
        mark_builtin_seeded(db, &version, now)?;
        logger.info(format!("Extensão Facet {version} instalada como padrão"));
        Ok(())
    })();

    if let Err(err) = res {
        logger.error(format!(
            "A extensão Facet integrada não pôde ser instalada: {}",
            err.message
        ));
    }
}

// ============================================================================
// StartupTabGuard, CDP chrome.storage autoconfig & ExtensionRuntime
// ============================================================================

fn is_never_close_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower == "about:blank"
        || lower.starts_with("chrome://newtab")
        || lower.starts_with("chrome://new-tab-page")
        || lower.starts_with("devtools:")
        || lower.starts_with(&format!("chrome-extension://{FACET_EXTENSION_ID}/"))
}

pub struct StartupTabGuard {
    client: Arc<CdpClient>,
    window_ms: u64,
    logger: Logger,
    ours: Arc<Mutex<HashSet<String>>>,
    candidates: Arc<Mutex<HashSet<String>>>,
    armed: Arc<AtomicBool>,
    stopped: Arc<AtomicBool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl StartupTabGuard {
    pub fn new(client: Arc<CdpClient>, window_ms: u64, logger: Logger) -> Self {
        Self {
            client,
            window_ms,
            logger,
            ours: Arc::new(Mutex::new(HashSet::new())),
            candidates: Arc::new(Mutex::new(HashSet::new())),
            armed: Arc::new(AtomicBool::new(false)),
            stopped: Arc::new(AtomicBool::new(false)),
            task: Mutex::new(None),
        }
    }

    pub async fn start(&self) -> AppResult<()> {
        let mut created_rx = self.client.on("Target.targetCreated");
        let mut changed_rx = self.client.on("Target.targetInfoChanged");
        let mut destroyed_rx = self.client.on("Target.targetDestroyed");

        self.client
            .send(
                "Target.setDiscoverTargets",
                Some(json!({ "discover": true })),
                None,
                5000,
            )
            .await?;

        if let Ok(targets_val) = self
            .client
            .send("Target.getTargets", Some(json!({})), None, 5000)
            .await
        {
            if let Some(arr) = targets_val.get("targetInfos").and_then(|v| v.as_array()) {
                for info in arr {
                    self.seen(info);
                }
            }
        }

        let ours = self.ours.clone();
        let candidates = self.candidates.clone();
        let armed = self.armed.clone();
        let stopped = self.stopped.clone();
        let client = self.client.clone();
        let logger = self.logger.clone();

        let handle = tokio::spawn(async move {
            loop {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                tokio::select! {
                    Some(ev) = created_rx.recv() => {
                        if let Some(info) = ev.params.get("targetInfo") {
                            Self::seen_static(info, &ours, &candidates, &armed, &stopped, &client, &logger).await;
                        }
                    }
                    Some(ev) = changed_rx.recv() => {
                        if let Some(info) = ev.params.get("targetInfo") {
                            Self::seen_static(info, &ours, &candidates, &armed, &stopped, &client, &logger).await;
                        }
                    }
                    Some(ev) = destroyed_rx.recv() => {
                        if let Some(tid) = ev.params.get("targetId").and_then(|v| v.as_str()) {
                            if let Ok(mut c) = candidates.lock() {
                                c.remove(tid);
                            }
                        }
                    }
                    else => break,
                }
            }
        });

        if let Ok(mut guard) = self.task.lock() {
            *guard = Some(handle);
        }
        Ok(())
    }

    fn seen(&self, info: &Value) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let Some(obj) = info.as_object() else {
            return;
        };
        if obj.get("type").and_then(|v| v.as_str()) != Some("page") {
            return;
        }
        let Some(tid) = obj.get("targetId").and_then(|v| v.as_str()) else {
            return;
        };
        if self
            .ours
            .lock()
            .map(|o| o.contains(tid))
            .unwrap_or(false)
        {
            return;
        }
        let url = obj.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let has_opener = obj
            .get("openerId")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if has_opener || is_never_close_url(url) {
            if let Ok(mut o) = self.ours.lock() {
                o.insert(tid.to_string());
            }
            if let Ok(mut c) = self.candidates.lock() {
                c.remove(tid);
            }
            return;
        }
        if let Ok(mut c) = self.candidates.lock() {
            c.insert(tid.to_string());
        }
    }

    async fn seen_static(
        info: &Value,
        ours: &Mutex<HashSet<String>>,
        candidates: &Mutex<HashSet<String>>,
        armed: &AtomicBool,
        stopped: &AtomicBool,
        client: &CdpClient,
        logger: &Logger,
    ) {
        if stopped.load(Ordering::Acquire) {
            return;
        }
        let Some(obj) = info.as_object() else {
            return;
        };
        if obj.get("type").and_then(|v| v.as_str()) != Some("page") {
            return;
        }
        let Some(tid) = obj.get("targetId").and_then(|v| v.as_str()) else {
            return;
        };
        if ours.lock().map(|o| o.contains(tid)).unwrap_or(false) {
            return;
        }
        let url = obj.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let has_opener = obj
            .get("openerId")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if has_opener || is_never_close_url(url) {
            if let Ok(mut o) = ours.lock() {
                o.insert(tid.to_string());
            }
            if let Ok(mut c) = candidates.lock() {
                c.remove(tid);
            }
            return;
        }
        if let Ok(mut c) = candidates.lock() {
            c.insert(tid.to_string());
        }
        if armed.load(Ordering::Acquire) {
            Self::sweep_static(ours, candidates, client, logger).await;
        }
    }

    pub fn keep(&self, target_id: &str) {
        if let Ok(mut o) = self.ours.lock() {
            o.insert(target_id.to_string());
        }
        if let Ok(mut c) = self.candidates.lock() {
            c.remove(target_id);
        }
    }

    pub fn arm(self: &Arc<Self>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        self.armed.store(true, Ordering::Release);
        let guard_clone = self.clone();
        tokio::spawn(async move {
            Self::sweep_static(
                &guard_clone.ours,
                &guard_clone.candidates,
                &guard_clone.client,
                &guard_clone.logger,
            )
            .await;
            tokio::time::sleep(Duration::from_millis(guard_clone.window_ms)).await;
            guard_clone.stop();
        });
    }

    async fn sweep_static(
        ours: &Mutex<HashSet<String>>,
        candidates: &Mutex<HashSet<String>>,
        client: &CdpClient,
        logger: &Logger,
    ) {
        let ids: Vec<String> = {
            let Ok(mut c) = candidates.lock() else {
                return;
            };
            let o = ours.lock().ok();
            let list: Vec<String> = c
                .iter()
                .filter(|id| !o.as_ref().map(|s| s.contains(*id)).unwrap_or(false))
                .cloned()
                .collect();
            for id in &list {
                c.remove(id);
            }
            list
        };
        if ids.is_empty() {
            return;
        }
        let Ok(targets_val) = client
            .send("Target.getTargets", Some(json!({})), None, 5000)
            .await
        else {
            return;
        };
        let pages: Vec<String> = targets_val
            .get("targetInfos")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
                    .filter_map(|t| t.get("targetId").and_then(|v| v.as_str()).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let present: Vec<String> = ids
            .into_iter()
            .filter(|id| pages.contains(id))
            .collect();
        let others_count = pages.iter().filter(|p| !present.contains(p)).count();
        let to_close = if others_count > 0 {
            &present[..]
        } else if present.len() > 1 {
            &present[1..]
        } else {
            &[]
        };
        for tid in to_close {
            if let Err(err) = client
                .send(
                    "Target.closeTarget",
                    Some(json!({ "targetId": tid })),
                    None,
                    5000,
                )
                .await
            {
                logger.warn(format!(
                    "Não foi possível fechar uma aba aberta por extensão: {}",
                    err.message
                ));
            }
        }
        if !to_close.is_empty() {
            logger.info(format!(
                "Abas de extensão fechadas ao iniciar: {}",
                to_close.len()
            ));
        }
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut guard) = self.task.lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
        if let Ok(mut c) = self.candidates.lock() {
            c.clear();
        }
    }
}

pub struct ExtensionPage {
    pub client: Arc<CdpClient>,
    pub target_id: String,
    pub session_id: String,
}

impl ExtensionPage {
    pub async fn close(self) {
        let _ = self
            .client
            .send(
                "Target.closeTarget",
                Some(json!({ "targetId": self.target_id })),
                None,
                3000,
            )
            .await;
    }
}

pub async fn open_extension_page(
    client: &Arc<CdpClient>,
    extension_id: &str,
) -> AppResult<ExtensionPage> {
    let url = format!("chrome-extension://{extension_id}/manifest.json");
    let created = match client
        .send(
            "Target.createTarget",
            Some(json!({ "url": url, "hidden": true, "background": true })),
            None,
            5000,
        )
        .await
    {
        Ok(v) => v,
        Err(_) => {
            client
                .send(
                    "Target.createTarget",
                    Some(json!({ "url": url, "background": true })),
                    None,
                    5000,
                )
                .await?
        }
    };

    let target_id = created
        .get("targetId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ext_config_failed("Target da extensão sem ID"))?
        .to_string();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(info) = client
            .send(
                "Target.getTargetInfo",
                Some(json!({ "targetId": target_id })),
                None,
                3000,
            )
            .await
        {
            if info.pointer("/targetInfo/url").and_then(|v| v.as_str()) == Some(url.as_str()) {
                break;
            }
        }
        if Instant::now() >= deadline {
            let _ = client
                .send(
                    "Target.closeTarget",
                    Some(json!({ "targetId": target_id })),
                    None,
                    2000,
                )
                .await;
            return Err(ext_config_failed(
                "A página da extensão não abriu (ela está carregada no perfil?)",
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let attached = client
        .send(
            "Target.attachToTarget",
            Some(json!({ "targetId": target_id, "flatten": true })),
            None,
            5000,
        )
        .await;

    let session_id = match attached {
        Ok(val) => val
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ext_config_failed("Sessão CDP da extensão ausente"))?
            .to_string(),
        Err(err) => {
            let _ = client
                .send(
                    "Target.closeTarget",
                    Some(json!({ "targetId": target_id })),
                    None,
                    2000,
                )
                .await;
            return Err(err);
        }
    };

    Ok(ExtensionPage {
        client: client.clone(),
        target_id,
        session_id,
    })
}

async fn evaluate_in_extension(
    client: &CdpClient,
    session_id: &str,
    expression: &str,
) -> AppResult<Value> {
    for attempt in 0..=10 {
        let res = client
            .send(
                "Runtime.evaluate",
                Some(json!({
                    "expression": expression,
                    "awaitPromise": true,
                    "returnByValue": true
                })),
                Some(session_id),
                10_000,
            )
            .await;
        match res {
            Ok(val) => {
                if let Some(exc) = val.get("exceptionDetails") {
                    let desc = exc
                        .pointer("/exception/description")
                        .or_else(|| exc.get("text"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("erro desconhecido");
                    if attempt < 10 && desc.to_ascii_lowercase().contains("execution context") {
                        tokio::time::sleep(Duration::from_millis(150)).await;
                        continue;
                    }
                    return Err(ext_config_failed(format!(
                        "Erro no contexto da extensão: {desc}"
                    )));
                }
                return Ok(val.pointer("/result/value").cloned().unwrap_or(Value::Null));
            }
            Err(err) => {
                if attempt < 10
                    && err
                        .message
                        .to_ascii_lowercase()
                        .contains("execution context")
                {
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(ext_config_failed("Contexto da extensão indisponível"))
}

pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(arr) => {
            let parts: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let k_json = serde_json::to_string(k).unwrap_or_default();
                    let v_json = canonical_json(&map[k]);
                    format!("{k_json}:{v_json}")
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

pub async fn write_extension_storage(
    client: &CdpClient,
    session_id: &str,
    area: ExtensionStorageArea,
    json_str: &str,
) -> AppResult<()> {
    let area_js = serde_json::to_string(area.as_str())?;
    let data_js = serde_json::to_string(json_str)?;
    let expr = format!(
        r#"(async () => {{
  const area = globalThis.chrome && chrome.storage && chrome.storage[{area_js}];
  if (!area) return 'NO_STORAGE';
  await area.set(JSON.parse({data_js}));
  return 'OK';
}})()"#
    );
    let val = evaluate_in_extension(client, session_id, &expr).await?;
    if val.as_str() == Some("NO_STORAGE") {
        return Err(ext_config_failed(
            "A extensão não tem acesso ao chrome.storage (permissão \"storage\")",
        ));
    }
    Ok(())
}

pub async fn read_extension_storage(
    client: &CdpClient,
    session_id: &str,
    area: ExtensionStorageArea,
    keys: Option<&[String]>,
) -> AppResult<Map<String, Value>> {
    let area_js = serde_json::to_string(area.as_str())?;
    let keys_js = match keys {
        Some(k) => serde_json::to_string(k)?,
        None => "null".to_string(),
    };
    let expr = format!(
        r#"(async () => {{
  const area = globalThis.chrome && chrome.storage && chrome.storage[{area_js}];
  if (!area) return 'NO_STORAGE';
  return JSON.stringify(await area.get({keys_js}));
}})()"#
    );
    let val = evaluate_in_extension(client, session_id, &expr).await?;
    if val.as_str() == Some("NO_STORAGE") {
        return Err(ext_config_failed(
            "A extensão não tem acesso ao chrome.storage (permissão \"storage\")",
        ));
    }
    let raw = val
        .as_str()
        .ok_or_else(|| ext_config_failed("Resposta inesperada do chrome.storage"))?;
    let parsed: Value = serde_json::from_str(raw)?;
    Ok(parsed.as_object().cloned().unwrap_or_default())
}

pub async fn apply_extension_config(
    client: &Arc<CdpClient>,
    extension_id: &str,
    area: ExtensionStorageArea,
    json_str: &str,
    verify_delay_ms: u64,
) -> AppResult<bool> {
    let expected_val: Value = serde_json::from_str(json_str)?;
    let expected_obj = expected_val
        .as_object()
        .cloned()
        .ok_or_else(|| ext_config_failed("Configuração da extensão deve ser um objeto JSON"))?;
    let keys: Vec<String> = expected_obj.keys().cloned().collect();

    let page = open_extension_page(client, extension_id).await?;
    let res = async {
        write_extension_storage(client, &page.session_id, area, json_str).await?;
        tokio::time::sleep(Duration::from_millis(verify_delay_ms)).await;
        let stored =
            read_extension_storage(client, &page.session_id, area, Some(&keys)).await?;
        let mut picked = Map::new();
        for k in &keys {
            if let Some(v) = stored.get(k) {
                picked.insert(k.clone(), v.clone());
            }
        }
        if canonical_json(&Value::Object(picked)) == canonical_json(&expected_val) {
            return Ok(false);
        }
        write_extension_storage(client, &page.session_id, area, json_str).await?;
        Ok(true)
    }
    .await;
    page.close().await;
    res
}

pub async fn capture_extension_config(
    client: &Arc<CdpClient>,
    extension_id: &str,
    area: ExtensionStorageArea,
) -> AppResult<(String, usize)> {
    let page = open_extension_page(client, extension_id).await?;
    let res = async {
        let values = read_extension_storage(client, &page.session_id, area, None).await?;
        let keys = values.len();
        if keys == 0 {
            return Err(ext_config_failed(
                "A extensão não tem nada salvo nesta área do chrome.storage",
            ));
        }
        let json = serde_json::to_string_pretty(&values)?;
        if json.len() > LIMITS.extension_config_max_bytes {
            return Err(ext_config_failed(
                "Os dados da extensão são grandes demais para a autoconfiguração",
            ));
        }
        Ok((json, keys))
    }
    .await;
    page.close().await;
    res
}

pub fn validate_extension_config_json(
    area: ExtensionStorageArea,
    mode: ExtensionConfigMode,
    json_str: &str,
) -> AppResult<ExtensionConfigWrite> {
    if json_str.len() > LIMITS.extension_config_max_bytes {
        return Err(ext_config_failed("Configuração da extensão grande demais"));
    }
    let val: Value = serde_json::from_str(json_str)
        .map_err(|_| ext_config_failed("JSON de configuração inválido"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| ext_config_failed("Configuração deve ser um objeto JSON"))?;
    Ok(ExtensionConfigWrite {
        area,
        mode,
        json: json_str.to_string(),
        keys: obj.len() as i64,
    })
}

#[derive(Debug, Clone)]
pub struct LaunchExtensionItem {
    pub id: String,
    pub name: String,
    pub dir_key: String,
    pub config_revision: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct ExtensionLaunch {
    pub items: Vec<LaunchExtensionItem>,
    pub directories: Vec<String>,
    pub dir_keys: Vec<String>,
    pub first_load: bool,
}

#[derive(Debug, Clone)]
pub struct ExtensionConfigResultPayload {
    pub profile_id: String,
    pub extension_id: String,
    pub ok: bool,
    pub error: Option<AppErrorPayload>,
    pub at: i64,
}

pub struct ExtensionRuntime {
    extensions_repo: Arc<ExtensionRepository>,
    sessions_repo: Arc<SessionRepository>,
    store: Arc<ExtensionStore>,
    logger: Logger,
    active: Mutex<HashMap<String, Vec<String>>>,
    on_config_result: Arc<dyn Fn(ExtensionConfigResultPayload) + Send + Sync>,
}

impl ExtensionRuntime {
    pub fn new(
        extensions_repo: Arc<ExtensionRepository>,
        sessions_repo: Arc<SessionRepository>,
        store: Arc<ExtensionStore>,
        logger: Logger,
        on_config_result: impl Fn(ExtensionConfigResultPayload) + Send + Sync + 'static,
    ) -> Self {
        Self {
            extensions_repo,
            sessions_repo,
            store,
            logger,
            active: Mutex::new(HashMap::new()),
            on_config_result: Arc::new(on_config_result),
        }
    }

    pub fn prepare(&self, profile: &Profile) -> AppResult<ExtensionLaunch> {
        if profile.extension_ids.is_empty() {
            if let Ok(mut act) = self.active.lock() {
                act.remove(&profile.id);
            }
            return Ok(ExtensionLaunch::default());
        }
        let mut rows = Vec::new();
        for id in &profile.extension_ids {
            if let Some(row) = self.extensions_repo.row(id)? {
                rows.push(row);
            }
        }
        let directories = self.store.resolve_for_launch(&rows)?;
        let states = self.extensions_repo.profile_state(&profile.id)?;
        let state_map: HashMap<String, _> = states
            .into_iter()
            .map(|s| (s.extension_id.clone(), s))
            .collect();

        let mut items = Vec::with_capacity(rows.len());
        let mut first_load = false;
        for row in &rows {
            let link = state_map.get(&row.package.id);
            if link.and_then(|l| l.first_loaded_at).is_none() {
                first_load = true;
            }
            let pending_rev = row.config.as_ref().and_then(|cfg| {
                if cfg.mode == ExtensionConfigMode::Always
                    || link.and_then(|l| l.config_revision).is_none()
                {
                    Some(cfg.revision)
                } else {
                    None
                }
            });
            items.push(LaunchExtensionItem {
                id: row.package.id.clone(),
                name: row.package.name.clone(),
                dir_key: format!("{}/{}", row.package.id, row.package.dir_name),
                config_revision: pending_rev,
            });
        }
        let dir_keys: Vec<String> = items.iter().map(|i| i.dir_key.clone()).collect();
        if let Ok(mut act) = self.active.lock() {
            act.insert(profile.id.clone(), dir_keys.clone());
        }
        Ok(ExtensionLaunch {
            items,
            directories,
            dir_keys,
            first_load,
        })
    }

    pub async fn after_connect(
        &self,
        client: &Arc<CdpClient>,
        launch: &ExtensionLaunch,
        settings: &AppSettings,
    ) -> AppResult<Option<Arc<StartupTabGuard>>> {
        if launch.items.is_empty() {
            return Ok(None);
        }
        self.verify_loaded(client, launch, 3000).await?;
        if !settings.close_extension_startup_tabs || launch.first_load {
            return Ok(None);
        }
        let guard = Arc::new(StartupTabGuard::new(
            client.clone(),
            10_000,
            self.logger.clone(),
        ));
        if let Err(err) = guard.start().await {
            guard.stop();
            self.logger.warn(format!(
                "Não foi possível vigiar as abas abertas pelas extensões: {}",
                err.message
            ));
            return Ok(None);
        }
        Ok(Some(guard))
    }

    async fn verify_loaded(
        &self,
        client: &CdpClient,
        launch: &ExtensionLaunch,
        verify_ms: u64,
    ) -> AppResult<()> {
        let deadline = Instant::now() + Duration::from_millis(verify_ms);
        loop {
            let res = client
                .send("Extensions.getExtensions", None, None, 3000)
                .await;
            let loaded = match res {
                Ok(v) => v,
                Err(err) => {
                    self.logger.warn(format!(
                        "O navegador não informou as extensões carregadas; seguindo sem conferir: {}",
                        err.message
                    ));
                    return Ok(());
                }
            };
            let enabled: HashSet<String> = loaded
                .get("extensions")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter(|e| e.get("enabled").and_then(|v| v.as_bool()) == Some(true))
                        .filter_map(|e| e.get("id").and_then(|v| v.as_str()).map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            let missing: Vec<&LaunchExtensionItem> = launch
                .items
                .iter()
                .filter(|item| !enabled.contains(&item.id))
                .collect();
            if missing.is_empty() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                let names: Vec<String> = missing.iter().map(|i| i.name.clone()).collect();
                let ids: Vec<String> = missing.iter().map(|i| i.id.clone()).collect();
                return Err(AppError::with_details(
                    ErrorCode::ExtensionNotLoaded,
                    format!(
                        "O navegador não carregou: {}. A versão do navegador pode ter recusado o pacote.",
                        names.join(", ")
                    ),
                    json!({ "names": names, "extensionIds": ids }),
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub fn after_start(
        self: &Arc<Self>,
        profile_id: &str,
        client: Arc<CdpClient>,
        launch: &ExtensionLaunch,
        mut abort_rx: watch::Receiver<bool>,
    ) {
        if launch.items.is_empty() {
            return;
        }
        let ids: Vec<String> = launch.items.iter().map(|i| i.id.clone()).collect();
        let now = Utc::now().timestamp_millis();
        if let Err(err) = self.extensions_repo.mark_loaded(profile_id, &ids, now) {
            self.logger.warn(format!(
                "Não foi possível registrar a carga das extensões: {}",
                err.message
            ));
        }

        let pending: Vec<LaunchExtensionItem> = launch
            .items
            .iter()
            .filter(|i| i.config_revision.is_some())
            .cloned()
            .collect();
        if pending.is_empty() {
            return;
        }

        let runtime = self.clone();
        let pid = profile_id.to_string();
        tokio::spawn(async move {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                _ = abort_rx.changed() => return,
            }
            for item in pending {
                if *abort_rx.borrow() {
                    return;
                }
                let Ok(Some(cfg)) = runtime.extensions_repo.config(&item.id) else {
                    continue;
                };
                let res = apply_extension_config(&client, &item.id, cfg.area, &cfg.json, 2000).await;
                if *abort_rx.borrow() {
                    return;
                }
                let at = Utc::now().timestamp_millis();
                match res {
                    Ok(_) => {
                        let outcome =
                            crate::db::extensions::ExtensionConfigOutcome::Success {
                                revision: cfg.revision,
                                at,
                            };
                        let _ = runtime.extensions_repo.mark_config_result(
                            &pid,
                            &item.id,
                            &outcome,
                        );
                        (runtime.on_config_result)(ExtensionConfigResultPayload {
                            profile_id: pid.clone(),
                            extension_id: item.id,
                            ok: true,
                            error: None,
                            at,
                        });
                    }
                    Err(err) => {
                        let outcome = crate::db::extensions::ExtensionConfigOutcome::Error {
                            error: err.message.clone(),
                        };
                        let _ = runtime.extensions_repo.mark_config_result(
                            &pid,
                            &item.id,
                            &outcome,
                        );
                        runtime.logger.warn(format!(
                            "Autoconfiguração de {} falhou: {}",
                            item.name, err.message
                        ));
                        (runtime.on_config_result)(ExtensionConfigResultPayload {
                            profile_id: pid.clone(),
                            extension_id: item.id,
                            ok: false,
                            error: Some(err.to_payload()),
                            at,
                        });
                    }
                }
            }
        });
    }

    pub fn released(&self, profile_id: &str) {
        if let Ok(mut act) = self.active.lock() {
            act.remove(profile_id);
        }
        self.collect_garbage();
    }

    pub fn collect_garbage(&self) -> usize {
        let mut in_use: HashSet<String> = self
            .extensions_repo
            .directories()
            .unwrap_or_default()
            .into_iter()
            .collect();
        if let Ok(sessions) = self.sessions_repo.list() {
            for s in sessions {
                if let Some(dirs) = s.extension_dirs {
                    in_use.extend(dirs);
                }
            }
        }
        if let Ok(act) = self.active.lock() {
            for keys in act.values() {
                in_use.extend(keys.iter().cloned());
            }
        }
        self.store.collect_garbage(&in_use)
    }
}
