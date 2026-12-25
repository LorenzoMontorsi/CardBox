//! Keys and sealed data: their public areas, names, creation and the
//! encryption that protects them outside the TPM.

use crate::crypto::{self, Point, Random, curve, hash, hash_size, kdfa, num, padded};
use crate::wire::*;
use serde::{Deserialize, Serialize};

/// Object attributes (TPMA_OBJECT).
pub mod attr {
    pub const FIXED_TPM: u32 = 1 << 1;
    pub const ST_CLEAR: u32 = 1 << 2;
    pub const FIXED_PARENT: u32 = 1 << 4;
    pub const SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
    pub const USER_WITH_AUTH: u32 = 1 << 6;
    pub const ADMIN_WITH_POLICY: u32 = 1 << 7;
    pub const NO_DA: u32 = 1 << 10;
    pub const ENCRYPTED_DUPLICATION: u32 = 1 << 11;
    pub const RESTRICTED: u32 = 1 << 16;
    pub const DECRYPT: u32 = 1 << 17;
    pub const SIGN: u32 = 1 << 18;
    pub const ALL: u32 = FIXED_TPM
        | ST_CLEAR
        | FIXED_PARENT
        | SENSITIVE_DATA_ORIGIN
        | USER_WITH_AUTH
        | ADMIN_WITH_POLICY
        | NO_DA
        | ENCRYPTED_DUPLICATION
        | RESTRICTED
        | DECRYPT
        | SIGN;
}

/// A symmetric cipher (TPMT_SYM_DEF_OBJECT); None is TPM_ALG_NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sym {
    pub bits: u16,
    pub mode: u16,
}

impl Sym {
    pub fn read(r: &mut Reader) -> Res<Option<Sym>> {
        match r.u16()? {
            alg::NULL => Ok(None),
            alg::AES => {
                let s = Sym {
                    bits: r.u16()?,
                    mode: r.u16()?,
                };
                if !matches!(s.bits, 128 | 192 | 256) {
                    return Err(rc::KEY_SIZE);
                }
                if !matches!(
                    s.mode,
                    alg::NULL | alg::CTR | alg::OFB | alg::CBC | alg::CFB | alg::ECB
                ) {
                    return Err(rc::MODE);
                }
                Ok(Some(s))
            }
            _ => Err(rc::SYMMETRIC),
        }
    }

    pub fn write(s: Option<Sym>, w: &mut Vec<u8>) {
        match s {
            None => w.p16(alg::NULL),
            Some(s) => {
                w.p16(alg::AES);
                w.p16(s.bits);
                w.p16(s.mode);
            }
        }
    }
}

/// A signing or encryption scheme and its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scheme {
    pub alg: u16,
    pub hash: u16,
}

impl Scheme {
    pub const NULL: Scheme = Scheme {
        alg: alg::NULL,
        hash: alg::NULL,
    };

    pub fn read(r: &mut Reader) -> Res<Scheme> {
        let a = r.u16()?;
        match a {
            alg::NULL | alg::RSAES => Ok(Scheme {
                alg: a,
                hash: alg::NULL,
            }),
            alg::RSASSA | alg::RSAPSS | alg::OAEP | alg::ECDSA | alg::ECDH | alg::HMAC => {
                let h = r.u16()?;
                hash_size(h).ok_or(rc::HASH)?;
                Ok(Scheme { alg: a, hash: h })
            }
            _ => Err(rc::SCHEME),
        }
    }

    pub fn write(&self, w: &mut Vec<u8>) {
        w.p16(self.alg);
        if self.hash != alg::NULL {
            w.p16(self.hash);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Params {
    Rsa {
        sym: Option<Sym>,
        scheme: Scheme,
        bits: u16,
        /// As given: 0 stands for 65537.
        exponent: u32,
    },
    Ecc {
        sym: Option<Sym>,
        scheme: Scheme,
        curve: u16,
        kdf: Option<(u16, u16)>,
    },
    KeyedHash {
        scheme: Scheme,
        /// The KDF of an XOR scheme.
        kdf: u16,
    },
    Cipher(Sym),
}

/// TPMT_PUBLIC. `unique` is the modulus, the digest or the X coordinate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Public {
    pub name_alg: u16,
    pub attrs: u32,
    pub policy: Vec<u8>,
    pub params: Params,
    pub unique: Vec<u8>,
    pub unique_y: Vec<u8>,
}

impl Params {
    pub fn type_alg(&self) -> u16 {
        match self {
            Params::Rsa { .. } => alg::RSA,
            Params::Ecc { .. } => alg::ECC,
            Params::KeyedHash { .. } => alg::KEYEDHASH,
            Params::Cipher(_) => alg::SYMCIPHER,
        }
    }

    pub fn read(kind: u16, r: &mut Reader) -> Res<Params> {
        Ok(match kind {
            alg::RSA => {
                let sym = Sym::read(r)?;
                let scheme = Scheme::read(r)?;
                if matches!(scheme.alg, alg::ECDSA | alg::ECDH | alg::HMAC) {
                    return Err(rc::SCHEME);
                }
                let bits = r.u16()?;
                let exponent = r.u32()?;
                if !matches!(bits, 1024 | 2048 | 3072 | 4096) {
                    return Err(rc::KEY_SIZE);
                }
                if !matches!(exponent, 0 | crypto::RSA_EXPONENT) {
                    return Err(rc::RANGE);
                }
                Params::Rsa {
                    sym,
                    scheme,
                    bits,
                    exponent,
                }
            }
            alg::ECC => {
                let sym = Sym::read(r)?;
                let scheme = Scheme::read(r)?;
                if !matches!(scheme.alg, alg::NULL | alg::ECDSA | alg::ECDH) {
                    return Err(rc::SCHEME);
                }
                let c = r.u16()?;
                curve(c).ok_or(rc::CURVE)?;
                let kdf = match r.u16()? {
                    alg::NULL => None,
                    k @ (alg::MGF1 | alg::KDF1_SP800_56A | alg::KDF1_SP800_108) => {
                        let h = r.u16()?;
                        hash_size(h).ok_or(rc::HASH)?;
                        Some((k, h))
                    }
                    _ => return Err(rc::KDF),
                };
                Params::Ecc {
                    sym,
                    scheme,
                    curve: c,
                    kdf,
                }
            }
            alg::KEYEDHASH => {
                let a = r.u16()?;
                let mut s = Scheme::NULL;
                let mut kdf = alg::NULL;
                if a != alg::NULL {
                    if !matches!(a, alg::HMAC | alg::XOR) {
                        return Err(rc::SCHEME);
                    }
                    s = Scheme {
                        alg: a,
                        hash: r.u16()?,
                    };
                    hash_size(s.hash).ok_or(rc::HASH)?;
                    if a == alg::XOR {
                        kdf = r.u16()?;
                    }
                }
                Params::KeyedHash { scheme: s, kdf }
            }
            alg::SYMCIPHER => Params::Cipher(Sym::read(r)?.ok_or(rc::SYMMETRIC)?),
            _ => return Err(rc::TYPE),
        })
    }

    fn write(&self, w: &mut Vec<u8>) {
        match self {
            Params::Rsa {
                sym,
                scheme,
                bits,
                exponent,
            } => {
                Sym::write(*sym, w);
                scheme.write(w);
                w.p16(*bits);
                w.p32(*exponent);
            }
            Params::Ecc {
                sym,
                scheme,
                curve,
                kdf,
            } => {
                Sym::write(*sym, w);
                scheme.write(w);
                w.p16(*curve);
                match kdf {
                    None => w.p16(alg::NULL),
                    Some((k, h)) => {
                        w.p16(*k);
                        w.p16(*h);
                    }
                }
            }
            Params::KeyedHash { scheme, kdf } => {
                scheme.write(w);
                if scheme.alg == alg::XOR {
                    w.p16(*kdf);
                }
            }
            Params::Cipher(s) => Sym::write(Some(*s), w),
        }
    }
}

impl Public {
    pub fn read(r: &mut Reader) -> Res<Public> {
        let kind = r.u16()?;
        let name_alg = r.u16()?;
        if name_alg != alg::NULL {
            hash_size(name_alg).ok_or(rc::HASH)?;
        }
        let attrs = r.u32()?;
        if attrs & !attr::ALL != 0 {
            return Err(rc::RESERVED_BITS);
        }
        let policy = r.blob_max(64)?;
        let params = Params::read(kind, r)?;
        let unique = r.blob_max(512)?;
        let unique_y = if kind == alg::ECC {
            r.blob_max(128)?
        } else {
            Vec::new()
        };
        if !policy.is_empty() && Some(policy.len()) != hash_size(name_alg) {
            return Err(rc::SIZE);
        }
        Ok(Public {
            name_alg,
            attrs,
            policy,
            params,
            unique,
            unique_y,
        })
    }

    /// From a TPM2B_PUBLIC, which must have nothing left over.
    pub fn read_sized(r: &mut Reader) -> Res<Public> {
        let mut b = Reader::new(r.blob()?);
        let p = Public::read(&mut b)?;
        if b.is_empty() { Ok(p) } else { Err(rc::SIZE) }
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.p16(self.params.type_alg());
        w.p16(self.name_alg);
        w.p32(self.attrs);
        w.blob(&self.policy);
        self.params.write(&mut w);
        w.blob(&self.unique);
        if matches!(self.params, Params::Ecc { .. }) {
            w.blob(&self.unique_y);
        }
        w
    }

    pub fn name(&self) -> Vec<u8> {
        if self.name_alg == alg::NULL {
            return Vec::new();
        }
        let mut n = self.name_alg.to_be_bytes().to_vec();
        n.extend(hash(self.name_alg, &[&self.bytes()]));
        n
    }

    pub fn has(&self, a: u32) -> bool {
        self.attrs & a == a
    }

    /// Can protect other objects.
    pub fn is_parent(&self) -> bool {
        self.has(attr::RESTRICTED | attr::DECRYPT)
            && !self.has(attr::SIGN)
            && self.name_alg != alg::NULL
            && self.sym().is_some()
    }

    /// The cipher a parent protects its children with.
    pub fn sym(&self) -> Option<Sym> {
        match self.params {
            Params::Rsa { sym, .. } | Params::Ecc { sym, .. } => sym,
            Params::Cipher(s) => Some(s),
            Params::KeyedHash { .. } => None,
        }
    }

    pub fn scheme(&self) -> Scheme {
        match self.params {
            Params::Rsa { scheme, .. }
            | Params::Ecc { scheme, .. }
            | Params::KeyedHash { scheme, .. } => scheme,
            Params::Cipher(_) => Scheme::NULL,
        }
    }

    pub fn point(&self) -> Point {
        Point {
            x: num(&self.unique),
            y: num(&self.unique_y),
        }
    }

    /// Checks the attributes and parameters of an object to create or load.
    pub fn check(&self) -> Res<()> {
        let restricted = self.has(attr::RESTRICTED);
        let (sign, decrypt) = (self.has(attr::SIGN), self.has(attr::DECRYPT));
        if restricted && sign == decrypt {
            return Err(rc::ATTRIBUTES);
        }
        let parent = restricted && decrypt;
        let scheme = self.scheme();
        match self.params {
            Params::Rsa { sym, .. } | Params::Ecc { sym, .. } => {
                if !sign && !decrypt {
                    return Err(rc::ATTRIBUTES);
                }
                // Storage keys have a cipher, the other keys do not.
                if parent != sym.is_some() || sym.is_some_and(|s| s.mode != alg::CFB) {
                    return Err(rc::SYMMETRIC);
                }
                let signing = matches!(scheme.alg, alg::RSASSA | alg::RSAPSS | alg::ECDSA);
                let ok = match scheme.alg {
                    alg::NULL => !(restricted && sign),
                    _ if signing => sign && !decrypt,
                    _ => decrypt && !sign && !restricted,
                };
                if !ok {
                    return Err(rc::SCHEME);
                }
            }
            Params::KeyedHash { .. } => {
                if (sign && scheme.alg == alg::XOR)
                    || (decrypt && !sign && scheme.alg == alg::HMAC)
                    || (!sign && !decrypt && scheme.alg != alg::NULL)
                    || (restricted && scheme.alg == alg::NULL)
                {
                    return Err(rc::SCHEME);
                }
            }
            Params::Cipher(s) => {
                if !sign && !decrypt {
                    return Err(rc::ATTRIBUTES);
                }
                if parent && s.mode != alg::CFB {
                    return Err(rc::MODE);
                }
            }
        }
        Ok(())
    }
}

/// TPMT_SENSITIVE.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Sensitive {
    pub auth: Vec<u8>,
    /// Protects the children of a storage key, blinds the others' digests.
    pub seed: Vec<u8>,
    /// A prime, the private scalar, the key or the sealed data.
    pub secret: Vec<u8>,
}

impl Sensitive {
    pub fn read(kind: u16, r: &mut Reader) -> Res<Sensitive> {
        if r.u16()? != kind {
            return Err(rc::TYPE);
        }
        Ok(Sensitive {
            auth: r.auth()?,
            seed: r.blob_max(64)?,
            secret: r.blob_max(256)?,
        })
    }

    pub fn bytes(&self, kind: u16) -> Vec<u8> {
        let mut w = Vec::new();
        w.p16(kind);
        w.blob(&self.auth);
        w.blob(&self.seed);
        w.blob(&self.secret);
        w
    }
}

/// An object in the TPM.
#[derive(Clone, Serialize, Deserialize)]
pub struct Object {
    pub public: Public,
    /// None: only the public part was loaded.
    pub sensitive: Option<Sensitive>,
    pub hierarchy: u32,
    pub name: Vec<u8>,
    pub qualified_name: Vec<u8>,
    /// Loaded by LoadExternal.
    pub external: bool,
}

/// Name of an object below `parent_qn`.
pub fn qualified(name_alg: u16, parent_qn: &[u8], name: &[u8]) -> Vec<u8> {
    if name_alg == alg::NULL {
        return Vec::new();
    }
    let mut n = name_alg.to_be_bytes().to_vec();
    n.extend(hash(name_alg, &[parent_qn, name]));
    n
}

impl Object {
    pub fn sensitive(&self) -> Res<&Sensitive> {
        self.sensitive.as_ref().ok_or(rc::AUTH_UNAVAILABLE)
    }

    pub fn auth(&self) -> &[u8] {
        self.sensitive.as_ref().map_or(&[], |s| &s.auth)
    }

    /// RSA private operation, checking the kind of key.
    pub fn rsa_private(&self, block: &[u8]) -> Res<Vec<u8>> {
        crypto::rsa_private(&self.public.unique, &self.sensitive()?.secret, block)
    }

    /// Recovers a secret that was encrypted to this key by
    /// [`share_secret`].
    pub fn recover_secret(&self, label: &str, blob: &[u8]) -> Res<Vec<u8>> {
        if !self.public.has(attr::DECRYPT) {
            return Err(rc::ATTRIBUTES);
        }
        let h = self.public.name_alg;
        match self.public.params {
            Params::Rsa { .. } => {
                if blob.len() != self.public.unique.len() {
                    return Err(rc::SIZE);
                }
                let label = [label.as_bytes(), &[0]].concat();
                let s = crypto::oaep_unpad(h, &label, &self.rsa_private(blob)?)?;
                if s.len() > hash_size(h).unwrap_or(0) {
                    return Err(rc::VALUE);
                }
                Ok(s)
            }
            Params::Ecc { curve: c, .. } => {
                let c = curve(c).ok_or(rc::CURVE)?;
                let q = read_point(&mut Reader::new(blob))?;
                if !c.contains(&q) {
                    return Err(rc::ECC_POINT);
                }
                let z = c
                    .mul(&num(&self.sensitive()?.secret), &q)
                    .ok_or(rc::ECC_POINT)?;
                Ok(self.ecdh_seed(label, &z, &q))
            }
            _ => Err(rc::KEY),
        }
    }

    fn ecdh_seed(&self, label: &str, z: &Point, ephemeral: &Point) -> Vec<u8> {
        let h = self.public.name_alg;
        let size = self.public.unique.len();
        crypto::kdfe(
            h,
            &padded(&z.x, size),
            label,
            &padded(&ephemeral.x, size),
            &self.public.unique,
            hash_size(h).unwrap_or(0) as u32 * 8,
        )
    }

    /// A fresh secret and its encryption to this key: (secret, blob).
    pub fn share_secret(&self, label: &str) -> Res<(Vec<u8>, Vec<u8>)> {
        let h = self.public.name_alg;
        match self.public.params {
            Params::Rsa { .. } => {
                let s = crypto::random(hash_size(h).ok_or(rc::HASH)?);
                let label = [label.as_bytes(), &[0]].concat();
                let b = crypto::oaep_pad(h, &label, &s, self.public.unique.len())?;
                Ok((s, crypto::rsa_public(&self.public.unique, &b)?))
            }
            Params::Ecc { curve: c, .. } => {
                let c = curve(c).ok_or(rc::CURVE)?;
                let (d, e) = c.generate(&mut crypto::SystemRandom);
                let z = c.mul(&d, &self.public.point()).ok_or(rc::ECC_POINT)?;
                let mut w = Vec::new();
                write_point(&mut w, &e, c.size());
                Ok((self.ecdh_seed(label, &z, &e), w))
            }
            _ => Err(rc::KEY),
        }
    }
}

/// TPMS_ECC_POINT.
pub fn read_point(r: &mut Reader) -> Res<Point> {
    Ok(Point {
        x: num(r.blob()?),
        y: num(r.blob()?),
    })
}

pub fn write_point(w: &mut Vec<u8>, p: &Point, size: usize) {
    w.blob(&padded(&p.x, size));
    w.blob(&padded(&p.y, size));
}

/// Generates the secret part of `public` and fills in its unique field.
/// `data` is what the caller wants sealed or used as key.
pub fn generate(
    public: &mut Public,
    auth: Vec<u8>,
    data: Vec<u8>,
    rng: &mut dyn Random,
) -> Res<Sensitive> {
    let digest = hash_size(public.name_alg).ok_or(rc::HASH)?;
    let own = public.has(attr::SENSITIVE_DATA_ORIGIN);
    let mut s = Sensitive {
        auth,
        ..Default::default()
    };
    let asymmetric = matches!(public.params, Params::Rsa { .. } | Params::Ecc { .. });
    if (asymmetric && !own) || (own && !data.is_empty()) {
        return Err(rc::ATTRIBUTES);
    }
    match public.params {
        Params::Rsa { bits, .. } => {
            let (n, p) = crypto::rsa_generate(bits, rng);
            public.unique = n;
            s.secret = p;
        }
        Params::Ecc { curve: c, .. } => {
            let c = curve(c).ok_or(rc::CURVE)?;
            let (d, q) = c.generate(rng);
            public.unique = padded(&q.x, c.size());
            public.unique_y = padded(&q.y, c.size());
            s.secret = padded(&d, c.size());
        }
        Params::KeyedHash { .. } => {
            let key = public.attrs & (attr::SIGN | attr::DECRYPT) != 0;
            if own && !key {
                return Err(rc::ATTRIBUTES); // sealed data must be given
            }
            if data.len() > 128 {
                return Err(rc::SIZE);
            }
            s.secret = if own { rng.bytes(digest) } else { data };
        }
        Params::Cipher(sym) => {
            let len = sym.bits as usize / 8;
            if !own && data.len() != len {
                return Err(rc::KEY_SIZE);
            }
            s.secret = if own { rng.bytes(len) } else { data };
        }
    }
    if !asymmetric || public.is_parent() {
        s.seed = rng.bytes(digest);
    }
    if !asymmetric {
        public.unique = hash(public.name_alg, &[&s.seed, &s.secret]);
    }
    Ok(s)
}

/// Checks that a secret belongs to its public part.
pub fn check_binding(public: &Public, s: &Sensitive) -> Res<()> {
    let ok = match public.params {
        Params::Rsa { bits, .. } => {
            let p = num(&s.secret);
            public.unique.len() == bits as usize / 8
                && s.secret.len() == bits as usize / 16
                && p.bits() > 1
                && num(&public.unique) % p == num(&[])
        }
        Params::Ecc { curve: c, .. } => {
            let c = curve(c).ok_or(rc::CURVE)?;
            let d = num(&s.secret);
            d != num(&[]) && d < c.n && c.mul(&d, &c.g) == Some(public.point())
        }
        _ => {
            public.name_alg == alg::NULL
                || hash(public.name_alg, &[&s.seed, &s.secret]) == public.unique
        }
    };
    if ok { Ok(()) } else { Err(rc::BINDING) }
}

/// How data is encrypted under a secret seed.
pub struct Protection {
    hash: u16,
    seed: Vec<u8>,
    key_bits: u16,
}

impl Protection {
    /// The protection given by the storage key `parent` with `seed`: its
    /// own for its children, a shared one for imports and credentials.
    pub fn new(parent: &Public, seed: &[u8]) -> Res<Self> {
        Ok(Protection {
            hash: parent.name_alg,
            seed: seed.to_vec(),
            key_bits: parent.sym().ok_or(rc::TYPE)?.bits,
        })
    }

    /// Protection by a seed of the TPM itself.
    pub fn with(hash: u16, seed: Vec<u8>, key_bits: u16) -> Self {
        Protection {
            hash,
            seed,
            key_bits,
        }
    }

    pub fn by(parent: &Object) -> Res<Self> {
        Self::new(&parent.public, &parent.sensitive()?.seed)
    }

    fn key(&self, name: &[u8]) -> Vec<u8> {
        kdfa(
            self.hash,
            &self.seed,
            "STORAGE",
            name,
            &[],
            self.key_bits as u32,
        )
    }

    fn mac(&self, data: &[u8], name: &[u8]) -> Vec<u8> {
        let bits = hash_size(self.hash).unwrap_or(0) as u32 * 8;
        let key = kdfa(self.hash, &self.seed, "INTEGRITY", &[], &[], bits);
        crypto::hmac(self.hash, &key, &[data, name])
    }

    /// integrity, [iv,] encrypted data. `with_iv` for the private areas
    /// this TPM makes for itself.
    pub fn wrap(&self, mut data: Vec<u8>, name: &[u8], with_iv: bool) -> Res<Vec<u8>> {
        let mut iv = [0u8; 16];
        let mut body = Vec::new();
        if with_iv {
            iv.copy_from_slice(&crypto::random(16));
            body.blob(&iv);
        }
        crypto::cfb(&self.key(name), &iv, &mut data, false)?;
        body.raw(&data);
        let mut out = Vec::new();
        out.blob(&self.mac(&body, name));
        out.raw(&body);
        Ok(out)
    }

    pub fn unwrap(&self, blob: &[u8], name: &[u8], with_iv: bool) -> Res<Vec<u8>> {
        let mut r = Reader::new(blob);
        let mac = r.blob()?;
        if !crypto::same(mac, &self.mac(r.rest(), name)) {
            return Err(rc::INTEGRITY);
        }
        let mut iv = [0u8; 16];
        if with_iv {
            iv = r.blob()?.try_into().map_err(|_| rc::SIZE)?;
        }
        let mut data = r.rest().to_vec();
        crypto::cfb(&self.key(name), &iv, &mut data, true)?;
        Ok(data)
    }
}
