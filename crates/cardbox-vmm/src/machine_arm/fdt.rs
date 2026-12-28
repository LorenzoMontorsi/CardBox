//! Writes flattened device trees (version 17), which describe the hardware
//! to ARM operating systems.

pub struct FdtWriter {
    structure: Vec<u8>,
    strings: Vec<u8>,
}

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROP: u32 = 3;
const END: u32 = 9;

impl FdtWriter {
    /// Opens the root node.
    pub fn new() -> Self {
        let mut w = FdtWriter {
            structure: Vec::new(),
            strings: Vec::new(),
        };
        w.begin("");
        w
    }

    pub fn begin(&mut self, name: &str) {
        self.word(BEGIN_NODE);
        self.structure.extend(name.as_bytes());
        self.structure.push(0);
        self.align();
    }

    pub fn end(&mut self) {
        self.word(END_NODE);
    }

    pub fn bytes(&mut self, name: &str, value: &[u8]) {
        let mut key = name.as_bytes().to_vec();
        key.push(0);
        let offset = self
            .strings
            .windows(key.len())
            .position(|w| w == key)
            .unwrap_or_else(|| {
                self.strings.extend(&key);
                self.strings.len() - key.len()
            });
        self.word(PROP);
        self.word(value.len() as u32);
        self.word(offset as u32);
        self.structure.extend(value);
        self.align();
    }

    pub fn flag(&mut self, name: &str) {
        self.bytes(name, &[]);
    }

    /// One or more strings.
    pub fn strs(&mut self, name: &str, values: &[&str]) {
        let mut v = Vec::new();
        for s in values {
            v.extend(s.as_bytes());
            v.push(0);
        }
        self.bytes(name, &v);
    }

    pub fn u32s(&mut self, name: &str, values: &[u32]) {
        let v: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
        self.bytes(name, &v);
    }

    /// 64-bit cells, such as `reg` with two address and two size cells.
    pub fn u64s(&mut self, name: &str, values: &[u64]) {
        let v: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
        self.bytes(name, &v);
    }

    /// Closes the root node and returns the blob.
    pub fn finish(mut self) -> Vec<u8> {
        const HEADER: usize = 40;
        /// The end marker of an empty list of reserved areas.
        const RESERVED: usize = 16;
        self.end();
        self.word(END);
        let structure = HEADER + RESERVED;
        let strings = structure + self.structure.len();
        let total = strings + self.strings.len();
        let mut out = Vec::with_capacity(total);
        for v in [
            0xD00D_FEED,
            total as u32,
            structure as u32,
            strings as u32,
            HEADER as u32,
            17, // version
            16, // compatible with
            0,  // boot CPU
            self.strings.len() as u32,
            self.structure.len() as u32,
        ] {
            out.extend(v.to_be_bytes());
        }
        out.resize(structure, 0);
        out.extend(self.structure);
        out.extend(self.strings);
        out
    }

    fn word(&mut self, v: u32) {
        self.structure.extend(v.to_be_bytes());
    }

    fn align(&mut self) {
        let len = self.structure.len().next_multiple_of(4);
        self.structure.resize(len, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let mut w = FdtWriter::new();
        w.u32s("#address-cells", &[2]);
        w.begin("a");
        w.strs("compatible", &["x", "yz"]);
        w.u32s("#address-cells", &[1]);
        w.end();
        let b = w.finish();
        let word = |at: usize| u32::from_be_bytes(b[at..at + 4].try_into().unwrap());
        assert_eq!(word(0), 0xD00D_FEED);
        assert_eq!(word(4) as usize, b.len());
        let (structure, strings) = (word(8) as usize, word(12) as usize);
        assert_eq!(structure + word(36) as usize, strings);
        // Names are stored once.
        assert_eq!(&b[strings..], b"#address-cells\0compatible\0");
        assert_eq!(word(strings - 4), END);
        assert_eq!(word(structure), BEGIN_NODE);
        assert_eq!(word(structure + 8), PROP);
    }
}
