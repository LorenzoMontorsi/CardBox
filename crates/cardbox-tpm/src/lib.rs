//! A software TPM 2.0 for virtual machines.
//!
//! [`Tpm::execute`] takes the commands of the TCG "Trusted Platform Module
//! Library" specification and returns the responses; the device model that
//! carries them to the guest is elsewhere. What a TPM keeps in its non
//! volatile memory (seeds, persistent keys, NV indexes, authorizations) is
//! written to a file, everything else can be saved with the machine.
//!
//! The secrets are as safe as that file and the host's memory: like every
//! virtual TPM this one protects the guest from its own software, not from
//! the host.

mod auth;
mod commands;
mod crypto;
mod nv;
mod object;
mod policy;
mod wire;

use crypto::hash_size;
use nv::NvIndex;
use object::Object;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;
use wire::*;

/// Largest command and response.
pub const MAX_COMMAND: usize = 3968;

const PCRS: usize = 24;
/// The hash algorithms with a PCR bank.
const BANKS: [u16; 2] = [alg::SHA1, alg::SHA256];
const MAX_TRANSIENT: u32 = 8;
const MAX_LOADED_SESSIONS: usize = 16;
const MAX_ACTIVE_SESSIONS: u32 = 64;
const MAX_PERSISTENT: usize = 64;
/// Largest transfer with an NV index, digest input and random data.
const MAX_BUFFER: usize = 1024;
const MAGIC: &[u8; 8] = b"CBTPM\x01\r\n";

type Policy = Option<(u16, Vec<u8>)>;

/// What survives power off.
#[derive(Clone, Serialize, Deserialize)]
struct Permanent {
    owner_seed: Vec<u8>,
    endorsement_seed: Vec<u8>,
    platform_seed: Vec<u8>,
    /// Keys of the tickets and contexts of each hierarchy.
    owner_proof: Vec<u8>,
    endorsement_proof: Vec<u8>,
    platform_proof: Vec<u8>,
    owner_auth: Vec<u8>,
    endorsement_auth: Vec<u8>,
    lockout_auth: Vec<u8>,
    owner_policy: Policy,
    endorsement_policy: Policy,
    lockout_policy: Policy,
    disable_clear: bool,
    nv: BTreeMap<u32, NvIndex>,
    max_counter: u64,
    persistent: BTreeMap<u32, Object>,
    reset_count: u32,
    restart_count: u32,
    clock: u64,
    orderly: bool,
    failed_tries: u32,
    max_tries: u32,
    /// Seconds to forget a failed try, and to try the lockout auth again.
    recovery_time: u32,
    lockout_recovery: u32,
}

impl Permanent {
    fn new() -> Self {
        let r = || crypto::random(32);
        Permanent {
            owner_seed: r(),
            endorsement_seed: r(),
            platform_seed: r(),
            owner_proof: r(),
            endorsement_proof: r(),
            platform_proof: r(),
            owner_auth: Vec::new(),
            endorsement_auth: Vec::new(),
            lockout_auth: Vec::new(),
            owner_policy: None,
            endorsement_policy: None,
            lockout_policy: None,
            disable_clear: false,
            nv: BTreeMap::new(),
            max_counter: 0,
            persistent: BTreeMap::new(),
            reset_count: 0,
            restart_count: 0,
            clock: 0,
            orderly: true,
            failed_tries: 0,
            max_tries: 32,
            recovery_time: 600,
            lockout_recovery: 86400,
        }
    }
}

/// A hash or HMAC computed over several commands.
#[derive(Clone, Serialize, Deserialize)]
enum Sequence {
    Hash(crypto::Hasher),
    Hmac(crypto::Hmac),
    /// One hash per PCR bank.
    Event(Vec<crypto::Hasher>),
}

#[derive(Clone, Serialize, Deserialize)]
enum Slot {
    Object(Box<Object>),
    Sequence {
        auth: Vec<u8>,
        seq: Sequence,
        /// The first bytes, to tell data that looks attested by the TPM.
        head: Vec<u8>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum SessionSym {
    None,
    Xor,
    Aes(u16),
}

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    policy: bool,
    trial: bool,
    hash: u16,
    sym: SessionSym,
    key: Vec<u8>,
    nonce_tpm: Vec<u8>,
    /// Name and authorization of the entity it is bound to.
    bound: Option<Vec<u8>>,
    start: u64,
    state: policy::PolicyState,
}

/// What is lost at power off.
#[derive(Clone, Serialize, Deserialize)]
struct Volatile {
    started: bool,
    banks: Vec<Vec<Vec<u8>>>,
    pcr_counter: u32,
    slots: BTreeMap<u32, Slot>,
    sessions: BTreeMap<u32, Session>,
    /// Sessions swapped out, with the sequence number of their context.
    saved_sessions: BTreeMap<u32, u64>,
    context_sequence: u64,
    /// Contexts saved before a restart do not load again.
    context_key: Vec<u8>,
    null_seed: Vec<u8>,
    null_proof: Vec<u8>,
    platform_auth: Vec<u8>,
    platform_policy: Policy,
    owner_enabled: bool,
    endorsement_enabled: bool,
    platform_enabled: bool,
    platform_nv_enabled: bool,
    /// Milliseconds since power on when this was saved.
    time: u64,
    /// When the last failed try was forgotten, and until when the lockout
    /// authorization cannot be used.
    healed_at: u64,
    lockout_until: u64,
}

impl Volatile {
    fn new() -> Self {
        let r = || crypto::random(32);
        Volatile {
            started: false,
            banks: BANKS
                .iter()
                .map(|a| (0..PCRS).map(|i| initial_pcr(*a, i)).collect())
                .collect(),
            pcr_counter: 0,
            slots: BTreeMap::new(),
            sessions: BTreeMap::new(),
            saved_sessions: BTreeMap::new(),
            context_sequence: 0,
            context_key: r(),
            null_seed: r(),
            null_proof: r(),
            platform_auth: Vec::new(),
            platform_policy: None,
            owner_enabled: true,
            endorsement_enabled: true,
            platform_enabled: true,
            platform_nv_enabled: true,
            time: 0,
            healed_at: 0,
            lockout_until: 0,
        }
    }
}

/// PCRs 17 to 22 belong to the dynamic root of trust: all ones until then.
fn initial_pcr(a: u16, i: usize) -> Vec<u8> {
    let fill = if (17..=22).contains(&i) { 0xFF } else { 0 };
    vec![fill; hash_size(a).unwrap_or(0)]
}

pub struct Tpm {
    file: Option<PathBuf>,
    perm: Permanent,
    vol: Volatile,
    /// Real time that corresponds to `vol.time`.
    origin: Instant,
    /// `perm` differs from the file.
    dirty: bool,
}

impl Tpm {
    /// A TPM just powered on, with its non volatile memory in `file`
    /// (created if missing; None: lost at the end).
    pub fn new(file: Option<PathBuf>) -> std::io::Result<Tpm> {
        let bad = |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
        let mut perm = None;
        if let Some(path) = &file
            && path.exists()
        {
            let data = std::fs::read(path)?;
            let body = data
                .strip_prefix(MAGIC)
                .ok_or_else(|| bad("not the memory of a CardBox TPM"))?;
            perm = Some(postcard::from_bytes(body).map_err(|_| bad("damaged TPM memory"))?);
        }
        let dirty = perm.is_none();
        let mut tpm = Tpm {
            file,
            perm: perm.unwrap_or_else(Permanent::new),
            vol: Volatile::new(),
            origin: Instant::now(),
            dirty,
        };
        tpm.store()?;
        Ok(tpm)
    }

    /// Writes the non volatile memory if it changed, all or nothing.
    fn store(&mut self) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(path) = &self.file {
            let mut data = MAGIC.to_vec();
            data.extend(postcard::to_stdvec(&self.perm).map_err(std::io::Error::other)?);
            let tmp = path.with_extension("tmp");
            let mut f = std::fs::File::create(&tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
            f.write_all(&data)?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, path)?;
        }
        self.dirty = false;
        Ok(())
    }

    /// The whole state, to resume the machine later.
    pub fn save(&mut self) -> Vec<u8> {
        self.vol.time = self.time();
        self.origin = Instant::now();
        postcard::to_stdvec(&(&self.perm, &self.vol)).unwrap_or_default()
    }

    /// Back to a state from [`Tpm::save`], file included.
    pub fn load(&mut self, state: &[u8]) -> Result<(), String> {
        (self.perm, self.vol) = postcard::from_bytes(state).map_err(|e| e.to_string())?;
        self.origin = Instant::now();
        self.dirty = true;
        self.store().map_err(|e| e.to_string())
    }

    /// Milliseconds since power on.
    fn time(&self) -> u64 {
        self.vol.time + self.origin.elapsed().as_millis() as u64
    }

    /// Milliseconds of operation in the life of the TPM.
    fn clock(&self) -> u64 {
        self.perm.clock + self.time()
    }

    /// Runs one command.
    pub fn execute(&mut self, command: &[u8]) -> Vec<u8> {
        let mut out = match self.run(command) {
            Ok(r) => r,
            Err(e) => {
                log::debug!("command {:02x?}: error {e:#x}", command.get(6..10));
                failure(e)
            }
        };
        if let Err(e) = self.store() {
            log::error!("cannot write the TPM memory: {e}");
            out = failure(rc::FAILURE);
        }
        out
    }
}

fn failure(e: Rc) -> Vec<u8> {
    let mut w = Vec::new();
    // An unknown tag is answered as TPM 1.2 would.
    w.p16(if e == rc::BAD_TAG {
        0x00C4
    } else {
        st::NO_SESSIONS
    });
    w.p32(10);
    w.p32(e);
    w
}
