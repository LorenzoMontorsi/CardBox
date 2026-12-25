//! Sound between a guest sound card and the host's audio devices.
//!
//! The two sides run at their own pace and sample rate: each direction is
//! a [`Pipe`], a short queue of stereo samples that converts the rate and
//! absorbs the difference between the two clocks. The machine knows
//! nothing about the host's audio API: whoever runs it moves the samples.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One stereo sample, left and right, from -1 to 1.
pub type Frame = [f32; 2];

/// Samples kept waiting, so that a late thread is not heard.
const TARGET: Duration = Duration::from_millis(40);
/// Beyond this the oldest samples are dropped: the sound would lag.
const LIMIT: Duration = Duration::from_millis(250);
/// How much faster or slower the samples may play to follow the clock of
/// the other side: not audible.
const ADJUST: f64 = 0.005;

fn frames(t: Duration, rate: u32) -> usize {
    (t.as_secs_f64() * rate as f64) as usize
}

#[derive(Default)]
struct Queue {
    frames: VecDeque<Frame>,
    rate: u32,
    /// Position between the first two samples of the queue.
    pos: f64,
    /// Enough samples were waiting: they are being played.
    flowing: bool,
    written: Option<Instant>,
    read: Option<Instant>,
}

/// A queue of samples between two clocks.
#[derive(Default)]
pub struct Pipe(Mutex<Queue>);

impl Pipe {
    fn lock(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds samples taken at `rate` Hz.
    pub fn write(&self, rate: u32, samples: &[Frame]) {
        let mut q = self.lock();
        q.written = Some(Instant::now());
        if q.rate != rate {
            q.frames.clear();
            q.pos = 0.0;
            q.flowing = false;
            q.rate = rate;
        }
        q.frames.extend(samples);
        if q.frames.len() > frames(LIMIT, rate) {
            let extra = q.frames.len() - frames(TARGET, rate);
            q.frames.drain(..extra);
            log::debug!("audio: {extra} samples dropped");
        }
    }

    /// Fills `out` with samples at `rate` Hz; silence when there are none.
    pub fn read(&self, rate: u32, out: &mut [Frame]) {
        let mut q = self.lock();
        q.read = Some(Instant::now());
        out.fill([0.0; 2]);
        if q.rate == 0 || rate == 0 {
            return;
        }
        let ratio = q.rate as f64 / rate as f64;
        // The reader may take more than the target at a time.
        let chunk = (out.len() as f64 * ratio) as usize + 2;
        let target = frames(TARGET, q.rate).max(chunk);
        if !q.flowing {
            if q.frames.len() < target {
                return;
            }
            q.flowing = true;
        }
        // Follow the other clock when the queue drifts away from the target.
        let drift = q.frames.len() as f64 / target as f64 - 1.0;
        let step = ratio
            * if drift > 0.5 {
                1.0 + ADJUST
            } else if drift < -0.5 {
                1.0 - ADJUST
            } else {
                1.0
            };
        for o in out {
            if q.frames.len() < 2 {
                q.flowing = false;
                log::debug!("audio: no more samples");
                return;
            }
            let (a, b, t) = (q.frames[0], q.frames[1], q.pos as f32);
            *o = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
            q.pos += step;
            let whole = (q.pos as usize).min(q.frames.len());
            q.frames.drain(..whole);
            q.pos -= whole as f64;
        }
    }

    /// Samples arrived within the last `t`.
    pub fn written_within(&self, t: Duration) -> bool {
        self.lock().written.is_some_and(|w| w.elapsed() < t)
    }

    /// Samples were asked for within the last `t`.
    pub fn read_within(&self, t: Duration) -> bool {
        self.lock().read.is_some_and(|r| r.elapsed() < t)
    }
}

/// The two directions of the sound of a machine.
#[derive(Default)]
pub struct AudioPipes {
    /// From the guest to the loudspeakers.
    pub playback: Pipe,
    /// From the microphone to the guest.
    pub capture: Pipe,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, hz: f64, n: usize) -> Vec<Frame> {
        (0..n)
            .map(|i| {
                let v = (i as f64 * hz * std::f64::consts::TAU / rate as f64).sin() as f32;
                [v, -v]
            })
            .collect()
    }

    /// 440 Hz at 44.1 kHz comes out as 440 Hz at 48 kHz.
    #[test]
    fn converts_the_rate() {
        let p = Pipe::default();
        let input = sine(44100, 440.0, 44100);
        let mut out = Vec::new();
        for c in input.chunks(441) {
            p.write(44100, c);
            let mut o = [[0.0; 2]; 480];
            p.read(48000, &mut o);
            out.extend(o);
        }
        let from = out.iter().position(|f| f[0] != 0.0).unwrap();
        assert!(from <= 48000 * 5 / 100, "starts within 50 ms");
        let sound = &out[from..];
        let rises = sound
            .windows(2)
            .filter(|w| w[0][0] <= 0.0 && w[1][0] > 0.0)
            .count();
        let hz = rises as f64 / (sound.len() as f64 / 48000.0);
        assert!((hz - 440.0).abs() < 4.0, "{hz} Hz");
        assert!(sound.iter().all(|f| (f[0] + f[1]).abs() < 1e-5));
        // No jumps: neighbours differ by at most the slope of the sine.
        assert!(sound.windows(2).all(|w| (w[1][0] - w[0][0]).abs() < 0.07));
    }

    #[test]
    fn never_lags_and_recovers_from_silence() {
        let p = Pipe::default();
        let mut o = [[0.0; 2]; 480];
        p.read(48000, &mut o);
        assert_eq!(o, [[0.0; 2]; 480]);
        // Nobody reads: the queue stays short.
        for _ in 0..200 {
            p.write(48000, &[[0.5; 2]; 480]);
        }
        assert!(p.lock().frames.len() <= 12000);
        // Then it runs dry, and waits for some samples before going on.
        for _ in 0..60 {
            p.read(48000, &mut o);
        }
        assert_eq!(o[479], [0.0; 2]);
        p.write(48000, &[[0.5; 2]; 480]);
        p.read(48000, &mut o);
        assert_eq!(o[0], [0.0; 2]);
        p.write(48000, &[[0.5; 2]; 1920]);
        p.read(48000, &mut o);
        assert_eq!(o[0], [0.5; 2]);
    }

    /// Clocks that differ a little neither fill the queue nor empty it.
    #[test]
    fn follows_the_other_clock() {
        for per_10ms in [479usize, 481] {
            let p = Pipe::default();
            let mut o = [[0.0; 2]; 480];
            let mut gaps = 0;
            for i in 0..6000 {
                p.write(48000, &vec![[0.5; 2]; per_10ms]);
                p.read(48000, &mut o);
                if i > 10 && o.iter().any(|f| f[0] < 0.4) {
                    gaps += 1;
                }
            }
            assert_eq!(gaps, 0, "{per_10ms} samples every 10 ms");
            assert!(p.lock().frames.len() < 48 * 100);
        }
    }
}
