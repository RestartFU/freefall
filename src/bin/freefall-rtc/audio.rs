//! Opus transport. Silence is the default. Capture, playback and recording are opt-in.
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;

#[cfg(not(windows))]
use anyhow::bail;
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use opus::{Application, Channels, Decoder, Encoder};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};
use webrtc::data_channel::{RTCDataChannel, data_channel_state::RTCDataChannelState};
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use crate::{log, send};

const SPEC: WavSpec = WavSpec {
    channels: 1,
    sample_rate: 48_000,
    bits_per_sample: 16,
    sample_format: SampleFormat::Int,
};
const PERIOD: Duration = Duration::from_millis(20);
const FRAME: usize = 960;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub mic: bool,
    pub play: bool,
    pub input: Option<PathBuf>,
    pub output: Option<PathBuf>,
    /// Start by sending silence, until the parent opens the microphone.
    pub closed: bool,
}

#[derive(Default)]
pub struct Stats {
    sent: AtomicU64,
    received: AtomicU64,
    outgoing_peak: AtomicU64,
    incoming_peak: AtomicU64,
    rx_samples: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self, done: bool) -> Value {
        json!({"kind":"stats","final":done,"audio_tx":self.sent.load(Relaxed),
            "audio_rx":self.received.load(Relaxed),"tx_peak":self.outgoing_peak.load(Relaxed),
            "rx_peak":self.incoming_peak.load(Relaxed),"rx_samples":self.rx_samples.load(Relaxed)})
    }
}

/// Tells speech from background noise, and how loud it is from 0 to 1.
struct Voice {
    floor: f64,
    loud: u32,
    quiet: u32,
    speaking: bool,
}

impl Voice {
    const START: u32 = 3;
    /// A second and a half, so pausing to think does not count as the end.
    const STOP: u32 = 75;

    fn new() -> Self {
        Self {
            floor: 60.0,
            loud: 0,
            quiet: 0,
            speaking: false,
        }
    }

    /// Takes one 20 ms frame. Returns a level while speaking, and -1 once at the end.
    fn update(&mut self, pcm: &[i16]) -> Option<f64> {
        let power: f64 = pcm.iter().map(|v| f64::from(*v).powi(2)).sum();
        let rms = (power / pcm.len().max(1) as f64).sqrt();
        // Follow the room down quickly and up slowly, so speech does not raise the bar.
        let rate = if rms < self.floor { 0.2 } else { 0.002 };
        self.floor += (rms - self.floor) * rate;
        let threshold = (self.floor * 3.0).clamp(150.0, 1500.0);
        if rms > threshold {
            self.loud += 1;
            self.quiet = 0;
        } else {
            self.loud = 0;
            self.quiet += 1;
        }
        if !self.speaking {
            self.speaking = self.loud >= Self::START;
            if !self.speaking {
                return None;
            }
        } else if self.quiet >= Self::STOP {
            self.speaking = false;
            return Some(-1.0);
        }
        // Loudness is heard in ratios: 150 is the faintest speech here, 6000 is loud.
        Some(((rms.max(1.0) / 150.0).ln() / 40.0f64.ln()).clamp(0.0, 1.0))
    }
}

fn peak(pcm: &[i16]) -> u64 {
    pcm.iter()
        .map(|v| u64::from(v.unsigned_abs()))
        .max()
        .unwrap_or_default()
}

#[cfg(not(windows))]
fn pulse(record: bool) -> Result<Child> {
    let mut command = Command::new("pacat");
    command
        .args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            "--latency-msec=60",
            "--client-name=freefall",
        ])
        .kill_on_drop(true);
    if record {
        command
            .arg("--record")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    } else {
        command
            .arg("--playback")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
    }
    command.spawn().context("starting pacat")
}

#[cfg(windows)]
mod wasapi {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex as StdMutex, mpsc as std_mpsc};
    use std::thread;

    use anyhow::{Context, Result, anyhow};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, Sample, SampleFormat, StreamConfig};
    use tokio::sync::mpsc;

    use super::{FRAME, SPEC};

    struct LinearResampler {
        step: f64,
        pos: f64,
        prev: f32,
        initialized: bool,
    }

    impl LinearResampler {
        fn new(in_rate: u32, out_rate: u32) -> Self {
            Self {
                step: f64::from(in_rate) / f64::from(out_rate),
                pos: 0.0,
                prev: 0.0,
                initialized: false,
            }
        }

        fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
            if input.is_empty() {
                return;
            }
            if (self.step - 1.0).abs() < 1e-6 {
                out.extend_from_slice(input);
                return;
            }
            let first = f32::from(input[0]);
            if !self.initialized {
                self.prev = first;
                self.initialized = true;
            }
            let n = input.len() as f64;
            while self.pos < n {
                let idx = self.pos.floor() as isize;
                let frac = (self.pos - idx as f64) as f32;
                let s0 = if idx <= 0 {
                    self.prev
                } else {
                    f32::from(input[(idx - 1) as usize])
                };
                let s1 = f32::from(input[idx.clamp(0, input.len() as isize - 1) as usize]);
                let sample = (s0 + (s1 - s0) * frac).round().clamp(-32768.0, 32767.0) as i16;
                out.push(sample);
                self.pos += self.step;
            }
            self.pos -= n;
            self.prev = f32::from(*input.last().unwrap());
        }
    }

    fn mix_to_mono_i16<T>(data: &[T], channels: usize, out: &mut Vec<i16>)
    where
        T: Sample,
        i16: FromSample<T>,
    {
        out.clear();
        let ch = channels.max(1);
        for frame in data.chunks(ch) {
            let sum: i32 = frame.iter().map(|&s| i32::from(i16::from_sample(s))).sum();
            out.push((sum / frame.len() as i32).clamp(-32768, 32767) as i16);
        }
    }

    pub struct Mic {
        rx: mpsc::Receiver<Vec<i16>>,
        _stop: std_mpsc::Sender<()>,
    }

    impl Mic {
        pub fn open() -> Result<Self> {
            let (frame_tx, frame_rx) = mpsc::channel::<Vec<i16>>(16);
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (stop_tx, stop_rx) = std_mpsc::channel::<()>();

            thread::Builder::new()
                .name("wasapi-mic".into())
                .spawn(move || {
                    let init = || -> Result<cpal::Stream> {
                        let host = cpal::default_host();
                        let device = host
                            .default_input_device()
                            .context("No default Windows microphone found")?;
                        let supported = device
                            .default_input_config()
                            .context("Reading default Windows microphone config")?;
                        let channels = usize::from(supported.channels());
                        let in_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();

                        struct MicState {
                            resampler: LinearResampler,
                            resampled: Vec<i16>,
                            pending: Vec<i16>,
                        }
                        let state = Arc::new(StdMutex::new(MicState {
                            resampler: LinearResampler::new(in_rate, SPEC.sample_rate),
                            resampled: Vec::new(),
                            pending: Vec::new(),
                        }));
                        let tx = frame_tx.clone();
                        let err_fn = |err| {
                            crate::log(format!("[AUDIO] WASAPI mic error: {err}"));
                        };

                        let push_mono = move |mono: &[i16], state: &StdMutex<MicState>| {
                            let Ok(mut guard) = state.lock() else {
                                return;
                            };
                            let MicState {
                                resampler,
                                resampled,
                                pending,
                            } = &mut *guard;
                            resampled.clear();
                            resampler.push(mono, resampled);
                            pending.extend_from_slice(resampled);
                            while pending.len() >= FRAME {
                                let frame: Vec<i16> = pending.drain(..FRAME).collect();
                                let _ = tx.try_send(frame);
                            }
                        };

                        let stream = match sample_format {
                            SampleFormat::F32 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[f32], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::I16 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[i16], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::U16 => {
                                let state = state.clone();
                                device.build_input_stream(
                                    config,
                                    move |data: &[u16], _| {
                                        let mut mono =
                                            Vec::with_capacity(data.len() / channels.max(1));
                                        mix_to_mono_i16(data, channels, &mut mono);
                                        push_mono(&mono, &state);
                                    },
                                    err_fn,
                                    None,
                                )
                            }
                            other => {
                                return Err(anyhow!(
                                    "Unsupported WASAPI input sample format: {other:?}"
                                ));
                            }
                        }
                        .context("Opening Windows microphone stream")?;
                        stream
                            .play()
                            .context("Starting Windows microphone stream")?;
                        Ok(stream)
                    };

                    match init() {
                        Ok(_stream) => {
                            let _ = ready_tx.send(Ok(()));
                            let _ = stop_rx.recv();
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .context("Spawning WASAPI microphone thread")?;

            ready_rx
                .recv()
                .context("WASAPI microphone thread exited unexpectedly")??;
            Ok(Self {
                rx: frame_rx,
                _stop: stop_tx,
            })
        }

        pub async fn read_frame(&mut self, pcm: &mut [i16; FRAME]) -> Result<()> {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(4), self.rx.recv())
                .await
                .context("WASAPI microphone timed out")?
                .context("WASAPI microphone stream closed")?;
            pcm.copy_from_slice(&frame[..FRAME]);
            Ok(())
        }
    }

    pub struct Speaker {
        queue: Arc<StdMutex<VecDeque<i16>>>,
        resampler: LinearResampler,
        channels: usize,
        _stop: std_mpsc::Sender<()>,
    }

    impl Speaker {
        pub fn open() -> Result<Self> {
            let queue = Arc::new(StdMutex::new(VecDeque::<i16>::new()));
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<(u32, usize)>>(1);
            let (stop_tx, stop_rx) = std_mpsc::channel::<()>();
            let queue_cb = queue.clone();

            thread::Builder::new()
                .name("wasapi-speaker".into())
                .spawn(move || {
                    let init = || -> Result<(cpal::Stream, u32, usize)> {
                        let host = cpal::default_host();
                        let device = host
                            .default_output_device()
                            .context("No default Windows audio output device found")?;
                        let supported = device
                            .default_output_config()
                            .context("Reading default Windows speaker config")?;
                        let channels = usize::from(supported.channels());
                        let out_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();
                        let err_fn = |err| {
                            crate::log(format!("[AUDIO] WASAPI speaker error: {err}"));
                        };

                        fn fill_output<T>(out: &mut [T], queue: &StdMutex<VecDeque<i16>>)
                        where
                            T: Sample + FromSample<i16>,
                        {
                            let mut guard = queue.lock().ok();
                            for slot in out.iter_mut() {
                                let sample =
                                    guard.as_mut().and_then(|q| q.pop_front()).unwrap_or(0);
                                *slot = T::from_sample(sample);
                            }
                        }

                        let stream = match sample_format {
                            SampleFormat::F32 => {
                                let q = queue_cb.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [f32], _| fill_output(data, &q),
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::I16 => {
                                let q = queue_cb.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [i16], _| fill_output(data, &q),
                                    err_fn,
                                    None,
                                )
                            }
                            SampleFormat::U16 => {
                                let q = queue_cb.clone();
                                device.build_output_stream(
                                    config,
                                    move |data: &mut [u16], _| fill_output(data, &q),
                                    err_fn,
                                    None,
                                )
                            }
                            other => {
                                return Err(anyhow!(
                                    "Unsupported WASAPI output sample format: {other:?}"
                                ));
                            }
                        }
                        .context("Opening Windows speaker stream")?;
                        stream.play().context("Starting Windows speaker stream")?;
                        Ok((stream, out_rate, channels))
                    };

                    match init() {
                        Ok((_stream, out_rate, channels)) => {
                            let _ = ready_tx.send(Ok((out_rate, channels)));
                            let _ = stop_rx.recv();
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .context("Spawning WASAPI speaker thread")?;

            let (out_rate, channels) = ready_rx
                .recv()
                .context("WASAPI speaker thread exited unexpectedly")??;
            Ok(Self {
                queue,
                resampler: LinearResampler::new(SPEC.sample_rate, out_rate),
                channels: channels.max(1),
                _stop: stop_tx,
            })
        }

        pub fn write(&mut self, pcm: &[i16]) {
            let mut resampled = Vec::with_capacity(pcm.len() + 16);
            self.resampler.push(pcm, &mut resampled);
            if let Ok(mut queue) = self.queue.lock() {
                let max_samples = 48_000 * self.channels / 2;
                for sample in resampled {
                    for _ in 0..self.channels {
                        if queue.len() >= max_samples {
                            queue.pop_front();
                        }
                        queue.push_back(sample);
                    }
                }
            }
        }
    }
}

enum Source {
    Silent,
    Wav(WavReader<BufReader<File>>),
    Mic,
}

impl Source {
    fn open(options: &Options) -> Result<Self> {
        if let Some(path) = &options.input {
            ensure!(!options.mic, "select only one audio source");
            let reader = WavReader::open(path)?;
            ensure!(
                reader.spec() == SPEC && reader.len() > 0,
                "expected nonempty 48 kHz mono 16-bit PCM WAV"
            );
            return Ok(Self::Wav(reader));
        }
        if options.mic {
            Ok(Self::Mic)
        } else {
            Ok(Self::Silent)
        }
    }

    async fn transmit(
        mut self,
        track: Arc<TrackLocalStaticSample>,
        stats: Arc<Stats>,
        open: Arc<AtomicBool>,
    ) -> Result<()> {
        #[cfg(not(windows))]
        let mut mic = if matches!(self, Self::Mic) {
            Some(pulse(true)?)
        } else {
            None
        };
        #[cfg(windows)]
        let mut mic = if matches!(self, Self::Mic) {
            Some(wasapi::Mic::open()?)
        } else {
            None
        };
        let mut codec = Encoder::new(48_000, Channels::Mono, Application::Voip)?;
        let mut clock = time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pcm = [0i16; FRAME];
        let mut voice = Voice::new();
        let mut frame = 0u32;
        loop {
            clock.tick().await;
            match &mut self {
                Self::Mic => {
                    #[cfg(not(windows))]
                    {
                        let mut raw = [0u8; FRAME * 2];
                        let stdout = mic
                            .as_mut()
                            .and_then(|p| p.stdout.as_mut())
                            .context("mic pipe closed")?;
                        time::timeout(Duration::from_secs(4), stdout.read_exact(&mut raw))
                            .await??;
                        for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                            *sample = i16::from_le_bytes(*pair);
                        }
                    }
                    #[cfg(windows)]
                    {
                        mic.as_mut()
                            .context("WASAPI mic unavailable")?
                            .read_frame(&mut pcm)
                            .await?;
                    }
                }
                Self::Wav(file) => {
                    pcm.fill(0);
                    let mut samples = file.samples::<i16>();
                    for sample in &mut pcm {
                        let Some(value) = samples.next() else { break };
                        *sample = value?;
                    }
                    if samples.len() == 0 {
                        self = Self::Silent;
                        log("[AUDIO] Input WAV complete");
                    }
                }
                Self::Silent => pcm.fill(0),
            }
            // Keep reading while closed, so nothing said meanwhile is sent afterwards.
            if !open.load(Relaxed) {
                pcm.fill(0);
            }
            if !matches!(self, Self::Silent)
                && let Some(level) = voice.update(&pcm)
            {
                // 25 updates a second are enough. The overlay smooths them.
                frame = frame.wrapping_add(1);
                if level < 0.0 || frame.is_multiple_of(2) {
                    send(json!({"kind":"voice","level":level}));
                }
            }
            let data = Bytes::from(codec.encode_vec(&pcm, 4000)?);
            // The connection state decides when a network loss ends the session. Until then
            // an unsent packet is an ordinary dropped packet.
            let written = track
                .write_sample(&Sample {
                    data,
                    duration: PERIOD,
                    ..Default::default()
                })
                .await;
            if written.is_err() {
                continue;
            }
            stats.outgoing_peak.fetch_max(peak(&pcm), Relaxed);
            let count = stats.sent.fetch_add(1, Relaxed) + 1;
            if count == 50 || count.is_multiple_of(250) {
                send(stats.snapshot(false));
            }
        }
    }
}

struct Sink {
    play: bool,
    #[cfg(not(windows))]
    speaker: Option<Child>,
    #[cfg(windows)]
    speaker: Option<wasapi::Speaker>,
    file: Option<WavWriter<BufWriter<File>>>,
}

impl Sink {
    fn open(options: &Options) -> Result<Self> {
        let file = if let Some(path) = &options.output {
            let mut open = OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            open.mode(0o600);
            let output = open.open(path).context("create a new audio output file")?;
            Some(WavWriter::new(BufWriter::new(output), SPEC)?)
        } else {
            None
        };
        Ok(Self {
            play: options.play,
            speaker: None,
            file,
        })
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if let Some(file) = &mut self.file {
            for sample in pcm {
                file.write_sample(*sample)?;
            }
        }
        if self.play {
            #[cfg(not(windows))]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(pulse(false)?);
                }
                let output = self
                    .speaker
                    .as_mut()
                    .and_then(|c| c.stdin.as_mut())
                    .context("speaker pipe closed")?;
                let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
                time::timeout(Duration::from_secs(1), output.write_all(&bytes)).await??;
            }
            #[cfg(windows)]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(wasapi::Speaker::open()?);
                }
                if let Some(speaker) = &mut self.speaker {
                    speaker.write(pcm);
                }
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.finalize()?;
        }
        #[cfg(not(windows))]
        if let Some(mut speaker) = self.speaker.take() {
            drop(speaker.stdin.take());
            if let Ok(result) = time::timeout(Duration::from_millis(750), speaker.wait()).await
                && !result?.success()
            {
                bail!("audio playback failed");
            }
        }
        #[cfg(windows)]
        {
            self.speaker.take();
        }
        Ok(())
    }
}

pub struct Audio {
    source: Option<Source>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    open: Arc<AtomicBool>,
    tx: Option<JoinHandle<()>>,
}

impl Audio {
    pub fn open(options: &Options) -> Result<Self> {
        Ok(Self {
            source: Some(Source::open(options)?),
            sink: Arc::new(Mutex::new(Sink::open(options)?)),
            stats: Arc::default(),
            open: Arc::new(AtomicBool::new(!options.closed)),
            tx: None,
        })
    }

    pub fn set_open(&self, open: bool) {
        self.open.store(open, Relaxed);
    }

    pub fn receive(&self, pc: &RTCPeerConnection) {
        let sink = self.sink.clone();
        let stats = self.stats.clone();
        pc.on_track(Box::new(move |track, _, _| {
            let sink = sink.clone();
            let stats = stats.clone();
            Box::pin(async move {
                if track.kind() != RTPCodecType::Audio {
                    return;
                }
                let result: Result<()> = async {
                    let mut decoder = Decoder::new(48000, Channels::Mono)?;
                    let mut pcm = [0i16; 5760];
                    while let Ok((packet, _)) = track.read_rtp().await {
                        stats.received.fetch_add(1, Relaxed);
                        let samples = decoder.decode(&packet.payload, &mut pcm, false)?;
                        stats
                            .incoming_peak
                            .fetch_max(peak(&pcm[..samples]), Relaxed);
                        stats.rx_samples.fetch_add(samples as u64, Relaxed);
                        sink.lock().await.write(&pcm[..samples]).await?;
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = result {
                    send(json!({"kind":"fatal","message":format!("Audio receive failed: {e:#}")}));
                }
            })
        }));
    }

    pub fn start(&mut self, track: Arc<TrackLocalStaticSample>, dc: Arc<RTCDataChannel>) {
        let stats = self.stats.clone();
        let open = self.open.clone();
        let source = self.source.take().expect("audio already started");
        self.tx = Some(tokio::spawn(async move {
            while dc.ready_state() != RTCDataChannelState::Open {
                time::sleep(PERIOD).await;
            }
            if let Err(e) = source.transmit(track, stats, open).await {
                send(json!({"kind":"fatal","message":format!("Audio input failed: {e:#}")}));
            }
        }));
    }

    pub async fn finish(&mut self) -> Result<()> {
        if let Some(tx) = self.tx.take() {
            tx.abort();
            let _ = tx.await;
        }
        self.sink.lock().await.finish().await?;
        send(self.stats.snapshot(true));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{add_track, rtc_api};
    use webrtc::api::setting_engine::SettingEngine;
    use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
    use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;

    #[test]
    fn voice_ignores_noise_and_bridges_short_pauses() {
        let frame = |amplitude: f64| -> Vec<i16> {
            (0..FRAME)
                .map(|i| ((i as f64 * 0.05).sin() * amplitude) as i16)
                .collect()
        };
        let mut voice = Voice::new();
        let mut run = |amplitude, frames| -> Vec<f64> {
            (0..frames)
                .filter_map(|_| voice.update(&frame(amplitude)))
                .collect()
        };
        assert!(run(40.0, 100).is_empty(), "room noise");
        assert!(run(8000.0, 2).is_empty(), "a click");
        run(0.0, 80);
        let speech = run(8000.0, 20);
        assert!(speech.len() > 15 && speech.iter().all(|l| *l > 0.8));
        assert!(run(0.0, 70).iter().all(|l| *l >= 0.0), "a short pause");
        assert!(run(8000.0, 20).iter().all(|l| *l > 0.8), "the same speech");
        assert_eq!(run(0.0, 80).last(), Some(&-1.0));
        assert!(run(0.0, 50).is_empty());
    }

    async fn gather(
        pc: &RTCPeerConnection,
        sdp: RTCSessionDescription,
    ) -> Result<RTCSessionDescription> {
        let mut done = pc.gathering_complete_promise().await;
        pc.set_local_description(sdp).await?;
        done.recv().await;
        pc.local_description().await.context("missing loopback SDP")
    }

    #[tokio::test]
    async fn opus_over_local_webrtc_reaches_the_wav_sink() -> Result<()> {
        time::timeout(Duration::from_secs(8), loopback(true)).await?
    }

    #[tokio::test]
    async fn closed_microphone_sends_only_silence() -> Result<()> {
        time::timeout(Duration::from_secs(8), loopback(false)).await?
    }

    async fn loopback(open: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("tone.wav");
        let output = dir.path().join("result.wav");
        let mut writer = WavWriter::create(&input, SPEC)?;
        for i in 0..24_000 {
            let phase = std::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0;
            writer.write_sample((phase.sin() * 12000.0) as i16)?;
        }
        writer.finalize()?;
        let source = Source::open(&Options {
            input: Some(input),
            ..Default::default()
        })?;
        let mut sound = Audio::open(&Options {
            output: Some(output.clone()),
            play: std::env::var("FREEFALL_TEST_SPEAKER").is_ok_and(|socket| {
                socket.starts_with("unix:")
                    && std::env::var("PULSE_SERVER").as_deref() == Ok(socket.as_str())
                    && std::env::var("PULSE_SINK").as_deref() == Ok("readback")
            }),
            ..Default::default()
        })?;
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(true);
        settings.set_ip_filter(Box::new(|ip| ip.is_loopback()));
        let (api, opus, _) = rtc_api(settings)?;
        let sender = api.new_peer_connection(Default::default()).await?;
        let receiver = api.new_peer_connection(Default::default()).await?;
        sound.receive(&receiver);
        let track = add_track(&sender, opus, "audio", RTCRtpTransceiverDirection::Sendrecv).await?;
        let offer = gather(&sender, sender.create_offer(None).await?).await?;
        receiver.set_remote_description(offer).await?;
        let answer = gather(&receiver, receiver.create_answer(None).await?).await?;
        sender.set_remote_description(answer).await?;
        while sender.connection_state()
            != webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState::Connected
        {
            time::sleep(PERIOD).await;
        }
        let tx =
            tokio::spawn(source.transmit(track, Arc::default(), Arc::new(AtomicBool::new(open))));
        while sound.stats.rx_samples.load(Relaxed) < 16_000 {
            time::sleep(PERIOD).await;
        }
        tx.abort();
        sender.close().await?;
        receiver.close().await?;
        sound.finish().await?;
        let mut recording = WavReader::open(output)?;
        assert_eq!(recording.spec(), SPEC);
        let pcm = recording
            .samples::<i16>()
            .collect::<hound::Result<Vec<_>>>()?;
        if !open {
            assert!(peak(&pcm) < 10, "heard {}", peak(&pcm));
            return Ok(());
        }
        assert!(peak(&pcm) > 5000);
        let crossings = pcm.windows(2).filter(|s| s[0] < 0 && s[1] >= 0).count();
        let hz = crossings * 48000 / pcm.len();
        assert!((410..=470).contains(&hz), "decoded frequency was {hz} Hz");
        Ok(())
    }
}
