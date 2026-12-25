//! The TPM seen by its guest: raw commands and responses.

use cardbox_tpm::Tpm;

const OWNER: u32 = 0x4000_0001;
const NULL: u32 = 0x4000_0007;

/// Marshals a command; `auth` gives password sessions.
fn command(code: u32, handles: &[u32], auth: &[&[u8]], params: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    handles.iter().for_each(|h| b.extend(h.to_be_bytes()));
    if !auth.is_empty() {
        let mut a = Vec::new();
        for p in auth {
            a.extend(0x4000_0009u32.to_be_bytes());
            a.extend([0, 0, 1]);
            a.extend(sized(p));
        }
        b.extend((a.len() as u32).to_be_bytes());
        b.extend(a);
    }
    b.extend(params);
    let mut c = vec![0x80, if auth.is_empty() { 1 } else { 2 }];
    c.extend((b.len() as u32 + 10).to_be_bytes());
    c.extend(code.to_be_bytes());
    c.extend(b);
    c
}

fn sized(b: &[u8]) -> Vec<u8> {
    [&(b.len() as u16).to_be_bytes()[..], b].concat()
}

fn code(r: &[u8]) -> u32 {
    u32::from_be_bytes(r[6..10].try_into().unwrap())
}

fn run(t: &mut Tpm, c: Vec<u8>) -> Vec<u8> {
    let r = t.execute(&c);
    assert_eq!(code(&r), 0, "command {:02x?}", &c[6..10]);
    assert_eq!(
        r.len(),
        u32::from_be_bytes(r[2..6].try_into().unwrap()) as usize
    );
    r[10..].to_vec()
}

fn startup(t: &mut Tpm) {
    run(t, command(0x144, &[], &[], &[0, 0]));
}

/// The sized buffer at `at` and where it ends.
fn blob(r: &[u8], at: usize) -> (Vec<u8>, usize) {
    let n = u16::from_be_bytes([r[at], r[at + 1]]) as usize;
    (r[at + 2..at + 2 + n].to_vec(), at + 2 + n)
}

/// An ECC P-256 storage key: (handle, public area).
fn primary(t: &mut Tpm, hierarchy: u32) -> (u32, Vec<u8>) {
    let mut public = vec![0, 0x23, 0, 0x0B];
    public.extend(0x0003_0072u32.to_be_bytes()); // restricted decrypt, fixed
    public.extend([0, 0]); // policy
    public.extend([0, 6, 0, 128, 0, 0x43, 0, 0x10, 0, 3, 0, 0x10]);
    public.extend([0, 0, 0, 0]); // unique
    let mut p = sized(&[0, 0, 0, 0]);
    p.extend(sized(&public));
    p.extend([0; 6]);
    let r = run(t, command(0x131, &[hierarchy], &[b""], &p));
    let handle = u32::from_be_bytes(r[..4].try_into().unwrap());
    (handle, blob(&r, 8).0)
}

#[test]
fn keys_survive_and_secrets_stay_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tpm.bin");
    let mut t = Tpm::new(Some(file.clone())).unwrap();
    assert_eq!(code(&t.execute(&command(0x17B, &[], &[], &[0, 8]))), 0x100);
    startup(&mut t);
    let (parent, public) = primary(&mut t, OWNER);
    let (_, null) = primary(&mut t, NULL);

    // Seal a secret under a password.
    let sealed = {
        let mut public = vec![0, 8, 0, 0x0B];
        public.extend(0x52u32.to_be_bytes());
        public.extend([0, 0, 0, 0x10, 0, 0]);
        let mut p = sized(&[sized(b"pw"), sized(b"secret")].concat());
        p.extend(sized(&public));
        p.extend([0; 6]);
        let r = run(&mut t, command(0x153, &[parent], &[b""], &p));
        let (private, at) = blob(&r, 4);
        let (public, _) = blob(&r, at);
        [sized(&private), sized(&public)].concat()
    };

    // The next boot: the same primary key, a new one for the null seed.
    let state = t.save();
    drop(t);
    let mut t = Tpm::new(Some(file.clone())).unwrap();
    startup(&mut t);
    let (parent, again) = primary(&mut t, OWNER);
    assert_eq!(public, again);
    assert_ne!(null, primary(&mut t, NULL).1);
    let r = run(&mut t, command(0x157, &[parent], &[b""], &sealed));
    let object = u32::from_be_bytes(r[..4].try_into().unwrap());
    let r = run(&mut t, command(0x15E, &[object], &[b"pw"], &[]));
    assert_eq!(blob(&r, 4).0, b"secret");
    let r = t.execute(&command(0x15E, &[object], &[b"no"], &[]));
    assert_eq!(code(&r), 0x98E, "authorization failure of session 1");
    let mut broken = sealed.clone();
    broken[60] ^= 1;
    let r = t.execute(&command(0x157, &[parent], &[b""], &broken));
    assert_eq!(code(&r), 0x1DF, "integrity of parameter 1");

    // Back to the saved state, where the first objects are loaded.
    t.load(&state).unwrap();
    run(&mut t, command(0x173, &[parent], &[], &[]));

    std::fs::write(&file, b"garbage").unwrap();
    assert!(Tpm::new(Some(file)).is_err());
}

#[test]
fn pcrs_measure() {
    let mut t = Tpm::new(None).unwrap();
    startup(&mut t);
    let read = |t: &mut Tpm| {
        let r = run(
            t,
            command(0x17E, &[], &[], &[0, 0, 0, 1, 0, 0x0B, 3, 1, 0, 0]),
        );
        r[r.len() - 32..].to_vec()
    };
    assert_eq!(read(&mut t), [0; 32]);
    let mut p = vec![0, 0, 0, 1, 0, 0x0B];
    p.extend([0xAB; 32]);
    run(&mut t, command(0x182, &[0], &[b""], &p));
    let first = read(&mut t);
    assert_ne!(first, [0; 32]);
    run(&mut t, command(0x182, &[0], &[b""], &p));
    assert_ne!(read(&mut t), first);
}

/// Whatever the guest writes, the TPM answers.
#[test]
fn garbage_gets_an_error() {
    let mut t = Tpm::new(None).unwrap();
    startup(&mut t);
    let mut x = 1u32;
    let mut random = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 24) as u8
    };
    for i in 0..20_000u32 {
        let body: Vec<u8> = (0..random() as usize)
            .map(|_| random() & random())
            .collect();
        let handles = [OWNER, NULL, 0, 0x4000_000A];
        let auth: &[&[u8]] = if i % 3 == 0 { &[] } else { &[b"", b""] };
        let n = i as usize % 4;
        let c = command(0x11F + i % 0x76, &handles[..n], auth, &body);
        let r = t.execute(&c);
        assert_eq!(
            r.len(),
            u32::from_be_bytes(r[2..6].try_into().unwrap()) as usize
        );
        t.execute(&c[..c.len().min(random() as usize)]);
    }
}
