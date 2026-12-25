//! The sound of a machine on the audio devices of the host (WASAPI, ALSA,
//! Core Audio). A device is open only while the guest plays or records:
//! the microphone is never on for nothing, and the host can go to sleep.

use anyhow::{Context, Result};
use cardbox_vmm::audio::{AudioPipes, Frame};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A device is closed after this much time without use.
const IDLE: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(3);

/// Starts the thread that connects the pipes to the devices; it ends when
/// the others let go of the pipes.
pub fn start() -> Arc<AudioPipes> {
    let pipes = Arc::new(AudioPipes::default());
    let weak = Arc::downgrade(&pipes);
    let thread = std::thread::Builder::new()
        .name("host-audio".into())
        .spawn(move || {
            let mut output = Device::new(open_output);
            let mut input = Device::new(open_input);
            while let Some(p) = weak.upgrade() {
                output.update(p.playback.written_within(IDLE), &p);
                input.update(p.capture.read_within(IDLE), &p);
                drop(p);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
    if let Err(e) = thread {
        log::warn!("no host audio: {e}");
    }
    pipes
}

type Open = fn(&Arc<AudioPipes>, Arc<AtomicBool>) -> Result<Stream>;

/// One direction: opened when wanted, reopened after an error.
struct Device {
    open: Open,
    stream: Option<Stream>,
    failed: Arc<AtomicBool>,
    retry: Option<Instant>,
}

impl Device {
    fn new(open: Open) -> Self {
        Device {
            open,
            stream: None,
            failed: Default::default(),
            retry: None,
        }
    }

    fn update(&mut self, wanted: bool, pipes: &Arc<AudioPipes>) {
        if self.failed.swap(false, Ordering::SeqCst) {
            self.stream = None;
            self.retry = Some(Instant::now() + RETRY);
        }
        if !wanted {
            self.stream = None;
            self.retry = None;
        } else if self.stream.is_none() && self.retry.is_none_or(|t| Instant::now() >= t) {
            match (self.open)(pipes, self.failed.clone()) {
                Ok(s) => self.stream = Some(s),
                Err(e) => {
                    log::warn!("host audio: {e:#}");
                    self.retry = Some(Instant::now() + RETRY);
                }
            }
        }
    }
}

/// What to do when a running stream reports an error: start over, unless
/// the stream goes on by itself.
fn on_error(failed: Arc<AtomicBool>) -> impl FnMut(cpal::Error) + Send + 'static {
    use cpal::ErrorKind::{DeviceChanged, RealtimeDenied, Xrun};
    move |e| {
        log::debug!("host audio: {e}");
        if !matches!(e.kind(), DeviceChanged | RealtimeDenied | Xrun) {
            failed.store(true, Ordering::SeqCst);
        }
    }
}

/// Calls `$f` for the sample type of the device.
macro_rules! for_format {
    ($format:expr, $f:ident($($arg:expr),*)) => {
        match $format {
            SampleFormat::F32 => $f::<f32>($($arg),*),
            SampleFormat::I16 => $f::<i16>($($arg),*),
            SampleFormat::I32 => $f::<i32>($($arg),*),
            SampleFormat::U8 => $f::<u8>($($arg),*),
            SampleFormat::U16 => $f::<u16>($($arg),*),
            SampleFormat::F64 => $f::<f64>($($arg),*),
            SampleFormat::I24 => $f::<cpal::I24>($($arg),*),
            other => anyhow::bail!("sample format {other} not supported"),
        }
    };
}

fn open_output(pipes: &Arc<AudioPipes>, failed: Arc<AtomicBool>) -> Result<Stream> {
    let device = cpal::default_host()
        .default_output_device()
        .context("no output device")?;
    let config = device.default_output_config()?;
    log::info!("audio output: {config:?}");
    let format = config.sample_format();
    for_format!(format, play(&device, config.into(), pipes.clone(), failed))
}

fn play<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: StreamConfig,
    pipes: Arc<AudioPipes>,
    failed: Arc<AtomicBool>,
) -> Result<Stream> {
    let (rate, channels) = (config.sample_rate, config.channels as usize);
    let mut frames: Vec<Frame> = Vec::new();
    let stream = device.build_output_stream(
        config,
        move |out: &mut [T], _: &cpal::OutputCallbackInfo| {
            frames.resize(out.len() / channels, [0.0; 2]);
            pipes.playback.read(rate, &mut frames);
            for (o, f) in out.chunks_mut(channels).zip(&frames) {
                put_frame(o, *f);
            }
        },
        on_error(failed),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

/// Left and right on the first two channels, both on a single one.
fn put_frame<T: Sample + FromSample<f32>>(out: &mut [T], f: Frame) {
    if let [mono] = out {
        *mono = T::from_sample((f[0] + f[1]) / 2.0);
        return;
    }
    for (i, o) in out.iter_mut().enumerate() {
        *o = T::from_sample(f.get(i).copied().unwrap_or(0.0));
    }
}

fn open_input(pipes: &Arc<AudioPipes>, failed: Arc<AtomicBool>) -> Result<Stream> {
    let device = cpal::default_host()
        .default_input_device()
        .context("no input device")?;
    let config = device.default_input_config()?;
    log::info!("audio input: {config:?}");
    let format = config.sample_format();
    for_format!(
        format,
        record(&device, config.into(), pipes.clone(), failed)
    )
}

fn record<T: SizedSample>(
    device: &cpal::Device,
    config: StreamConfig,
    pipes: Arc<AudioPipes>,
    failed: Arc<AtomicBool>,
) -> Result<Stream>
where
    f32: FromSample<T>,
{
    let (rate, channels) = (config.sample_rate, config.channels as usize);
    let mut frames: Vec<Frame> = Vec::new();
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            frames.clear();
            frames.extend(data.chunks(channels).map(|c| {
                let left = f32::from_sample(c[0]);
                [left, c.get(1).map_or(left, |r| f32::from_sample(*r))]
            }));
            pipes.capture.write(rate, &frames);
        },
        on_error(failed),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels() {
        let mut mono = [0.0f32];
        put_frame(&mut mono, [0.5, 0.0]);
        assert_eq!(mono, [0.25]);
        let mut surround = [1i16; 6];
        put_frame(&mut surround, [0.5, -0.5]);
        assert_eq!(surround, [16384, -16384, 0, 0, 0, 0]);
    }
}
