//! Policy sessions: the commands that build a policy digest and the check
//! of what a session promised when it is used.

use crate::auth::{Command, Reply, cc, digest_len};
use crate::crypto::{hash, hmac, same};
use crate::object::attr;
use crate::wire::*;
use crate::{Policy, Session, Tpm};
use serde::{Deserialize, Serialize};

/// What the policy commands left in a session.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct PolicyState {
    pub digest: Vec<u8>,
    pub command: Option<u32>,
    /// Digest of the only command, set of names or template allowed.
    pub cp_hash: Vec<u8>,
    pub name_hash: Vec<u8>,
    pub template: Vec<u8>,
    pub auth_value: bool,
    pub password: bool,
    pub pcr_counter: Option<u32>,
    /// Milliseconds since power on.
    pub timeout: Option<u64>,
    pub nv_written: Option<bool>,
    /// 0: any.
    pub locality: u8,
}

impl Session {
    pub fn reset_policy(&mut self, now: u64) {
        self.state = PolicyState {
            digest: vec![0; digest_len(self.hash)],
            ..Default::default()
        };
        self.start = now;
    }

    fn extend(&mut self, code: u32, parts: &[&[u8]]) {
        let code = code.to_be_bytes();
        let all = [&[&self.state.digest[..], &code], parts].concat();
        self.state.digest = hash(self.hash, &all);
    }

    /// PolicyUpdate() of the specification.
    fn extend_ref(&mut self, code: u32, name: &[u8], policy_ref: &[u8]) {
        self.extend(code, &[name]);
        self.state.digest = hash(self.hash, &[&self.state.digest, policy_ref]);
    }

    fn zero(&mut self) {
        self.state.digest.fill(0);
    }

    fn set_cp_hash(&mut self, h: &[u8]) -> Res<()> {
        if h.is_empty() {
            return Ok(());
        }
        if h.len() != digest_len(self.hash) {
            return Err(rc::SIZE);
        }
        if !self.state.cp_hash.is_empty() && self.state.cp_hash != h {
            return Err(rc::CPHASH);
        }
        self.state.cp_hash = h.to_vec();
        Ok(())
    }

    fn set_command(&mut self, code: u32) -> Res<()> {
        if self.state.command.is_some_and(|c| c != code) {
            return Err(rc::VALUE);
        }
        self.state.command = Some(code);
        Ok(())
    }
}

/// `a op b` of TPM2_PolicyNV and TPM2_PolicyCounterTimer.
fn compare(op: u16, a: &[u8], b: &[u8]) -> Res<bool> {
    use std::cmp::Ordering::*;
    let unsigned = a.cmp(b);
    let negative = |v: &[u8]| v.first().is_some_and(|x| x & 0x80 != 0);
    let signed = match (negative(a), negative(b)) {
        (true, false) => Less,
        (false, true) => Greater,
        _ => unsigned,
    };
    Ok(match op {
        0 => unsigned == Equal,
        1 => unsigned != Equal,
        2 => signed == Greater,
        3 => unsigned == Greater,
        4 => signed == Less,
        5 => unsigned == Less,
        6 => signed != Less,
        7 => unsigned != Less,
        8 => signed != Greater,
        9 => unsigned != Greater,
        10 => a.iter().zip(b).all(|(x, y)| x & y == *y),
        11 => a.iter().zip(b).all(|(x, y)| x & y == 0),
        _ => return Err(rc::VALUE),
    })
}

impl Tpm {
    fn policy(&mut self, h: u32) -> Res<&mut Session> {
        self.vol
            .sessions
            .get_mut(&h)
            .filter(|s| s.policy)
            .ok_or(rc::VALUE)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn check_policy(
        &self,
        s: &Session,
        cmd: &Command,
        role: char,
        wanted: Policy,
        entity: u32,
        names: &[Vec<u8>],
        cp_hash: &dyn Fn(u16) -> Vec<u8>,
        params: &[u8],
    ) -> Res<()> {
        let p = &s.state;
        let (a, digest) = wanted.ok_or(rc::POLICY_FAIL)?;
        if a != s.hash || !same(&digest, &p.digest) {
            return Err(rc::POLICY_FAIL);
        }
        if p.timeout.is_some_and(|t| t < self.time()) {
            return Err(rc::EXPIRED);
        }
        if p.pcr_counter.is_some_and(|c| c != self.vol.pcr_counter) {
            return Err(rc::PCR_CHANGED);
        }
        match p.command {
            Some(c) if c != cmd.code => return Err(rc::POLICY_CC),
            // These roles want the policy to name the command.
            None if role != 'U' => return Err(rc::POLICY_FAIL),
            _ => {}
        }
        if p.locality != 0 && !(p.locality < 32 && p.locality & 1 != 0) {
            return Err(rc::POLICY_FAIL); // commands come from locality 0
        }
        if !p.cp_hash.is_empty() && p.cp_hash != cp_hash(s.hash) {
            return Err(rc::POLICY_FAIL);
        }
        let all: Vec<&[u8]> = names.iter().map(|n| &n[..]).collect();
        if !p.name_hash.is_empty() && p.name_hash != hash(s.hash, &all) {
            return Err(rc::POLICY_FAIL);
        }
        if !p.template.is_empty() {
            let mut r = Reader::new(params);
            r.blob()?;
            let creates = matches!(
                cmd.code,
                cc::CREATE | cc::CREATE_PRIMARY | cc::CREATE_LOADED
            );
            if !creates || p.template != hash(s.hash, &[r.blob()?]) {
                return Err(rc::POLICY_FAIL);
            }
        }
        if let Some(w) = p.nv_written {
            let n = self.perm.nv.get(&entity).ok_or(rc::POLICY_FAIL)?;
            if (n.attrs & crate::nv::nva::WRITTEN != 0) != w {
                return Err(rc::POLICY_FAIL);
            }
        }
        Ok(())
    }

    /// Common part of PolicySigned, PolicySecret and PolicyTicket: checks
    /// and records the nonce, the command and the expiration.
    fn promise(&mut self, h: u32, nonce: &[u8], cp_hash: &[u8], timeout: Option<u64>) -> Res<()> {
        let now = self.time();
        let s = self.policy(h)?;
        if !s.trial {
            if !nonce.is_empty() && nonce != s.nonce_tpm {
                return Err(rc::NONCE).param(1);
            }
            if timeout.is_some_and(|t| t < now) {
                return Err(rc::EXPIRED).param(4);
            }
        }
        s.set_cp_hash(cp_hash).param(2)?;
        if let Some(t) = timeout {
            s.state.timeout = Some(s.state.timeout.map_or(t, |old| old.min(t)));
        }
        Ok(())
    }

    fn expiry(&self, h: u32, seconds: i32, nonce: &[u8]) -> Option<u64> {
        // Counted from the start of the session if its nonce was signed.
        let start = match self.vol.sessions.get(&h) {
            Some(s) if !nonce.is_empty() => s.start,
            _ => self.time(),
        };
        (seconds != 0).then(|| start + seconds.unsigned_abs() as u64 * 1000)
    }

    fn auth_ticket(&self, tag: u16, hierarchy: u32, parts: &[&[u8]], timeout: &[u8]) -> Vec<u8> {
        // A ticket dies with the power: it carries the key of the contexts.
        let tag = tag.to_be_bytes();
        let all = [&[&tag[..], timeout, &self.vol.context_key], parts].concat();
        hmac(alg::SHA256, &self.proof(hierarchy), &all)
    }

    /// The timeout and ticket at the end of PolicySigned and PolicySecret.
    fn ticket_reply(
        &self,
        tag: u16,
        entity: u32,
        seconds: i32,
        timeout: Option<u64>,
        parts: &[&[u8]],
    ) -> Vec<u8> {
        let mut w = Vec::new();
        match timeout {
            Some(t) if seconds < 0 => {
                let t = t.to_be_bytes();
                let hierarchy = self.hierarchy_of(entity);
                w.blob(&t);
                w.p16(tag);
                w.p32(hierarchy);
                w.blob(&self.auth_ticket(tag, hierarchy, parts, &t));
            }
            _ => {
                w.blob(&[]);
                w.p16(tag);
                w.p32(rh::NULL);
                w.blob(&[]);
            }
        }
        w
    }

    pub(crate) fn policy_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        match code {
            cc::POLICY_SECRET => {
                let nonce = r.blob()?;
                let cp_hash = r.blob()?;
                let policy_ref = r.blob_max(64)?;
                let seconds = r.u32()? as i32;
                let name = self.name_of(h[0]);
                let timeout = self.expiry(h[1], seconds, nonce);
                self.promise(h[1], nonce, cp_hash, timeout)?;
                self.policy(h[1])?.extend_ref(code, &name, &policy_ref);
                let parts = [cp_hash, &policy_ref, &name];
                let w = self.ticket_reply(st::AUTH_SECRET, h[0], seconds, timeout, &parts);
                return Ok(w.into());
            }
            cc::POLICY_SIGNED => {
                let nonce = r.blob()?;
                let cp_hash = r.blob()?;
                let policy_ref = r.blob_max(64)?;
                let expiration = r.u32()?;
                let timeout = self.expiry(h[1], expiration as i32, nonce);
                let key = self.object(h[0])?.clone();
                self.promise(h[1], nonce, cp_hash, timeout)?;
                if !self.policy(h[1])?.trial {
                    let sig = crate::commands::Signature::read(r).param(5)?;
                    let a = sig.hash;
                    let digest = hash(a, &[nonce, &expiration.to_be_bytes(), cp_hash, &policy_ref]);
                    key.verify(&digest, &sig).param(5)?;
                }
                self.policy(h[1])?.extend_ref(code, &key.name, &policy_ref);
                let parts = [cp_hash, &policy_ref, &key.name];
                let w =
                    self.ticket_reply(st::AUTH_SIGNED, h[0], expiration as i32, timeout, &parts);
                return Ok(w.into());
            }
            cc::POLICY_TICKET => {
                let timeout = r.blob()?;
                let cp_hash = r.blob()?;
                let policy_ref = r.blob_max(64)?;
                let name = r.blob()?;
                let (tag, hierarchy, mac) = (r.u16()?, r.u32()?, r.blob()?);
                let t: [u8; 8] = timeout.try_into().map_err(|_| rc::VALUE).param(1)?;
                let good = self.auth_ticket(tag, hierarchy, &[cp_hash, &policy_ref, name], timeout);
                if !same(mac, &good) {
                    return Err(rc::TICKET).param(5);
                }
                let code = match tag {
                    st::AUTH_SECRET => cc::POLICY_SECRET,
                    st::AUTH_SIGNED => cc::POLICY_SIGNED,
                    _ => return Err(rc::TICKET).param(5),
                };
                self.promise(h[0], &[], cp_hash, Some(u64::from_be_bytes(t)))?;
                self.policy(h[0])?.extend_ref(code, name, &policy_ref);
            }
            cc::POLICY_OR => {
                let n = r.u32()?;
                if !(2..=8).contains(&n) {
                    return Err(rc::SIZE).param(1);
                }
                let list = (0..n).map(|_| r.blob()).collect::<Res<Vec<_>>>()?;
                let s = self.policy(h[0])?;
                if !s.trial && !list.contains(&&s.state.digest[..]) {
                    return Err(rc::VALUE).param(1);
                }
                s.zero();
                s.extend(code, &list);
            }
            cc::POLICY_PCR => {
                let given = r.blob()?;
                let sel = crate::commands::read_selection(r).param(2)?;
                let a = self.policy(h[0])?.hash;
                let (sel, mut digest) = self.selected_pcrs(&sel, a);
                let counter = self.vol.pcr_counter;
                let s = self.policy(h[0])?;
                if s.trial {
                    if !given.is_empty() {
                        digest = given.to_vec();
                    }
                } else {
                    if s.state.pcr_counter.is_some_and(|c| c != counter) {
                        return Err(rc::PCR_CHANGED);
                    }
                    if !given.is_empty() && given != digest {
                        return Err(rc::VALUE).param(1);
                    }
                    s.state.pcr_counter = Some(counter);
                }
                s.extend(code, &[&sel, &digest]);
            }
            cc::POLICY_LOCALITY => {
                let l = r.u8()?;
                let s = self.policy(h[0])?;
                let old = s.state.locality;
                let new = if old == 0 { l } else { old & l };
                if new == 0 || (old != 0 && (old < 32) != (l < 32)) {
                    return Err(rc::RANGE).param(1);
                }
                s.state.locality = new;
                s.extend(code, &[&[l]]);
            }
            cc::POLICY_NV => {
                let operand = r.blob()?;
                let (offset, op) = (r.u16()?, r.u16()?);
                let name = self.name_of(h[1]);
                if !self.policy(h[2])?.trial {
                    self.nv_access(h[0], h[1], false)?;
                    let n = self.perm.nv.get(&h[1]).ok_or(rc::HANDLE)?;
                    let v = n.read(offset as usize, operand.len())?;
                    if !compare(op, v, operand).param(3)? {
                        return Err(0x126); // TPM_RC_POLICY
                    }
                }
                let s = self.policy(h[2])?;
                let args = hash(s.hash, &[operand, &offset.to_be_bytes(), &op.to_be_bytes()]);
                s.extend(code, &[&args, &name]);
            }
            cc::POLICY_COUNTER_TIMER => {
                let operand = r.blob()?;
                let (offset, op) = (r.u16()?, r.u16()?);
                let info = self.time_info();
                let s = self.policy(h[0])?;
                if !s.trial {
                    let at = offset as usize;
                    let v = info.get(at..at + operand.len()).ok_or(rc::RANGE)?;
                    if !compare(op, v, operand).param(3)? {
                        return Err(0x126);
                    }
                }
                let args = hash(s.hash, &[operand, &offset.to_be_bytes(), &op.to_be_bytes()]);
                s.extend(code, &[&args]);
            }
            cc::POLICY_COMMAND_CODE => {
                let c = r.u32()?;
                Command::find(c).ok_or(rc::POLICY_CC).param(1)?;
                let s = self.policy(h[0])?;
                s.set_command(c).param(1)?;
                s.extend(code, &[&c.to_be_bytes()]);
            }
            cc::POLICY_CP_HASH | cc::POLICY_NAME_HASH | cc::POLICY_TEMPLATE => {
                let d = r.blob()?;
                let s = self.policy(h[0])?;
                if d.len() != digest_len(s.hash) {
                    return Err(rc::SIZE).param(1);
                }
                match code {
                    cc::POLICY_CP_HASH => s.set_cp_hash(d)?,
                    cc::POLICY_NAME_HASH if s.state.name_hash.is_empty() => {
                        s.state.name_hash = d.to_vec()
                    }
                    cc::POLICY_TEMPLATE if s.state.template.is_empty() => {
                        s.state.template = d.to_vec()
                    }
                    _ => return Err(rc::CPHASH),
                }
                s.extend(code, &[d]);
            }
            cc::POLICY_DUPLICATION_SELECT => {
                let (object, parent) = (r.blob()?, r.blob()?);
                let include = r.yes_no()?;
                let s = self.policy(h[0])?;
                if !s.state.name_hash.is_empty() || !s.state.cp_hash.is_empty() {
                    return Err(rc::CPHASH);
                }
                s.set_command(cc::DUPLICATE)?;
                s.state.name_hash = hash(s.hash, &[object, parent]);
                let first = if include { object } else { &[] };
                s.extend(code, &[first, parent, &[include as u8]]);
            }
            cc::POLICY_AUTHORIZE => {
                let approved = r.blob()?;
                let policy_ref = r.blob_max(64)?;
                let key = r.blob()?;
                let (tag, hierarchy, mac) = (r.u16()?, r.u32()?, r.blob()?);
                let s = self.policy(h[0])?.clone();
                if !s.trial {
                    if approved != s.state.digest {
                        return Err(rc::VALUE).param(1);
                    }
                    let a = key
                        .get(..2)
                        .map(|b| u16::from_be_bytes([b[0], b[1]]))
                        .filter(|a| digest_len(*a) != 0)
                        .ok_or(rc::HASH)
                        .param(3)?;
                    let digest = hash(a, &[approved, &policy_ref]);
                    if tag != st::VERIFIED
                        || !same(mac, &self.verified_ticket(hierarchy, &digest, key))
                    {
                        return Err(rc::TICKET).param(4);
                    }
                }
                let s = self.policy(h[0])?;
                s.zero();
                s.extend_ref(code, key, &policy_ref);
            }
            cc::POLICY_AUTHORIZE_NV => {
                let name = self.name_of(h[1]);
                if !self.policy(h[2])?.trial {
                    self.nv_access(h[0], h[1], false)?;
                    let s = self.policy(h[2])?.clone();
                    let n = self.perm.nv.get(&h[1]).ok_or(rc::HANDLE)?;
                    let v = n.read(0, 2 + s.state.digest.len())?;
                    if v[..2] != s.hash.to_be_bytes() || v[2..] != s.state.digest {
                        return Err(rc::VALUE);
                    }
                }
                let s = self.policy(h[2])?;
                s.zero();
                s.extend(code, &[&name]);
            }
            cc::POLICY_AUTH_VALUE | cc::POLICY_PASSWORD => {
                let s = self.policy(h[0])?;
                s.state.password = code == cc::POLICY_PASSWORD;
                s.state.auth_value = !s.state.password;
                s.extend(cc::POLICY_AUTH_VALUE, &[]); // the same digest
            }
            cc::POLICY_NV_WRITTEN => {
                let w = r.yes_no()?;
                let s = self.policy(h[0])?;
                if s.state.nv_written.is_some_and(|old| old != w) {
                    return Err(rc::VALUE).param(1);
                }
                s.state.nv_written = Some(w);
                s.extend(code, &[&[w as u8]]);
            }
            cc::POLICY_GET_DIGEST => {
                let mut w = Vec::new();
                w.blob(&self.policy(h[0])?.state.digest);
                return Ok(w.into());
            }
            cc::POLICY_RESTART => {
                let now = self.time();
                self.policy(h[0])?.reset_policy(now);
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(Reply::default())
    }

    /// The hierarchy an entity belongs to.
    pub(crate) fn hierarchy_of(&self, h: u32) -> u32 {
        match h {
            rh::OWNER | rh::ENDORSEMENT | rh::PLATFORM | rh::NULL => h,
            _ => match self.object(h) {
                Ok(o) if !o.public.has(attr::ST_CLEAR) => o.hierarchy,
                Ok(_) => rh::NULL,
                Err(_) => rh::OWNER,
            },
        }
    }
}
