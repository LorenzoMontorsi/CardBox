//! The TPM's wire format: constants of the TCG library specification
//! (part 2) and big endian marshalling.

/// A TPM response code (never 0 when used as an error).
pub type Rc = u32;
pub type Res<T> = Result<T, Rc>;

pub mod alg {
    pub const RSA: u16 = 0x01;
    pub const SHA1: u16 = 0x04;
    pub const HMAC: u16 = 0x05;
    pub const AES: u16 = 0x06;
    pub const MGF1: u16 = 0x07;
    pub const KEYEDHASH: u16 = 0x08;
    pub const XOR: u16 = 0x0A;
    pub const SHA256: u16 = 0x0B;
    pub const SHA384: u16 = 0x0C;
    pub const SHA512: u16 = 0x0D;
    pub const NULL: u16 = 0x10;
    pub const RSASSA: u16 = 0x14;
    pub const RSAES: u16 = 0x15;
    pub const RSAPSS: u16 = 0x16;
    pub const OAEP: u16 = 0x17;
    pub const ECDSA: u16 = 0x18;
    pub const ECDH: u16 = 0x19;
    pub const KDF1_SP800_56A: u16 = 0x20;
    pub const KDF1_SP800_108: u16 = 0x22;
    pub const ECC: u16 = 0x23;
    pub const SYMCIPHER: u16 = 0x25;
    pub const CTR: u16 = 0x40;
    pub const OFB: u16 = 0x41;
    pub const CBC: u16 = 0x42;
    pub const CFB: u16 = 0x43;
    pub const ECB: u16 = 0x44;
}

/// Permanent handles.
pub mod rh {
    pub const OWNER: u32 = 0x4000_0001;
    pub const NULL: u32 = 0x4000_0007;
    pub const PW: u32 = 0x4000_0009;
    pub const LOCKOUT: u32 = 0x4000_000A;
    pub const ENDORSEMENT: u32 = 0x4000_000B;
    pub const PLATFORM: u32 = 0x4000_000C;
    pub const PLATFORM_NV: u32 = 0x4000_000D;
}

/// Structure tags.
pub mod st {
    pub const NO_SESSIONS: u16 = 0x8001;
    pub const SESSIONS: u16 = 0x8002;
    pub const ATTEST_NV: u16 = 0x8014;
    pub const ATTEST_CERTIFY: u16 = 0x8017;
    pub const ATTEST_QUOTE: u16 = 0x8018;
    pub const ATTEST_TIME: u16 = 0x8019;
    pub const ATTEST_CREATION: u16 = 0x801A;
    pub const CREATION: u16 = 0x8021;
    pub const VERIFIED: u16 = 0x8022;
    pub const AUTH_SECRET: u16 = 0x8023;
    pub const HASHCHECK: u16 = 0x8024;
    pub const AUTH_SIGNED: u16 = 0x8025;
}

/// First bytes of everything the TPM attests, so that nobody can have it
/// signed as plain data.
pub const GENERATED: u32 = 0xFF54_4347;

pub mod rc {
    use super::Rc;
    pub const BAD_TAG: Rc = 0x01E;
    pub const INITIALIZE: Rc = 0x100;
    pub const FAILURE: Rc = 0x101;
    pub const DISABLED: Rc = 0x120;
    pub const AUTH_TYPE: Rc = 0x124;
    pub const AUTH_MISSING: Rc = 0x125;
    pub const PCR_CHANGED: Rc = 0x128;
    pub const TOO_MANY_CONTEXTS: Rc = 0x12E;
    pub const AUTH_UNAVAILABLE: Rc = 0x12F;
    pub const COMMAND_SIZE: Rc = 0x142;
    pub const COMMAND_CODE: Rc = 0x143;
    pub const AUTHSIZE: Rc = 0x144;
    pub const NV_RANGE: Rc = 0x146;
    pub const NV_LOCKED: Rc = 0x148;
    pub const NV_AUTHORIZATION: Rc = 0x149;
    pub const NV_UNINITIALIZED: Rc = 0x14A;
    pub const NV_SPACE: Rc = 0x14B;
    pub const NV_DEFINED: Rc = 0x14C;
    pub const CPHASH: Rc = 0x151;
    pub const LOCALITY: Rc = 0x907;
    // Format one: about a handle, session or parameter.
    pub const ATTRIBUTES: Rc = 0x082;
    pub const HASH: Rc = 0x083;
    pub const VALUE: Rc = 0x084;
    pub const HIERARCHY: Rc = 0x085;
    pub const KEY_SIZE: Rc = 0x087;
    pub const MODE: Rc = 0x089;
    pub const TYPE: Rc = 0x08A;
    pub const HANDLE: Rc = 0x08B;
    pub const KDF: Rc = 0x08C;
    pub const RANGE: Rc = 0x08D;
    pub const AUTH_FAIL: Rc = 0x08E;
    pub const NONCE: Rc = 0x08F;
    pub const SCHEME: Rc = 0x092;
    pub const SIZE: Rc = 0x095;
    pub const SYMMETRIC: Rc = 0x096;
    pub const TAG: Rc = 0x097;
    pub const INSUFFICIENT: Rc = 0x09A;
    pub const SIGNATURE: Rc = 0x09B;
    pub const KEY: Rc = 0x09C;
    pub const POLICY_FAIL: Rc = 0x09D;
    pub const INTEGRITY: Rc = 0x09F;
    pub const TICKET: Rc = 0x0A0;
    pub const RESERVED_BITS: Rc = 0x0A1;
    pub const BAD_AUTH: Rc = 0x0A2;
    pub const EXPIRED: Rc = 0x0A3;
    pub const POLICY_CC: Rc = 0x0A4;
    pub const BINDING: Rc = 0x0A5;
    pub const CURVE: Rc = 0x0A6;
    pub const ECC_POINT: Rc = 0x0A7;
    // Warnings.
    pub const OBJECT_MEMORY: Rc = 0x902;
    pub const SESSION_MEMORY: Rc = 0x903;
    pub const SESSION_HANDLES: Rc = 0x905;
    pub const REFERENCE_H0: Rc = 0x910;
    pub const REFERENCE_S0: Rc = 0x918;
    pub const LOCKOUT: Rc = 0x921;
}

fn numbered(e: Rc, bits: Rc) -> Rc {
    // Only format one codes, without a number yet, can take one.
    if e & 0x080 != 0 && e & 0xF40 == 0 {
        e | bits
    } else {
        e
    }
}

/// Says which part of the command an error is about (from 1).
pub trait About<T> {
    fn param(self, n: u32) -> Res<T>;
    fn handle(self, n: u32) -> Res<T>;
    fn session(self, n: u32) -> Res<T>;
}

impl<T> About<T> for Res<T> {
    fn param(self, n: u32) -> Res<T> {
        self.map_err(|e| numbered(e, 0x040 | n << 8))
    }
    fn handle(self, n: u32) -> Res<T> {
        self.map_err(|e| numbered(e, n << 8))
    }
    fn session(self, n: u32) -> Res<T> {
        self.map_err(|e| numbered(e, 0x800 | n << 8))
    }
}

/// Reads big endian structures.
#[derive(Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data }
    }

    pub fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        if n > self.data.len() {
            return Err(rc::INSUFFICIENT);
        }
        let (a, b) = self.data.split_at(n);
        self.data = b;
        Ok(a)
    }

    pub fn rest(&self) -> &'a [u8] {
        self.data
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn u8(&mut self) -> Res<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u16(&mut self) -> Res<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    pub fn u32(&mut self) -> Res<u32> {
        self.take(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn u64(&mut self) -> Res<u64> {
        Ok((self.u32()? as u64) << 32 | self.u32()? as u64)
    }

    /// TPMI_YES_NO.
    pub fn yes_no(&mut self) -> Res<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(rc::VALUE),
        }
    }

    /// A sized buffer (TPM2B).
    pub fn blob(&mut self) -> Res<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }

    /// A sized buffer of at most `max` bytes.
    pub fn blob_max(&mut self, max: usize) -> Res<Vec<u8>> {
        let b = self.blob()?;
        if b.len() > max {
            return Err(rc::SIZE);
        }
        Ok(b.to_vec())
    }

    /// An authorization value: trailing zeros do not count.
    pub fn auth(&mut self) -> Res<Vec<u8>> {
        let mut a = self.blob_max(64)?;
        while a.last() == Some(&0) {
            a.pop();
        }
        Ok(a)
    }
}

/// Writes big endian structures.
pub trait Put {
    fn p8(&mut self, v: u8);
    fn p16(&mut self, v: u16);
    fn p32(&mut self, v: u32);
    fn p64(&mut self, v: u64);
    fn raw(&mut self, v: &[u8]);
    fn blob(&mut self, v: &[u8]);
}

impl Put for Vec<u8> {
    fn p8(&mut self, v: u8) {
        self.push(v);
    }
    fn p16(&mut self, v: u16) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn p32(&mut self, v: u32) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn p64(&mut self, v: u64) {
        self.extend_from_slice(&v.to_be_bytes());
    }
    fn raw(&mut self, v: &[u8]) {
        self.extend_from_slice(v);
    }
    fn blob(&mut self, v: &[u8]) {
        self.p16(v.len() as u16);
        self.raw(v);
    }
}
