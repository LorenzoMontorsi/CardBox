//! NV indexes: small non volatile areas, counters, bit fields and hashes.

use crate::auth::{Reply, cc};
use crate::crypto::{hash, hash_size};
use crate::wire::*;
use crate::{MAX_BUFFER, Tpm};
use serde::{Deserialize, Serialize};

/// Attributes of an NV index (TPMA_NV).
pub mod nva {
    pub const PP_WRITE: u32 = 1 << 0;
    pub const OWNER_WRITE: u32 = 1 << 1;
    pub const AUTH_WRITE: u32 = 1 << 2;
    pub const POLICY_WRITE: u32 = 1 << 3;
    pub const POLICY_DELETE: u32 = 1 << 10;
    pub const WRITE_LOCKED: u32 = 1 << 11;
    pub const WRITE_ALL: u32 = 1 << 12;
    pub const WRITE_DEFINE: u32 = 1 << 13;
    pub const WRITE_ST_CLEAR: u32 = 1 << 14;
    pub const GLOBAL_LOCK: u32 = 1 << 15;
    pub const PP_READ: u32 = 1 << 16;
    pub const OWNER_READ: u32 = 1 << 17;
    pub const AUTH_READ: u32 = 1 << 18;
    pub const POLICY_READ: u32 = 1 << 19;
    pub const NO_DA: u32 = 1 << 25;
    pub const CLEAR_ST_CLEAR: u32 = 1 << 27;
    pub const READ_LOCKED: u32 = 1 << 28;
    pub const WRITTEN: u32 = 1 << 29;
    pub const PLATFORM_CREATE: u32 = 1 << 30;
    pub const READ_ST_CLEAR: u32 = 1 << 31;
    pub const RESERVED: u32 = 0x01F0_0300;
}

const ORDINARY: u32 = 0;
const COUNTER: u32 = 1;
const BITS: u32 = 2;
const EXTEND: u32 = 4;
/// Total bytes and number of the indexes.
const MAX_SPACE: usize = 128 << 10;
const MAX_INDEXES: usize = 256;
const MAX_INDEX_SIZE: usize = 2048;

#[derive(Clone, Serialize, Deserialize)]
pub struct NvIndex {
    pub alg: u16,
    pub attrs: u32,
    pub policy: Vec<u8>,
    pub auth: Vec<u8>,
    pub data: Vec<u8>,
}

impl NvIndex {
    fn kind(&self) -> u32 {
        self.attrs >> 4 & 0xF
    }

    fn written(&self) -> bool {
        self.attrs & nva::WRITTEN != 0
    }

    pub fn public(&self, index: u32) -> Vec<u8> {
        let mut w = Vec::new();
        w.p32(index);
        w.p16(self.alg);
        w.p32(self.attrs);
        w.blob(&self.policy);
        w.p16(self.data.len() as u16);
        w
    }

    pub fn name(&self, index: u32) -> Vec<u8> {
        let mut n = self.alg.to_be_bytes().to_vec();
        n.extend(hash(self.alg, &[&self.public(index)]));
        n
    }

    /// What a start does to the locks and to temporary contents.
    pub fn restart(&mut self) {
        self.attrs &= !nva::READ_LOCKED;
        if self.attrs & nva::WRITE_DEFINE == 0 || !self.written() {
            self.attrs &= !nva::WRITE_LOCKED;
        }
        if self.attrs & nva::CLEAR_ST_CLEAR != 0 && self.kind() != COUNTER {
            self.attrs &= !nva::WRITTEN;
        }
    }

    /// Up to `size` bytes at `offset`, for TPM2_NV_Read and the like.
    pub fn read(&self, offset: usize, size: usize) -> Res<&[u8]> {
        if !self.written() {
            return Err(rc::NV_UNINITIALIZED);
        }
        self.data.get(offset..offset + size).ok_or(rc::NV_RANGE)
    }

    fn u64(&self) -> u64 {
        self.data
            .as_slice()
            .try_into()
            .map_or(0, u64::from_be_bytes)
    }
}

impl Tpm {
    fn index(&mut self, h: u32) -> Res<&mut NvIndex> {
        self.perm.nv.get_mut(&h).ok_or(rc::HANDLE)
    }

    /// May `auth` read or write the index?
    pub(crate) fn nv_access(&self, auth: u32, index: u32, write: bool) -> Res<()> {
        let n = self.perm.nv.get(&index).ok_or(rc::HANDLE)?;
        let (pp, owner, locked) = if write {
            (nva::PP_WRITE, nva::OWNER_WRITE, nva::WRITE_LOCKED)
        } else {
            (nva::PP_READ, nva::OWNER_READ, nva::READ_LOCKED)
        };
        let ok = match auth {
            rh::OWNER => n.attrs & owner != 0,
            rh::PLATFORM => n.attrs & pp != 0,
            h => h == index, // the attributes were checked with the auth
        };
        if !ok {
            return Err(rc::NV_AUTHORIZATION);
        }
        if n.attrs & locked != 0 {
            return Err(rc::NV_LOCKED);
        }
        Ok(())
    }

    pub(crate) fn nv_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        match code {
            cc::NV_DEFINE_SPACE => {
                let auth = r.auth()?;
                let mut p = Reader::new(r.blob()?);
                let index = p.u32()?;
                let mut n = NvIndex {
                    alg: p.u16()?,
                    attrs: p.u32()?,
                    policy: p.blob_max(64)?,
                    auth,
                    data: Vec::new(),
                };
                let size = p.u16()? as usize;
                self.define(h[0], index, &mut n, size).param(2)?;
                self.perm.nv.insert(index, n);
            }
            cc::NV_UNDEFINE_SPACE => {
                let n = self.index(h[1])?;
                if n.attrs & nva::POLICY_DELETE != 0 {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                if h[0] != rh::PLATFORM
                    && (h[0] != rh::OWNER || n.attrs & nva::PLATFORM_CREATE != 0)
                {
                    return Err(rc::NV_AUTHORIZATION);
                }
                self.perm.nv.remove(&h[1]);
            }
            cc::NV_UNDEFINE_SPACE_SPECIAL => {
                if h[1] != rh::PLATFORM {
                    return Err(rc::VALUE).handle(2);
                }
                if self.index(h[0])?.attrs & nva::POLICY_DELETE == 0 {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                self.perm.nv.remove(&h[0]);
            }
            cc::NV_READ_PUBLIC => {
                let n = self.index(h[0])?;
                let mut w = Vec::new();
                w.blob(&n.public(h[0]));
                w.blob(&n.name(h[0]));
                return Ok(w.into());
            }
            cc::NV_READ => {
                let (size, offset) = (r.u16()? as usize, r.u16()? as usize);
                self.nv_access(h[0], h[1], false)?;
                if size > MAX_BUFFER {
                    return Err(rc::VALUE).param(1);
                }
                let mut w = Vec::new();
                w.blob(self.index(h[1])?.read(offset, size)?);
                return Ok(w.into());
            }
            cc::NV_WRITE => {
                let data = r.blob_max(MAX_BUFFER)?;
                let offset = r.u16()? as usize;
                self.nv_access(h[0], h[1], true)?;
                let n = self.index(h[1])?;
                if n.kind() != ORDINARY {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                let size = n.data.len();
                if offset + data.len() > size
                    || (n.attrs & nva::WRITE_ALL != 0 && data.len() != size)
                {
                    return Err(rc::NV_RANGE);
                }
                if !n.written() {
                    n.data.fill(0xFF);
                }
                n.data[offset..offset + data.len()].copy_from_slice(&data);
                n.attrs |= nva::WRITTEN;
            }
            cc::NV_INCREMENT => {
                self.nv_access(h[0], h[1], true)?;
                let max = self.perm.max_counter;
                let n = self.index(h[1])?;
                if n.kind() != COUNTER {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                // A new counter starts above all those that existed.
                let v = if n.written() { n.u64() } else { max } + 1;
                n.data = v.to_be_bytes().to_vec();
                n.attrs |= nva::WRITTEN;
                self.perm.max_counter = max.max(v);
            }
            cc::NV_SET_BITS => {
                let bits = r.u64()?;
                self.nv_access(h[0], h[1], true)?;
                let n = self.index(h[1])?;
                if n.kind() != BITS {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                let old = if n.written() { n.u64() } else { 0 };
                n.data = (old | bits).to_be_bytes().to_vec();
                n.attrs |= nva::WRITTEN;
            }
            cc::NV_EXTEND => {
                let data = r.blob_max(MAX_BUFFER)?;
                self.nv_access(h[0], h[1], true)?;
                let n = self.index(h[1])?;
                if n.kind() != EXTEND {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                if !n.written() {
                    n.data.fill(0);
                }
                n.data = hash(n.alg, &[&n.data, &data]);
                n.attrs |= nva::WRITTEN;
            }
            cc::NV_WRITE_LOCK => {
                match self.nv_access(h[0], h[1], true) {
                    Err(rc::NV_LOCKED) => {}
                    r => r?,
                }
                let n = self.index(h[1])?;
                if n.attrs & (nva::WRITE_DEFINE | nva::WRITE_ST_CLEAR) == 0 {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                n.attrs |= nva::WRITE_LOCKED;
            }
            cc::NV_READ_LOCK => {
                match self.nv_access(h[0], h[1], false) {
                    Err(rc::NV_LOCKED) => {}
                    r => r?,
                }
                let n = self.index(h[1])?;
                if n.attrs & nva::READ_ST_CLEAR == 0 {
                    return Err(rc::ATTRIBUTES).handle(2);
                }
                n.attrs |= nva::READ_LOCKED;
            }
            cc::NV_GLOBAL_WRITE_LOCK => {
                for n in self.perm.nv.values_mut() {
                    if n.attrs & nva::GLOBAL_LOCK != 0 {
                        n.attrs |= nva::WRITE_LOCKED;
                    }
                }
            }
            cc::NV_CHANGE_AUTH => {
                let auth = r.auth()?;
                let n = self.index(h[0])?;
                if auth.len() > hash_size(n.alg).unwrap_or(0) {
                    return Err(rc::SIZE).param(1);
                }
                n.auth = auth;
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(Reply::default())
    }

    fn define(&self, auth: u32, index: u32, n: &mut NvIndex, size: usize) -> Res<()> {
        let digest = hash_size(n.alg).ok_or(rc::HASH)?;
        let a = n.attrs;
        if index >> 24 != 1 {
            return Err(rc::VALUE);
        }
        if a & nva::RESERVED != 0 {
            return Err(rc::RESERVED_BITS);
        }
        if (!n.policy.is_empty() && n.policy.len() != digest) || n.auth.len() > digest {
            return Err(rc::SIZE);
        }
        let platform = match auth {
            rh::OWNER => false,
            rh::PLATFORM => true,
            _ => return Err(rc::VALUE).handle(1),
        };
        let writers = nva::PP_WRITE | nva::OWNER_WRITE | nva::AUTH_WRITE | nva::POLICY_WRITE;
        let readers = nva::PP_READ | nva::OWNER_READ | nva::AUTH_READ | nva::POLICY_READ;
        if a & (nva::WRITTEN | nva::WRITE_LOCKED | nva::READ_LOCKED) != 0
            || a & writers == 0
            || a & readers == 0
            || (a & nva::PLATFORM_CREATE != 0) != platform
            || (a & nva::POLICY_DELETE != 0 && !platform)
            || (n.kind() == COUNTER && a & nva::CLEAR_ST_CLEAR != 0)
        {
            return Err(rc::ATTRIBUTES);
        }
        let right_size = match n.kind() {
            ORDINARY => size <= MAX_INDEX_SIZE,
            COUNTER | BITS => size == 8,
            EXTEND => size == digest,
            _ => return Err(rc::ATTRIBUTES),
        };
        if !right_size {
            return Err(rc::SIZE);
        }
        if self.perm.nv.contains_key(&index) {
            return Err(rc::NV_DEFINED);
        }
        let used: usize = self.perm.nv.values().map(|n| n.data.len()).sum();
        if used + size > MAX_SPACE || self.perm.nv.len() >= MAX_INDEXES {
            return Err(rc::NV_SPACE);
        }
        n.data = vec![0; size];
        Ok(())
    }
}
