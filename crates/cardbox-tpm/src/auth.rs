//! From the bytes of a command to its execution: handles, sessions,
//! authorizations and parameter encryption.

use crate::crypto::{self, hash, hash_size, kdfa};
use crate::nv::nva;
use crate::object::attr;
use crate::wire::*;
use crate::{MAX_COMMAND, Policy, SessionSym, Slot, Tpm};

/// Session attributes.
const CONTINUE: u8 = 0x01;
const AUDIT: u8 = 0x80 | 0x02 | 0x04;
const DECRYPT: u8 = 0x20;
const ENCRYPT: u8 = 0x40;

/// A command: its handles, and what it does with sessions.
pub struct Command {
    pub code: u32,
    /// One letter per handle: '-' without authorization, 'U'ser, 'A'dmin
    /// or 'D'uplication role.
    pub handles: &'static str,
    /// 'h' returns a handle, 'n' writes non volatile memory, 'f' flushes
    /// its first handle, 'd' and 'e': the first parameter of the command
    /// and of the response is a sized buffer, which can be encrypted.
    pub flags: &'static str,
}

const fn c(code: u32, handles: &'static str, flags: &'static str) -> Command {
    Command {
        code,
        handles,
        flags,
    }
}

pub mod cc {
    pub const NV_UNDEFINE_SPACE_SPECIAL: u32 = 0x11F;
    pub const EVICT_CONTROL: u32 = 0x120;
    pub const HIERARCHY_CONTROL: u32 = 0x121;
    pub const NV_UNDEFINE_SPACE: u32 = 0x122;
    pub const CHANGE_EPS: u32 = 0x124;
    pub const CHANGE_PPS: u32 = 0x125;
    pub const CLEAR: u32 = 0x126;
    pub const CLEAR_CONTROL: u32 = 0x127;
    pub const CLOCK_SET: u32 = 0x128;
    pub const HIERARCHY_CHANGE_AUTH: u32 = 0x129;
    pub const NV_DEFINE_SPACE: u32 = 0x12A;
    pub const PCR_ALLOCATE: u32 = 0x12B;
    pub const SET_PRIMARY_POLICY: u32 = 0x12E;
    pub const CLOCK_RATE_ADJUST: u32 = 0x130;
    pub const CREATE_PRIMARY: u32 = 0x131;
    pub const NV_GLOBAL_WRITE_LOCK: u32 = 0x132;
    pub const NV_INCREMENT: u32 = 0x134;
    pub const NV_SET_BITS: u32 = 0x135;
    pub const NV_EXTEND: u32 = 0x136;
    pub const NV_WRITE: u32 = 0x137;
    pub const NV_WRITE_LOCK: u32 = 0x138;
    pub const DA_LOCK_RESET: u32 = 0x139;
    pub const DA_PARAMETERS: u32 = 0x13A;
    pub const NV_CHANGE_AUTH: u32 = 0x13B;
    pub const PCR_EVENT: u32 = 0x13C;
    pub const PCR_RESET: u32 = 0x13D;
    pub const SEQUENCE_COMPLETE: u32 = 0x13E;
    pub const INCREMENTAL_SELF_TEST: u32 = 0x142;
    pub const SELF_TEST: u32 = 0x143;
    pub const STARTUP: u32 = 0x144;
    pub const SHUTDOWN: u32 = 0x145;
    pub const STIR_RANDOM: u32 = 0x146;
    pub const ACTIVATE_CREDENTIAL: u32 = 0x147;
    pub const CERTIFY: u32 = 0x148;
    pub const POLICY_NV: u32 = 0x149;
    pub const CERTIFY_CREATION: u32 = 0x14A;
    pub const DUPLICATE: u32 = 0x14B;
    pub const GET_TIME: u32 = 0x14C;
    pub const NV_READ: u32 = 0x14E;
    pub const NV_READ_LOCK: u32 = 0x14F;
    pub const OBJECT_CHANGE_AUTH: u32 = 0x150;
    pub const POLICY_SECRET: u32 = 0x151;
    pub const CREATE: u32 = 0x153;
    pub const ECDH_ZGEN: u32 = 0x154;
    pub const HMAC: u32 = 0x155;
    pub const IMPORT: u32 = 0x156;
    pub const LOAD: u32 = 0x157;
    pub const QUOTE: u32 = 0x158;
    pub const RSA_DECRYPT: u32 = 0x159;
    pub const HMAC_START: u32 = 0x15B;
    pub const SEQUENCE_UPDATE: u32 = 0x15C;
    pub const SIGN: u32 = 0x15D;
    pub const UNSEAL: u32 = 0x15E;
    pub const POLICY_SIGNED: u32 = 0x160;
    pub const CONTEXT_LOAD: u32 = 0x161;
    pub const CONTEXT_SAVE: u32 = 0x162;
    pub const ECDH_KEYGEN: u32 = 0x163;
    pub const ENCRYPT_DECRYPT: u32 = 0x164;
    pub const FLUSH_CONTEXT: u32 = 0x165;
    pub const LOAD_EXTERNAL: u32 = 0x167;
    pub const MAKE_CREDENTIAL: u32 = 0x168;
    pub const NV_READ_PUBLIC: u32 = 0x169;
    pub const POLICY_AUTHORIZE: u32 = 0x16A;
    pub const POLICY_AUTH_VALUE: u32 = 0x16B;
    pub const POLICY_COMMAND_CODE: u32 = 0x16C;
    pub const POLICY_COUNTER_TIMER: u32 = 0x16D;
    pub const POLICY_CP_HASH: u32 = 0x16E;
    pub const POLICY_LOCALITY: u32 = 0x16F;
    pub const POLICY_NAME_HASH: u32 = 0x170;
    pub const POLICY_OR: u32 = 0x171;
    pub const POLICY_TICKET: u32 = 0x172;
    pub const READ_PUBLIC: u32 = 0x173;
    pub const RSA_ENCRYPT: u32 = 0x174;
    pub const START_AUTH_SESSION: u32 = 0x176;
    pub const VERIFY_SIGNATURE: u32 = 0x177;
    pub const ECC_PARAMETERS: u32 = 0x178;
    pub const GET_CAPABILITY: u32 = 0x17A;
    pub const GET_RANDOM: u32 = 0x17B;
    pub const GET_TEST_RESULT: u32 = 0x17C;
    pub const HASH: u32 = 0x17D;
    pub const PCR_READ: u32 = 0x17E;
    pub const POLICY_PCR: u32 = 0x17F;
    pub const POLICY_RESTART: u32 = 0x180;
    pub const READ_CLOCK: u32 = 0x181;
    pub const PCR_EXTEND: u32 = 0x182;
    pub const NV_CERTIFY: u32 = 0x184;
    pub const EVENT_SEQUENCE_COMPLETE: u32 = 0x185;
    pub const HASH_SEQUENCE_START: u32 = 0x186;
    pub const POLICY_DUPLICATION_SELECT: u32 = 0x188;
    pub const POLICY_GET_DIGEST: u32 = 0x189;
    pub const TEST_PARMS: u32 = 0x18A;
    pub const POLICY_PASSWORD: u32 = 0x18C;
    pub const POLICY_NV_WRITTEN: u32 = 0x18F;
    pub const POLICY_TEMPLATE: u32 = 0x190;
    pub const CREATE_LOADED: u32 = 0x191;
    pub const POLICY_AUTHORIZE_NV: u32 = 0x192;
    pub const ENCRYPT_DECRYPT_2: u32 = 0x193;
}

/// Every command, by increasing code.
pub const COMMANDS: &[Command] = &[
    c(cc::NV_UNDEFINE_SPACE_SPECIAL, "AU", "n"),
    c(cc::EVICT_CONTROL, "U-", "n"),
    c(cc::HIERARCHY_CONTROL, "U", "n"),
    c(cc::NV_UNDEFINE_SPACE, "U-", "n"),
    c(cc::CHANGE_EPS, "U", "n"),
    c(cc::CHANGE_PPS, "U", "n"),
    c(cc::CLEAR, "U", "n"),
    c(cc::CLEAR_CONTROL, "U", "n"),
    c(cc::CLOCK_SET, "U", "n"),
    c(cc::HIERARCHY_CHANGE_AUTH, "U", "nd"),
    c(cc::NV_DEFINE_SPACE, "U", "nd"),
    c(cc::PCR_ALLOCATE, "U", "n"),
    c(cc::SET_PRIMARY_POLICY, "U", "nd"),
    c(cc::CLOCK_RATE_ADJUST, "U", ""),
    c(cc::CREATE_PRIMARY, "U", "hde"),
    c(cc::NV_GLOBAL_WRITE_LOCK, "U", "n"),
    c(cc::NV_INCREMENT, "U-", "n"),
    c(cc::NV_SET_BITS, "U-", "n"),
    c(cc::NV_EXTEND, "U-", "nd"),
    c(cc::NV_WRITE, "U-", "nd"),
    c(cc::NV_WRITE_LOCK, "U-", "n"),
    c(cc::DA_LOCK_RESET, "U", "n"),
    c(cc::DA_PARAMETERS, "U", "n"),
    c(cc::NV_CHANGE_AUTH, "A", "nd"),
    c(cc::PCR_EVENT, "U", "d"),
    c(cc::PCR_RESET, "U", ""),
    c(cc::SEQUENCE_COMPLETE, "U", "def"),
    c(cc::INCREMENTAL_SELF_TEST, "", ""),
    c(cc::SELF_TEST, "", ""),
    c(cc::STARTUP, "", "n"),
    c(cc::SHUTDOWN, "", "n"),
    c(cc::STIR_RANDOM, "", "d"),
    c(cc::ACTIVATE_CREDENTIAL, "AU", "de"),
    c(cc::CERTIFY, "AU", "de"),
    c(cc::POLICY_NV, "U--", "d"),
    c(cc::CERTIFY_CREATION, "U-", "de"),
    c(cc::DUPLICATE, "D-", "de"),
    c(cc::GET_TIME, "UU", "de"),
    c(cc::NV_READ, "U-", "e"),
    c(cc::NV_READ_LOCK, "U-", "n"),
    c(cc::OBJECT_CHANGE_AUTH, "A-", "de"),
    c(cc::POLICY_SECRET, "U-", "de"),
    c(cc::CREATE, "U", "de"),
    c(cc::ECDH_ZGEN, "U", "de"),
    c(cc::HMAC, "U", "de"),
    c(cc::IMPORT, "U", "de"),
    c(cc::LOAD, "U", "hde"),
    c(cc::QUOTE, "U", "de"),
    c(cc::RSA_DECRYPT, "U", "de"),
    c(cc::HMAC_START, "U", "hd"),
    c(cc::SEQUENCE_UPDATE, "U", "d"),
    c(cc::SIGN, "U", "d"),
    c(cc::UNSEAL, "U", "e"),
    c(cc::POLICY_SIGNED, "--", "de"),
    c(cc::CONTEXT_LOAD, "", "h"),
    c(cc::CONTEXT_SAVE, "-", ""),
    c(cc::ECDH_KEYGEN, "-", "e"),
    c(cc::ENCRYPT_DECRYPT, "U", "e"),
    c(cc::FLUSH_CONTEXT, "", ""),
    c(cc::LOAD_EXTERNAL, "", "hde"),
    c(cc::MAKE_CREDENTIAL, "-", "de"),
    c(cc::NV_READ_PUBLIC, "-", "e"),
    c(cc::POLICY_AUTHORIZE, "-", "d"),
    c(cc::POLICY_AUTH_VALUE, "-", ""),
    c(cc::POLICY_COMMAND_CODE, "-", ""),
    c(cc::POLICY_COUNTER_TIMER, "-", "d"),
    c(cc::POLICY_CP_HASH, "-", "d"),
    c(cc::POLICY_LOCALITY, "-", ""),
    c(cc::POLICY_NAME_HASH, "-", "d"),
    c(cc::POLICY_OR, "-", ""),
    c(cc::POLICY_TICKET, "-", "d"),
    c(cc::READ_PUBLIC, "-", "e"),
    c(cc::RSA_ENCRYPT, "-", "de"),
    c(cc::START_AUTH_SESSION, "--", "hde"),
    c(cc::VERIFY_SIGNATURE, "-", "d"),
    c(cc::ECC_PARAMETERS, "", ""),
    c(cc::GET_CAPABILITY, "", ""),
    c(cc::GET_RANDOM, "", "e"),
    c(cc::GET_TEST_RESULT, "", "e"),
    c(cc::HASH, "", "de"),
    c(cc::PCR_READ, "", ""),
    c(cc::POLICY_PCR, "-", "d"),
    c(cc::POLICY_RESTART, "-", ""),
    c(cc::READ_CLOCK, "", ""),
    c(cc::PCR_EXTEND, "U", ""),
    c(cc::NV_CERTIFY, "UU-", "de"),
    c(cc::EVENT_SEQUENCE_COMPLETE, "UU", "d"),
    c(cc::HASH_SEQUENCE_START, "", "hd"),
    c(cc::POLICY_DUPLICATION_SELECT, "-", "d"),
    c(cc::POLICY_GET_DIGEST, "-", "e"),
    c(cc::TEST_PARMS, "", ""),
    c(cc::POLICY_PASSWORD, "-", ""),
    c(cc::POLICY_NV_WRITTEN, "-", ""),
    c(cc::POLICY_TEMPLATE, "-", "d"),
    c(cc::CREATE_LOADED, "U", "hde"),
    c(cc::POLICY_AUTHORIZE_NV, "U--", ""),
    c(cc::ENCRYPT_DECRYPT_2, "U", "de"),
];

impl Command {
    pub fn find(code: u32) -> Option<&'static Command> {
        COMMANDS
            .binary_search_by_key(&code, |c| c.code)
            .ok()
            .map(|i| &COMMANDS[i])
    }

    pub fn has(&self, flag: char) -> bool {
        self.flags.contains(flag)
    }

    /// TPMA_CC.
    pub fn attributes(&self) -> u32 {
        let extensive = matches!(self.code, cc::CLEAR | cc::CHANGE_EPS | cc::CHANGE_PPS);
        self.code
            | (self.has('n') as u32) << 22
            | (extensive as u32) << 23
            | (self.has('f') as u32) << 24
            | (self.handles.len() as u32) << 25
            | (self.has('h') as u32) << 28
    }
}

/// One entry of the authorization area.
struct Auth {
    handle: u32,
    nonce: Vec<u8>,
    attrs: u8,
    hmac: Vec<u8>,
}

/// What a command returns.
#[derive(Default)]
pub struct Reply {
    pub handle: Option<u32>,
    pub params: Vec<u8>,
}

impl From<Vec<u8>> for Reply {
    fn from(params: Vec<u8>) -> Self {
        Reply {
            handle: None,
            params,
        }
    }
}

fn trimmed(a: &[u8]) -> &[u8] {
    let n = a.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    &a[..n]
}

impl Tpm {
    pub(crate) fn run(&mut self, command: &[u8]) -> Res<Vec<u8>> {
        let mut r = Reader::new(command);
        let header = |e| {
            if e == rc::INSUFFICIENT {
                rc::COMMAND_SIZE
            } else {
                e
            }
        };
        let tag = r.u16().map_err(header)?;
        if tag != st::NO_SESSIONS && tag != st::SESSIONS {
            return Err(rc::BAD_TAG);
        }
        let size = r.u32().map_err(header)? as usize;
        let code = r.u32().map_err(header)?;
        if size != command.len() || size > MAX_COMMAND {
            return Err(rc::COMMAND_SIZE);
        }
        let cmd = Command::find(code).ok_or(rc::COMMAND_CODE)?;
        if !self.vol.started && code != cc::STARTUP {
            return Err(rc::INITIALIZE);
        }
        self.heal();

        let mut handles = Vec::new();
        for i in 0..cmd.handles.len() {
            let h = r.u32().handle(i as u32 + 1)?;
            self.check_handle(h, i as u32)?;
            handles.push(h);
        }
        let needed = cmd.handles.chars().filter(|c| *c != '-').count();
        let mut auths = Vec::new();
        if tag == st::SESSIONS {
            let n = r.u32()? as usize;
            let mut a = Reader::new(r.take(n).map_err(|_| rc::AUTHSIZE)?);
            while !a.is_empty() {
                if auths.len() == 3 {
                    return Err(rc::AUTHSIZE);
                }
                auths.push(Auth {
                    handle: a.u32().map_err(|_| rc::AUTHSIZE)?,
                    nonce: a.blob().map_err(|_| rc::AUTHSIZE)?.to_vec(),
                    attrs: a.u8().map_err(|_| rc::AUTHSIZE)?,
                    hmac: a.blob().map_err(|_| rc::AUTHSIZE)?.to_vec(),
                });
            }
            if auths.is_empty() {
                return Err(rc::AUTHSIZE);
            }
        }
        if auths.len() < needed {
            return Err(rc::AUTH_MISSING);
        }
        if auths.is_empty() {
            let reply = self.dispatch(cmd, &handles, &mut r)?;
            self.dirty |= cmd.has('n');
            let mut w = Vec::new();
            w.p16(st::NO_SESSIONS);
            w.p32(0);
            w.p32(0);
            if let Some(h) = reply.handle {
                w.p32(h);
            }
            w.raw(&reply.params);
            return Ok(sized(w));
        }

        let mut params = r.rest().to_vec();
        let names: Vec<Vec<u8>> = handles.iter().map(|h| self.name_of(*h)).collect();
        self.authorize(cmd, &handles, &names, &auths, needed, &params)?;
        // The session that encrypts the parameters also uses the
        // authorization of the entity it authorizes, as it was then.
        let encrypter = auths.iter().position(|a| a.attrs & ENCRYPT != 0);
        if let Some(i) = auths.iter().position(|a| a.attrs & DECRYPT != 0) {
            let extra = handles.get(i).filter(|_| i < needed);
            let extra = extra.map_or(Vec::new(), |h| self.auth_of(*h));
            let s = &self.vol.sessions[&auths[i].handle];
            crypt(s, &extra, &auths[i].nonce, &s.nonce_tpm, &mut params, true)
                .session(i as u32 + 1)?;
        }

        let reply = self.dispatch(cmd, &handles, &mut Reader::new(&params))?;
        self.dirty |= cmd.has('n');

        let mut out = reply.params;
        // New nonces, then the response is encrypted, then signed.
        for a in &auths {
            if let Some(s) = self.vol.sessions.get_mut(&a.handle) {
                s.nonce_tpm = crypto::random(s.nonce_tpm.len());
            }
        }
        let assoc = |i: usize| handles.get(i).copied().filter(|_| i < needed);
        if let Some(i) = encrypter {
            let extra = assoc(i).map_or(Vec::new(), |h| self.auth_of(h));
            if let Some(s) = self.vol.sessions.get(&auths[i].handle) {
                crypt(s, &extra, &s.nonce_tpm, &auths[i].nonce, &mut out, false)?;
            }
        }
        let mut w = Vec::new();
        w.p16(st::SESSIONS);
        w.p32(0);
        w.p32(0);
        if let Some(h) = reply.handle {
            w.p32(h);
        }
        w.p32(out.len() as u32);
        w.raw(&out);
        for (i, a) in auths.iter().enumerate() {
            let entity = assoc(i);
            let auth = entity.map_or(Vec::new(), |h| self.auth_of(h));
            let Some(s) = self.vol.sessions.get(&a.handle) else {
                // A password, or a session the command itself flushed.
                w.blob(&[]);
                w.p8(CONTINUE);
                w.blob(&[]);
                continue;
            };
            let bound =
                entity.is_some_and(|h| s.bound.as_ref() == Some(&bind(&self.name_of(h), &auth)));
            let with_auth = entity.is_some() && if s.policy { s.state.auth_value } else { !bound };
            let mut key = s.key.clone();
            if with_auth {
                key.extend(&auth);
            }
            w.blob(&s.nonce_tpm);
            w.p8(a.attrs);
            if (key.is_empty() && a.hmac.is_empty()) || (s.policy && s.state.password) {
                w.blob(&[]);
            } else {
                let rp = hash(s.hash, &[&0u32.to_be_bytes(), &code.to_be_bytes(), &out]);
                let mac = crypto::hmac(s.hash, &key, &[&rp, &s.nonce_tpm, &a.nonce, &[a.attrs]]);
                w.blob(&mac);
            }
            if a.attrs & CONTINUE == 0 {
                self.vol.sessions.remove(&a.handle);
            } else if entity.is_some() {
                let time = self.time();
                if let Some(s) = self.vol.sessions.get_mut(&a.handle).filter(|s| s.policy) {
                    s.reset_policy(time);
                }
            }
        }
        Ok(sized(w))
    }

    /// The handle refers to something (`i` counts from 0).
    fn check_handle(&self, h: u32, i: u32) -> Res<()> {
        let hierarchy = |on: bool| if on { Ok(()) } else { Err(rc::HIERARCHY) };
        match h >> 24 {
            0x00 if h < crate::PCRS as u32 => Ok(()),
            0x01 if self.perm.nv.contains_key(&h) => Ok(()),
            0x02 | 0x03 if self.vol.sessions.contains_key(&h) => Ok(()),
            0x02 | 0x03 => return Err(rc::REFERENCE_H0 + i),
            0x40 => match h {
                rh::OWNER => hierarchy(self.vol.owner_enabled),
                rh::ENDORSEMENT => hierarchy(self.vol.endorsement_enabled),
                rh::PLATFORM => hierarchy(self.vol.platform_enabled),
                rh::NULL | rh::LOCKOUT => Ok(()),
                _ => Err(rc::VALUE),
            },
            0x80 if self.vol.slots.contains_key(&h) => Ok(()),
            0x80 => return Err(rc::REFERENCE_H0 + i),
            0x81 if self.perm.persistent.contains_key(&h) => Ok(()),
            0x01 | 0x81 => Err(rc::HANDLE),
            _ => Err(rc::VALUE),
        }
        .handle(i + 1)
    }

    pub(crate) fn auth_of(&self, h: u32) -> Vec<u8> {
        match h >> 24 {
            0x01 => self.perm.nv.get(&h).map(|n| n.auth.clone()),
            0x40 => Some(match h {
                rh::OWNER => self.perm.owner_auth.clone(),
                rh::ENDORSEMENT => self.perm.endorsement_auth.clone(),
                rh::PLATFORM => self.vol.platform_auth.clone(),
                rh::LOCKOUT => self.perm.lockout_auth.clone(),
                _ => Vec::new(),
            }),
            0x80 => self.vol.slots.get(&h).map(|s| match s {
                Slot::Object(o) => o.auth().to_vec(),
                Slot::Sequence { auth, .. } => auth.clone(),
            }),
            0x81 => self.perm.persistent.get(&h).map(|o| o.auth().to_vec()),
            _ => None,
        }
        .unwrap_or_default()
    }

    fn policy_of(&self, h: u32) -> Policy {
        let some = |a: u16, p: &Vec<u8>| (!p.is_empty()).then(|| (a, p.clone()));
        match h >> 24 {
            0x01 => self.perm.nv.get(&h).and_then(|n| some(n.alg, &n.policy)),
            0x40 => match h {
                rh::OWNER => self.perm.owner_policy.clone(),
                rh::ENDORSEMENT => self.perm.endorsement_policy.clone(),
                rh::PLATFORM => self.vol.platform_policy.clone(),
                rh::LOCKOUT => self.perm.lockout_policy.clone(),
                _ => None,
            },
            _ => {
                let o = self.object(h).ok()?;
                some(o.public.name_alg, &o.public.policy)
            }
        }
    }

    /// The name of any entity.
    pub(crate) fn name_of(&self, h: u32) -> Vec<u8> {
        match h >> 24 {
            0x01 => self.perm.nv.get(&h).map_or(Vec::new(), |n| n.name(h)),
            0x80 | 0x81 => self.object(h).map_or(Vec::new(), |o| o.name.clone()),
            _ => h.to_be_bytes().to_vec(),
        }
    }

    /// Failed authorizations count against this entity's lockout.
    fn is_da(&self, h: u32) -> bool {
        match h >> 24 {
            0x01 => self
                .perm
                .nv
                .get(&h)
                .is_some_and(|n| n.attrs & nva::NO_DA == 0),
            0x80 | 0x81 => self
                .object(h)
                .is_ok_and(|o| !o.public.has(attr::NO_DA) && o.hierarchy != rh::NULL),
            _ => false,
        }
    }

    pub(crate) fn locked_out(&self) -> bool {
        self.perm.failed_tries >= self.perm.max_tries
    }

    /// Forgets failed tries as time passes.
    fn heal(&mut self) {
        let step = self.perm.recovery_time as u64 * 1000;
        let now = self.time();
        if self.perm.failed_tries == 0 || step == 0 {
            self.vol.healed_at = now;
            return;
        }
        while self.perm.failed_tries > 0 && now - self.vol.healed_at.min(now) >= step {
            self.vol.healed_at += step;
            self.perm.failed_tries -= 1;
            self.dirty = true;
        }
    }

    /// Can `h` be authorized this way for this role?
    fn check_role(&self, cmd: &Command, h: u32, role: char, policy: bool) -> Res<()> {
        let ok = match h >> 24 {
            0x01 => {
                let n = self.perm.nv.get(&h).ok_or(rc::HANDLE)?;
                let writes = matches!(
                    cmd.code,
                    cc::NV_WRITE
                        | cc::NV_EXTEND
                        | cc::NV_INCREMENT
                        | cc::NV_SET_BITS
                        | cc::NV_WRITE_LOCK
                );
                match (role, writes, policy) {
                    ('U', true, false) => n.attrs & nva::AUTH_WRITE != 0,
                    ('U', true, true) => n.attrs & nva::POLICY_WRITE != 0,
                    ('U', false, false) => n.attrs & nva::AUTH_READ != 0,
                    ('U', false, true) => n.attrs & nva::POLICY_READ != 0,
                    (_, _, policy) => policy,
                }
            }
            0x80 | 0x81 => match self.object(h) {
                Err(_) => true, // a sequence
                Ok(o) => match role {
                    'U' => policy || o.public.has(attr::USER_WITH_AUTH),
                    'A' => policy || !o.public.has(attr::ADMIN_WITH_POLICY),
                    _ => policy,
                },
            },
            _ => true,
        };
        if ok {
            Ok(())
        } else {
            Err(rc::AUTH_UNAVAILABLE)
        }
    }

    fn authorize(
        &mut self,
        cmd: &Command,
        handles: &[u32],
        names: &[Vec<u8>],
        auths: &[Auth],
        needed: usize,
        params: &[u8],
    ) -> Res<()> {
        let cp_hash = |a: u16| {
            let mut h = crypto::Hasher::new(a);
            h.update(&cmd.code.to_be_bytes());
            names.iter().for_each(|n| h.update(n));
            h.update(params);
            h.finish()
        };
        for flag in [ENCRYPT, DECRYPT] {
            if auths.iter().filter(|a| a.attrs & flag != 0).count() > 1 {
                return Err(rc::ATTRIBUTES).session(2);
            }
        }
        let other_nonce = |i: usize, flag: u8| -> Vec<u8> {
            // The first HMAC covers the nonces of the sessions that
            // encrypt, so that they cannot be taken away.
            auths
                .iter()
                .position(|a| a.attrs & flag != 0)
                .filter(|j| i == 0 && *j != 0)
                .and_then(|j| self.vol.sessions.get(&auths[j].handle))
                .map_or(Vec::new(), |s| s.nonce_tpm.clone())
        };
        let mut failed = None;
        for (i, a) in auths.iter().enumerate() {
            let n = i as u32 + 1;
            let entity = handles.get(i).copied().filter(|_| i < needed);
            let role = cmd.handles.chars().nth(i).unwrap_or('-');
            let auth = entity.map_or(Vec::new(), |h| self.auth_of(h));
            let da = entity.is_some_and(|h| self.is_da(h));
            let lockout = entity == Some(rh::LOCKOUT);
            let shut =
                (da && self.locked_out()) || (lockout && self.time() < self.vol.lockout_until);
            if a.handle == rh::PW {
                let h = entity.ok_or(rc::HANDLE).session(n)?;
                if a.attrs & !CONTINUE != 0 {
                    return Err(rc::ATTRIBUTES).session(n);
                }
                self.check_role(cmd, h, role, false)?;
                if shut {
                    return Err(rc::LOCKOUT);
                }
                if !crypto::same(trimmed(&a.hmac), &auth) {
                    failed = Some((n, da, lockout));
                    break;
                }
                continue;
            }
            if !matches!(a.handle >> 24, 2 | 3) {
                return Err(rc::VALUE).session(n);
            }
            let s = self
                .vol
                .sessions
                .get(&a.handle)
                .ok_or(rc::REFERENCE_S0 + i as u32)?;
            if auths[..i].iter().any(|b| b.handle == a.handle) {
                return Err(rc::HANDLE).session(n);
            }
            if a.attrs & AUDIT != 0
                || (a.attrs & DECRYPT != 0 && !cmd.has('d'))
                || (a.attrs & ENCRYPT != 0 && !cmd.has('e'))
                || (s.trial && entity.is_some())
            {
                return Err(rc::ATTRIBUTES).session(n);
            }
            if a.attrs & (DECRYPT | ENCRYPT) != 0 && s.sym == SessionSym::None {
                return Err(rc::SYMMETRIC).session(n);
            }
            let mut key = s.key.clone();
            let mut uses_auth = false;
            if let Some(h) = entity {
                self.check_role(cmd, h, role, s.policy)?;
                if s.policy {
                    let policy = self.policy_of(h);
                    self.check_policy(s, cmd, role, policy, h, names, &cp_hash, params)
                        .session(n)?;
                    uses_auth = s.state.auth_value || s.state.password;
                } else {
                    uses_auth = s.bound.as_ref() != Some(&bind(&names[i], &auth));
                }
                if uses_auth && shut {
                    return Err(rc::LOCKOUT);
                }
            }
            let good = if s.policy && s.state.password && entity.is_some() {
                crypto::same(trimmed(&a.hmac), &auth)
            } else {
                if uses_auth {
                    key.extend(&auth);
                }
                (key.is_empty() && a.hmac.is_empty())
                    || crypto::same(
                        &a.hmac,
                        &crypto::hmac(
                            s.hash,
                            &key,
                            &[
                                &cp_hash(s.hash),
                                &a.nonce,
                                &s.nonce_tpm,
                                &other_nonce(i, DECRYPT),
                                &if auths
                                    .iter()
                                    .any(|a| a.attrs & (DECRYPT | ENCRYPT) == DECRYPT | ENCRYPT)
                                {
                                    Vec::new() // one session does both
                                } else {
                                    other_nonce(i, ENCRYPT)
                                },
                                &[a.attrs],
                            ],
                        ),
                    )
            };
            if !good {
                failed = Some((n, da && uses_auth, lockout));
                break;
            }
        }
        let Some((n, da, lockout)) = failed else {
            return Ok(());
        };
        if lockout {
            // One try, then a pause (0: until the next start).
            let pause = match self.perm.lockout_recovery {
                0 => u64::MAX / 2,
                s => s as u64 * 1000,
            };
            self.vol.lockout_until = self.time() + pause;
        }
        if da {
            if self.perm.failed_tries == 0 {
                self.vol.healed_at = self.time();
            }
            self.perm.failed_tries += 1;
            self.dirty = true;
        }
        Err(if da { rc::AUTH_FAIL } else { rc::BAD_AUTH }).session(n)
    }
}

/// What a session bound to an entity remembers of it.
pub fn bind(name: &[u8], auth: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    b.blob(name);
    b.blob(auth);
    b
}

/// Encrypts or decrypts the sized buffer at the start of `params`.
fn crypt(
    s: &crate::Session,
    extra: &[u8],
    newer: &[u8],
    older: &[u8],
    params: &mut [u8],
    decrypt: bool,
) -> Res<()> {
    let mut r = Reader::new(params);
    let len = r.blob()?.len();
    let data = &mut params[2..2 + len];
    let key = [&s.key[..], extra].concat();
    match s.sym {
        SessionSym::None => return Err(rc::SYMMETRIC),
        SessionSym::Xor => {
            let pad = kdfa(s.hash, &key, "XOR", newer, older, len as u32 * 8);
            data.iter_mut().zip(pad).for_each(|(d, p)| *d ^= p);
        }
        SessionSym::Aes(bits) => {
            let k = kdfa(s.hash, &key, "CFB", newer, older, bits as u32 + 128);
            let (k, iv) = k.split_at(bits as usize / 8);
            crypto::cfb(k, iv.try_into().map_err(|_| rc::FAILURE)?, data, decrypt)?;
        }
    }
    Ok(())
}

fn sized(mut w: Vec<u8>) -> Vec<u8> {
    let n = w.len() as u32;
    w[2..6].copy_from_slice(&n.to_be_bytes());
    w
}

/// Length of the digests of a session hash.
pub fn digest_len(a: u16) -> usize {
    hash_size(a).unwrap_or(0)
}
