//! The cryptography of the TPM: hashes with a state that can be saved,
//! HMAC, the TPM's key derivation functions, AES modes, RSA and the NIST
//! elliptic curves. Big number arithmetic is not constant time: the only
//! one who could time it is the guest the keys belong to.

use crate::wire::{Rc, alg, rc};
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};

// ---- random numbers -------------------------------------------------------

/// Where key material comes from: the system, or a seed.
pub trait Random {
    fn fill(&mut self, out: &mut [u8]);

    fn bytes(&mut self, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        self.fill(&mut v);
        v
    }
}

pub struct SystemRandom;

impl Random for SystemRandom {
    fn fill(&mut self, out: &mut [u8]) {
        getrandom::fill(out).expect("the system has no random numbers");
    }
}

/// The same stream for the same seed and context: primary keys must come
/// out identical every time, in every future version of this program.
pub struct SeededRandom {
    seed: Vec<u8>,
    context: Vec<u8>,
    counter: u32,
}

impl SeededRandom {
    pub fn new(seed: &[u8], context: Vec<u8>) -> Self {
        SeededRandom {
            seed: seed.to_vec(),
            context,
            counter: 0,
        }
    }
}

impl Random for SeededRandom {
    fn fill(&mut self, out: &mut [u8]) {
        self.counter += 1;
        let v = kdfa(
            alg::SHA256,
            &self.seed,
            "PRIMARY",
            &self.context,
            &self.counter.to_be_bytes(),
            out.len() as u32 * 8,
        );
        out.copy_from_slice(&v);
    }
}

pub fn random(n: usize) -> Vec<u8> {
    SystemRandom.bytes(n)
}

// ---- hashes ---------------------------------------------------------------

/// Digest size of a supported hash algorithm.
pub fn hash_size(a: u16) -> Option<usize> {
    match a {
        alg::SHA1 => Some(20),
        alg::SHA256 => Some(32),
        alg::SHA384 => Some(48),
        alg::SHA512 => Some(64),
        _ => None,
    }
}

fn block_size(a: u16) -> usize {
    if matches!(a, alg::SHA384 | alg::SHA512) {
        128
    } else {
        64
    }
}

/// A hash being computed. Unlike those of the hash crates its state can be
/// saved: the guest swaps hash sequences out of the TPM.
#[derive(Clone, Serialize, Deserialize)]
pub struct Hasher {
    alg: u16,
    state: [u64; 8],
    buf: Vec<u8>,
    len: u64,
}

impl Hasher {
    /// `a` must be a supported hash algorithm (see [`hash_size`]).
    pub fn new(a: u16) -> Self {
        let state = match a {
            alg::SHA1 => [
                0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0, 0, 0, 0,
            ],
            alg::SHA256 => [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            alg::SHA384 => [
                0xcbbb9d5dc1059ed8,
                0x629a292a367cd507,
                0x9159015a3070dd17,
                0x152fecd8f70e5939,
                0x67332667ffc00b31,
                0x8eb44a8768581511,
                0xdb0c2e0d64f98fa7,
                0x47b5481dbefa4fa4,
            ],
            _ => [
                0x6a09e667f3bcc908,
                0xbb67ae8584caa73b,
                0x3c6ef372fe94f82b,
                0xa54ff53a5f1d36f1,
                0x510e527fade682d1,
                0x9b05688c2b3e6c1f,
                0x1f83d9abfb41bd6b,
                0x5be0cd19137e2179,
            ],
        };
        Hasher {
            alg: a,
            state,
            buf: Vec::new(),
            len: 0,
        }
    }

    pub fn alg(&self) -> u16 {
        self.alg
    }

    fn compress(&mut self, blocks: &[u8]) {
        if blocks.is_empty() {
            return;
        }
        match self.alg {
            alg::SHA1 => {
                let mut s: [u32; 5] = std::array::from_fn(|i| self.state[i] as u32);
                for b in blocks.chunks_exact(64) {
                    sha1::compress(&mut s, &[*GenericArray::from_slice(b)]);
                }
                (0..5).for_each(|i| self.state[i] = s[i] as u64);
            }
            alg::SHA256 => {
                let mut s: [u32; 8] = std::array::from_fn(|i| self.state[i] as u32);
                for b in blocks.chunks_exact(64) {
                    sha2::compress256(&mut s, &[*GenericArray::from_slice(b)]);
                }
                (0..8).for_each(|i| self.state[i] = s[i] as u64);
            }
            _ => {
                for b in blocks.chunks_exact(128) {
                    sha2::compress512(&mut self.state, &[*GenericArray::from_slice(b)]);
                }
            }
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        let bs = block_size(self.alg);
        self.len += data.len() as u64;
        if !self.buf.is_empty() {
            let n = data.len().min(bs - self.buf.len());
            self.buf.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.buf.len() < bs {
                return;
            }
            let b = std::mem::take(&mut self.buf);
            self.compress(&b);
        }
        let whole = data.len() / bs * bs;
        self.compress(&data[..whole]);
        self.buf = data[whole..].to_vec();
    }

    pub fn finish(mut self) -> Vec<u8> {
        let bs = block_size(self.alg);
        let len_field = bs / 8;
        let mut tail = std::mem::take(&mut self.buf);
        tail.push(0x80);
        while tail.len() % bs != bs - len_field {
            tail.push(0);
        }
        let bits = (self.len as u128) << 3;
        tail.extend_from_slice(&bits.to_be_bytes()[16 - len_field..]);
        self.compress(&tail);
        let wide = bs == 128;
        let mut out: Vec<u8> = self
            .state
            .iter()
            .flat_map(|w| w.to_be_bytes()[if wide { 0 } else { 4 }..].to_vec())
            .collect();
        out.truncate(hash_size(self.alg).unwrap_or(0));
        out
    }
}

pub fn hash(a: u16, parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Hasher::new(a);
    parts.iter().for_each(|p| h.update(p));
    h.finish()
}

/// An HMAC being computed.
#[derive(Clone, Serialize, Deserialize)]
pub struct Hmac {
    inner: Hasher,
    outer: Hasher,
}

impl Hmac {
    pub fn new(a: u16, key: &[u8]) -> Self {
        let bs = block_size(a);
        let mut k = if key.len() > bs {
            hash(a, &[key])
        } else {
            key.to_vec()
        };
        k.resize(bs, 0);
        let pad = |x: u8| {
            let mut h = Hasher::new(a);
            h.update(&k.iter().map(|b| b ^ x).collect::<Vec<_>>());
            h
        };
        Hmac {
            inner: pad(0x36),
            outer: pad(0x5C),
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.outer.update(&self.inner.finish());
        self.outer.finish()
    }
}

pub fn hmac(a: u16, key: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Hmac::new(a, key);
    parts.iter().for_each(|p| h.update(p));
    h.finish()
}

/// Comparison that does not tell where two secrets differ.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---- key derivation -------------------------------------------------------

/// KDFa (SP800-108 in counter mode). `bits` is a multiple of 8.
pub fn kdfa(a: u16, key: &[u8], label: &str, u: &[u8], v: &[u8], bits: u32) -> Vec<u8> {
    let len = bits as usize / 8;
    let base = Hmac::new(a, key);
    let mut out = Vec::with_capacity(len + 64);
    let mut i = 0u32;
    while out.len() < len {
        i += 1;
        let mut h = base.clone();
        h.update(&i.to_be_bytes());
        h.update(label.as_bytes());
        h.update(&[0]);
        h.update(u);
        h.update(v);
        h.update(&bits.to_be_bytes());
        out.extend(h.finish());
    }
    out.truncate(len);
    out
}

/// KDFe (SP800-56A), for secrets agreed with ECDH.
pub fn kdfe(a: u16, z: &[u8], label: &str, u: &[u8], v: &[u8], bits: u32) -> Vec<u8> {
    let len = bits as usize / 8;
    let mut out = Vec::new();
    let mut i = 0u32;
    while out.len() < len {
        i += 1;
        out.extend(hash(
            a,
            &[&i.to_be_bytes(), z, label.as_bytes(), &[0], u, v],
        ));
    }
    out.truncate(len);
    out
}

// ---- AES --------------------------------------------------------------------

enum Aes {
    K128(aes::Aes128),
    K192(aes::Aes192),
    K256(aes::Aes256),
}

impl Aes {
    fn new(key: &[u8]) -> Result<Self, Rc> {
        Ok(match key.len() {
            16 => Aes::K128(aes::Aes128::new(GenericArray::from_slice(key))),
            24 => Aes::K192(aes::Aes192::new(GenericArray::from_slice(key))),
            32 => Aes::K256(aes::Aes256::new(GenericArray::from_slice(key))),
            _ => return Err(rc::KEY_SIZE),
        })
    }

    fn encrypt(&self, block: &mut [u8]) {
        let b = GenericArray::from_mut_slice(block);
        match self {
            Aes::K128(c) => c.encrypt_block(b),
            Aes::K192(c) => c.encrypt_block(b),
            Aes::K256(c) => c.encrypt_block(b),
        }
    }

    fn decrypt(&self, block: &mut [u8]) {
        use aes::cipher::BlockDecrypt;
        let b = GenericArray::from_mut_slice(block);
        match self {
            Aes::K128(c) => c.decrypt_block(b),
            Aes::K192(c) => c.decrypt_block(b),
            Aes::K256(c) => c.decrypt_block(b),
        }
    }
}

/// Encrypts or decrypts `data` in place; `iv` becomes the next one.
pub fn aes(
    mode: u16,
    key: &[u8],
    iv: &mut [u8; 16],
    data: &mut [u8],
    decrypt: bool,
) -> Result<(), Rc> {
    let c = Aes::new(key)?;
    if matches!(mode, alg::CBC | alg::ECB) && !data.len().is_multiple_of(16) {
        return Err(rc::SIZE);
    }
    let xor = |a: &mut [u8], b: &[u8]| a.iter_mut().zip(b).for_each(|(x, y)| *x ^= y);
    for block in data.chunks_mut(16) {
        match (mode, decrypt) {
            (alg::CFB, _) => {
                let mut pad = *iv;
                c.encrypt(&mut pad);
                if decrypt {
                    iv[..block.len()].copy_from_slice(block);
                }
                xor(block, &pad);
                if !decrypt {
                    iv[..block.len()].copy_from_slice(block);
                }
            }
            (alg::OFB, _) => {
                c.encrypt(iv);
                xor(block, &*iv);
            }
            (alg::CTR, _) => {
                let mut pad = *iv;
                c.encrypt(&mut pad);
                xor(block, &pad);
                *iv = u128::from_be_bytes(*iv).wrapping_add(1).to_be_bytes();
            }
            (alg::CBC, false) => {
                xor(block, &*iv);
                c.encrypt(block);
                iv.copy_from_slice(block);
            }
            (alg::CBC, true) => {
                let next: [u8; 16] = (&*block).try_into().map_err(|_| rc::SIZE)?;
                c.decrypt(block);
                xor(block, &*iv);
                *iv = next;
            }
            (alg::ECB, false) => c.encrypt(block),
            (alg::ECB, true) => c.decrypt(block),
            _ => return Err(rc::MODE),
        }
    }
    Ok(())
}

/// AES-CFB with the given IV, the TPM's usual encryption.
pub fn cfb(key: &[u8], iv: &[u8; 16], data: &mut [u8], decrypt: bool) -> Result<(), Rc> {
    aes(alg::CFB, key, &mut iv.clone(), data, decrypt)
}

// ---- big numbers ------------------------------------------------------------

pub fn num(b: &[u8]) -> BigUint {
    BigUint::from_bytes_be(b)
}

/// Big endian, padded on the left to `len` bytes.
pub fn padded(n: &BigUint, len: usize) -> Vec<u8> {
    let b = n.to_bytes_be();
    let b = if *n == BigUint::ZERO { Vec::new() } else { b };
    let mut out = vec![0; len.saturating_sub(b.len())];
    out.extend(b);
    out
}

fn small_primes() -> &'static [u32] {
    static PRIMES: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    PRIMES.get_or_init(|| {
        let mut p: Vec<u32> = vec![3];
        for n in (5..8192).step_by(2) {
            if p.iter().take_while(|q| *q * *q <= n).all(|q| n % q != 0) {
                p.push(n);
            }
        }
        p
    })
}

/// Miller-Rabin with random bases.
fn probably_prime(n: &BigUint, rng: &mut dyn Random) -> bool {
    let one = BigUint::from(1u32);
    let n1 = n - &one;
    let s = n1.trailing_zeros().unwrap_or(0);
    let d = &n1 >> s;
    let len = (n.bits() as usize).div_ceil(8);
    'round: for i in 0..12 {
        let base = if i == 0 {
            BigUint::from(2u32)
        } else {
            num(&rng.bytes(len)) % (n - 3u32) + 2u32
        };
        let mut x = base.modpow(&d, n);
        if x == one || x == n1 {
            continue;
        }
        for _ in 1..s {
            x = &x * &x % n;
            if x == n1 {
                continue 'round;
            }
        }
        return false;
    }
    true
}

/// A prime of exactly `bits` bits with the two top bits set (so that the
/// product of two has twice the bits), and p-1 prime to `e`.
fn prime(bits: usize, e: u32, rng: &mut dyn Random) -> BigUint {
    loop {
        let mut b = rng.bytes(bits / 8);
        b[0] |= 0xC0;
        *b.last_mut().unwrap() |= 1;
        let start = num(&b);
        let rems: Vec<(u32, u32)> = small_primes()
            .iter()
            .map(|p| (*p, (&start % *p).try_into().unwrap_or(0u32)))
            .collect();
        for delta in (0..4096u32).step_by(2) {
            if rems.iter().any(|(p, r)| (r + delta) % p == 0) {
                continue;
            }
            let p = &start + delta;
            if p.bits() as usize != bits || (&p - 1u32) % e == BigUint::ZERO {
                continue;
            }
            if probably_prime(&p, rng) {
                return p;
            }
        }
    }
}

// ---- RSA --------------------------------------------------------------------

pub const RSA_EXPONENT: u32 = 65537;

/// (modulus, first prime).
pub fn rsa_generate(bits: u16, rng: &mut dyn Random) -> (Vec<u8>, Vec<u8>) {
    let half = bits as usize / 2;
    loop {
        let p = prime(half, RSA_EXPONENT, rng);
        let q = prime(half, RSA_EXPONENT, rng);
        let n = &p * &q;
        // Primes that share their upper half would make n easy to factor.
        if (padded(&p, half / 8)[..12] != padded(&q, half / 8)[..12]) && n.bits() == bits as u64 {
            return (padded(&n, bits as usize / 8), padded(&p, half / 8));
        }
    }
}

/// The public operation, on a block of the size of the modulus.
pub fn rsa_public(n: &[u8], block: &[u8]) -> Result<Vec<u8>, Rc> {
    let (nn, m) = (num(n), num(block));
    if m >= nn {
        return Err(rc::VALUE);
    }
    Ok(padded(&m.modpow(&RSA_EXPONENT.into(), &nn), n.len()))
}

/// The private operation, from the modulus and one prime.
pub fn rsa_private(n: &[u8], p: &[u8], block: &[u8]) -> Result<Vec<u8>, Rc> {
    let (nn, p, c) = (num(n), num(p), num(block));
    if c >= nn {
        return Err(rc::VALUE);
    }
    if p.bits() < 2 || &nn % &p != BigUint::ZERO {
        return Err(rc::BINDING);
    }
    let q = &nn / &p;
    let e = BigUint::from(RSA_EXPONENT);
    let part = |f: &BigUint| {
        let d = e.modinv(&(f - 1u32)).ok_or(rc::BINDING)?;
        Ok::<_, Rc>((&c % f).modpow(&d, f))
    };
    let (mp, mq) = (part(&p)?, part(&q)?);
    // Garner: m = mq + q * ((mp - mq) / q mod p)
    let qinv = q.modinv(&p).ok_or(rc::BINDING)?;
    let h = (&mp + &p - &mq % &p) * qinv % &p;
    Ok(padded(&(mq + q * h), n.len()))
}

fn mgf1(a: u16, seed: &[u8], data: &mut [u8]) {
    let size = hash_size(a).unwrap_or(20);
    for (i, chunk) in data.chunks_mut(size).enumerate() {
        let pad = hash(a, &[seed, &(i as u32).to_be_bytes()]);
        chunk.iter_mut().zip(pad).for_each(|(x, y)| *x ^= y);
    }
}

pub fn oaep_pad(a: u16, label: &[u8], msg: &[u8], len: usize) -> Result<Vec<u8>, Rc> {
    let h = hash_size(a).ok_or(rc::HASH)?;
    if msg.len() + 2 * h + 2 > len {
        return Err(rc::VALUE);
    }
    let mut out = vec![0u8];
    out.extend(random(h));
    out.extend(hash(a, &[label]));
    out.resize(len - msg.len() - 1, 0);
    out.push(1);
    out.extend_from_slice(msg);
    let (seed, db) = out[1..].split_at_mut(h);
    mgf1(a, seed, db);
    mgf1(a, db, seed);
    Ok(out)
}

pub fn oaep_unpad(a: u16, label: &[u8], block: &[u8]) -> Result<Vec<u8>, Rc> {
    let h = hash_size(a).ok_or(rc::HASH)?;
    if block.len() < 2 * h + 2 {
        return Err(rc::VALUE);
    }
    let mut b = block.to_vec();
    let (seed, db) = b[1..].split_at_mut(h);
    mgf1(a, db, seed);
    mgf1(a, seed, db);
    let good = block[0] == 0 && same(&db[..h], &hash(a, &[label]));
    let one = db[h..].iter().position(|x| *x != 0).map(|i| i + h);
    match one {
        Some(i) if good && db[i] == 1 => Ok(db[i + 1..].to_vec()),
        _ => Err(rc::VALUE),
    }
}

/// PKCS#1 v1.5 encryption padding.
pub fn rsaes_pad(msg: &[u8], len: usize) -> Result<Vec<u8>, Rc> {
    if msg.len() + 11 > len {
        return Err(rc::VALUE);
    }
    let mut out = vec![0, 2];
    out.extend(random(len - msg.len() - 3).iter().map(|b| b % 255 + 1));
    out.push(0);
    out.extend_from_slice(msg);
    Ok(out)
}

pub fn rsaes_unpad(block: &[u8]) -> Result<Vec<u8>, Rc> {
    let end = block.iter().skip(2).position(|b| *b == 0).map(|i| i + 2);
    match end {
        Some(i) if i >= 10 && block[..2] == [0, 2] => Ok(block[i + 1..].to_vec()),
        _ => Err(rc::VALUE),
    }
}

/// PKCS#1 v1.5 signature padding.
pub fn rsassa_pad(a: u16, digest: &[u8], len: usize) -> Result<Vec<u8>, Rc> {
    let oid: &[u8] = match a {
        alg::SHA1 => &[5, 0x2B, 0x0E, 3, 2, 0x1A],
        alg::SHA256 => &[9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 1],
        alg::SHA384 => &[9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 2],
        alg::SHA512 => &[9, 0x60, 0x86, 0x48, 1, 0x65, 3, 4, 2, 3],
        _ => return Err(rc::HASH),
    };
    let (o, d) = (oid.len() as u8, digest.len() as u8);
    let mut info = vec![0x30, o + d + 7, 0x30, o + 3, 6];
    info.extend_from_slice(oid);
    info.extend_from_slice(&[5, 0, 4, d]);
    info.extend_from_slice(digest);
    if info.len() + 11 > len {
        return Err(rc::KEY_SIZE);
    }
    let mut out = vec![0, 1];
    out.resize(len - info.len() - 1, 0xFF);
    out.push(0);
    out.extend(info);
    Ok(out)
}

pub fn pss_pad(a: u16, digest: &[u8], len: usize) -> Result<Vec<u8>, Rc> {
    let h = hash_size(a).ok_or(rc::HASH)?;
    // The salt is as long as the digest, or as long as it fits.
    let salt = random(h.min(len.checked_sub(h + 2).ok_or(rc::KEY_SIZE)?));
    let m = hash(a, &[&[0; 8], digest, &salt]);
    let mut db = vec![0u8; len - h - 1 - salt.len() - 1];
    db.push(1);
    db.extend(&salt);
    mgf1(a, &m, &mut db);
    db[0] &= 0x7F;
    db.extend(m);
    db.push(0xBC);
    Ok(db)
}

pub fn pss_verify(a: u16, digest: &[u8], block: &[u8]) -> bool {
    let Some(h) = hash_size(a) else { return false };
    if block.len() < 2 * h + 2 || block.last() != Some(&0xBC) || block[0] & 0x80 != 0 {
        return false;
    }
    let (db, m) = block[..block.len() - 1].split_at(block.len() - 1 - h);
    let mut db = db.to_vec();
    mgf1(a, m, &mut db);
    db[0] &= 0x7F;
    match db.iter().position(|b| *b != 0) {
        Some(i) if db[i] == 1 => same(m, &hash(a, &[&[0; 8], digest, &db[i + 1..]])),
        _ => false,
    }
}

// ---- elliptic curves --------------------------------------------------------

/// y² = x³ - 3x + b over the integers modulo p.
pub struct Curve {
    pub id: u16,
    pub bits: u16,
    pub p: BigUint,
    pub b: BigUint,
    pub g: Point,
    pub n: BigUint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: BigUint,
    pub y: BigUint,
}

/// (X, Y, Z) for (X/Z², Y/Z³); Z = 0 is the point at infinity.
type Jacobian = (BigUint, BigUint, BigUint);

pub fn curve(id: u16) -> Option<&'static Curve> {
    static CURVES: std::sync::OnceLock<[Curve; 2]> = std::sync::OnceLock::new();
    let hex = |s: &str| BigUint::parse_bytes(s.as_bytes(), 16).expect("curve constant");
    CURVES
        .get_or_init(|| {
            [
                Curve {
                    id: 3,
                    bits: 256,
                    p: hex("FFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF"),
                    b: hex("5AC635D8AA3A93E7B3EBBD55769886BC651D06B0CC53B0F63BCE3C3E27D2604B"),
                    g: Point {
                        x: hex("6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296"),
                        y: hex("4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5"),
                    },
                    n: hex("FFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551"),
                },
                Curve {
                    id: 4,
                    bits: 384,
                    p: hex(concat!(
                        "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
                        "FFFFFFFFFFFFFFFEFFFFFFFF0000000000000000FFFFFFFF"
                    )),
                    b: hex(concat!(
                        "B3312FA7E23EE7E4988E056BE3F82D19181D9C6EFE814112",
                        "0314088F5013875AC656398D8A2ED19D2A85C8EDD3EC2AEF"
                    )),
                    g: Point {
                        x: hex(concat!(
                            "AA87CA22BE8B05378EB1C71EF320AD746E1D3B628BA79B98",
                            "59F741E082542A385502F25DBF55296C3A545E3872760AB7"
                        )),
                        y: hex(concat!(
                            "3617DE4A96262C6F5D9E98BF9292DC29F8F41DBD289A147C",
                            "E9DA3113B5F0B8C00A60B1CE1D7E819D7A431D7C90EA0E5F"
                        )),
                    },
                    n: hex(concat!(
                        "FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
                        "C7634D81F4372DDF581A0DB248B0A77AECEC196ACCC52973"
                    )),
                },
            ]
        })
        .iter()
        .find(|c| c.id == id)
}

impl Curve {
    /// Bytes of a coordinate.
    pub fn size(&self) -> usize {
        self.bits as usize / 8
    }

    fn sub(&self, a: &BigUint, b: &BigUint) -> BigUint {
        (a + &self.p - b % &self.p) % &self.p
    }

    pub fn contains(&self, q: &Point) -> bool {
        if q.x >= self.p || q.y >= self.p {
            return false;
        }
        let x3 = &q.x * &q.x * &q.x + &self.b;
        &q.y * &q.y % &self.p == self.sub(&(x3 % &self.p), &(&q.x * 3u32))
    }

    fn double(&self, q: &Jacobian) -> Jacobian {
        let (x, y, z) = q;
        if *z == BigUint::ZERO || *y == BigUint::ZERO {
            return (1u32.into(), 1u32.into(), BigUint::ZERO);
        }
        let p = &self.p;
        let zz = z * z % p;
        let m = self.sub(x, &zz) * (x + &zz) * 3u32 % p;
        let yy = y * y % p;
        let s = x * &yy * 4u32 % p;
        let x3 = self.sub(&(&m * &m), &(&s * 2u32));
        let y3 = self.sub(&(m * self.sub(&s, &x3)), &(&yy * &yy * 8u32));
        (x3, y3, y * z * 2u32 % p)
    }

    fn add(&self, a: &Jacobian, b: &Jacobian) -> Jacobian {
        if a.2 == BigUint::ZERO {
            return b.clone();
        }
        if b.2 == BigUint::ZERO {
            return a.clone();
        }
        let p = &self.p;
        let (z1, z2) = (&a.2 * &a.2 % p, &b.2 * &b.2 % p);
        let (u1, u2) = (&a.0 * &z2 % p, &b.0 * &z1 % p);
        let (s1, s2) = (&a.1 * &z2 * &b.2 % p, &b.1 * &z1 * &a.2 % p);
        if u1 == u2 {
            return if s1 == s2 {
                self.double(a)
            } else {
                (1u32.into(), 1u32.into(), BigUint::ZERO)
            };
        }
        let (h, r) = (self.sub(&u2, &u1), self.sub(&s2, &s1));
        let hh = &h * &h % p;
        let hhh = &hh * &h % p;
        let v = u1 * hh % p;
        let x3 = self.sub(&(&r * &r), &(&hhh + &v * 2u32));
        let y3 = self.sub(&(r * self.sub(&v, &x3)), &(s1 * &hhh));
        (x3, y3, h * &a.2 * &b.2 % p)
    }

    /// k·q, None at infinity.
    pub fn mul(&self, k: &BigUint, q: &Point) -> Option<Point> {
        self.affine(&self.ladder(k, q))
    }

    fn ladder(&self, k: &BigUint, q: &Point) -> Jacobian {
        let q = (q.x.clone(), q.y.clone(), BigUint::from(1u32));
        let mut acc = (1u32.into(), 1u32.into(), BigUint::ZERO);
        for i in (0..k.bits()).rev() {
            acc = self.double(&acc);
            if k.bit(i) {
                acc = self.add(&acc, &q);
            }
        }
        acc
    }

    fn affine(&self, q: &Jacobian) -> Option<Point> {
        let zi = q.2.modinv(&self.p)?;
        let zz = &zi * &zi % &self.p;
        Some(Point {
            x: &q.0 * &zz % &self.p,
            y: &q.1 * zz * zi % &self.p,
        })
    }

    /// A private scalar and its public point.
    pub fn generate(&self, rng: &mut dyn Random) -> (BigUint, Point) {
        // 64 more bits than needed: no bias worth mentioning.
        let d = num(&rng.bytes(self.size() + 8)) % (&self.n - 1u32) + 1u32;
        let q = self.mul(&d, &self.g).expect("0 < d < n");
        (d, q)
    }

    fn digest(&self, digest: &[u8]) -> BigUint {
        num(&digest[..digest.len().min(self.size())])
    }

    pub fn ecdsa_sign(&self, d: &BigUint, digest: &[u8]) -> (BigUint, BigUint) {
        let z = self.digest(digest);
        loop {
            let (k, q) = self.generate(&mut SystemRandom);
            let r = q.x % &self.n;
            let Some(ki) = k.modinv(&self.n) else {
                continue;
            };
            let s = ki * (&z + &r * d) % &self.n;
            if r != BigUint::ZERO && s != BigUint::ZERO {
                return (r, s);
            }
        }
    }

    pub fn ecdsa_verify(&self, q: &Point, digest: &[u8], r: &BigUint, s: &BigUint) -> bool {
        let ok = |v: &BigUint| *v != BigUint::ZERO && *v < self.n;
        if !ok(r) || !ok(s) || !self.contains(q) {
            return false;
        }
        let Some(w) = s.modinv(&self.n) else {
            return false;
        };
        let u1 = self.digest(digest) * &w % &self.n;
        let u2 = r * w % &self.n;
        let sum = self.add(&self.ladder(&u1, &self.g), &self.ladder(&u2, q));
        self.affine(&sum).is_some_and(|p| p.x % &self.n == *r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn hashes_match_the_crates() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7) as u8).collect();
        for n in [0, 1, 55, 56, 63, 64, 65, 111, 112, 127, 128, 129, 1000] {
            for (a, want) in [
                (alg::SHA1, sha1::Sha1::digest(&data[..n]).to_vec()),
                (alg::SHA256, sha2::Sha256::digest(&data[..n]).to_vec()),
                (alg::SHA384, sha2::Sha384::digest(&data[..n]).to_vec()),
                (alg::SHA512, sha2::Sha512::digest(&data[..n]).to_vec()),
            ] {
                let mut h = Hasher::new(a);
                data[..n].chunks(37).for_each(|c| h.update(c));
                assert_eq!(h.finish(), want, "{a:#x} {n}");
            }
        }
        // RFC 4231, test case 2.
        let h = hmac(
            alg::SHA256,
            b"Jefe",
            &[b"what do ya want ", b"for nothing?"],
        );
        assert_eq!(h[..4], [0x5B, 0xDC, 0xC1, 0x46]);
    }

    #[test]
    fn rsa_round_trips() {
        let (n, p) = rsa_generate(1024, &mut SeededRandom::new(b"seed", vec![1]));
        assert_eq!(
            rsa_generate(1024, &mut SeededRandom::new(b"seed", vec![1])).0,
            n,
            "same seed, same key"
        );
        let len = n.len();
        let enc = |b: &[u8]| rsa_public(&n, b).unwrap();
        let dec = |b: &[u8]| rsa_private(&n, &p, b).unwrap();
        let m = oaep_pad(alg::SHA256, b"L\0", b"hello", len).unwrap();
        let out = dec(&enc(&m));
        assert_eq!(oaep_unpad(alg::SHA256, b"L\0", &out).unwrap(), b"hello");
        assert!(oaep_unpad(alg::SHA256, b"M\0", &out).is_err());
        let m = rsaes_pad(b"hi", len).unwrap();
        assert_eq!(rsaes_unpad(&dec(&enc(&m))).unwrap(), b"hi");
        let d = hash(alg::SHA256, &[b"msg"]);
        let sig = dec(&pss_pad(alg::SHA256, &d, len).unwrap());
        assert!(pss_verify(alg::SHA256, &d, &enc(&sig)));
        assert!(!pss_verify(
            alg::SHA256,
            &hash(alg::SHA256, &[b"x"]),
            &enc(&sig)
        ));
        let sig = dec(&rsassa_pad(alg::SHA256, &d, len).unwrap());
        assert_eq!(enc(&sig), rsassa_pad(alg::SHA256, &d, len).unwrap());
    }

    #[test]
    fn curves() {
        for id in [3, 4] {
            let c = curve(id).unwrap();
            assert!(c.contains(&c.g));
            assert!(c.mul(&c.n, &c.g).is_none(), "order of the generator");
            let (a, qa) = c.generate(&mut SystemRandom);
            let (b, qb) = c.generate(&mut SystemRandom);
            assert!(c.contains(&qa));
            assert_eq!(c.mul(&a, &qb), c.mul(&b, &qa), "Diffie-Hellman");
            let d = hash(alg::SHA384, &[b"msg"]);
            let (r, s) = c.ecdsa_sign(&a, &d);
            assert!(c.ecdsa_verify(&qa, &d, &r, &s));
            assert!(!c.ecdsa_verify(&qb, &d, &r, &s));
        }
    }

    #[test]
    fn aes_modes() {
        // SP800-38A: first block of CFB128 and CBC with AES-128.
        let hex = |s: &str| padded(&BigUint::parse_bytes(s.as_bytes(), 16).unwrap(), 16);
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let plain = hex("6bc1bee22e409f96e93d7e117393172a");
        for (mode, want) in [
            (alg::CFB, "3b3fd92eb72dad20333449f8e83cfb4a"),
            (alg::CBC, "7649abac8119b246cee98e9b12e9197d"),
        ] {
            let mut d = plain.clone();
            aes(
                mode,
                &key,
                &mut std::array::from_fn(|i| i as u8),
                &mut d,
                false,
            )
            .unwrap();
            assert_eq!(d, hex(want));
        }
        for mode in [alg::CFB, alg::CBC, alg::ECB, alg::CTR, alg::OFB] {
            let mut d = plain.repeat(3);
            aes(mode, &key, &mut [9; 16], &mut d, false).unwrap();
            aes(mode, &key, &mut [9; 16], &mut d, true).unwrap();
            assert_eq!(d, plain.repeat(3));
        }
    }
}
