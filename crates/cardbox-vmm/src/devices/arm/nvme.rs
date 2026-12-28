//! NVM Express 1.2 controller with one disk. UEFI, Linux and Windows have a
//! driver for it.
//!
//! The guest puts commands in queues in its memory and rings a doorbell; a
//! thread runs them one at a time, so that a slow host disk never holds a
//! processor, and announces the results with MSI-X messages.

use crate::devices::MmioDevice;
use crate::devices::ioapic::{ApicMessage, ApicSink};
use crate::devices::pci::{BarSink, PciFunction};
use crate::memory::GuestMemory;
use cardbox_core::disk::{BlockDevice, SECTOR_SIZE};
use std::sync::atomic::{AtomicU32, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

pub const MMIO_SIZE: u32 = 0x4000;
const DOORBELLS: u64 = 0x1000;
const MSIX_TABLE: u64 = 0x2000;
const MSIX_PENDING: u64 = 0x3000;

/// Queue pairs, the administration one included; each may have a vector.
const QUEUES: usize = 9;
const MAX_ENTRIES: u32 = 256;
/// The longest transfer, as a power of two of 4 KiB pages.
const MAX_TRANSFER_SHIFT: u8 = 7;
const PAGE: u64 = 4096;

const CC_ENABLE: u32 = 1;
const CC_SHUTDOWN: u32 = 3 << 14;
const CSTS_READY: u32 = 1;
const CSTS_SHUTDOWN_DONE: u32 = 2 << 2;

type Status = u16;
/// "Do not retry".
const FINAL: Status = 1 << 14;
const INVALID_OPCODE: Status = 0x01 | FINAL;
const INVALID_FIELD: Status = 0x02 | FINAL;
const BAD_ADDRESS: Status = 0x04 | FINAL;
const INVALID_NAMESPACE: Status = 0x0B | FINAL;
const OUT_OF_RANGE: Status = 0x80 | FINAL;
const NO_SUCH_COMPLETION_QUEUE: Status = 0x100 | FINAL;
const INVALID_QUEUE: Status = 0x101 | FINAL;
const INVALID_QUEUE_SIZE: Status = 0x102 | FINAL;
const INVALID_VECTOR: Status = 0x108 | FINAL;
const INVALID_LOG_PAGE: Status = 0x109 | FINAL;
const QUEUE_IN_USE: Status = 0x10C | FINAL;
const WRITE_FAULT: Status = 0x280;
const READ_ERROR: Status = 0x281;

#[derive(Clone, Copy)]
struct Submission {
    base: u64,
    entries: u32,
    head: u32,
    tail: u32,
    completion: usize,
}

#[derive(Clone, Copy)]
struct Completion {
    base: u64,
    entries: u32,
    head: u32,
    tail: u32,
    phase: bool,
    vector: Option<usize>,
}

impl Completion {
    fn full(&self) -> bool {
        (self.tail + 1) % self.entries == self.head
    }
}

/// A command as the guest writes it: 16 words.
#[derive(Clone, Copy)]
struct Command([u32; 16]);

impl Command {
    fn opcode(&self) -> u8 {
        self.0[0] as u8
    }

    fn id(&self) -> u32 {
        self.0[0] >> 16
    }

    fn wide(&self, word: usize) -> u64 {
        self.0[word] as u64 | (self.0[word + 1] as u64) << 32
    }
}

struct State {
    sink: ApicSink,
    msix_control: Arc<AtomicU32>,
    /// Address (two words), data, mask.
    vectors: [[u32; 4]; QUEUES],
    /// Vectors raised while masked.
    pending: u32,
    config: u32,
    ready: bool,
    shut_down: bool,
    admin_sizes: u32,
    admin_submission: u64,
    admin_completion: u64,
    submissions: [Option<Submission>; QUEUES],
    completions: [Option<Completion>; QUEUES],
    /// Where the search for the next command starts: every queue in turn.
    turn: usize,
    /// Values of the features that only have to be remembered.
    features: [u32; 16],
    /// Changes at each reset: what was running then is forgotten.
    epoch: u64,
    stop: bool,
}

struct Shared {
    mem: Arc<GuestMemory>,
    state: Mutex<State>,
    changed: Condvar,
    sectors: u64,
    serial: String,
}

pub struct Nvme {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

/// The controller of `disk`; `serial` tells it from the others.
pub fn nvme(
    mem: Arc<GuestMemory>,
    bar: BarSink,
    sink: ApicSink,
    disk: Box<dyn BlockDevice>,
    serial: &str,
) -> (PciFunction, Nvme) {
    // The identifiers of QEMU's controller, and the class of all NVMe ones.
    let mut f = PciFunction::new(0x1B36, 0x0010, 2, 0x01_08_02, 0);
    f.add_mem_bar(0, MMIO_SIZE, false, bar);
    let control = Arc::new(AtomicU32::new(0));
    let mut capability = (QUEUES as u16 - 1).to_le_bytes().to_vec();
    capability.extend_from_slice(&(MSIX_TABLE as u32).to_le_bytes());
    capability.extend_from_slice(&(MSIX_PENDING as u32).to_le_bytes());
    let at = f.add_capability(0x11, &capability);
    f.allow_writes(at + 3, 0xC0); // enable, mask all
    f.mirror16(at + 2, control.clone());

    let shared = Arc::new(Shared {
        mem,
        state: Mutex::new(State {
            sink,
            msix_control: control,
            vectors: [[0, 0, 0, 1]; QUEUES],
            pending: 0,
            config: 0,
            ready: false,
            shut_down: false,
            admin_sizes: 0,
            admin_submission: 0,
            admin_completion: 0,
            submissions: [None; QUEUES],
            completions: [None; QUEUES],
            turn: 0,
            features: [0; 16],
            epoch: 0,
            stop: false,
        }),
        changed: Condvar::new(),
        sectors: disk.sector_count(),
        serial: serial.into(),
    });
    let run = shared.clone();
    let thread = std::thread::Builder::new()
        .name("cardbox-nvme".into())
        .spawn(move || run.run(disk))
        .expect("cannot start a disk thread");
    let nvme = Nvme {
        shared,
        thread: Some(thread),
    };
    (f, nvme)
}

impl Drop for Nvme {
    fn drop(&mut self) {
        self.shared.state().stop = true;
        self.shared.changed.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl State {
    fn raise(&mut self, vector: usize) {
        let control = self.msix_control.load(Ordering::Relaxed);
        if control & 0x8000 == 0 {
            return;
        }
        let [_, _, data, mask] = self.vectors[vector];
        if control & 0x4000 != 0 || mask & 1 != 0 {
            self.pending |= 1 << vector;
            return;
        }
        self.pending &= !(1 << vector);
        self.sink.deliver(ApicMessage {
            vector: data as u8,
            delivery_mode: (data >> 8) as u8 & 7,
            destination: 0,
            logical: false,
            level_triggered: false,
        });
    }

    fn reset(&mut self) {
        self.ready = false;
        self.submissions = [None; QUEUES];
        self.completions = [None; QUEUES];
        self.features = [0; 16];
        self.epoch += 1;
    }

    fn enable(&mut self) {
        let size = |shift: u32| (self.admin_sizes >> shift & 0xFFF) + 1;
        self.submissions[0] = Some(Submission {
            base: self.admin_submission & !0xFFF,
            entries: size(0),
            head: 0,
            tail: 0,
            completion: 0,
        });
        self.completions[0] = Some(Completion {
            base: self.admin_completion & !0xFFF,
            entries: size(16),
            head: 0,
            tail: 0,
            phase: true,
            vector: Some(0),
        });
    }

    /// The queue of the next command that can run.
    fn next_queue(&self) -> Option<usize> {
        if !self.ready {
            return None;
        }
        let waiting = |&q: &usize| {
            self.submissions[q].is_some_and(|s| {
                s.head != s.tail && self.completions[s.completion].is_some_and(|c| !c.full())
            })
        };
        (0..QUEUES).map(|n| (self.turn + n) % QUEUES).find(waiting)
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn run(&self, mut disk: Box<dyn BlockDevice>) {
        let mut s = self.state();
        while !s.stop {
            // Between two commands the controller can change its state.
            if s.config & CC_ENABLE == 0 && s.ready {
                s.reset();
            } else if s.config & CC_ENABLE != 0 && !s.ready {
                s.enable();
                s.ready = true;
            }
            let shutdown = s.config & CC_SHUTDOWN != 0;
            if s.shut_down && !shutdown {
                s.shut_down = false;
            }
            let Some(queue) = s.next_queue() else {
                if shutdown && !s.shut_down {
                    if let Err(e) = disk.flush() {
                        log::error!("NVMe disk: {e}");
                    }
                    s.shut_down = true;
                }
                s = self.changed.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            };
            s.turn = queue + 1;
            let q = s.submissions[queue].as_mut().unwrap();
            let mut bytes = [0; 64];
            fence(Ordering::Acquire);
            self.mem.read(q.base + 64 * q.head as u64, &mut bytes);
            q.head = (q.head + 1) % q.entries;
            let (words, _) = bytes.as_chunks();
            let command = Command(std::array::from_fn(|i| u32::from_le_bytes(words[i])));
            let result = if queue == 0 {
                self.administer(&mut s, &command)
            } else {
                let epoch = s.epoch;
                drop(s);
                let r = self.transfer(disk.as_mut(), &command);
                s = self.state();
                if s.epoch != epoch {
                    continue;
                }
                r.map(|()| Some(0))
            };
            let (value, status) = match result {
                Ok(Some(value)) => (value, 0),
                Ok(None) => continue,
                Err(status) => {
                    log::debug!(
                        "NVMe: command {:#x} of queue {queue} failed: {status:#x}",
                        command.opcode()
                    );
                    (0, status)
                }
            };
            self.complete(&mut s, queue, command.id(), value, status);
        }
        drop(s);
        if let Err(e) = disk.flush() {
            log::error!("NVMe disk: {e}");
        }
    }

    fn complete(&self, s: &mut State, queue: usize, id: u32, value: u32, status: Status) {
        // The queue may have been deleted meanwhile.
        let Some(q) = s.submissions[queue] else {
            return;
        };
        let Some(c) = s.completions[q.completion].as_mut() else {
            return;
        };
        let at = c.base + 16 * c.tail as u64;
        let position = q.head | (queue as u32) << 16;
        for (i, word) in [value, 0, position].into_iter().enumerate() {
            self.mem.write(at + 4 * i as u64, &word.to_le_bytes());
        }
        // The guest waits for the phase bit to change.
        fence(Ordering::Release);
        let last = id | (c.phase as u32) << 16 | (status as u32) << 17;
        self.mem.write(at + 12, &last.to_le_bytes());
        c.tail = (c.tail + 1) % c.entries;
        c.phase ^= c.tail == 0;
        if let Some(vector) = c.vector {
            s.raise(vector);
        }
    }

    // ---- administration ----

    /// The value for the guest, or None if the command does not end now.
    fn administer(&self, s: &mut State, c: &Command) -> Result<Option<u32>, Status> {
        let (q, entries) = ((c.0[10] & 0xFFFF) as usize, (c.0[10] >> 16) + 1);
        let new_queue = |exists: bool| {
            if q == 0 || q >= QUEUES || exists {
                Err(INVALID_QUEUE)
            } else if !(2..=MAX_ENTRIES).contains(&entries) {
                Err(INVALID_QUEUE_SIZE)
            } else if c.0[11] & 1 == 0 {
                Err(INVALID_FIELD) // only in contiguous memory
            } else {
                Ok(c.wide(6) & !0xFFF)
            }
        };
        match c.opcode() {
            // Delete a submission queue.
            0x00 if q > 0 && q < QUEUES && s.submissions[q].is_some() => {
                s.submissions[q] = None;
            }
            // Create one.
            0x01 => {
                let base = new_queue(s.submissions.get(q).is_some_and(|q| q.is_some()))?;
                let completion = (c.0[11] >> 16) as usize;
                if completion == 0 || !matches!(s.completions.get(completion), Some(Some(_))) {
                    return Err(NO_SUCH_COMPLETION_QUEUE);
                }
                s.submissions[q] = Some(Submission {
                    base,
                    entries,
                    head: 0,
                    tail: 0,
                    completion,
                });
            }
            0x02 => {
                let mut page = [0; 512];
                match c.0[10] & 0xFF {
                    1 | 3 => {} // no errors; no names for the firmware
                    2 => {
                        page[1..3].copy_from_slice(&300u16.to_le_bytes()); // kelvin
                        page[3] = 100; // spare blocks, %
                        page[4] = 10; // when to worry
                    }
                    _ => return Err(INVALID_LOG_PAGE),
                }
                let len = ((c.0[10] >> 16 & 0xFFF) as usize + 1) * 4;
                self.copy(c, len.min(page.len()), |mem, at, range| {
                    mem.write(at, &page[range])
                })?;
            }
            // Delete a completion queue.
            0x04 if q > 0 && q < QUEUES && s.completions[q].is_some() => {
                if s.submissions.iter().flatten().any(|s| s.completion == q) {
                    return Err(QUEUE_IN_USE);
                }
                s.completions[q] = None;
            }
            0x00 | 0x04 => return Err(INVALID_QUEUE),
            // Create one.
            0x05 => {
                let base = new_queue(s.completions.get(q).is_some_and(|q| q.is_some()))?;
                let vector = (c.0[11] >> 16) as usize;
                if vector >= QUEUES {
                    return Err(INVALID_VECTOR);
                }
                s.completions[q] = Some(Completion {
                    base,
                    entries,
                    head: 0,
                    tail: 0,
                    phase: true,
                    vector: (c.0[11] & 2 != 0).then_some(vector),
                });
            }
            0x06 => {
                let page = self.identify(c)?;
                self.copy(c, page.len(), |mem, at, range| mem.write(at, &page[range]))?;
            }
            // Abort: too late, commands do not wait here.
            0x08 => return Ok(Some(1)),
            0x09 | 0x0A => {
                let feature = (c.0[10] & 0xFF) as usize;
                if feature == 7 {
                    // Queues for the guest, less one, of the two kinds.
                    let n = QUEUES as u32 - 2;
                    return Ok(Some(n << 16 | n));
                }
                if !matches!(feature, 1 | 2 | 4..=0xB) {
                    return Err(INVALID_FIELD);
                }
                if c.opcode() == 0x09 {
                    s.features[feature] = c.0[11];
                }
                return Ok(Some(s.features[feature]));
            }
            // Asynchronous event: it ends when there is one, never.
            0x0C => return Ok(None),
            _ => return Err(INVALID_OPCODE),
        }
        Ok(Some(0))
    }

    fn identify(&self, c: &Command) -> Result<[u8; 4096], Status> {
        let mut page = [0; 4096];
        let mut put = |at: usize, v: &[u8]| page[at..at + v.len()].copy_from_slice(v);
        let mut text = [b' '; 72];
        match c.0[10] & 0xFF {
            0 => {
                if c.0[1] != 1 && c.0[1] != u32::MAX {
                    // A namespace that is not there: all zeros.
                    return Ok(page);
                }
                for at in [0, 8, 16] {
                    put(at, &self.sectors.to_le_bytes()); // size, capacity, use
                }
                put(128, &((SECTOR_SIZE.ilog2()) << 16).to_le_bytes());
            }
            1 => {
                for (at, s) in [
                    (4, &self.serial[..]),
                    (24, "CardBox NVMe disk"),
                    (64, "1.0"),
                ] {
                    text[at..at + s.len()].copy_from_slice(s.as_bytes());
                }
                put(4, &text[4..72]);
                put(0, &0x1B36u16.to_le_bytes());
                put(2, &0x1B36u16.to_le_bytes());
                put(77, &[MAX_TRANSFER_SHIFT]);
                put(80, &VERSION.to_le_bytes());
                put(259, &[0, 3]); // events, firmware: one slot, read-only
                put(266, &343u16.to_le_bytes()); // warning temperature
                put(268, &353u16.to_le_bytes()); // critical temperature
                put(512, &[0x66, 0x44]); // sizes of the queue entries
                put(516, &1u32.to_le_bytes()); // namespaces
                put(525, &[1]); // the host has a write cache
                let name = format!("nqn.2026-12.cardbox:nvme:{}", self.serial);
                put(768, name.as_bytes());
                put(2048, &2500u16.to_le_bytes()); // power, 0.01 W
            }
            2 => {
                if c.0[1] == 0 {
                    put(0, &1u32.to_le_bytes());
                }
            }
            _ => return Err(INVALID_FIELD),
        }
        Ok(page)
    }

    // ---- data ----

    fn transfer(&self, disk: &mut dyn BlockDevice, c: &Command) -> Result<(), Status> {
        let write = match c.opcode() {
            0x00 => return disk.flush().map_err(|_| WRITE_FAULT),
            0x01 => true,
            0x02 => false,
            _ => return Err(INVALID_OPCODE),
        };
        if c.0[1] != 1 {
            return Err(INVALID_NAMESPACE);
        }
        let (lba, count) = (c.wide(10), (c.0[12] & 0xFFFF) as u64 + 1);
        if lba.checked_add(count).is_none_or(|end| end > self.sectors) {
            return Err(OUT_OF_RANGE);
        }
        let mut data = vec![0; count as usize * SECTOR_SIZE];
        if data.len() as u64 > PAGE << MAX_TRANSFER_SHIFT {
            return Err(INVALID_FIELD);
        }
        let failed = |e, status| {
            log::error!("NVMe disk, sector {lba}: {e}");
            status
        };
        if write {
            self.copy(c, data.len(), |mem, at, range| {
                mem.read(at, &mut data[range])
            })?;
            disk.write_sectors(lba, &data)
                .map_err(|e| failed(e, WRITE_FAULT))?;
            // "Force unit access".
            if c.0[12] & 1 << 30 != 0 {
                disk.flush().map_err(|e| failed(e, WRITE_FAULT))?;
            }
            Ok(())
        } else {
            disk.read_sectors(lba, &mut data)
                .map_err(|e| failed(e, READ_ERROR))?;
            self.copy(c, data.len(), |mem, at, range| mem.write(at, &data[range]))
        }
    }

    /// Calls `f` for each piece of guest memory of a command that moves
    /// `len` bytes. The first page may begin anywhere in it; the second
    /// pointer is another page or, for more than two, a list of pages.
    fn copy(
        &self,
        c: &Command,
        len: usize,
        mut f: impl FnMut(&GuestMemory, u64, std::ops::Range<usize>) -> bool,
    ) -> Result<(), Status> {
        let mut piece = |at: u64, done: usize| {
            let n = ((PAGE - at % PAGE) as usize).min(len - done);
            if f(&self.mem, at, done..done + n) {
                Ok(done + n)
            } else {
                Err(BAD_ADDRESS)
            }
        };
        let mut done = piece(c.wide(6), 0)?;
        let mut list = c.wide(8);
        if done < len && len - done <= PAGE as usize {
            done = piece(list & !(PAGE - 1), done)?;
        }
        while done < len {
            let mut entry = [0; 8];
            let mut next = |list: &mut u64| {
                let ok = self.mem.read(*list & !7, &mut entry);
                *list += 8;
                if ok {
                    Ok(u64::from_le_bytes(entry))
                } else {
                    Err(BAD_ADDRESS)
                }
            };
            // The last entry of a page leads to the rest of the list.
            if list % PAGE == PAGE - 8 && len - done > PAGE as usize {
                list = next(&mut list)?;
            }
            let page = next(&mut list)?;
            done = piece(page & !(PAGE - 1), done)?;
        }
        Ok(())
    }
}

const VERSION: u32 = 0x0001_0200;

impl State {
    fn read(&self, at: u64) -> u32 {
        // Contiguous queues, 10 s to become ready; NVM commands.
        const CAPABILITIES: u64 = MAX_ENTRIES as u64 - 1 | 1 << 16 | 20 << 24 | 1 << 37;
        match at {
            0x00 => CAPABILITIES as u32,
            0x04 => (CAPABILITIES >> 32) as u32,
            0x08 => VERSION,
            0x14 => self.config,
            0x1C => {
                let ready = if self.ready { CSTS_READY } else { 0 };
                let done = if self.shut_down {
                    CSTS_SHUTDOWN_DONE
                } else {
                    0
                };
                ready | done
            }
            0x24 => self.admin_sizes,
            0x28 => self.admin_submission as u32,
            0x2C => (self.admin_submission >> 32) as u32,
            0x30 => self.admin_completion as u32,
            0x34 => (self.admin_completion >> 32) as u32,
            MSIX_TABLE..MSIX_PENDING => {
                let word = (at - MSIX_TABLE) as usize / 4;
                self.vectors.as_flattened().get(word).copied().unwrap_or(0)
            }
            MSIX_PENDING => self.pending,
            _ => 0,
        }
    }

    /// Returns whether the thread has something to do.
    fn write(&mut self, at: u64, v: u32) -> bool {
        let low = |r: &mut u64| *r = *r & !0xFFFF_FFFF | v as u64;
        let high = |r: &mut u64| *r = *r & 0xFFFF_FFFF | (v as u64) << 32;
        match at {
            0x14 => {
                self.config = v;
                return true;
            }
            0x24 => self.admin_sizes = v,
            0x28 => low(&mut self.admin_submission),
            0x2C => high(&mut self.admin_submission),
            0x30 => low(&mut self.admin_completion),
            0x34 => high(&mut self.admin_completion),
            DOORBELLS..MSIX_TABLE => return self.ring((at - DOORBELLS) as usize / 4, v & 0xFFFF),
            MSIX_TABLE..MSIX_PENDING => {
                let word = (at - MSIX_TABLE) as usize / 4;
                if let Some(w) = self.vectors.as_flattened_mut().get_mut(word) {
                    *w = v;
                }
                for vector in 0..QUEUES {
                    if self.pending & 1 << vector != 0 {
                        self.raise(vector);
                    }
                }
            }
            _ => {}
        }
        false
    }

    fn ring(&mut self, doorbell: usize, v: u32) -> bool {
        let queue = doorbell / 2;
        if queue >= QUEUES {
            return false;
        }
        if doorbell % 2 == 0 {
            if let Some(s) = self.submissions[queue].as_mut().filter(|s| v < s.entries) {
                s.tail = v;
                return true;
            }
        } else if let Some(c) = self.completions[queue].as_mut().filter(|c| v < c.entries) {
            let full = c.full();
            c.head = v;
            return full;
        }
        false
    }
}

impl MmioDevice for Nvme {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let s = self.shared.state();
        for (i, b) in data.iter_mut().enumerate() {
            let at = offset + i as u64;
            *b = s.read(at & !3).to_le_bytes()[at as usize & 3];
        }
    }

    /// The guest writes words, or two at once.
    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut s = self.shared.state();
        let mut work = false;
        for (i, word) in data.as_chunks().0.iter().enumerate() {
            work |= s.write(offset + 4 * i as u64, u32::from_le_bytes(*word));
        }
        if work {
            self.shared.changed.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::PortDevice;
    use crate::devices::ioapic::LocalApic;
    use crate::devices::pci::PciBus;
    use cardbox_core::disk::{DiskFormat, create_disk, open_disk};
    use std::time::{Duration, Instant};

    const ADMIN: u64 = 0x1_0000;
    const ADMIN_DONE: u64 = 0x1_1000;
    const IO: u64 = 0x1_2000;
    const IO_DONE: u64 = 0x1_3000;
    const LIST: u64 = 0x1_4000;
    const DATA: u64 = 0x2_0000;

    struct Count(AtomicU32);
    impl LocalApic for Count {
        fn deliver(&self, m: ApicMessage) {
            self.0.fetch_add(m.vector as u32, Ordering::Relaxed);
        }
    }

    struct Guest {
        mem: Arc<GuestMemory>,
        nvme: Nvme,
        /// Commands given to each queue.
        sent: [u32; 2],
    }

    impl Guest {
        fn write(&mut self, at: u64, v: u32) {
            self.nvme.mmio_write(at, &v.to_le_bytes());
        }

        fn wait(&mut self, at: u64, value: u32) {
            let start = Instant::now();
            loop {
                let mut b = [0; 4];
                self.nvme.mmio_read(at, &mut b);
                if u32::from_le_bytes(b) == value {
                    return;
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
        }

        /// Runs a command given as (word, value); returns value and status.
        fn command(&mut self, queue: usize, words: &[(usize, u32)]) -> (u32, u32) {
            let n = self.sent[queue];
            self.sent[queue] += 1;
            let mut c = [0u32; 16];
            for &(i, v) in words {
                c[i] = v;
            }
            c[0] |= n << 16;
            let bytes: Vec<u8> = c.iter().flat_map(|w| w.to_le_bytes()).collect();
            let (from, to) = [(ADMIN, ADMIN_DONE), (IO, IO_DONE)][queue];
            self.mem.write(from + 64 * (n % 4) as u64, &bytes);
            self.write(DOORBELLS + 8 * queue as u64, (n + 1) % 4);
            // The phase changes at each turn of the queue.
            let phase = 1 - n / 4 % 2;
            let start = Instant::now();
            loop {
                let mut b = [0; 16];
                self.mem.read(to + 16 * (n % 4) as u64, &mut b);
                let word = |i: usize| u32::from_le_bytes(*b[4 * i..].first_chunk().unwrap());
                if word(3) >> 16 & 1 == phase && (n > 0 || word(3) != 0) {
                    assert_eq!(word(3) & 0xFFFF, n);
                    self.write(DOORBELLS + 8 * queue as u64 + 4, (n + 1) % 4);
                    return (word(0), word(3) >> 17);
                }
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn queues_and_transfers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.img");
        create_disk(&path, 1 << 20, DiskFormat::Raw).unwrap();
        let mem = Arc::new(GuestMemory::new(1).unwrap());
        let interrupts = Arc::new(Count(AtomicU32::new(0)));
        let disk = open_disk(&path, false).unwrap();
        let (f, nvme) = nvme(
            mem.clone(),
            Arc::new(|_| {}),
            interrupts.clone(),
            disk,
            "CB0",
        );
        let mut bus = PciBus::new(vec![(0, 0, f)], Arc::default());
        bus.write(0, 4, 0x8000_0040);
        bus.write(4 + 2, 2, 0x8000); // enable MSI-X
        let mut g = Guest {
            mem,
            nvme,
            sent: [0; 2],
        };
        g.write(MSIX_TABLE + 16 + 8, 7); // vector 1
        g.write(MSIX_TABLE + 16 + 12, 0);
        g.write(0x24, 3 << 16 | 3);
        g.write(0x28, ADMIN as u32);
        g.write(0x30, ADMIN_DONE as u32);
        g.write(0x14, CC_ENABLE);
        g.wait(0x1C, CSTS_READY);

        assert_eq!(g.command(0, &[(0, 6), (6, DATA as u32), (10, 1)]), (0, 0));
        let mut model = [0; 17];
        g.mem.read(DATA + 24, &mut model);
        assert_eq!(&model, b"CardBox NVMe disk");
        let namespace = [(0, 6), (1, 1), (6, DATA as u32)];
        assert_eq!(g.command(0, &namespace), (0, 0));
        let mut sectors = [0; 8];
        g.mem.read(DATA, &mut sectors);
        assert_eq!(u64::from_le_bytes(sectors), 2048);

        let queue = |opcode, base: u64, flags| {
            [
                (0, opcode),
                (6, base as u32),
                (10, 3 << 16 | 1),
                (11, flags),
            ]
        };
        let submission = queue(1, IO, 1 << 16 | 1);
        let r = g.command(0, &submission);
        assert_eq!(r.1, NO_SUCH_COMPLETION_QUEUE as u32);
        assert_eq!(g.command(0, &queue(5, IO_DONE, 1 << 16 | 3)), (0, 0));
        assert_eq!(g.command(0, &submission), (0, 0));

        // 9 KiB from the middle of a page: three pages, so a list.
        let bytes: Vec<u8> = (0..9216u32).map(|n| (n / 7) as u8).collect();
        g.mem.write(DATA + 0xE00, &bytes);
        for (n, page) in [DATA + 0x1000, DATA + 0x2000, DATA + 0x3000]
            .into_iter()
            .enumerate()
        {
            g.mem.write(LIST + 8 * n as u64, &page.to_le_bytes());
        }
        let io = |opcode, from: u64| {
            [
                (0, opcode),
                (1, 1),
                (6, from as u32),
                (8, LIST as u32),
                (10, 100),
                (12, 17),
            ]
        };
        assert_eq!(g.command(1, &io(1, DATA + 0xE00)), (0, 0));
        assert_eq!(interrupts.0.load(Ordering::Relaxed), 7);
        g.mem.write(DATA, &vec![0; 0x4000]);
        assert_eq!(g.command(1, &io(2, DATA + 0xE00)), (0, 0));
        let mut back = vec![0; bytes.len()];
        g.mem.read(DATA + 0xE00, &mut back);
        assert!(back == bytes);
        let mut far = io(2, DATA);
        far[4].1 = 2040;
        assert_eq!(g.command(1, &far).1, OUT_OF_RANGE as u32);

        g.write(0x14, CC_ENABLE | 1 << 14);
        g.wait(0x1C, CSTS_READY | CSTS_SHUTDOWN_DONE);
        g.write(0x14, 0);
        g.wait(0x1C, 0);
        let written = std::fs::read(&path).unwrap();
        assert!(written[100 * 512..][..bytes.len()] == bytes);
    }
}
