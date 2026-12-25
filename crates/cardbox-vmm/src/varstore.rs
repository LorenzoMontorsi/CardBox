//! The variable store of OVMF seen from outside: adding and removing the
//! Secure Boot keys of an existing machine without losing its other
//! variables (boot entries, settings).

use crate::firmware::{OVMF_VARS, OVMF_VARS_SECURE};

/// gEfiAuthenticatedVariableGuid, the signature of the store.
const STORE_GUID: [u8; 16] = [
    0x78, 0x2C, 0xF3, 0xAA, 0x7B, 0x94, 0x9A, 0x43, 0xA1, 0x80, 0x2E, 0x14, 0x4E, 0xC3, 0x77, 0x92,
];
const STORE_HEADER: usize = 28;
const VARIABLE_HEADER: usize = 60;
const VARIABLE_ID: u16 = 0x55AA;
/// States of a variable: written, and being replaced (still valid until
/// the new one is written).
const ADDED: u8 = 0x3F;
const REPLACING: u8 = 0x3E;

/// The variables that hold keys and the state of Secure Boot.
const SECURITY: &[&str] = &[
    "PK",
    "KEK",
    "db",
    "dbx",
    "dbt",
    "dbr",
    "SecureBootEnable",
    "CustomMode",
    "VendorKeys",
    "VendorKeysNv",
    "certdb",
    "certdbv",
    "AuthVarKeyDatabase",
];

struct Variable<'a> {
    name: String,
    state: u8,
    record: &'a [u8],
    data: &'a [u8],
}

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// Start and end of the area of the variables.
fn area(store: &[u8]) -> Option<(usize, usize)> {
    let start = u16_at(store, 48)?; // length of the volume header
    if store.get(start..start + 16)? != STORE_GUID {
        return None;
    }
    let end = start + u32_at(store, start + 16)?;
    (end <= store.len()).then_some((start + STORE_HEADER, end))
}

/// The valid variables, and where the free space starts.
fn variables(store: &[u8]) -> Option<(Vec<Variable<'_>>, usize)> {
    let (mut at, end) = area(store)?;
    let mut list = Vec::new();
    while at + VARIABLE_HEADER <= end && u16_at(store, at)? == VARIABLE_ID as usize {
        let (name, data) = (u32_at(store, at + 36)?, u32_at(store, at + 40)?);
        let names = at + VARIABLE_HEADER;
        let size = VARIABLE_HEADER.checked_add(name)?.checked_add(data)?;
        if at + size > end {
            return None;
        }
        let state = store[at + 2];
        if state == ADDED || state == REPLACING {
            let utf16: Vec<u16> = store[names..names + name]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|c| *c != 0)
                .collect();
            list.push(Variable {
                name: String::from_utf16_lossy(&utf16),
                state,
                record: &store[at..at + size],
                data: &store[names + name..at + size],
            });
        }
        at = (at + size).next_multiple_of(4);
    }
    // Of a variable being replaced only the last copy counts.
    let done: Vec<&[u8]> = list
        .iter()
        .filter(|v| v.state == ADDED)
        .map(|v| key(v.record))
        .collect();
    list.retain(|v| v.state == ADDED || !done.contains(&key(v.record)));
    Some((list, at))
}

/// Vendor and name of a record.
fn key(record: &[u8]) -> &[u8] {
    let name = u32_at(record, 36).unwrap_or(0);
    &record[44..VARIABLE_HEADER + name]
}

/// The store with the keys of Secure Boot added or removed, or None if it
/// is already as wanted. Keys that are not those of CardBox belong to the
/// user and stay.
pub fn set_secure_boot(store: &[u8], on: bool) -> Option<Vec<u8>> {
    let (list, _) = variables(store)?;
    let pk = |l: &[Variable]| l.iter().find(|v| v.name == "PK").map(|v| v.data.to_vec());
    let ours = pk(&variables(OVMF_VARS_SECURE)?.0);
    let present = pk(&list);
    if on == present.is_some() || (!on && present != ours) {
        return None;
    }
    let mut out = if on { OVMF_VARS_SECURE } else { OVMF_VARS }.to_vec();
    let mut at = variables(&out)?.1;
    let end = area(&out)?.1;
    for v in list.iter().filter(|v| !SECURITY.contains(&&*v.name)) {
        if at + v.record.len() > end {
            log::warn!("UEFI variable {} dropped: no room", v.name);
            continue;
        }
        out[at..at + v.record.len()].copy_from_slice(v.record);
        out[at + 2] = ADDED;
        at = (at + v.record.len()).next_multiple_of(4);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(store: &[u8]) -> Vec<String> {
        variables(store)
            .unwrap()
            .0
            .into_iter()
            .map(|v| v.name)
            .collect()
    }

    /// Appends a variable as the firmware does.
    fn add(store: &mut [u8], name: &str, data: &[u8]) {
        let at = variables(store).unwrap().1;
        let name: Vec<u8> = name
            .encode_utf16()
            .chain([0])
            .flat_map(|c| c.to_le_bytes())
            .collect();
        let mut v = vec![0u8; VARIABLE_HEADER];
        v[..2].copy_from_slice(&VARIABLE_ID.to_le_bytes());
        v[2] = ADDED;
        v[36..40].copy_from_slice(&(name.len() as u32).to_le_bytes());
        v[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend(name);
        v.extend(data);
        store[at..at + v.len()].copy_from_slice(&v);
    }

    #[test]
    fn keys_come_and_go() {
        assert!(names(OVMF_VARS).is_empty());
        let keys = names(OVMF_VARS_SECURE);
        for k in ["PK", "KEK", "db", "SecureBootEnable"] {
            assert!(keys.iter().any(|n| n == k), "{k} missing: {keys:?}");
        }
        let mut store = OVMF_VARS.to_vec();
        add(&mut store, "Boot0004", b"entry");
        assert!(set_secure_boot(&store, false).is_none(), "nothing to do");
        let on = set_secure_boot(&store, true).unwrap();
        assert_eq!(on.len(), store.len());
        assert!(names(&on).contains(&"PK".into()) && names(&on).contains(&"Boot0004".into()));
        assert!(set_secure_boot(&on, true).is_none());
        let off = set_secure_boot(&on, false).unwrap();
        assert_eq!(names(&off), ["Boot0004"]);

        // The user's own keys are not touched.
        add(&mut store, "PK", b"mine");
        assert!(set_secure_boot(&store, false).is_none());
        assert!(set_secure_boot(&store, true).is_none());
        assert!(set_secure_boot(&[0; 100], true).is_none());
    }
}
