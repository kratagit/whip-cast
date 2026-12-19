//! Audio: Opus packets in, 48 kHz stereo out through the default device (WASAPI on Windows).
//!
//! Between the decoder and the device sits a small jitter buffer. Playback starts once
//! `TARGET` is queued; if the queue grows past `MAX` (the network delivered a burst, or the
//! device clock runs slower than the sender's) the oldest audio is dropped back to `TARGET`, so
//! latency can never creep up the way it would with an unbounded queue.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

const RATE: u32 = 48_000;
/// Frames (one sample per channel) per millisecond at 48 kHz.
const PER_MS: usize = (RATE / 1000) as usize;
/// Queue depth at which playback (re)starts.
const TARGET: usize = 40 * PER_MS;
/// Queue depth beyond which old audio is discarded.
const MAX: usize = 120 * PER_MS;
/// Longest Opus frame (120 ms) in stereo samples.
const MAX_FRAME: usize = 120 * PER_MS * 2;

pub struct Packet {
    pub data: Arc<[u8]>,
    /// The packet before this one was lost.
    pub after_gap: bool,
}

#[derive(Default)]
struct Queue {
    /// Interleaved stereo samples.
    samples: VecDeque<f32>,
    playing: bool,
    underruns: u64,
    dropped_ms: u64,
}

impl Queue {
    fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    fn push(&mut self, stereo: &[f32]) {
        self.samples.extend(stereo);
        if self.frames() > MAX {
            let excess = self.frames() - TARGET;
            self.samples.drain(..excess * 2);
            self.dropped_ms += (excess / PER_MS) as u64;
        }
    }

    fn pop(&mut self) -> Option<[f32; 2]> {
        if !self.playing {
            if self.frames() < TARGET {
                return None;
            }
            self.playing = true;
        }
        match (self.samples.pop_front(), self.samples.pop_front()) {
            (Some(l), Some(r)) => Some([l, r]),
            _ => {
                // Ran dry: go silent and rebuffer to TARGET instead of crackling sample by sample.
                self.playing = false;
                self.underruns += 1;
                None
            }
        }
    }
}

/// Runs until the packet channel closes. Owns the output stream (not `Send` on every host).
pub fn run(packets: Receiver<Packet>, shared: Arc<crate::whep::Shared>) {
    let queue = Arc::new(Mutex::new(Queue::default()));
    let stream = match open_output(queue.clone(), shared) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[audio] no output device ({e}); audio disabled");
            // Keep draining so the network thread never blocks on us.
            for _ in packets {}
            return;
        }
    };
    if let Err(e) = stream.play() {
        eprintln!("[audio] cannot start output: {e}");
    }

    let mut decoder = match opus::Decoder::new(RATE, opus::Channels::Stereo) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("[audio] opus: {e}");
            return;
        }
    };
    let mut pcm = vec![0f32; MAX_FRAME];
    let mut decoded = 0u64;
    let mut concealed = 0u64;
    let mut last_report = Instant::now();
    let mut reported = (0u64, 0u64, 0u64, 0u64);

    loop {
        match packets.recv_timeout(Duration::from_millis(500)) {
            Ok(packet) => {
                if packet.after_gap {
                    // Recover the lost frame from this packet's in-band FEC, or let Opus
                    // conceal it; either beats a hole in the output.
                    if let Ok(n) = decoder.decode_float(&packet.data, &mut pcm, true) {
                        queue.lock().unwrap().push(&pcm[..n * 2]);
                        concealed += 1;
                    }
                }
                match decoder.decode_float(&packet.data, &mut pcm, false) {
                    Ok(n) => {
                        queue.lock().unwrap().push(&pcm[..n * 2]);
                        decoded += 1;
                    }
                    Err(e) => eprintln!("[audio] decode: {e}"),
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }

        if last_report.elapsed() >= Duration::from_secs(2) {
            let q = queue.lock().unwrap();
            let now = (decoded, concealed, q.underruns, q.dropped_ms);
            if decoded > reported.0 {
                eprintln!(
                    "[audio] {} packets, buffer {} ms, concealed {}, underruns {}, dropped {} ms",
                    now.0 - reported.0,
                    q.frames() / PER_MS,
                    now.1 - reported.1,
                    now.2 - reported.2,
                    now.3 - reported.3,
                );
            }
            reported = now;
            last_report = Instant::now();
        }
    }
}

fn open_output(
    queue: Arc<Mutex<Queue>>,
    shared: Arc<crate::whep::Shared>,
) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
    let device = cpal::default_host().default_output_device().ok_or("no default output device")?;
    let name = device.description().map(|d| d.name().to_owned()).unwrap_or_default();

    // Ask for Opus's native format first: WASAPI converts to the mix format itself.
    let native = cpal::StreamConfig { channels: 2, sample_rate: RATE, buffer_size: cpal::BufferSize::Default };
    let err = |e| eprintln!("[audio] stream error: {e}");
    if let Ok(stream) = device.build_output_stream(native.clone(), callback(queue.clone(), shared.clone(), 2, 1.0), err, None) {
        eprintln!("[audio] {name}: 48000 Hz stereo");
        return Ok(stream);
    }

    // Otherwise use whatever the device wants, resampling and mapping channels ourselves.
    let config = device.default_output_config()?.config();
    let step = f64::from(RATE) / f64::from(config.sample_rate);
    let channels = usize::from(config.channels);
    eprintln!("[audio] {name}: {} Hz, {channels} ch (resampling)", config.sample_rate);
    Ok(device.build_output_stream(config, callback(queue, shared, channels, step), err, None)?)
}

/// Device callback: linear interpolation between queued frames at `step` source frames per
/// output frame; stereo goes to the first two channels, any others stay silent.
fn callback(
    queue: Arc<Mutex<Queue>>,
    shared: Arc<crate::whep::Shared>,
    channels: usize,
    step: f64,
) -> impl FnMut(&mut [f32], &cpal::OutputCallbackInfo) + Send + 'static {
    let mut prev = [0f32; 2];
    let mut next = [0f32; 2];
    let mut frac = 0f64;
    move |out, _| {
        let mut q = queue.lock().unwrap();
        if shared.paused.load(std::sync::atomic::Ordering::Relaxed) {
            // Stay live while paused: discard audio as it arrives, so resume is "now".
            q.samples.clear();
            q.playing = false;
            out.fill(0.0);
            return;
        }
        let gain = shared.gain();
        for frame in out.chunks_mut(channels) {
            while frac >= 1.0 {
                prev = next;
                next = q.pop().unwrap_or([0.0; 2]);
                frac -= 1.0;
            }
            let t = frac as f32;
            let l = (prev[0] + (next[0] - prev[0]) * t) * gain;
            let r = (prev[1] + (next[1] - prev[1]) * t) * gain;
            frame.fill(0.0);
            frame[0] = l;
            if channels > 1 {
                frame[1] = r;
            } else {
                frame[0] = 0.5 * (l + r);
            }
            frac += step;
        }
    }
}
