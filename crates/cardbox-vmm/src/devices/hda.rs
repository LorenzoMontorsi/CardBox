//! Intel High Definition Audio: the ICH6 controller (8086:2668) with one
//! codec, a line out and a microphone. Windows (since Vista), Linux, macOS
//! and the BSDs have a class driver for it.
//!
//! The driver talks to the codec with verbs, through the CORB and RIRB
//! rings or the immediate command registers. Samples move between guest
//! memory and the streams, at the pace of the sample rate, on a thread of
//! their own; the sound goes to and comes from [`AudioPipes`].

use super::MmioDevice;
use super::pci::{BarSink, PciFunction, PciIrq};
use crate::audio::{AudioPipes, Frame};
use crate::memory::GuestMemory;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Size of the register BAR.
pub const MMIO_SIZE: u64 = 0x4000;

// Registers, as offsets of 32-bit words.
const GCAP: u32 = 0x00; // + VMIN, VMAJ
const OUTPAY: u32 = 0x04; // + INPAY
const GCTL: u32 = 0x08;
const WAKEEN: u32 = 0x0C; // + STATESTS
const GSTS: u32 = 0x10;
const STRMPAY: u32 = 0x18;
const INTCTL: u32 = 0x20;
const INTSTS: u32 = 0x24;
const WALCLK: u32 = 0x30;
const SSYNC_ICH6: u32 = 0x34;
const SSYNC: u32 = 0x38;
const CORBLBASE: u32 = 0x40;
const CORBUBASE: u32 = 0x44;
const CORBWP: u32 = 0x48; // + CORBRP
const CORBCTL: u32 = 0x4C; // + CORBSTS, CORBSIZE
const RIRBLBASE: u32 = 0x50;
const RIRBUBASE: u32 = 0x54;
const RIRBWP: u32 = 0x58; // + RINTCNT
const RIRBCTL: u32 = 0x5C; // + RIRBSTS, RIRBSIZE
const ICOI: u32 = 0x60;
const IRII: u32 = 0x64;
const ICIS: u32 = 0x68;
const DPLBASE: u32 = 0x70;
const DPUBASE: u32 = 0x74;
const STREAMS: u32 = 0x80;
const WALCLK_ALIAS: u32 = 0x2030;

const GCTL_CRST: u32 = 1 << 0;
const GCTL_FCNTRL: u32 = 1 << 1;
const GCTL_UNSOL: u32 = 1 << 8;
const CORBCTL_RUN: u32 = 1 << 1;
const RIRBCTL_RINTCTL: u32 = 1 << 0;
const RIRBCTL_DMAEN: u32 = 1 << 1;
const RIRBSTS_RINTFL: u32 = 1 << 0;
const ICIS_BUSY: u32 = 1 << 0;
const ICIS_VALID: u32 = 1 << 1;
const INT_GLOBAL: u32 = 1 << 31;
const INT_CONTROLLER: u32 = 1 << 30;

const SD_SRST: u32 = 1 << 0;
const SD_RUN: u32 = 1 << 1;
const SD_IOCE: u32 = 1 << 2;
/// Stream status bits, in the top byte of the control word.
const SD_BCIS: u32 = 1 << 26;
const SD_W1C: u32 = 0x1C << 24;
const SD_FIFORDY: u32 = 1 << 29;

const INPUTS: usize = 4;
const OUTPUTS: usize = 4;
const RING_ENTRIES: u32 = 256;

/// The driver is late by more than this (host busy, machine paused): the
/// stream goes on from there instead of catching up.
const MAX_CATCH_UP: f64 = 0.1;

/// The PCI function: BAR0 registers, INTA#.
pub fn pci_function(registers: BarSink) -> PciFunction {
    let mut f = PciFunction::new(0x8086, 0x2668, 0x01, 0x04_03_00, 0x00);
    f.set16(0x2C, 0x1AF4);
    f.set16(0x2E, 0x1100);
    f.set8(0x3D, 1); // INTA#
    f.set8(0x40, 0x01); // HDCTL: HD Audio mode
    f.add_mem_bar(0, MMIO_SIZE as u32, false, registers);
    f
}

/// Sample format of a stream or converter (register SDnFMT).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Format {
    rate: u32,
    channels: usize,
    /// Bytes of one sample.
    bytes: usize,
}

impl Format {
    fn new(v: u16) -> Self {
        let base = if v & 0x4000 != 0 { 44100 } else { 48000 };
        let mult = ((v >> 11 & 7) as u32).min(3) + 1;
        let div = (v >> 8 & 7) as u32 + 1;
        Format {
            rate: base * mult / div,
            channels: (v & 0xF) as usize + 1,
            bytes: match v >> 4 & 7 {
                0 => 1,
                1 => 2,
                _ => 4, // 20, 24 and 32 bits, at the top of 32
            },
        }
    }

    fn frame(&self) -> usize {
        self.channels * self.bytes
    }

    fn sample(&self, b: &[u8]) -> f32 {
        match self.bytes {
            1 => (b[0] as f32 - 128.0) / 128.0,
            2 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            _ => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2147483648.0,
        }
    }

    fn put_sample(&self, v: f32, b: &mut [u8]) {
        let v = v.clamp(-1.0, 1.0);
        match self.bytes {
            1 => b[0] = (v * 127.0 + 128.0) as u8,
            2 => b.copy_from_slice(&((v * 32767.0) as i16).to_le_bytes()),
            _ => b.copy_from_slice(&((v as f64 * 2147483647.0) as i32).to_le_bytes()),
        }
    }
}

// ---- codec ---------------------------------------------------------------

const VENDOR: u32 = 0x1AF4_0022;
const ROOT: u8 = 0;
const FUNCTION: u8 = 1;
const DAC: u8 = 2;
const LINE_OUT: u8 = 3;
const ADC: u8 = 4;
const MIC: u8 = 5;
const LAST_NODE: u8 = MIC;

/// 44.1, 48 and 96 kHz; 16 and 24 bits.
const PCM_CAPS: u32 = 1 << 5 | 1 << 6 | 1 << 8 | 1 << 17 | 1 << 19;
/// 74 steps of 1 dB below 0 dB, and mute.
const AMP_CAPS: u32 = 1 << 31 | 3 << 16 | (AMP_0DB as u32) << 8 | AMP_0DB as u32;
const AMP_0DB: u8 = 0x4A;
const AMP_MUTE: u8 = 0x80;

/// A converter widget: the DAC or the ADC.
#[derive(Clone, Serialize, Deserialize)]
struct Converter {
    /// Tag of the stream (high nibble; 0: none) and first channel.
    stream: u8,
    format: u16,
    /// Gain in the low 7 bits, mute in bit 7; left and right.
    amp: [u8; 2],
}

impl Converter {
    fn new() -> Self {
        Converter {
            stream: 0,
            format: 0x0011, // 48 kHz, 16 bits, stereo
            amp: [AMP_0DB; 2],
        }
    }

    fn gain(&self) -> Frame {
        self.amp.map(|a| {
            if a & AMP_MUTE != 0 {
                0.0
            } else {
                10f32.powf((a.min(AMP_0DB) as f32 - AMP_0DB as f32) / 20.0)
            }
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Codec {
    dac: Converter,
    adc: Converter,
    /// Per node: power state, pin control, unsolicited response, EAPD.
    power: [u8; 6],
    pin: [u8; 6],
    unsolicited: [u8; 6],
    eapd: [u8; 6],
    /// Configuration defaults of the pins.
    config: [u32; 6],
    subsystem: u32,
}

impl Codec {
    fn new() -> Self {
        let mut config = [0; 6];
        config[LINE_OUT as usize] = 0x0101_4010; // rear, line out, 3.5 mm, green
        config[MIC as usize] = 0x01A1_9020; // rear, microphone, 3.5 mm, pink
        let mut pin = [0; 6];
        pin[LINE_OUT as usize] = 0x40;
        pin[MIC as usize] = 0x20;
        Codec {
            dac: Converter::new(),
            adc: Converter::new(),
            power: [0; 6],
            pin,
            unsolicited: [0; 6],
            eapd: [0x02; 6],
            config,
            subsystem: 0x1AF4_1100,
        }
    }

    fn converter(&mut self, node: u8) -> Option<&mut Converter> {
        match node {
            DAC => Some(&mut self.dac),
            ADC => Some(&mut self.adc),
            _ => None,
        }
    }

    fn parameter(&self, node: u8, id: u8) -> u32 {
        const STEREO: u32 = 1 << 0;
        const IN_AMP: u32 = 1 << 1;
        const OUT_AMP: u32 = 1 << 2;
        const AMP_OVERRIDE: u32 = 1 << 3;
        const FORMAT_OVERRIDE: u32 = 1 << 4;
        const UNSOLICITED: u32 = 1 << 7;
        const CONNECTIONS: u32 = 1 << 8;
        match (node, id) {
            (ROOT, 0x00) => VENDOR,
            (ROOT, 0x02) => 0x0010_0101, // revision
            (ROOT, 0x04) => 0x0001_0001, // one function group, node 1
            (FUNCTION, 0x04) => (DAC as u32) << 16 | (LAST_NODE - FUNCTION) as u32,
            (FUNCTION, 0x05) => 1,   // audio function group
            (FUNCTION, 0x0F) => 0x9, // power states D0 and D3
            // Audio widget capabilities.
            (DAC, 0x09) => FORMAT_OVERRIDE | AMP_OVERRIDE | OUT_AMP | STEREO,
            (ADC, 0x09) => 1 << 20 | CONNECTIONS | FORMAT_OVERRIDE | AMP_OVERRIDE | IN_AMP | STEREO,
            (LINE_OUT, 0x09) => 4 << 20 | CONNECTIONS | UNSOLICITED | STEREO,
            (MIC, 0x09) => 4 << 20 | UNSOLICITED | STEREO,
            (FUNCTION | DAC | ADC, 0x0A) => PCM_CAPS,
            (FUNCTION | DAC | ADC, 0x0B) => 1, // PCM streams
            // Pin capabilities: presence detection, output or input.
            (LINE_OUT, 0x0C) => 1 << 4 | 1 << 2,
            (MIC, 0x0C) => 1 << 5 | 1 << 2,
            (ADC, 0x0D) => AMP_CAPS,
            (DAC, 0x12) => AMP_CAPS,
            (LINE_OUT | ADC, 0x0E) => 1, // connection list length
            _ => 0,
        }
    }

    /// Runs a verb: node in bits 20-27, verb and payload below. `mic` tells
    /// whether something is plugged into the microphone jack.
    fn verb(&mut self, command: u32, mic: bool) -> u32 {
        let node = (command >> 20) as u8;
        if node > LAST_NODE {
            return 0;
        }
        let n = node as usize;
        let data = command as u8;
        // Verbs with a 16-bit payload.
        match command >> 16 & 0xF {
            0x2 => {
                if let Some(c) = self.converter(node) {
                    c.format = command as u16;
                }
                return 0;
            }
            0x3 => {
                let output = command & 1 << 15 != 0;
                let input = command & 1 << 14 != 0;
                if (node == DAC && output) || (node == ADC && input) {
                    let c = self.converter(node).unwrap();
                    if command & 1 << 13 != 0 {
                        c.amp[0] = data;
                    }
                    if command & 1 << 12 != 0 {
                        c.amp[1] = data;
                    }
                }
                return 0;
            }
            0xA => return self.converter(node).map_or(0, |c| c.format as u32),
            0xB => {
                let output = command & 1 << 15 != 0;
                let right = command & 1 << 13 == 0;
                return match self.converter(node) {
                    Some(c) if output == (node == DAC) => c.amp[right as usize] as u32,
                    _ => 0,
                };
            }
            _ => {}
        }
        match command >> 8 & 0xFFF {
            0xF00 => return self.parameter(node, data),
            0xF02 if data == 0 => {
                return match node {
                    LINE_OUT => DAC as u32,
                    ADC => MIC as u32,
                    _ => 0,
                };
            }
            0x705 => self.power[n] = data & 0x0F,
            0xF05 => return self.power[n] as u32 * 0x11, // state asked and reached
            0x706 => {
                if let Some(c) = self.converter(node) {
                    c.stream = data;
                }
            }
            0xF06 => return self.converter(node).map_or(0, |c| c.stream as u32),
            0x707 => self.pin[n] = data,
            0xF07 => return self.pin[n] as u32,
            0x708 => self.unsolicited[n] = data,
            0xF08 => return self.unsolicited[n] as u32,
            0xF09 => {
                let plugged = node == LINE_OUT || (node == MIC && mic);
                return (plugged as u32) << 31;
            }
            0x70C => self.eapd[n] = data,
            0xF0C => return self.eapd[n] as u32,
            v @ 0x71C..=0x71F => set_byte(&mut self.config[n], v - 0x71C, data),
            0xF1C => return self.config[n],
            v @ 0x720..=0x723 if node == FUNCTION => set_byte(&mut self.subsystem, v - 0x720, data),
            0xF20 if node <= FUNCTION => return self.subsystem,
            0x7FF if node == FUNCTION => {
                // Function reset: the pin configuration stays.
                let (config, subsystem) = (self.config, self.subsystem);
                *self = Codec {
                    config,
                    subsystem,
                    ..Codec::new()
                };
            }
            v => log::trace!("HDA codec: node {node}, verb {v:#x} {data:#x} ignored"),
        }
        0
    }
}

fn set_byte(v: &mut u32, byte: u32, data: u8) {
    *v = *v & !(0xFF << (8 * byte)) | (data as u32) << (8 * byte);
}

// ---- controller ----------------------------------------------------------

#[derive(Clone, Default, Serialize, Deserialize)]
struct Stream {
    /// SDnCTL in bits 0-23, SDnSTS in bits 24-31.
    ctl: u32,
    /// Position in the cyclic buffer.
    lpib: u32,
    /// Length of the cyclic buffer.
    cbl: u32,
    /// Last valid descriptor.
    lvi: u32,
    fmt: u16,
    bdl: u64,
    /// Descriptor in use, and position in its buffer.
    entry: u32,
    offset: u32,
}

/// The pace of a running stream.
#[derive(Clone, Copy)]
struct Clock {
    since: Instant,
    /// Samples moved since then.
    done: u64,
}

struct State {
    mem: Arc<GuestMemory>,
    irq: PciIrq,
    pipes: Arc<AudioPipes>,
    /// The guest hears the host's microphone.
    mic: bool,
    /// The machine is being saved: its memory must not change.
    paused: Arc<AtomicBool>,
    worker: Option<Thread>,

    codec: Codec,
    gctl: u32,
    wakeen: u32,
    statests: u32,
    gsts: u32,
    intctl: u32,
    ssync: u32,
    corb: u64,
    corb_wp: u32,
    corb_rp: u32,
    corb_rp_reset: bool,
    corb_ctl: u32,
    rirb: u64,
    rirb_wp: u32,
    rintcnt: u32,
    rirb_ctl: u32,
    rirb_sts: u32,
    ic_command: u32,
    ic_response: u32,
    ic_status: u32,
    positions: u64,
    /// Inputs first, then outputs.
    streams: [Stream; INPUTS + OUTPUTS],
    clocks: [Clock; INPUTS + OUTPUTS],
    wall: Instant,
}

impl State {
    fn reset(&mut self) {
        self.gctl = 0;
        self.gsts = 0;
        self.intctl = 0;
        self.ssync = 0;
        self.corb = 0;
        self.corb_wp = 0;
        self.corb_rp = 0;
        self.corb_rp_reset = false;
        self.corb_ctl = 0;
        self.rirb = 0;
        self.rirb_wp = 0;
        self.rintcnt = 0;
        self.rirb_ctl = 0;
        self.rirb_sts = 0;
        self.ic_command = 0;
        self.ic_response = 0;
        self.ic_status = 0;
        self.positions = 0;
        self.streams = Default::default();
        self.wall = Instant::now();
        self.codec = Codec::new();
        self.update_irq();
    }

    fn intsts(&self) -> u32 {
        let mut v = 0;
        for (i, s) in self.streams.iter().enumerate() {
            if s.ctl & SD_BCIS != 0 && s.ctl & SD_IOCE != 0 {
                v |= 1 << i;
            }
        }
        if (self.rirb_sts & RIRBSTS_RINTFL != 0 && self.rirb_ctl & RIRBCTL_RINTCTL != 0)
            || self.statests & self.wakeen != 0
        {
            v |= INT_CONTROLLER;
        }
        if v & self.intctl != 0 {
            v |= INT_GLOBAL;
        }
        v
    }

    fn update_irq(&mut self) {
        let level = self.intctl & INT_GLOBAL != 0 && self.intsts() & INT_GLOBAL != 0;
        self.irq.set(level);
    }

    /// Runs the verbs waiting in the CORB.
    fn run_corb(&mut self) {
        if self.corb_ctl & CORBCTL_RUN == 0 || self.rirb_ctl & RIRBCTL_DMAEN == 0 {
            return;
        }
        let mut answered = false;
        while self.corb_rp != self.corb_wp {
            self.corb_rp = (self.corb_rp + 1) % RING_ENTRIES;
            let mut b = [0u8; 4];
            if !self.mem.read(self.corb + 4 * self.corb_rp as u64, &mut b) {
                log::debug!("HDA: CORB outside of memory");
                break;
            }
            let command = u32::from_le_bytes(b);
            if command >> 28 != 0 {
                continue; // no such codec: no answer
            }
            let response = self.codec.verb(command, self.mic);
            log::trace!("HDA verb {command:#010x} -> {response:#x}");
            self.rirb_wp = (self.rirb_wp + 1) % RING_ENTRIES;
            let mut e = [0u8; 8]; // response, codec 0
            e[..4].copy_from_slice(&response.to_le_bytes());
            self.mem.write(self.rirb + 8 * self.rirb_wp as u64, &e);
            answered = true;
        }
        if answered {
            self.rirb_sts |= RIRBSTS_RINTFL;
        }
    }

    /// The samples due by now go through every running stream. Returns
    /// whether any runs.
    fn tick(&mut self, now: Instant) -> bool {
        let mut running = false;
        for i in 0..self.streams.len() {
            if self.streams[i].ctl & SD_RUN == 0 {
                continue;
            }
            running = true;
            let rate = Format::new(self.streams[i].fmt).rate as f64;
            let clock = &mut self.clocks[i];
            if self.ssync & 1 << i != 0 || self.paused.load(Ordering::SeqCst) {
                *clock = Clock {
                    since: now,
                    done: 0,
                };
                continue;
            }
            let elapsed = now.saturating_duration_since(clock.since).as_secs_f64();
            let mut due = ((elapsed * rate) as u64).saturating_sub(clock.done);
            if due as f64 > rate * MAX_CATCH_UP {
                due = (rate * MAX_CATCH_UP) as u64;
                *clock = Clock {
                    since: now,
                    done: 0,
                };
            } else {
                clock.done += due;
            }
            if due > 0 {
                self.transfer(i, due as usize);
            }
        }
        self.update_irq();
        running
    }

    fn transfer(&mut self, i: usize, frames: usize) {
        let format = Format::new(self.streams[i].fmt);
        let mut data = vec![0u8; frames * format.frame()];
        let tag = (self.streams[i].ctl >> 20 & 0xF) as u8;
        let input = i < INPUTS;
        if input {
            if tag != 0 && self.codec.adc.stream >> 4 == tag && self.mic {
                let mut samples = vec![[0.0; 2]; frames];
                self.pipes.capture.read(format.rate, &mut samples);
                let gain = self.codec.adc.gain();
                for (f, out) in samples.iter().zip(data.chunks_mut(format.frame())) {
                    for (c, b) in out.chunks_mut(format.bytes).enumerate() {
                        format.put_sample(f[c & 1] * gain[c & 1], b);
                    }
                }
            } else if format.bytes == 1 {
                data.fill(0x80);
            }
        }
        self.dma(i, &mut data, input);
        if !input && tag != 0 && self.codec.dac.stream >> 4 == tag {
            let gain = self.codec.dac.gain();
            let samples: Vec<Frame> = data
                .chunks(format.frame())
                .map(|f| {
                    let left = format.sample(f);
                    let right = if format.channels > 1 {
                        format.sample(&f[format.bytes..])
                    } else {
                        left
                    };
                    [left * gain[0], right * gain[1]]
                })
                .collect();
            self.pipes.playback.write(format.rate, &samples);
        }
        if self.positions & 1 != 0 {
            let at = (self.positions & !0x7F) + 8 * i as u64;
            self.mem.write(at, &self.streams[i].lpib.to_le_bytes());
        }
    }

    /// Moves `data` between the buffers of stream `i` and the link.
    fn dma(&mut self, i: usize, data: &mut [u8], to_guest: bool) {
        let s = &mut self.streams[i];
        let mut at = 0;
        let mut empty = 0;
        while at < data.len() {
            let mut d = [0u8; 16];
            if s.cbl == 0 || !self.mem.read(s.bdl + 16 * s.entry as u64, &mut d) {
                return;
            }
            let word = |o: usize| u32::from_le_bytes(d[o..o + 4].try_into().unwrap());
            let address = word(0) as u64 | (word(4) as u64) << 32;
            let len = word(8);
            let n = (data.len() - at)
                .min(len.saturating_sub(s.offset) as usize)
                .min(s.cbl.saturating_sub(s.lpib) as usize);
            let chunk = &mut data[at..at + n];
            if to_guest {
                self.mem.write(address + s.offset as u64, chunk);
            } else {
                self.mem.read(address + s.offset as u64, chunk);
            }
            at += n;
            s.offset += n as u32;
            s.lpib += n as u32;
            if s.lpib >= s.cbl {
                s.lpib = 0;
            }
            if s.offset >= len {
                if word(12) & 1 != 0 {
                    s.ctl |= SD_BCIS;
                }
                s.offset = 0;
                s.entry = if s.entry >= s.lvi { 0 } else { s.entry + 1 };
            }
            // A list without any data would never end.
            empty = if n == 0 { empty + 1 } else { 0 };
            if empty > 256 {
                return;
            }
        }
    }

    fn walclk(&self) -> u32 {
        (self.wall.elapsed().as_nanos() * 24 / 1000) as u32 // 24 MHz
    }

    fn read(&mut self, reg: u32) -> u32 {
        match reg {
            GCAP => 0x0100_0001 | (OUTPUTS as u32) << 12 | (INPUTS as u32) << 8, // 1.0, 64 bits
            OUTPAY => 0x001D_003C,
            GCTL => self.gctl,
            WAKEEN => self.wakeen | self.statests << 16,
            GSTS => self.gsts,
            STRMPAY => 0,
            INTCTL => self.intctl,
            INTSTS => self.intsts(),
            WALCLK | WALCLK_ALIAS => self.walclk(),
            SSYNC | SSYNC_ICH6 => self.ssync,
            CORBLBASE => self.corb as u32,
            CORBUBASE => (self.corb >> 32) as u32,
            CORBWP => self.corb_wp | self.corb_rp << 16 | (self.corb_rp_reset as u32) << 31,
            CORBCTL => self.corb_ctl | 0x42 << 16, // 256 entries
            RIRBLBASE => self.rirb as u32,
            RIRBUBASE => (self.rirb >> 32) as u32,
            RIRBWP => self.rirb_wp | self.rintcnt << 16,
            RIRBCTL => self.rirb_ctl | self.rirb_sts << 8 | 0x42 << 16,
            ICOI => self.ic_command,
            IRII => self.ic_response,
            ICIS => self.ic_status,
            DPLBASE => self.positions as u32,
            DPUBASE => (self.positions >> 32) as u32,
            _ => match stream_register(reg) {
                Some((i, 0x04)) => {
                    // The position as of now, not of the last tick.
                    self.tick(Instant::now());
                    self.streams[i].lpib
                }
                Some((i, r)) => {
                    let s = &self.streams[i];
                    match r {
                        0x00 => {
                            let ready = if s.ctl & SD_RUN != 0 { SD_FIFORDY } else { 0 };
                            s.ctl | ready
                        }
                        0x08 => s.cbl,
                        0x0C => s.lvi,
                        0x10 => 0xFF | (s.fmt as u32) << 16, // FIFO size
                        0x18 => s.bdl as u32,
                        0x1C => (s.bdl >> 32) as u32,
                        _ => 0,
                    }
                }
                None => 0,
            },
        }
    }

    /// Writes the bits of a register in `mask`.
    fn write(&mut self, reg: u32, v: u32, mask: u32) {
        let put = |old: u32, writable: u32| {
            let m = mask & writable;
            old & !m | v & m
        };
        let put_low =
            |old: u64, writable: u32| old & !0xFFFF_FFFF | put(old as u32, writable) as u64;
        let put_high = |old: u64| old & 0xFFFF_FFFF | (put((old >> 32) as u32, !0) as u64) << 32;
        let set = v & mask; // for the bits that act when written as 1
        if self.gctl & GCTL_CRST == 0 && !matches!(reg, GCTL | WAKEEN) {
            return; // held in reset
        }
        match reg {
            GCTL => {
                let new = put(self.gctl, GCTL_CRST | GCTL_UNSOL);
                if new & GCTL_CRST == 0 {
                    self.reset();
                } else {
                    if self.gctl & GCTL_CRST == 0 {
                        self.statests |= 1; // the codec shows up on the link
                        self.wall = Instant::now();
                    }
                    self.gctl = new;
                    if set & GCTL_FCNTRL != 0 {
                        self.gsts |= 1 << 1; // flushed
                    }
                }
            }
            WAKEEN => {
                self.wakeen = put(self.wakeen, 0x7FFF);
                self.statests &= !(set >> 16);
            }
            GSTS => self.gsts &= !(set & 2),
            INTCTL => self.intctl = put(self.intctl, !0),
            SSYNC | SSYNC_ICH6 => self.ssync = put(self.ssync, 0xFF),
            CORBLBASE => self.corb = put_low(self.corb, !0x7F),
            CORBUBASE => self.corb = put_high(self.corb),
            CORBWP => {
                self.corb_wp = put(self.corb_wp, 0xFF);
                if mask & 0x8000_0000 != 0 {
                    self.corb_rp_reset = v & 0x8000_0000 != 0;
                    if self.corb_rp_reset {
                        self.corb_rp = 0;
                    }
                }
                self.run_corb();
            }
            CORBCTL => {
                self.corb_ctl = put(self.corb_ctl, 0x3);
                self.run_corb();
            }
            RIRBLBASE => self.rirb = put_low(self.rirb, !0x7F),
            RIRBUBASE => self.rirb = put_high(self.rirb),
            RIRBWP => {
                if set & 0x8000 != 0 {
                    self.rirb_wp = 0;
                }
                self.rintcnt = put(self.rintcnt << 16, 0xFF << 16) >> 16;
            }
            RIRBCTL => {
                self.rirb_ctl = put(self.rirb_ctl, 0x7);
                self.rirb_sts &= !(set >> 8 & 0x5);
                self.run_corb();
            }
            ICOI => self.ic_command = put(self.ic_command, !0),
            ICIS => {
                self.ic_status &= !(set & ICIS_VALID);
                if set & ICIS_BUSY != 0 && self.ic_command >> 28 == 0 {
                    self.ic_response = self.codec.verb(self.ic_command, self.mic);
                    self.ic_status |= ICIS_VALID;
                }
            }
            DPLBASE => self.positions = put_low(self.positions, !0x7E),
            DPUBASE => self.positions = put_high(self.positions),
            _ => {
                let Some((i, r)) = stream_register(reg) else {
                    return;
                };
                self.tick(Instant::now());
                let s = &mut self.streams[i];
                match r {
                    0x00 => {
                        let was = s.ctl;
                        s.ctl = put(s.ctl, 0x00FF_001F) & !(set & SD_W1C);
                        if s.ctl & SD_SRST != 0 {
                            *s = Stream {
                                ctl: SD_SRST,
                                ..Default::default()
                            };
                        } else if s.ctl & SD_RUN != 0 && was & SD_RUN == 0 {
                            log::debug!("HDA: stream {i} runs, {:?}", Format::new(s.fmt));
                            self.clocks[i] = Clock {
                                since: Instant::now(),
                                done: 0,
                            };
                            if let Some(w) = &self.worker {
                                w.unpark();
                            }
                        }
                    }
                    0x08 => s.cbl = put(s.cbl, !0),
                    0x0C => s.lvi = put(s.lvi, 0xFF),
                    0x10 => s.fmt = (put((s.fmt as u32) << 16, 0x7F7F_0000) >> 16) as u16,
                    0x18 => s.bdl = put_low(s.bdl, !0x7F),
                    0x1C => s.bdl = put_high(s.bdl),
                    _ => {}
                }
            }
        }
        self.update_irq();
    }
}

/// Stream and register offset of a stream descriptor register; the
/// position has an alias at 0x2084.
fn stream_register(reg: u32) -> Option<(usize, u32)> {
    let (at, alias) = match reg {
        0x2080.. => (reg - 0x2080, true),
        STREAMS.. => (reg - STREAMS, false),
        _ => return None,
    };
    let (i, r) = ((at / 0x20) as usize, at % 0x20);
    (i < INPUTS + OUTPUTS && (!alias || r == 0x04)).then_some((i, r))
}

/// The sound card: registers in memory, streams on a worker thread.
pub struct Hda(Arc<Mutex<State>>);

impl Hda {
    /// Sound goes to and, with `mic`, comes from `pipes`. While `paused`
    /// the streams stand still.
    pub fn new(
        mem: Arc<GuestMemory>,
        irq: PciIrq,
        pipes: Arc<AudioPipes>,
        mic: bool,
        paused: Arc<AtomicBool>,
    ) -> Self {
        let now = Instant::now();
        let state = Arc::new(Mutex::new(State {
            mem,
            irq,
            pipes,
            mic,
            paused,
            worker: None,
            codec: Codec::new(),
            gctl: 0,
            wakeen: 0,
            statests: 0,
            gsts: 0,
            intctl: 0,
            ssync: 0,
            corb: 0,
            corb_wp: 0,
            corb_rp: 0,
            corb_rp_reset: false,
            corb_ctl: 0,
            rirb: 0,
            rirb_wp: 0,
            rintcnt: 0,
            rirb_ctl: 0,
            rirb_sts: 0,
            ic_command: 0,
            ic_response: 0,
            ic_status: 0,
            positions: 0,
            streams: Default::default(),
            clocks: [Clock {
                since: now,
                done: 0,
            }; INPUTS + OUTPUTS],
            wall: now,
        }));
        let weak = Arc::downgrade(&state);
        let worker = std::thread::Builder::new()
            .name("cardbox-audio".into())
            .spawn(move || stream_thread(weak));
        match worker {
            Ok(w) => state.lock().unwrap().worker = Some(w.thread().clone()),
            Err(e) => log::warn!("no audio thread: {e}"),
        }
        Hda(state)
    }
}

/// Moves samples while the card exists.
fn stream_thread(state: Weak<Mutex<State>>) {
    loop {
        let running = {
            let Some(s) = state.upgrade() else { return };
            let mut s = s.lock().unwrap();
            s.tick(Instant::now())
        };
        std::thread::park_timeout(Duration::from_millis(if running { 2 } else { 500 }));
    }
}

impl MmioDevice for Hda {
    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) {
        let mut s = self.0.lock().unwrap();
        let mut word = (u32::MAX, 0);
        for (i, b) in data.iter_mut().enumerate() {
            let at = offset as u32 + i as u32;
            if word.0 != at & !3 {
                word = (at & !3, s.read(at & !3));
            }
            *b = (word.1 >> (8 * (at & 3))) as u8;
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) {
        let mut s = self.0.lock().unwrap();
        let (mut at, mut rest) = (offset as u32, data);
        while !rest.is_empty() {
            let shift = at & 3;
            let n = rest.len().min(4 - shift as usize);
            let (mut v, mut mask) = (0, 0);
            for (i, b) in rest[..n].iter().enumerate() {
                v |= (*b as u32) << (8 * (shift + i as u32));
                mask |= 0xFF << (8 * (shift + i as u32));
            }
            log::trace!("HDA {:#x} <- {v:#x} ({mask:#x})", at & !3);
            s.write(at & !3, v, mask);
            at += n as u32;
            rest = &rest[n..];
        }
    }

    fn save(&mut self, w: &mut crate::state::StateWriter) {
        let s = self.0.lock().unwrap();
        crate::save_fields!(w, s; codec, gctl, wakeen, statests, gsts, intctl, ssync, corb,
            corb_wp, corb_rp, corb_rp_reset, corb_ctl, rirb, rirb_wp, rintcnt, rirb_ctl,
            rirb_sts, ic_command, ic_response, ic_status, positions, streams);
        s.irq.save(w);
        w.time(s.wall);
    }

    fn paused_for(&mut self, time: Duration) {
        self.0.lock().unwrap().wall += time;
    }

    fn load(&mut self, r: &mut crate::state::StateReader) -> crate::Result<()> {
        let mut s = self.0.lock().unwrap();
        crate::load_fields!(r, s; codec, gctl, wakeen, statests, gsts, intctl, ssync, corb,
            corb_wp, corb_rp, corb_rp_reset, corb_ctl, rirb, rirb_wp, rintcnt, rirb_ctl,
            rirb_sts, ic_command, ic_response, ic_status, positions, streams);
        s.irq.load(r)?;
        s.wall = r.time()?;
        s.clocks = [Clock {
            since: Instant::now(),
            done: 0,
        }; INPUTS + OUTPUTS];
        if let Some(w) = &s.worker {
            w.unpark();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::chipset::ChipsetHandle;
    use crate::devices::pci::PirqRouting;
    use crate::state::{StateReader, StateWriter};

    struct Card {
        hda: Hda,
        mem: Arc<GuestMemory>,
        pipes: Arc<AudioPipes>,
        paused: Arc<AtomicBool>,
    }

    fn card(mic: bool) -> Card {
        let mem = Arc::new(GuestMemory::new(4).unwrap());
        let pipes = Arc::new(AudioPipes::default());
        // The tests move the streams by hand.
        let paused = Arc::new(AtomicBool::new(true));
        let irq = PciIrq::new(PirqRouting::default(), ChipsetHandle::new(), 11, 0);
        let hda = Hda::new(mem.clone(), irq, pipes.clone(), mic, paused.clone());
        Card {
            hda,
            mem,
            pipes,
            paused,
        }
    }

    impl Card {
        fn w(&mut self, reg: u32, size: usize, v: u32) {
            self.hda.mmio_write(reg as u64, &v.to_le_bytes()[..size]);
        }

        fn r(&mut self, reg: u32, size: usize) -> u32 {
            let mut b = [0u8; 4];
            self.hda.mmio_read(reg as u64, &mut b[..size]);
            u32::from_le_bytes(b)
        }

        fn irq(&self) -> bool {
            self.hda.0.lock().unwrap().irq.asserted()
        }

        /// Out of reset, with the command rings at 0x1000 and 0x2000.
        fn start(&mut self) {
            assert_eq!(self.r(0x08, 4), 0);
            self.w(0x08, 4, 1);
            assert_eq!(self.r(0x0E, 2), 1, "codec 0 present");
            self.w(0x0E, 2, 1);
            assert_eq!(self.r(0x0E, 2), 0);
            self.w(0x40, 4, 0x1000);
            self.w(0x50, 4, 0x2000);
            // The handshake that resets the read pointer.
            self.w(0x4A, 2, 0x8000);
            assert_eq!(self.r(0x4A, 2), 0x8000);
            self.w(0x4A, 2, 0);
            assert_eq!(self.r(0x4A, 2), 0);
            self.w(0x58, 2, 0x8000);
            self.w(0x5A, 2, 1);
            self.w(0x4C, 1, 2);
            self.w(0x5C, 1, 3);
        }

        fn verb(&mut self, node: u32, verb: u32) -> u32 {
            let i = (self.r(0x48, 2) + 1) % 256;
            self.mem
                .write(0x1000 + 4 * i as u64, &(node << 20 | verb).to_le_bytes());
            self.w(0x48, 2, i);
            assert_eq!(self.r(0x4A, 2), i, "read by the controller");
            let mut b = [0u8; 4];
            let at = self.r(0x58, 2);
            self.mem.read(0x2000 + 8 * at as u64, &mut b);
            u32::from_le_bytes(b)
        }

        /// Stream `i` with tag 1: two buffers of 1024 bytes at 0x10000.
        fn stream(&mut self, i: u32) -> u32 {
            let sd = 0x80 + 0x20 * i;
            self.w(sd, 1, 1);
            assert_eq!(self.r(sd, 1), 1);
            self.w(sd, 1, 0);
            for n in 0..2u64 {
                let mut d = [0u8; 16];
                d[..4].copy_from_slice(&(0x10000 + 1024 * n as u32).to_le_bytes());
                d[8..12].copy_from_slice(&1024u32.to_le_bytes());
                d[12] = n as u8; // interrupt at the end of the second
                self.mem.write(0x3000 + 16 * n, &d);
            }
            self.w(sd + 0x18, 4, 0x3000);
            self.w(sd + 0x08, 4, 2048);
            self.w(sd + 0x0C, 2, 1);
            self.w(sd + 0x12, 2, 0x0011);
            self.w(0x70, 4, 0x4001);
            self.w(0x20, 4, 1 << 31 | 1 << i);
            self.w(sd + 2, 1, 0x10);
            self.w(sd, 1, 0x06);
            sd
        }

        fn transfer(&mut self, i: usize, frames: usize) {
            let mut s = self.hda.0.lock().unwrap();
            s.transfer(i, frames);
            s.update_irq();
        }
    }

    #[test]
    fn formats() {
        let f = |v| {
            let f = Format::new(v);
            (f.rate, f.channels, f.bytes)
        };
        assert_eq!(f(0x0011), (48000, 2, 2));
        assert_eq!(f(0x4011), (44100, 2, 2));
        assert_eq!(f(0x0831), (96000, 2, 4));
        assert_eq!(f(0x0510), (8000, 1, 2));
        assert_eq!(f(0x4111), (22050, 2, 2));
    }

    #[test]
    fn codec_through_the_rings() {
        let mut c = card(false);
        c.w(0x20, 4, 0xC000_0000);
        assert_eq!(c.r(0x20, 4), 0, "writes ignored in reset");
        c.start();
        c.w(0x20, 4, 0xC000_0000);
        assert_eq!(c.verb(0, 0xF0000), VENDOR);
        assert!(c.irq());
        assert_eq!(c.r(0x24, 4), 0xC000_0000);
        c.w(0x5D, 1, 1);
        assert!(!c.irq());
        assert_eq!(c.verb(1, 0xF0004), 0x0002_0004, "nodes 2 to 5");
        assert_eq!(c.verb(3, 0xF0200), 2, "the line out plays the DAC");
        assert_eq!(c.verb(3, 0xF0900), 0x8000_0000);
        assert_eq!(c.verb(5, 0xF0900), 0, "no microphone");
        // Volume: left -10 dB, right mute.
        c.verb(2, 0x3_0000 | 0xA000 | 0x40);
        c.verb(2, 0x3_0000 | 0x9000 | 0x80);
        assert_eq!(c.verb(2, 0xB_0000 | 0xA000), 0x40);
        assert_eq!(c.verb(2, 0xB_0000 | 0x8000), 0x80);
        c.verb(3, 0x71F02);
        assert_eq!(c.verb(3, 0xF1C00), 0x0201_4010);
        // Immediate commands.
        c.w(0x60, 4, 0xF0002);
        c.w(0x68, 2, 1);
        assert_eq!(c.r(0x68, 2), 2);
        assert_eq!(c.r(0x64, 4), 0x0010_0101);
        // A controller reset puts everything back.
        c.w(0x08, 4, 0);
        assert_eq!(c.r(0x48, 4), 0);
        c.start();
        assert_eq!(c.verb(2, 0xB_0000 | 0xA000), AMP_0DB as u32);
    }

    #[test]
    fn playback() {
        let mut c = card(false);
        c.start();
        c.verb(2, 0x70610); // stream 1, channel 0
        c.verb(2, 0x3_0000 | 0x9000 | 0x80); // right: mute
        for n in 0..1024u64 {
            c.mem.write(0x10000 + 2 * n, &16384i16.to_le_bytes());
        }
        c.w(0x5D, 1, 1); // the answers were read
        let sd = c.stream(4);
        c.transfer(4, 300);
        assert_eq!(c.r(sd + 4, 4), 1200);
        assert_eq!(c.r(0x2084 + 0x20 * 4, 4), 1200, "alias");
        assert!(!c.irq(), "no interrupt asked at the first buffer");
        let mut p = [0u8; 4];
        c.mem.read(0x4000 + 8 * 4, &mut p);
        assert_eq!(u32::from_le_bytes(p), 1200, "position in memory");
        c.transfer(4, 212);
        assert_eq!(c.r(sd + 4, 4), 0, "wraps around");
        assert!(c.irq());
        assert_eq!(c.r(0x24, 4), 1 << 31 | 1 << 4);
        c.w(sd + 3, 1, 0x04);
        assert!(!c.irq());
        assert_eq!(c.r(sd, 3), 0x10_0006, "still running");
        c.transfer(4, 2500);
        let mut out = [[0.0; 2]; 480];
        c.pipes.playback.read(48000, &mut out);
        assert_eq!(out[100], [0.5, 0.0]);
    }

    #[test]
    fn recording() {
        for mic in [false, true] {
            let mut c = card(mic);
            c.start();
            assert_eq!(c.verb(5, 0xF0900) >> 31, mic as u32);
            c.verb(4, 0x70610);
            c.stream(0);
            c.pipes.capture.write(48000, &[[0.5, -0.5]; 4800]);
            c.transfer(0, 256);
            let mut b = [0u8; 4];
            c.mem.read(0x10000 + 400, &mut b);
            let left = i16::from_le_bytes([b[0], b[1]]);
            let right = i16::from_le_bytes([b[2], b[3]]);
            let v = if mic { 16383 } else { 0 };
            assert_eq!((left, right), (v, -v));
        }
    }

    /// The worker thread plays at the pace of the sample rate, not while
    /// the machine is paused.
    #[test]
    fn runs_in_real_time() {
        let mut c = card(false);
        c.start();
        c.verb(2, 0x70610);
        let sd = c.stream(4);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(c.r(sd + 4, 4), 0, "paused");
        let position = |c: &mut Card| {
            c.r(sd + 4, 4);
            c.hda.0.lock().unwrap().clocks[4].done
        };
        let start = Instant::now();
        c.paused.store(false, Ordering::SeqCst);
        while !c.irq() {
            assert!(start.elapsed() < Duration::from_secs(2), "no interrupt");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(start.elapsed() >= Duration::from_millis(10));
        let (t, from) = (Instant::now(), position(&mut c));
        std::thread::sleep(Duration::from_millis(50));
        let moved = position(&mut c) - from;
        let expected = t.elapsed().as_secs_f64() * 48000.0;
        assert!(
            (moved as f64 - expected).abs() < 480.0,
            "{moved} samples instead of {expected}"
        );
    }

    #[test]
    fn survives_a_broken_descriptor_list() {
        let mut c = card(false);
        c.start();
        c.stream(4);
        c.mem.write(0x3000, &[0; 32]);
        c.transfer(4, 1000);
        c.w(0x80 + 0x20 * 4 + 0x18, 4, 0xFFFF_FF80);
        c.transfer(4, 1000);
    }

    #[test]
    fn saved_and_restored() {
        let mut a = card(false);
        a.start();
        a.verb(2, 0x70610);
        let sd = a.stream(4);
        a.transfer(4, 100);
        let mut w = StateWriter::new();
        a.hda.save(&mut w);
        let bytes = w.into_bytes();
        let mut b = card(false);
        b.hda.load(&mut StateReader::new(&bytes)).unwrap();
        assert_eq!(b.r(sd + 4, 4), 400);
        assert_eq!(b.r(sd, 3), 0x10_0006);
        assert_eq!(b.verb(2, 0xF0600), 0x10);
    }
}
