//! The commands, except those about NV indexes and policies.

use crate::auth::{COMMANDS, Command, Reply, bind, cc, digest_len};
use crate::crypto::{self, Hasher, Hmac, curve, hash, hash_size, hmac, kdfa, num, padded, same};
use crate::object::*;
use crate::wire::*;
use crate::*;

type Selection = Vec<(u16, u32)>;

/// TPML_PCR_SELECTION: a bit mask per bank.
pub fn read_selection(r: &mut Reader) -> Res<Selection> {
    let n = r.u32()?;
    if n > 16 {
        return Err(rc::SIZE);
    }
    (0..n)
        .map(|_| {
            let a = r.u16()?;
            hash_size(a).ok_or(rc::HASH)?;
            let size = r.u8()? as usize;
            if !(1..=4).contains(&size) {
                return Err(rc::VALUE);
            }
            let mut mask = [0; 4];
            mask[..size].copy_from_slice(r.take(size)?);
            Ok((a, u32::from_le_bytes(mask) & ((1 << PCRS) - 1)))
        })
        .collect()
}

fn write_selection(w: &mut Vec<u8>, s: &Selection) {
    w.p32(s.len() as u32);
    for (a, mask) in s {
        w.p16(*a);
        w.p8(3);
        w.raw(&mask.to_le_bytes()[..3]);
    }
}

/// TPMT_SIGNATURE: r is the whole signature except for ECDSA.
pub struct Signature {
    pub alg: u16,
    pub hash: u16,
    pub r: Vec<u8>,
    pub s: Vec<u8>,
}

impl Signature {
    pub fn read(r: &mut Reader) -> Res<Signature> {
        let a = r.u16()?;
        if !matches!(a, alg::RSASSA | alg::RSAPSS | alg::ECDSA | alg::HMAC) {
            return Err(rc::SCHEME);
        }
        let h = r.u16()?;
        let size = hash_size(h).ok_or(rc::HASH)?;
        let mut sig = Signature {
            alg: a,
            hash: h,
            r: Vec::new(),
            s: Vec::new(),
        };
        if a == alg::HMAC {
            sig.r = r.take(size)?.to_vec();
        } else {
            sig.r = r.blob_max(512)?;
        }
        if a == alg::ECDSA {
            sig.s = r.blob_max(512)?;
        }
        Ok(sig)
    }
}

impl Object {
    /// The scheme to use: the key's own, or the caller's if it has none.
    fn choose_scheme(&self, given: Scheme) -> Res<Scheme> {
        let own = self.public.scheme();
        if own.alg == alg::NULL {
            Ok(given)
        } else if given.alg == alg::NULL || given == own {
            Ok(own)
        } else {
            Err(rc::SCHEME)
        }
    }

    /// TPMT_SIGNATURE of a digest.
    fn sign(&self, scheme: Scheme, digest: &[u8]) -> Res<Vec<u8>> {
        if !self.public.has(attr::SIGN) {
            return Err(rc::KEY);
        }
        let secret = &self.sensitive()?.secret;
        let mut w = Vec::new();
        w.p16(scheme.alg);
        w.p16(scheme.hash);
        if Some(digest.len()) != hash_size(scheme.hash) {
            return Err(rc::SIZE);
        }
        match (self.public.params, scheme.alg) {
            (Params::Rsa { .. }, alg::RSASSA | alg::RSAPSS) => {
                let len = self.public.unique.len();
                let block = if scheme.alg == alg::RSASSA {
                    crypto::rsassa_pad(scheme.hash, digest, len)?
                } else {
                    crypto::pss_pad(scheme.hash, digest, len)?
                };
                w.blob(&self.rsa_private(&block)?);
            }
            (Params::Ecc { curve: c, .. }, alg::ECDSA) => {
                let c = curve(c).ok_or(rc::CURVE)?;
                let (r, s) = c.ecdsa_sign(&num(secret), digest);
                w.blob(&padded(&r, c.size()));
                w.blob(&padded(&s, c.size()));
            }
            (Params::KeyedHash { .. }, alg::HMAC) => w.raw(&hmac(scheme.hash, secret, &[digest])),
            _ => return Err(rc::SCHEME),
        }
        Ok(w)
    }

    pub(crate) fn verify(&self, digest: &[u8], sig: &Signature) -> Res<()> {
        let public = &self.public;
        let ok = match (public.params, sig.alg) {
            (Params::Rsa { .. }, alg::RSASSA | alg::RSAPSS) => {
                let block = crypto::rsa_public(&public.unique, &sig.r).unwrap_or_default();
                if sig.r.len() != public.unique.len() {
                    false
                } else if sig.alg == alg::RSASSA {
                    Ok(block) == crypto::rsassa_pad(sig.hash, digest, public.unique.len())
                } else {
                    crypto::pss_verify(sig.hash, digest, &block)
                }
            }
            (Params::Ecc { curve: c, .. }, alg::ECDSA) => {
                let c = curve(c).ok_or(rc::CURVE)?;
                c.ecdsa_verify(&public.point(), digest, &num(&sig.r), &num(&sig.s))
            }
            (Params::KeyedHash { .. }, alg::HMAC) => same(
                &sig.r,
                &hmac(sig.hash, &self.sensitive()?.secret, &[digest]),
            ),
            _ => return Err(rc::SCHEME),
        };
        if ok { Ok(()) } else { Err(rc::SIGNATURE) }
    }

    /// Hash and key of a keyed hash object used for HMAC.
    fn hmac_key(&self, given: u16) -> Res<(u16, &[u8])> {
        let Params::KeyedHash { scheme, .. } = self.public.params else {
            return Err(rc::TYPE);
        };
        if self.public.has(attr::RESTRICTED) || !self.public.has(attr::SIGN) {
            return Err(rc::ATTRIBUTES);
        }
        let h = match (scheme.hash, given) {
            (alg::NULL, h) | (h, alg::NULL) => h,
            (h, g) if h == g => h,
            _ => return Err(rc::VALUE),
        };
        hash_size(h).ok_or(rc::VALUE)?;
        Ok((h, &self.sensitive()?.secret))
    }
}

/// The inputs of the commands that create objects.
struct Creation {
    outside: Vec<u8>,
    pcrs: Selection,
}

fn read_sensitive_create(r: &mut Reader) -> Res<(Vec<u8>, Vec<u8>)> {
    let mut s = Reader::new(r.blob()?);
    Ok((s.auth()?, s.blob()?.to_vec()))
}

fn sized_sensitive(o: &Object) -> Res<Vec<u8>> {
    let mut w = Vec::new();
    w.blob(&o.sensitive()?.bytes(o.public.params.type_alg()));
    Ok(w)
}

impl Tpm {
    pub(crate) fn object(&self, h: u32) -> Res<&Object> {
        match h >> 24 {
            0x80 => match self.vol.slots.get(&h) {
                Some(Slot::Object(o)) => Ok(o),
                _ => Err(rc::MODE),
            },
            0x81 => self.perm.persistent.get(&h).ok_or(rc::HANDLE),
            _ => Err(rc::TYPE),
        }
    }

    pub(crate) fn proof(&self, hierarchy: u32) -> Vec<u8> {
        match hierarchy {
            rh::OWNER => &self.perm.owner_proof,
            rh::ENDORSEMENT => &self.perm.endorsement_proof,
            rh::PLATFORM => &self.perm.platform_proof,
            _ => &self.vol.null_proof,
        }
        .clone()
    }

    fn add_slot(&mut self, s: Slot) -> Res<u32> {
        let h = (0..MAX_TRANSIENT)
            .map(|i| 0x8000_0000 + i)
            .find(|h| !self.vol.slots.contains_key(h))
            .ok_or(rc::OBJECT_MEMORY)?;
        self.vol.slots.insert(h, s);
        Ok(h)
    }

    /// A storage key with its secret.
    fn parent(&self, h: u32) -> Res<&Object> {
        let o = self.object(h)?;
        if !o.public.is_parent() || o.sensitive.is_none() {
            return Err(rc::TYPE);
        }
        Ok(o)
    }

    // ---- PCRs --------------------------------------------------------------

    /// The marshalled selection of the banks that exist, and the digest of
    /// the PCRs in it.
    pub(crate) fn selected_pcrs(&self, sel: &Selection, a: u16) -> (Vec<u8>, Vec<u8>) {
        let mut h = Hasher::new(a);
        let mut real = Selection::new();
        for (bank, mask) in sel {
            let found = BANKS.iter().position(|b| b == bank);
            real.push((*bank, if found.is_some() { *mask } else { 0 }));
            for i in (0..PCRS).filter(|i| mask >> i & 1 != 0) {
                if let Some(b) = found {
                    h.update(&self.vol.banks[b][i]);
                }
            }
        }
        let mut w = Vec::new();
        write_selection(&mut w, &real);
        (w, h.finish())
    }

    fn extend_pcr(&mut self, h: u32, digests: &[(u16, Vec<u8>)]) -> Res<()> {
        if h == rh::NULL {
            return Ok(());
        }
        let i = h as usize;
        if (17..=22).contains(&i) {
            return Err(rc::LOCALITY);
        }
        for (a, d) in digests {
            if let Some(b) = BANKS.iter().position(|x| x == a) {
                let pcr = &mut self.vol.banks[b][i];
                *pcr = hash(*a, &[pcr, d]);
            }
        }
        if i != 16 && i != 23 {
            self.vol.pcr_counter = self.vol.pcr_counter.wrapping_add(1);
        }
        Ok(())
    }

    // ---- attestation -------------------------------------------------------

    /// TPMS_CLOCK_INFO.
    fn clock_info(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.p64(self.clock());
        w.p32(self.perm.reset_count);
        w.p32(self.perm.restart_count);
        w.p8(1);
        w
    }

    /// TPMS_TIME_INFO.
    pub(crate) fn time_info(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.p64(self.time());
        w.raw(&self.clock_info());
        w
    }

    /// Signs a TPMS_ATTEST; without a key the signature is empty.
    fn attest(&self, tag: u16, key: u32, extra: &[u8], given: Scheme, body: &[u8]) -> Res<Vec<u8>> {
        let o = match key {
            rh::NULL => None,
            h => Some(self.object(h)?),
        };
        let mut a = Vec::new();
        a.p32(GENERATED);
        a.p16(tag);
        a.blob(o.map_or(&[], |o| &o.qualified_name));
        a.blob(extra);
        a.raw(&self.clock_info());
        a.p64(FIRMWARE_VERSION);
        a.raw(body);
        let mut w = Vec::new();
        w.blob(&a);
        match o {
            None => w.p16(alg::NULL),
            Some(o) => {
                let s = o.choose_scheme(given)?;
                hash_size(s.hash).ok_or(rc::SCHEME)?;
                w.raw(&o.sign(s, &hash(s.hash, &[&a]))?);
            }
        }
        Ok(w)
    }

    fn put_ticket(w: &mut Vec<u8>, tag: u16, hierarchy: u32, mac: &[u8]) {
        w.p16(tag);
        w.p32(hierarchy);
        w.blob(if hierarchy == rh::NULL { &[] } else { mac });
    }

    pub(crate) fn verified_ticket(&self, hierarchy: u32, digest: &[u8], name: &[u8]) -> Vec<u8> {
        let tag = st::VERIFIED.to_be_bytes();
        hmac(alg::SHA256, &self.proof(hierarchy), &[&tag, digest, name])
    }

    fn creation_ticket(&self, hierarchy: u32, name: &[u8], digest: &[u8]) -> Vec<u8> {
        let tag = st::CREATION.to_be_bytes();
        hmac(alg::SHA256, &self.proof(hierarchy), &[&tag, name, digest])
    }

    /// The ticket that says that a digest is not of attested data.
    fn put_hash_ticket(&self, w: &mut Vec<u8>, hierarchy: u32, a: u16, digest: &[u8], head: &[u8]) {
        let hierarchy = if head == GENERATED.to_be_bytes() {
            rh::NULL
        } else {
            hierarchy
        };
        Self::put_ticket(
            w,
            st::HASHCHECK,
            hierarchy,
            &self.hash_ticket(hierarchy, a, digest),
        );
    }

    fn hash_ticket(&self, hierarchy: u32, a: u16, digest: &[u8]) -> Vec<u8> {
        let tag = st::HASHCHECK.to_be_bytes();
        let parts: [&[u8]; 3] = [&tag, &a.to_be_bytes(), digest];
        hmac(alg::SHA256, &self.proof(hierarchy), &parts)
    }

    // ---- objects -------------------------------------------------------------

    /// Checks that the public area fits below its parent (None: a primary).
    fn check_family(public: &Public, parent: Option<&Object>) -> Res<()> {
        public.check()?;
        hash_size(public.name_alg).ok_or(rc::HASH)?;
        let fixed_parent = public.has(attr::FIXED_PARENT);
        let fixed_tpm = public.has(attr::FIXED_TPM);
        let parent_fixed = parent.is_none_or(|p| p.public.has(attr::FIXED_TPM));
        let ok = if parent_fixed {
            fixed_tpm == fixed_parent && !(fixed_tpm && public.has(attr::ENCRYPTED_DUPLICATION))
        } else {
            !fixed_tpm
        };
        if ok { Ok(()) } else { Err(rc::ATTRIBUTES) }
    }

    /// Adds creationData, creationHash and creationTicket to a response.
    fn put_creation(&self, w: &mut Vec<u8>, o: &Object, parent: Option<&Object>, c: &Creation) {
        let a = o.public.name_alg;
        let (sel, digest) = self.selected_pcrs(&c.pcrs, a);
        let mut d = Vec::new();
        d.raw(&sel);
        d.blob(&digest);
        d.p8(1); // locality 0
        match parent {
            Some(p) => {
                d.p16(p.public.name_alg);
                d.blob(&p.name);
                d.blob(&p.qualified_name);
            }
            None => {
                d.p16(alg::NULL);
                d.blob(&o.hierarchy.to_be_bytes());
                d.blob(&o.hierarchy.to_be_bytes());
            }
        }
        d.blob(&c.outside);
        let digest = hash(a, &[&d]);
        w.blob(&d);
        w.blob(&digest);
        let mac = self.creation_ticket(o.hierarchy, &o.name, &digest);
        Self::put_ticket(w, st::CREATION, o.hierarchy, &mac);
    }

    fn primary(
        &self,
        hierarchy: u32,
        mut public: Public,
        auth: Vec<u8>,
        data: Vec<u8>,
    ) -> Res<Object> {
        let seed = match hierarchy {
            rh::OWNER => &self.perm.owner_seed,
            rh::ENDORSEMENT => &self.perm.endorsement_seed,
            rh::PLATFORM => &self.perm.platform_seed,
            rh::NULL => &self.vol.null_seed,
            _ => return Err(rc::HIERARCHY).handle(1),
        };
        Self::check_family(&public, None).param(2)?;
        let context = hash(alg::SHA256, &[&public.bytes(), &data]);
        let mut rng = crypto::SeededRandom::new(seed, context);
        let s = generate(&mut public, auth, data, &mut rng).param(2)?;
        Ok(Self::assemble(
            public,
            Some(s),
            hierarchy,
            &hierarchy.to_be_bytes(),
        ))
    }

    fn assemble(
        public: Public,
        sensitive: Option<Sensitive>,
        hierarchy: u32,
        parent_qn: &[u8],
    ) -> Object {
        let name = public.name();
        Object {
            qualified_name: qualified(public.name_alg, parent_qn, &name),
            name,
            public,
            sensitive,
            hierarchy,
            external: false,
        }
    }

    fn child(
        &self,
        parent: &Object,
        mut public: Public,
        auth: Vec<u8>,
        data: Vec<u8>,
    ) -> Res<Object> {
        Self::check_family(&public, Some(parent)).param(2)?;
        let s = generate(&mut public, auth, data, &mut crypto::SystemRandom).param(2)?;
        Ok(Self::assemble(
            public,
            Some(s),
            parent.hierarchy,
            &parent.qualified_name,
        ))
    }

    fn private_of(parent: &Object, o: &Object) -> Res<Vec<u8>> {
        Protection::by(parent)?.wrap(sized_sensitive(o)?, &o.name, true)
    }

    fn object_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let mut w = Vec::new();
        let mut handle = None;
        match code {
            cc::CREATE_PRIMARY | cc::CREATE => {
                let (auth, data) = read_sensitive_create(r).param(1)?;
                let public = Public::read_sized(r).param(2)?;
                let creation = Creation {
                    outside: r.blob_max(64).param(3)?,
                    pcrs: read_selection(r).param(4)?,
                };
                if auth.len() > digest_len(public.name_alg) {
                    return Err(rc::SIZE).param(1);
                }
                if code == cc::CREATE {
                    let parent = self.parent(h[0]).handle(1)?;
                    let o = self.child(parent, public, auth, data)?;
                    w.blob(&Self::private_of(parent, &o)?);
                    w.blob(&o.public.bytes());
                    self.put_creation(&mut w, &o, Some(parent), &creation);
                } else {
                    let o = self.primary(h[0], public, auth, data)?;
                    w.blob(&o.public.bytes());
                    self.put_creation(&mut w, &o, None, &creation);
                    w.blob(&o.name);
                    handle = Some(self.add_slot(Slot::Object(Box::new(o)))?);
                }
            }
            cc::CREATE_LOADED => {
                let (auth, data) = read_sensitive_create(r).param(1)?;
                let public = Public::read_sized(r).param(2)?;
                let (o, private) = if h[0] >> 24 == 0x40 {
                    (self.primary(h[0], public, auth, data)?, Vec::new())
                } else {
                    let parent = self.parent(h[0]).handle(1)?;
                    let o = self.child(parent, public, auth, data)?;
                    let private = Self::private_of(parent, &o)?;
                    (o, private)
                };
                w.blob(&private);
                w.blob(&o.public.bytes());
                w.blob(&o.name);
                handle = Some(self.add_slot(Slot::Object(Box::new(o)))?);
            }
            cc::LOAD => {
                let private = r.blob()?;
                let public = Public::read_sized(r).param(2)?;
                let parent = self.parent(h[0]).handle(1)?;
                Self::check_family(&public, Some(parent)).param(2)?;
                let data = Protection::by(parent)?
                    .unwrap(private, &public.name(), true)
                    .param(1)?;
                let mut s = Reader::new(&data);
                let s = Sensitive::read(public.params.type_alg(), &mut Reader::new(s.blob()?))?;
                check_binding(&public, &s).param(1)?;
                let o = Self::assemble(public, Some(s), parent.hierarchy, &parent.qualified_name);
                w.blob(&o.name);
                handle = Some(self.add_slot(Slot::Object(Box::new(o)))?);
            }
            cc::LOAD_EXTERNAL => {
                let private = r.blob()?;
                let public = Public::read_sized(r).param(2)?;
                let hierarchy = r.u32()?;
                if !matches!(
                    hierarchy,
                    rh::OWNER | rh::ENDORSEMENT | rh::PLATFORM | rh::NULL
                ) {
                    return Err(rc::VALUE).param(3);
                }
                let mut s = None;
                if !private.is_empty() {
                    if hierarchy != rh::NULL {
                        return Err(rc::HIERARCHY).param(3);
                    }
                    if public.attrs & (attr::FIXED_TPM | attr::FIXED_PARENT | attr::RESTRICTED) != 0
                    {
                        return Err(rc::ATTRIBUTES).param(2);
                    }
                    let kind = public.params.type_alg();
                    let read = Sensitive::read(kind, &mut Reader::new(private)).param(1)?;
                    check_binding(&public, &read).param(1)?;
                    s = Some(read);
                }
                if let Params::Ecc { curve: c, .. } = public.params
                    && !curve(c).ok_or(rc::CURVE)?.contains(&public.point())
                {
                    return Err(rc::ECC_POINT).param(2);
                }
                if let Params::Rsa { bits, .. } = public.params
                    && public.unique.len() != bits as usize / 8
                {
                    return Err(rc::KEY_SIZE).param(2);
                }
                let mut o = Self::assemble(public, s, hierarchy, &hierarchy.to_be_bytes());
                o.external = true;
                w.blob(&o.name);
                handle = Some(self.add_slot(Slot::Object(Box::new(o)))?);
            }
            cc::READ_PUBLIC => {
                let o = self.object(h[0]).handle(1)?;
                w.blob(&o.public.bytes());
                w.blob(&o.name);
                w.blob(&o.qualified_name);
            }
            cc::OBJECT_CHANGE_AUTH => {
                let auth = r.auth()?;
                let mut o = self.object(h[0]).handle(1)?.clone();
                let parent = self.parent(h[1]).handle(2)?;
                if qualified(o.public.name_alg, &parent.qualified_name, &o.name) != o.qualified_name
                {
                    return Err(rc::TYPE).handle(2);
                }
                if auth.len() > digest_len(o.public.name_alg) {
                    return Err(rc::SIZE).param(1);
                }
                o.sensitive.as_mut().ok_or(rc::AUTH_UNAVAILABLE)?.auth = auth;
                w.blob(&Self::private_of(parent, &o)?);
            }
            cc::UNSEAL => {
                let o = self.object(h[0]).handle(1)?;
                if !matches!(o.public.params, Params::KeyedHash { .. }) {
                    return Err(rc::TYPE).handle(1);
                }
                if o.public.attrs & (attr::RESTRICTED | attr::SIGN | attr::DECRYPT) != 0 {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                w.blob(&o.sensitive()?.secret);
            }
            cc::EVICT_CONTROL => {
                let at = r.u32()?;
                let owner = 0x8100_0000..0x8180_0000;
                let platform = 0x8180_0000..0x8200_0000;
                let mine = match h[0] {
                    rh::OWNER => owner.contains(&at),
                    rh::PLATFORM => owner.contains(&at) || platform.contains(&at),
                    _ => return Err(rc::VALUE).handle(1),
                };
                if !mine {
                    return Err(rc::RANGE).param(1);
                }
                if h[1] >> 24 == 0x81 {
                    if h[1] != at {
                        return Err(rc::HANDLE).handle(2);
                    }
                    self.perm.persistent.remove(&at);
                } else {
                    let o = self.object(h[1]).handle(2)?.clone();
                    if o.external || o.sensitive.is_none() || o.public.has(attr::ST_CLEAR) {
                        return Err(rc::ATTRIBUTES).handle(2);
                    }
                    if o.hierarchy == rh::NULL
                        || (o.hierarchy == rh::PLATFORM) != (h[0] == rh::PLATFORM)
                    {
                        return Err(rc::HIERARCHY).handle(2);
                    }
                    if self.perm.persistent.contains_key(&at) {
                        return Err(rc::NV_DEFINED);
                    }
                    if self.perm.persistent.len() >= MAX_PERSISTENT {
                        return Err(rc::NV_SPACE);
                    }
                    self.perm.persistent.insert(at, o);
                }
            }
            cc::MAKE_CREDENTIAL => {
                let credential = r.blob_max(64)?;
                let name = r.blob()?;
                let key = self.object(h[0]).handle(1)?;
                if !key.public.is_parent() {
                    return Err(rc::TYPE).handle(1);
                }
                if credential.len() > digest_len(key.public.name_alg) {
                    return Err(rc::SIZE).param(1);
                }
                let (seed, secret) = key.share_secret("IDENTITY")?;
                let mut inner = Vec::new();
                inner.blob(&credential);
                w.blob(&Protection::new(&key.public, &seed)?.wrap(inner, name, false)?);
                w.blob(&secret);
            }
            cc::ACTIVATE_CREDENTIAL => {
                let (blob, secret) = (r.blob()?, r.blob()?);
                let name = self.object(h[0]).handle(1)?.name.clone();
                let key = self.parent(h[1]).handle(2)?;
                let seed = key.recover_secret("IDENTITY", secret).param(2)?;
                let inner = Protection::new(&key.public, &seed)?
                    .unwrap(blob, &name, false)
                    .param(1)?;
                w.blob(Reader::new(&inner).blob()?);
            }
            cc::DUPLICATE => {
                let mut key = r.blob()?.to_vec();
                let sym = Sym::read(r).param(2)?;
                let o = self.object(h[0]).handle(1)?;
                if o.public.has(attr::FIXED_PARENT) {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                let target = match h[1] {
                    rh::NULL => None,
                    t => Some(self.object(t).handle(2)?),
                };
                if target.is_some_and(|t| !t.public.is_parent()) {
                    return Err(rc::TYPE).handle(2);
                }
                if o.public.has(attr::ENCRYPTED_DUPLICATION) {
                    if sym.is_none() {
                        return Err(rc::SYMMETRIC).param(2);
                    }
                    if target.is_none() {
                        return Err(rc::HIERARCHY).handle(2);
                    }
                }
                let mut data = sized_sensitive(o)?;
                let mut key_out = Vec::new();
                if let Some(s) = sym {
                    let len = s.bits as usize / 8;
                    if key.is_empty() {
                        key = crypto::random(len);
                        key_out.clone_from(&key);
                    } else if key.len() != len {
                        return Err(rc::SIZE).param(1);
                    }
                    let mut inner = Vec::new();
                    inner.blob(&hash(o.public.name_alg, &[&data, &o.name]));
                    inner.raw(&data);
                    crypto::cfb(&key, &[0; 16], &mut inner, false)?;
                    data = inner;
                }
                let mut secret = Vec::new();
                if let Some(t) = target {
                    let (seed, s) = t.share_secret("DUPLICATE")?;
                    data = Protection::new(&t.public, &seed)?.wrap(data, &o.name, false)?;
                    secret = s;
                }
                w.blob(&key_out);
                w.blob(&data);
                w.blob(&secret);
            }
            cc::IMPORT => {
                let key = r.blob()?;
                let public = Public::read_sized(r).param(2)?;
                let mut data = r.blob()?.to_vec();
                let secret = r.blob()?;
                let sym = Sym::read(r).param(5)?;
                let parent = self.parent(h[0]).handle(1)?;
                if public.attrs & (attr::FIXED_TPM | attr::FIXED_PARENT) != 0 {
                    return Err(rc::ATTRIBUTES).param(2);
                }
                public.check().param(2)?;
                let name = public.name();
                if !secret.is_empty() {
                    let seed = parent.recover_secret("DUPLICATE", secret).param(4)?;
                    data = Protection::new(&parent.public, &seed)?
                        .unwrap(&data, &name, false)
                        .param(3)?;
                }
                if let Some(s) = sym {
                    if key.len() != s.bits as usize / 8 {
                        return Err(rc::SIZE).param(1);
                    }
                    crypto::cfb(key, &[0; 16], &mut data, true)?;
                    let mut d = Reader::new(&data);
                    let mac = d.blob().param(3)?;
                    if !same(mac, &hash(public.name_alg, &[d.rest(), &name])) {
                        return Err(rc::INTEGRITY).param(3);
                    }
                    data = d.rest().to_vec();
                }
                let kind = public.params.type_alg();
                let s = Reader::new(&data)
                    .blob()
                    .and_then(|b| Sensitive::read(kind, &mut Reader::new(b)))
                    .param(3)?;
                check_binding(&public, &s).param(3)?;
                let o = Self::assemble(public, Some(s), parent.hierarchy, &parent.qualified_name);
                w.blob(&Self::private_of(parent, &o)?);
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(Reply { handle, params: w })
    }

    // ---- use of the keys -------------------------------------------------------

    fn key_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let mut w = Vec::new();
        match code {
            cc::RSA_ENCRYPT | cc::RSA_DECRYPT => {
                let data = r.blob()?;
                let given = Scheme::read(r).param(2)?;
                let label = r.blob()?;
                let o = self.object(h[0]).handle(1)?;
                let decrypt = code == cc::RSA_DECRYPT;
                if !matches!(o.public.params, Params::Rsa { .. }) {
                    return Err(rc::KEY).handle(1);
                }
                if decrypt && (o.public.has(attr::RESTRICTED) || !o.public.has(attr::DECRYPT)) {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                if label.last().is_some_and(|z| *z != 0) {
                    return Err(rc::VALUE).param(3);
                }
                let s = o.choose_scheme(given).param(2)?;
                let len = o.public.unique.len();
                if decrypt {
                    if data.len() != len {
                        return Err(rc::SIZE).param(1);
                    }
                    let b = o.rsa_private(data).param(1)?;
                    w.blob(&match s.alg {
                        alg::NULL => b,
                        alg::RSAES => crypto::rsaes_unpad(&b).param(1)?,
                        alg::OAEP => crypto::oaep_unpad(s.hash, label, &b).param(1)?,
                        _ => return Err(rc::SCHEME).param(2),
                    });
                } else {
                    let b = match s.alg {
                        alg::NULL if data.len() <= len => padded(&num(data), len),
                        alg::NULL => return Err(rc::SIZE).param(1),
                        alg::RSAES => crypto::rsaes_pad(data, len).param(1)?,
                        alg::OAEP => crypto::oaep_pad(s.hash, label, data, len).param(1)?,
                        _ => return Err(rc::SCHEME).param(2),
                    };
                    w.blob(&crypto::rsa_public(&o.public.unique, &b).param(1)?);
                }
            }
            cc::ECDH_KEYGEN | cc::ECDH_ZGEN => {
                let o = self.object(h[0]).handle(1)?;
                let Params::Ecc { curve: c, .. } = o.public.params else {
                    return Err(rc::KEY).handle(1);
                };
                let c = curve(c).ok_or(rc::CURVE)?;
                if o.public.has(attr::RESTRICTED) || !o.public.has(attr::DECRYPT) {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                let mut point = |p: &crypto::Point| {
                    let mut b = Vec::new();
                    write_point(&mut b, p, c.size());
                    w.blob(&b);
                };
                if code == cc::ECDH_KEYGEN {
                    let (d, e) = c.generate(&mut crypto::SystemRandom);
                    point(&c.mul(&d, &o.public.point()).ok_or(rc::ECC_POINT)?);
                    point(&e);
                } else {
                    let p = read_point(&mut Reader::new(r.blob()?)).param(1)?;
                    if !c.contains(&p) {
                        return Err(rc::ECC_POINT).param(1);
                    }
                    let z = c.mul(&num(&o.sensitive()?.secret), &p);
                    point(&z.ok_or(rc::ECC_POINT)?);
                }
            }
            cc::ENCRYPT_DECRYPT | cc::ENCRYPT_DECRYPT_2 => {
                let second = code == cc::ENCRYPT_DECRYPT_2;
                let mut data = Vec::new();
                if second {
                    data = r.blob_max(MAX_BUFFER)?;
                }
                let decrypt = r.yes_no()?;
                let given = r.u16()?;
                let iv = r.blob()?;
                if !second {
                    data = r.blob_max(MAX_BUFFER)?;
                }
                let o = self.object(h[0]).handle(1)?;
                let Params::Cipher(s) = o.public.params else {
                    return Err(rc::KEY).handle(1);
                };
                // "sign" stands for encrypt in a cipher key.
                let need = if decrypt { attr::DECRYPT } else { attr::SIGN };
                if o.public.has(attr::RESTRICTED) || !o.public.has(need) {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                let mode = match (s.mode, given) {
                    (alg::NULL, m) | (m, alg::NULL) => m,
                    (m, g) if m == g => m,
                    _ => return Err(rc::MODE),
                };
                let ecb = mode == alg::ECB;
                if iv.len() != if ecb { 0 } else { 16 } {
                    return Err(rc::SIZE);
                }
                let mut v = [0; 16];
                v[..iv.len()].copy_from_slice(iv);
                crypto::aes(mode, &o.sensitive()?.secret, &mut v, &mut data, decrypt)?;
                w.blob(&data);
                w.blob(if ecb { &[] } else { &v });
            }
            cc::SIGN => {
                let digest = r.blob_max(64)?;
                let given = Scheme::read(r).param(2)?;
                let (tag, hierarchy, mac) = (r.u16()?, r.u32()?, r.blob()?);
                if tag != st::HASHCHECK {
                    return Err(rc::TAG).param(3);
                }
                let o = self.object(h[0]).handle(1)?;
                let s = o.choose_scheme(given).param(2)?;
                if !mac.is_empty() || o.public.has(attr::RESTRICTED) {
                    // A restricted key signs only what the TPM hashed.
                    if hierarchy == rh::NULL
                        || !same(mac, &self.hash_ticket(hierarchy, s.hash, &digest))
                    {
                        return Err(rc::TICKET).param(3);
                    }
                }
                w = o.sign(s, &digest)?;
            }
            cc::VERIFY_SIGNATURE => {
                let digest = r.blob_max(64)?;
                let sig = Signature::read(r).param(2)?;
                let o = self.object(h[0]).handle(1)?;
                if !o.public.has(attr::SIGN) {
                    return Err(rc::ATTRIBUTES).handle(1);
                }
                o.verify(&digest, &sig).param(2)?;
                let mac = self.verified_ticket(o.hierarchy, &digest, &o.name);
                Self::put_ticket(&mut w, st::VERIFIED, o.hierarchy, &mac);
            }
            cc::HMAC => {
                let data = r.blob_max(MAX_BUFFER)?;
                let (a, key) = self.object(h[0])?.hmac_key(r.u16()?)?;
                w.blob(&hmac(a, key, &[&data]));
            }
            cc::QUOTE => {
                let extra = r.blob_max(64)?;
                let given = Scheme::read(r).param(2)?;
                let sel = read_selection(r).param(3)?;
                let a = match h[0] {
                    rh::NULL => alg::SHA256,
                    key => {
                        self.object(key)
                            .handle(1)?
                            .choose_scheme(given)
                            .param(2)?
                            .hash
                    }
                };
                hash_size(a).ok_or(rc::SCHEME).param(2)?;
                let (mut body, digest) = self.selected_pcrs(&sel, a);
                body.blob(&digest);
                w = self.attest(st::ATTEST_QUOTE, h[0], &extra, given, &body)?;
            }
            cc::CERTIFY => {
                let extra = r.blob_max(64)?;
                let given = Scheme::read(r).param(2)?;
                let o = self.object(h[0]).handle(1)?;
                let mut body = Vec::new();
                body.blob(&o.name);
                body.blob(&o.qualified_name);
                w = self.attest(st::ATTEST_CERTIFY, h[1], &extra, given, &body)?;
            }
            cc::CERTIFY_CREATION => {
                let extra = r.blob_max(64)?;
                let digest = r.blob_max(64)?;
                let given = Scheme::read(r).param(3)?;
                let (tag, hierarchy, mac) = (r.u16()?, r.u32()?, r.blob()?);
                let name = &self.object(h[1]).handle(2)?.name;
                if tag != st::CREATION
                    || !same(mac, &self.creation_ticket(hierarchy, name, &digest))
                {
                    return Err(rc::TICKET).param(4);
                }
                let mut body = Vec::new();
                body.blob(name);
                body.blob(&digest);
                w = self.attest(st::ATTEST_CREATION, h[0], &extra, given, &body)?;
            }
            cc::GET_TIME => {
                let extra = r.blob_max(64)?;
                let given = Scheme::read(r).param(2)?;
                if h[0] != rh::ENDORSEMENT {
                    return Err(rc::VALUE).handle(1);
                }
                let mut body = self.time_info();
                body.p64(FIRMWARE_VERSION);
                w = self.attest(st::ATTEST_TIME, h[1], &extra, given, &body)?;
            }
            cc::NV_CERTIFY => {
                let extra = r.blob_max(64)?;
                let given = Scheme::read(r).param(2)?;
                let (size, offset) = (r.u16()? as usize, r.u16()?);
                self.nv_access(h[1], h[2], false)?;
                let n = self.perm.nv.get(&h[2]).ok_or(rc::HANDLE)?;
                if size > MAX_BUFFER {
                    return Err(rc::VALUE).param(3);
                }
                let mut body = Vec::new();
                body.blob(&n.name(h[2]));
                body.p16(offset);
                body.blob(n.read(offset as usize, size)?);
                w = self.attest(st::ATTEST_NV, h[0], &extra, given, &body)?;
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(w.into())
    }

    // ---- hashes ------------------------------------------------------------------

    fn hash_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let mut w = Vec::new();
        match code {
            cc::HASH => {
                let data = r.blob_max(MAX_BUFFER)?;
                let a = r.u16()?;
                hash_size(a).ok_or(rc::HASH).param(2)?;
                let hierarchy = r.u32()?;
                let digest = hash(a, &[&data]);
                w.blob(&digest);
                self.put_hash_ticket(&mut w, hierarchy, a, &digest, &data[..data.len().min(4)]);
            }
            cc::HASH_SEQUENCE_START | cc::HMAC_START => {
                let auth = r.auth()?;
                let a = r.u16()?;
                let seq = if code == cc::HMAC_START {
                    let (a, key) = self.object(h[0]).handle(1)?.hmac_key(a)?;
                    Sequence::Hmac(Hmac::new(a, key))
                } else if a == alg::NULL {
                    Sequence::Event(BANKS.map(Hasher::new).to_vec())
                } else {
                    hash_size(a).ok_or(rc::HASH).param(2)?;
                    Sequence::Hash(Hasher::new(a))
                };
                let head = Vec::new();
                let handle = Some(self.add_slot(Slot::Sequence { auth, seq, head })?);
                return Ok(Reply { handle, params: w });
            }
            cc::SEQUENCE_UPDATE | cc::SEQUENCE_COMPLETE | cc::EVENT_SEQUENCE_COMPLETE => {
                let at = *h.last().unwrap_or(&0);
                let data = r.blob_max(MAX_BUFFER)?;
                let Some(Slot::Sequence { seq, head, .. }) = self.vol.slots.get_mut(&at) else {
                    return Err(rc::MODE).handle(h.len() as u32);
                };
                match (&mut *seq, code) {
                    (Sequence::Event(_), cc::SEQUENCE_COMPLETE) => return Err(rc::MODE).handle(1),
                    (Sequence::Event(v), _) => v.iter_mut().for_each(|x| x.update(&data)),
                    (_, cc::EVENT_SEQUENCE_COMPLETE) => return Err(rc::MODE).handle(2),
                    (Sequence::Hash(x), _) => x.update(&data),
                    (Sequence::Hmac(x), _) => x.update(&data),
                }
                let more = 4 - head.len();
                head.extend(data.iter().take(more));
                if code == cc::SEQUENCE_UPDATE {
                    return Ok(Reply::default());
                }
                let (seq, head) = (seq.clone(), head.clone());
                match seq {
                    Sequence::Hash(x) => {
                        let hierarchy = r.u32()?;
                        let a = x.alg();
                        let d = x.finish();
                        w.blob(&d);
                        self.put_hash_ticket(&mut w, hierarchy, a, &d, &head);
                    }
                    Sequence::Hmac(x) => {
                        w.blob(&x.finish());
                        Self::put_ticket(&mut w, st::HASHCHECK, rh::NULL, &[]);
                    }
                    Sequence::Event(v) => {
                        let d: Vec<_> = v.into_iter().map(|x| (x.alg(), x.finish())).collect();
                        self.extend_pcr(h[0], &d).handle(1)?;
                        put_digests(&mut w, &d);
                    }
                }
                self.vol.slots.remove(&at);
            }
            cc::PCR_EVENT => {
                let data = r.blob_max(MAX_BUFFER)?;
                let d: Vec<_> = BANKS.iter().map(|a| (*a, hash(*a, &[&data]))).collect();
                self.extend_pcr(h[0], &d).handle(1)?;
                put_digests(&mut w, &d);
            }
            cc::PCR_EXTEND => {
                let n = r.u32()?;
                if n > 8 {
                    return Err(rc::SIZE).param(1);
                }
                let mut d = Vec::new();
                for _ in 0..n {
                    let a = r.u16()?;
                    let size = hash_size(a).ok_or(rc::HASH).param(1)?;
                    d.push((a, r.take(size)?.to_vec()));
                }
                self.extend_pcr(h[0], &d).handle(1)?;
            }
            cc::PCR_READ => {
                let sel = read_selection(r).param(1)?;
                let mut left = 8; // digests that fit in a response
                let mut out = Selection::new();
                let mut digests = Vec::new();
                for (a, mask) in sel {
                    let bank = BANKS.iter().position(|b| *b == a);
                    let mut got = 0;
                    for i in (0..PCRS).filter(|i| mask >> i & 1 != 0) {
                        if let Some(b) = bank.filter(|_| left > 0) {
                            digests.push(&self.vol.banks[b][i]);
                            got |= 1 << i;
                            left -= 1;
                        }
                    }
                    out.push((a, got));
                }
                w.p32(self.vol.pcr_counter);
                write_selection(&mut w, &out);
                w.p32(digests.len() as u32);
                digests.iter().for_each(|d| w.blob(d));
            }
            cc::PCR_RESET => {
                let i = h[0] as usize;
                if i != 16 && i != 23 {
                    return Err(rc::LOCALITY);
                }
                for (b, a) in BANKS.iter().enumerate() {
                    self.vol.banks[b][i] = initial_pcr(*a, i);
                }
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(w.into())
    }

    // ---- sessions and contexts -----------------------------------------------------

    fn start_session(&mut self, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let nonce = r.blob_max(64)?;
        let salt = r.blob()?;
        let kind = r.u8()?;
        let sym = match r.u16()? {
            alg::NULL => SessionSym::None,
            alg::XOR => {
                hash_size(r.u16()?).ok_or(rc::HASH).param(4)?;
                SessionSym::Xor
            }
            alg::AES => {
                let bits = r.u16()?;
                if !matches!(bits, 128 | 192 | 256) {
                    return Err(rc::KEY_SIZE).param(4);
                }
                if r.u16()? != alg::CFB {
                    return Err(rc::MODE).param(4);
                }
                SessionSym::Aes(bits)
            }
            _ => return Err(rc::SYMMETRIC).param(4),
        };
        let a = r.u16()?;
        let size = hash_size(a).ok_or(rc::HASH).param(5)?;
        if nonce.len() < 16 || nonce.len() > size {
            return Err(rc::SIZE).param(1);
        }
        if !matches!(kind, 0 | 1 | 3) {
            return Err(rc::VALUE).param(3);
        }
        let mut secret = Vec::new();
        let mut bound = None;
        if h[1] != rh::NULL {
            let auth = self.auth_of(h[1]);
            bound = (kind == 0).then(|| bind(&self.name_of(h[1]), &auth));
            secret.extend(auth);
        }
        if h[0] == rh::NULL {
            if !salt.is_empty() {
                return Err(rc::VALUE).param(2);
            }
        } else {
            let key = self.object(h[0]).handle(1)?;
            secret.extend(key.recover_secret("SECRET", salt).param(2)?);
        }
        let nonce_tpm = crypto::random(size);
        let key = if h[0] == rh::NULL && h[1] == rh::NULL {
            Vec::new()
        } else {
            kdfa(a, &secret, "ATH", &nonce_tpm, &nonce, size as u32 * 8)
        };
        if self.vol.sessions.len() >= MAX_LOADED_SESSIONS {
            return Err(rc::SESSION_MEMORY);
        }
        let base = if kind == 0 { 0x0200_0000 } else { 0x0300_0000 };
        // The number is unique among the sessions of both kinds.
        let busy = |i: u32| {
            [0x0200_0000, 0x0300_0000].iter().any(|b| {
                self.vol.sessions.contains_key(&(b + i))
                    || self.vol.saved_sessions.contains_key(&(b + i))
            })
        };
        let i = (0..MAX_ACTIVE_SESSIONS)
            .find(|i| !busy(*i))
            .ok_or(rc::SESSION_HANDLES)?;
        let mut s = Session {
            policy: kind != 0,
            trial: kind == 3,
            hash: a,
            sym,
            key,
            nonce_tpm: nonce_tpm.clone(),
            bound,
            start: 0,
            state: Default::default(),
        };
        s.reset_policy(self.time());
        self.vol.sessions.insert(base + i, s);
        let mut w = Vec::new();
        w.blob(&nonce_tpm);
        Ok(Reply {
            handle: Some(base + i),
            params: w,
        })
    }

    fn context_protection(&self, hierarchy: u32, sequence: u64, saved: u32) -> Protection {
        let mut c = sequence.to_be_bytes().to_vec();
        c.p32(saved);
        let seed = kdfa(
            alg::SHA256,
            &self.proof(hierarchy),
            "CONTEXT",
            &self.vol.context_key,
            &c,
            256,
        );
        Protection::with(alg::SHA256, seed, 256)
    }

    fn context_command(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let fail = |_| rc::FAILURE;
        let mut w = Vec::new();
        match code {
            cc::CONTEXT_SAVE => {
                let (saved, hierarchy, data) = match h[0] >> 24 {
                    2 | 3 => {
                        if self.vol.saved_sessions.len() >= MAX_ACTIVE_SESSIONS as usize {
                            return Err(rc::TOO_MANY_CONTEXTS);
                        }
                        let s = self.vol.sessions.get(&h[0]).ok_or(rc::HANDLE)?;
                        (h[0], rh::NULL, postcard::to_stdvec(s).map_err(fail)?)
                    }
                    0x80 => {
                        let s = self.vol.slots.get(&h[0]).ok_or(rc::HANDLE)?;
                        let (saved, hierarchy) = match s {
                            Slot::Object(o) if o.public.has(attr::ST_CLEAR) => {
                                (0x8000_0002, o.hierarchy)
                            }
                            Slot::Object(o) => (0x8000_0000, o.hierarchy),
                            Slot::Sequence { .. } => (0x8000_0001, rh::NULL),
                        };
                        (saved, hierarchy, postcard::to_stdvec(s).map_err(fail)?)
                    }
                    _ => return Err(rc::HANDLE).handle(1),
                };
                self.vol.context_sequence += 1;
                let n = self.vol.context_sequence;
                w.p64(n);
                w.p32(saved);
                w.p32(hierarchy);
                let p = self.context_protection(hierarchy, n, saved);
                w.blob(&p.wrap(data, &[], false)?);
                if saved == h[0] && h[0] >> 24 != 0x80 {
                    self.vol.sessions.remove(&h[0]);
                    self.vol.saved_sessions.insert(h[0], n);
                }
                Ok(w.into())
            }
            cc::CONTEXT_LOAD => {
                let (n, saved, hierarchy) = (r.u64()?, r.u32()?, r.u32()?);
                let blob = r.blob()?;
                let data = self
                    .context_protection(hierarchy, n, saved)
                    .unwrap(blob, &[], false)
                    .param(1)?;
                let handle = if matches!(saved >> 24, 2 | 3) {
                    if self.vol.saved_sessions.get(&saved) != Some(&n) {
                        return Err(rc::HANDLE).param(1); // an old copy
                    }
                    if self.vol.sessions.len() >= MAX_LOADED_SESSIONS {
                        return Err(rc::SESSION_MEMORY);
                    }
                    let s = postcard::from_bytes(&data).map_err(fail)?;
                    self.vol.saved_sessions.remove(&saved);
                    self.vol.sessions.insert(saved, s);
                    saved
                } else {
                    self.add_slot(postcard::from_bytes(&data).map_err(fail)?)?
                };
                Ok(Reply {
                    handle: Some(handle),
                    params: w,
                })
            }
            _ => {
                let h = r.u32()?;
                let found = match h >> 24 {
                    2 | 3 => {
                        self.vol.sessions.remove(&h).is_some()
                            | self.vol.saved_sessions.remove(&h).is_some()
                    }
                    0x80 => self.vol.slots.remove(&h).is_some(),
                    _ => false,
                };
                if found {
                    Ok(w.into())
                } else {
                    Err(rc::HANDLE).param(1)
                }
            }
        }
    }

    // ---- management -------------------------------------------------------------------

    fn startup(&mut self, kind: u16) -> Res<()> {
        if self.vol.started {
            return Err(rc::INITIALIZE);
        }
        match kind {
            0 => {}
            // Resuming from S3, a state these machines do not have.
            _ => return Err(rc::VALUE).param(1),
        }
        self.vol.started = true;
        self.perm.reset_count = self.perm.reset_count.wrapping_add(1);
        self.perm.restart_count = 0;
        if !self.perm.orderly {
            // Power was cut in the middle of guesses, perhaps on purpose.
            self.perm.failed_tries += (self.perm.failed_tries > 0) as u32;
        }
        self.perm.orderly = false;
        self.perm.nv.values_mut().for_each(|n| n.restart());
        self.perm
            .persistent
            .retain(|_, o| !o.public.has(attr::ST_CLEAR));
        Ok(())
    }

    /// Flushes the objects of a hierarchy.
    fn flush_hierarchy(&mut self, hierarchy: u32) {
        self.vol
            .slots
            .retain(|_, s| !matches!(s, Slot::Object(o) if o.hierarchy == hierarchy));
    }

    fn manage(&mut self, code: u32, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let hierarchy = h.first().copied().unwrap_or(rh::NULL);
        let wants = |list: &[u32]| {
            if list.contains(&hierarchy) {
                Ok(())
            } else {
                Err(rc::VALUE).handle(1)
            }
        };
        match code {
            cc::STARTUP => self.startup(r.u16()?)?,
            cc::SHUTDOWN => {
                if r.u16()? > 1 {
                    return Err(rc::VALUE).param(1);
                }
                self.perm.clock = self.clock();
                self.vol.time = 0;
                self.origin = Instant::now();
                self.perm.orderly = true;
            }
            cc::HIERARCHY_CHANGE_AUTH => {
                let auth = r.auth()?;
                if auth.len() > 32 {
                    return Err(rc::SIZE).param(1);
                }
                match hierarchy {
                    rh::OWNER => self.perm.owner_auth = auth,
                    rh::ENDORSEMENT => self.perm.endorsement_auth = auth,
                    rh::LOCKOUT => self.perm.lockout_auth = auth,
                    rh::PLATFORM => self.vol.platform_auth = auth,
                    _ => return Err(rc::VALUE).handle(1),
                }
            }
            cc::SET_PRIMARY_POLICY => {
                let d = r.blob_max(64)?;
                let a = r.u16()?;
                if d.len() != hash_size(a).unwrap_or(0) || (a != alg::NULL && d.is_empty()) {
                    return Err(rc::SIZE).param(1);
                }
                let p = (!d.is_empty()).then_some((a, d));
                match hierarchy {
                    rh::OWNER => self.perm.owner_policy = p,
                    rh::ENDORSEMENT => self.perm.endorsement_policy = p,
                    rh::LOCKOUT => self.perm.lockout_policy = p,
                    rh::PLATFORM => self.vol.platform_policy = p,
                    _ => return Err(rc::VALUE).handle(1),
                }
            }
            cc::HIERARCHY_CONTROL => {
                let (which, on) = (r.u32()?, r.yes_no()?);
                let platform = hierarchy == rh::PLATFORM;
                // The platform rules them all; the others can only give up.
                if !platform && (hierarchy != which || on) {
                    return Err(rc::AUTH_TYPE);
                }
                match which {
                    rh::OWNER => self.vol.owner_enabled = on,
                    rh::ENDORSEMENT => self.vol.endorsement_enabled = on,
                    rh::PLATFORM if !on => self.vol.platform_enabled = false,
                    rh::PLATFORM_NV => self.vol.platform_nv_enabled = on,
                    _ => return Err(rc::VALUE).param(1),
                }
                if !on {
                    self.flush_hierarchy(which);
                }
            }
            cc::CLEAR_CONTROL => {
                wants(&[rh::LOCKOUT, rh::PLATFORM])?;
                let disable = r.yes_no()?;
                if !disable && hierarchy == rh::LOCKOUT {
                    return Err(rc::AUTH_FAIL);
                }
                self.perm.disable_clear = disable;
            }
            cc::CLEAR => {
                wants(&[rh::LOCKOUT, rh::PLATFORM])?;
                if self.perm.disable_clear {
                    return Err(rc::DISABLED);
                }
                let fresh = Permanent::new();
                let old = std::mem::replace(&mut self.perm, fresh);
                let p = &mut self.perm;
                // The identity of the TPM and what the platform keeps stay.
                p.endorsement_seed = old.endorsement_seed;
                p.platform_seed = old.platform_seed;
                p.platform_proof = old.platform_proof;
                p.nv = old.nv;
                p.nv.retain(|_, n| n.attrs & crate::nv::nva::PLATFORM_CREATE != 0);
                p.max_counter = old.max_counter;
                p.persistent = old.persistent;
                p.persistent.retain(|_, o| o.hierarchy == rh::PLATFORM);
                p.orderly = false;
                self.vol.time = 0;
                self.vol.healed_at = 0;
                self.vol.lockout_until = 0;
                self.origin = Instant::now();
                self.vol.owner_enabled = true;
                self.vol.endorsement_enabled = true;
                self.flush_hierarchy(rh::OWNER);
                self.flush_hierarchy(rh::ENDORSEMENT);
            }
            cc::CHANGE_EPS => {
                wants(&[rh::PLATFORM])?;
                self.perm.endorsement_seed = crypto::random(32);
                self.perm.endorsement_proof = crypto::random(32);
                self.perm.endorsement_auth.clear();
                self.perm.endorsement_policy = None;
                self.perm
                    .persistent
                    .retain(|_, o| o.hierarchy != rh::ENDORSEMENT);
                self.flush_hierarchy(rh::ENDORSEMENT);
            }
            cc::CHANGE_PPS => {
                wants(&[rh::PLATFORM])?;
                self.perm.platform_seed = crypto::random(32);
                self.perm.platform_proof = crypto::random(32);
                self.vol.platform_policy = None;
                self.perm
                    .persistent
                    .retain(|_, o| o.hierarchy != rh::PLATFORM);
                self.flush_hierarchy(rh::PLATFORM);
            }
            cc::DA_LOCK_RESET => {
                wants(&[rh::LOCKOUT])?;
                self.perm.failed_tries = 0;
            }
            cc::DA_PARAMETERS => {
                wants(&[rh::LOCKOUT])?;
                self.perm.max_tries = r.u32()?;
                self.perm.recovery_time = r.u32()?;
                self.perm.lockout_recovery = r.u32()?;
            }
            cc::CLOCK_SET => {
                wants(&[rh::OWNER, rh::PLATFORM])?;
                let t = r.u64()?;
                if t < self.clock() || t >= 0xFFFF_0000_0000_0000 {
                    return Err(rc::VALUE).param(1);
                }
                self.perm.clock = t - self.time();
            }
            cc::CLOCK_RATE_ADJUST => {
                wants(&[rh::OWNER, rh::PLATFORM])?;
                r.u8()?; // the host's clock is as good as it gets
            }
            cc::PCR_ALLOCATE => {
                wants(&[rh::PLATFORM])?;
                let sel = read_selection(r).param(1)?;
                // The banks are fixed: only their present state is accepted.
                let all = (1u32 << PCRS) - 1;
                let ok = sel
                    .iter()
                    .all(|(a, m)| *m == if BANKS.contains(a) { all } else { 0 });
                let mut w = vec![ok as u8];
                w.p32(PCRS as u32);
                let size: usize = BANKS.iter().map(|a| digest_len(*a) * PCRS).sum();
                w.p32(size as u32);
                w.p32(size as u32);
                return Ok(w.into());
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(Reply::default())
    }

    fn info(&mut self, code: u32, r: &mut Reader) -> Res<Reply> {
        let mut w = Vec::new();
        match code {
            cc::SELF_TEST | cc::STIR_RANDOM => {}
            cc::INCREMENTAL_SELF_TEST => w.p32(0), // nothing left to test
            cc::GET_TEST_RESULT => {
                w.blob(&[]);
                w.p32(0);
            }
            cc::GET_RANDOM => {
                let n = r.u16()? as usize;
                w.blob(&crypto::random(n.min(64)));
            }
            cc::READ_CLOCK => w = self.time_info(),
            cc::TEST_PARMS => {
                let kind = r.u16()?;
                Params::read(kind, r).param(1)?;
            }
            cc::ECC_PARAMETERS => {
                let c = curve(r.u16()?).ok_or(rc::CURVE).param(1)?;
                w.p16(c.id);
                w.p16(c.bits);
                w.p16(alg::NULL);
                w.p16(alg::NULL);
                let a = &c.p - 3u32;
                for v in [&c.p, &a, &c.b, &c.g.x, &c.g.y, &c.n] {
                    w.blob(&padded(v, c.size()));
                }
                w.blob(&[1]);
            }
            cc::GET_CAPABILITY => {
                let (cap, first, max) = (r.u32()?, r.u32()?, r.u32()?);
                w = self.capability(cap, first, max as usize)?;
            }
            _ => return Err(rc::COMMAND_CODE),
        }
        Ok(w.into())
    }

    fn capability(&self, cap: u32, first: u32, max: usize) -> Res<Vec<u8>> {
        let mut w = vec![0]; // more data
        w.p32(cap);
        // (key, entry) pairs in order of key.
        let items: Vec<(u32, Vec<u8>)> = match cap {
            0 => ALGORITHMS
                .iter()
                .map(|(a, attrs)| {
                    let mut e = Vec::new();
                    e.p16(*a);
                    e.p32(*attrs);
                    (*a as u32, e)
                })
                .collect(),
            1 => {
                let mut list: Vec<u32> = match first >> 24 {
                    0x00 => (0..PCRS as u32).collect(),
                    0x01 => self.perm.nv.keys().copied().collect(),
                    0x02 => self.vol.sessions.keys().copied().collect(),
                    0x03 => self.vol.saved_sessions.keys().copied().collect(),
                    0x40 => vec![
                        rh::OWNER,
                        rh::NULL,
                        rh::PW,
                        rh::LOCKOUT,
                        rh::ENDORSEMENT,
                        rh::PLATFORM,
                        rh::PLATFORM_NV,
                    ],
                    0x80 => self.vol.slots.keys().copied().collect(),
                    0x81 => self.perm.persistent.keys().copied().collect(),
                    _ => return Err(rc::HANDLE).param(2),
                };
                list.sort_unstable();
                list.into_iter()
                    .map(|h| {
                        // Sessions are listed by number, whatever their kind.
                        let key = if matches!(first >> 24, 2 | 3) {
                            h & 0xFF_FFFF | first & 0xFF00_0000
                        } else {
                            h
                        };
                        (key, h.to_be_bytes().to_vec())
                    })
                    .collect()
            }
            2 => COMMANDS
                .iter()
                .map(|c| (c.code, c.attributes().to_be_bytes().to_vec()))
                .collect(),
            3 | 4 | 9 => Vec::new(),
            5 => {
                let all = (1u32 << PCRS) - 1;
                write_selection(&mut w, &BANKS.iter().map(|a| (*a, all)).collect());
                return Ok(w);
            }
            6 => self
                .properties()
                .into_iter()
                .map(|(k, v)| {
                    let mut e = Vec::new();
                    e.p32(k);
                    e.p32(v);
                    (k, e)
                })
                .collect(),
            7 => PCR_PROPERTIES
                .iter()
                .map(|(k, mask)| {
                    let mut e = Vec::new();
                    e.p32(*k);
                    e.p8(3);
                    e.raw(&mask.to_le_bytes()[..3]);
                    (*k, e)
                })
                .collect(),
            8 => [3u16, 4]
                .iter()
                .map(|c| (*c as u32, c.to_be_bytes().to_vec()))
                .collect(),
            _ => return Err(rc::VALUE).param(1),
        };
        let size = items.first().map_or(4, |i| i.1.len());
        let room = max.min((MAX_BUFFER - 8) / size);
        let from = items.iter().filter(|(k, _)| *k >= first);
        let found: Vec<_> = from.clone().take(room).collect();
        w[0] = (from.count() > found.len()) as u8;
        w.p32(found.len() as u32);
        found.iter().for_each(|(_, e)| w.raw(e));
        Ok(w)
    }

    fn properties(&self) -> Vec<(u32, u32)> {
        let text = |s: &[u8; 4]| u32::from_be_bytes(*s);
        let (p, v) = (&self.perm, &self.vol);
        let library = COMMANDS.len() as u32;
        let set = |b: bool, bit: u32| (b as u32) << bit;
        let transient = v.slots.len() as u32;
        let loaded = v.sessions.len() as u32;
        let active = loaded + v.saved_sessions.len() as u32;
        let counters = p.nv.values().filter(|n| n.attrs >> 4 & 0xF == 1).count() as u32;
        vec![
            (0x100, text(b"2.0\0")),
            (0x101, 0),
            (0x102, 159), // revision 1.59
            (0x103, 312),
            (0x104, 2019),
            (0x105, text(b"CBOX")),
            (0x106, text(b"Card")),
            (0x107, text(b"Box ")),
            (0x108, text(b"vTPM")),
            (0x109, 0),
            (0x10A, 1),
            (0x10B, (FIRMWARE_VERSION >> 32) as u32),
            (0x10C, FIRMWARE_VERSION as u32),
            (0x10D, MAX_BUFFER as u32),
            (0x10E, MAX_TRANSIENT),
            (0x10F, MAX_PERSISTENT as u32),
            (0x110, MAX_LOADED_SESSIONS as u32),
            (0x111, MAX_ACTIVE_SESSIONS),
            (0x112, PCRS as u32),
            (0x113, 3),
            (0x114, u32::MAX),
            (0x116, 0),
            (0x117, 2048),
            (0x118, 2),       // object contexts share the memory
            (0x119, 1 << 22), // clock update, milliseconds
            (0x11A, alg::SHA256 as u32),
            (0x11B, alg::AES as u32),
            (0x11C, 256),
            (0x11D, 255),
            (0x11E, MAX_COMMAND as u32),
            (0x11F, MAX_COMMAND as u32),
            (0x120, 64),
            (0x121, 2048),
            (0x122, 1024),
            (0x123, 1), // PC client platform
            (0x124, 0),
            (0x125, 0x105),
            (0x126, 0),
            (0x127, 0),
            (0x128, 0),
            (0x129, library),
            (0x12A, library),
            (0x12B, 0),
            (0x12C, MAX_BUFFER as u32),
            (0x12D, 0),
            (0x12E, MAX_BUFFER as u32),
            (
                0x200,
                set(!p.owner_auth.is_empty(), 0)
                    | set(!p.endorsement_auth.is_empty(), 1)
                    | set(!p.lockout_auth.is_empty(), 2)
                    | set(p.disable_clear, 8)
                    | set(self.locked_out(), 9)
                    | set(true, 10),
            ),
            (
                0x201,
                set(v.platform_enabled, 0)
                    | set(v.owner_enabled, 1)
                    | set(v.endorsement_enabled, 2)
                    | set(v.platform_nv_enabled, 3)
                    | set(p.orderly, 31),
            ),
            (0x202, p.nv.len() as u32),
            (0x203, loaded),
            (0x204, MAX_LOADED_SESSIONS as u32 - loaded),
            (0x205, active),
            (0x206, MAX_ACTIVE_SESSIONS.saturating_sub(active)),
            (0x207, MAX_TRANSIENT - transient),
            (0x208, p.persistent.len() as u32),
            (0x209, (MAX_PERSISTENT - p.persistent.len()) as u32),
            (0x20A, counters),
            (0x20B, 64),
            (0x20C, 0),
            (0x20D, 2),
            (0x20E, p.failed_tries),
            (0x20F, p.max_tries),
            (0x210, p.recovery_time),
            (0x211, p.lockout_recovery),
            (0x212, 0),
            (0x213, 0),
            (0x214, 0),
        ]
    }

    /// Runs a command whose handles and authorizations were checked.
    pub(crate) fn dispatch(&mut self, cmd: &Command, h: &[u32], r: &mut Reader) -> Res<Reply> {
        let code = cmd.code;
        match code {
            cc::NV_UNDEFINE_SPACE_SPECIAL
            | cc::NV_UNDEFINE_SPACE
            | cc::NV_DEFINE_SPACE
            | cc::NV_GLOBAL_WRITE_LOCK..=cc::NV_WRITE_LOCK
            | cc::NV_CHANGE_AUTH
            | cc::NV_READ
            | cc::NV_READ_LOCK
            | cc::NV_READ_PUBLIC => self.nv_command(code, h, r),
            cc::POLICY_NV
            | cc::POLICY_SECRET
            | cc::POLICY_SIGNED
            | cc::POLICY_AUTHORIZE..=cc::POLICY_TICKET
            | cc::POLICY_PCR
            | cc::POLICY_RESTART
            | cc::POLICY_DUPLICATION_SELECT
            | cc::POLICY_GET_DIGEST
            | cc::POLICY_PASSWORD
            | cc::POLICY_NV_WRITTEN
            | cc::POLICY_TEMPLATE
            | cc::POLICY_AUTHORIZE_NV => self.policy_command(code, h, r),
            cc::CREATE_PRIMARY
            | cc::CREATE
            | cc::CREATE_LOADED
            | cc::LOAD
            | cc::LOAD_EXTERNAL
            | cc::READ_PUBLIC
            | cc::OBJECT_CHANGE_AUTH
            | cc::UNSEAL
            | cc::EVICT_CONTROL
            | cc::MAKE_CREDENTIAL
            | cc::ACTIVATE_CREDENTIAL
            | cc::DUPLICATE
            | cc::IMPORT => self.object_command(code, h, r),
            cc::RSA_ENCRYPT
            | cc::RSA_DECRYPT
            | cc::ECDH_KEYGEN
            | cc::ECDH_ZGEN
            | cc::ENCRYPT_DECRYPT
            | cc::ENCRYPT_DECRYPT_2
            | cc::SIGN
            | cc::VERIFY_SIGNATURE
            | cc::HMAC
            | cc::QUOTE
            | cc::CERTIFY
            | cc::CERTIFY_CREATION
            | cc::GET_TIME
            | cc::NV_CERTIFY => self.key_command(code, h, r),
            cc::HASH
            | cc::HASH_SEQUENCE_START
            | cc::HMAC_START
            | cc::SEQUENCE_UPDATE
            | cc::SEQUENCE_COMPLETE
            | cc::EVENT_SEQUENCE_COMPLETE
            | cc::PCR_EVENT
            | cc::PCR_EXTEND
            | cc::PCR_READ
            | cc::PCR_RESET => self.hash_command(code, h, r),
            cc::START_AUTH_SESSION => self.start_session(h, r),
            cc::CONTEXT_SAVE | cc::CONTEXT_LOAD | cc::FLUSH_CONTEXT => {
                self.context_command(code, h, r)
            }
            cc::SELF_TEST
            | cc::STIR_RANDOM
            | cc::INCREMENTAL_SELF_TEST
            | cc::GET_TEST_RESULT
            | cc::GET_RANDOM
            | cc::READ_CLOCK
            | cc::TEST_PARMS
            | cc::ECC_PARAMETERS
            | cc::GET_CAPABILITY => self.info(code, r),
            _ => self.manage(code, h, r),
        }
    }
}

const FIRMWARE_VERSION: u64 = 0x0001_0000_0000_0000;

/// TPML_DIGEST_VALUES.
fn put_digests(w: &mut Vec<u8>, d: &[(u16, Vec<u8>)]) {
    w.p32(d.len() as u32);
    for (a, d) in d {
        w.p16(*a);
        w.raw(d);
    }
}

/// Algorithms and their attributes: asymmetric 1, symmetric 2, hash 4,
/// object 8, signing 0x100, encrypting 0x200, method 0x400.
const ALGORITHMS: &[(u16, u32)] = &[
    (alg::RSA, 0x009),
    (alg::SHA1, 0x004),
    (alg::HMAC, 0x104),
    (alg::AES, 0x002),
    (alg::MGF1, 0x404),
    (alg::KEYEDHASH, 0x30C),
    (alg::XOR, 0x006),
    (alg::SHA256, 0x004),
    (alg::SHA384, 0x004),
    (alg::SHA512, 0x004),
    (alg::NULL, 0x000),
    (alg::RSASSA, 0x101),
    (alg::RSAES, 0x201),
    (alg::RSAPSS, 0x101),
    (alg::OAEP, 0x201),
    (alg::ECDSA, 0x101),
    (alg::ECDH, 0x401),
    (alg::KDF1_SP800_56A, 0x404),
    (alg::KDF1_SP800_108, 0x404),
    (alg::ECC, 0x009),
    (alg::SYMCIPHER, 0x00A),
    (alg::CTR, 0x202),
    (alg::OFB, 0x202),
    (alg::CBC, 0x202),
    (alg::CFB, 0x202),
    (alg::ECB, 0x202),
];

/// Which PCRs can be extended and reset, by locality.
const PCR_PROPERTIES: &[(u32, u32)] = &[
    (0x01, 0x81_FFFF), // extended from locality 0
    (0x02, 0x81_0000), // reset from locality 0
    (0x11, 0x81_0000), // changes do not count for policies
];
