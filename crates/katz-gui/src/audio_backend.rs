use std::{
    error::Error,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::Duration,
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};

use crate::renderer_host::{RendererHtmlVideoMediaBudget, RendererHtmlVideoMediaReservation};
use katz_media::{AudioFrame, MediaError, WebmOpusDecoder};

// Prebuffer 2.5 seconds to cover WSLg's large PulseAudio callbacks.
const AUDIO_STARTUP_BUFFER_MS: u64 = 2_500;
const AUDIO_RING_BUFFER_SECONDS: usize = 4;

/// Counts audio output starvation without blocking the real-time callback.
#[derive(Default)]
pub(super) struct AudioUnderrunStats {
    silent_frames: AtomicU64,
    callbacks: AtomicU64,
    output_callbacks: AtomicU64,
    pub(super) output_frames: Arc<AtomicU64>,
    max_callback_frames: AtomicU64,
    pub(super) producer_finished: AtomicBool,
}

impl AudioUnderrunStats {
    pub(super) fn record_output_callback(&self, output_samples: usize, channels: usize) {
        if channels == 0 {
            return;
        }

        let frames = output_samples.div_ceil(channels) as u64;
        self.output_callbacks.fetch_add(1, Ordering::Relaxed);
        self.output_frames.fetch_add(frames, Ordering::Relaxed);
        self.max_callback_frames
            .fetch_max(frames, Ordering::Relaxed);
    }

    pub(super) fn callback_snapshot(&self) -> (u64, u64, u64) {
        (
            self.output_callbacks.load(Ordering::Relaxed),
            self.output_frames.load(Ordering::Relaxed),
            self.max_callback_frames.load(Ordering::Relaxed),
        )
    }

    fn record_underrun(&self, missing_samples: usize, channels: usize) {
        if missing_samples == 0 || channels == 0 {
            return;
        }

        let missing_frames = missing_samples.div_ceil(channels);
        self.silent_frames
            .fetch_add(missing_frames as u64, Ordering::Relaxed);
        self.callbacks.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> (u64, u64) {
        (
            self.silent_frames.load(Ordering::Relaxed),
            self.callbacks.load(Ordering::Relaxed),
        )
    }
}

/// Media clock driven by frames submitted to the audio output device.
#[derive(Clone)]
pub(super) struct AudioPlaybackClock {
    output_frames: Arc<AtomicU64>,
    sample_rate: u32,
    media_start_seconds: f64,
}

impl AudioPlaybackClock {
    #[cfg(test)]
    pub(super) fn new(output_frames: Arc<AtomicU64>, sample_rate: u32) -> Self {
        Self::with_media_start(output_frames, sample_rate, 0.0)
    }

    pub(super) fn with_media_start(
        output_frames: Arc<AtomicU64>,
        sample_rate: u32,
        media_start_seconds: f64,
    ) -> Self {
        Self {
            output_frames,
            sample_rate,
            media_start_seconds: if media_start_seconds.is_finite() {
                media_start_seconds.max(0.0)
            } else {
                0.0
            },
        }
    }

    pub(super) fn media_time_seconds(&self) -> f64 {
        if self.sample_rate == 0 {
            return self.media_start_seconds;
        }

        self.media_start_seconds
            + self.output_frames.load(Ordering::Relaxed) as f64 / f64::from(self.sample_rate)
    }
}

/// Keeps the audio output stream alive for the lifetime of video playback.
pub(super) struct LocalAudioPlayback {
    _stream: cpal::Stream,
    _worker_thread: thread::JoinHandle<()>,
    _audio_ring_reservation: Option<RendererHtmlVideoMediaReservation>,
    underrun_stats: Arc<AudioUnderrunStats>,
    output_rate: u32,
    pub(super) clock: AudioPlaybackClock,
    paused: bool,
}

impl LocalAudioPlayback {
    pub(super) fn spawn(path: &Path) -> Result<Option<Self>, Box<dyn Error>> {
        // Video-only WebM files remain valid playback inputs.
        let decoder = match WebmOpusDecoder::open(path) {
            Ok(decoder) => decoder,
            Err(MediaError::Unsupported(message)) => {
                eprintln!("Audio playback unavailable: {message}");
                return Ok(None);
            }
            Err(error) => return Err(Box::new(error)),
        };

        Self::spawn_decoder(decoder)
    }

    pub(super) fn spawn_shared_bytes(bytes: Arc<Vec<u8>>) -> Result<Option<Self>, Box<dyn Error>> {
        let decoder = match WebmOpusDecoder::from_shared_bytes(bytes) {
            Ok(decoder) => decoder,
            Err(MediaError::Unsupported(message)) => {
                eprintln!("Remote audio unavailable: {message}");
                return Ok(None);
            }
            Err(error) => return Err(Box::new(error)),
        };

        Self::spawn_decoder(decoder)
    }

    fn spawn_decoder(decoder: WebmOpusDecoder) -> Result<Option<Self>, Box<dyn Error>> {
        Self::spawn_decoder_with_options(decoder, 0.0, false)
    }

    fn spawn_decoder_with_options(
        decoder: WebmOpusDecoder,
        start_seconds: f64,
        start_paused: bool,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        // Use the platform's default native audio backend.
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| io::Error::other("No default audio output device found."))?;

        let supported_config = device.default_output_config()?;
        let sample_format = supported_config.sample_format();
        let config: cpal::StreamConfig = supported_config.into();

        let output_rate = config.sample_rate;
        let output_channels = usize::from(config.channels);

        if output_rate == 0 || output_channels == 0 || output_channels > 8 {
            return Err(io::Error::other("Unsupported audio output dimensions.").into());
        }

        // Allocate four seconds of interleaved samples before playback.
        let ring_capacity = usize::try_from(output_rate)
            .ok()
            .and_then(|rate| rate.checked_mul(output_channels))
            .and_then(|samples_per_second| {
                samples_per_second.checked_mul(AUDIO_RING_BUFFER_SECONDS)
            })
            .ok_or_else(|| io::Error::other("Audio ring buffer capacity overflow."))?;

        let _ring_buffer_bytes = ring_capacity
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or_else(|| io::Error::other("Audio ring buffer byte size overflow."))?;

        let audio_ring_reservation: Option<RendererHtmlVideoMediaReservation> = None;

        let (producer, consumer) = RingBuffer::<f32>::new(ring_capacity);
        let (ready_sender, ready_receiver) = sync_channel(1);

        let worker_audio_ring_reservation = audio_ring_reservation.clone();
        let worker_thread = thread::Builder::new()
            .name("katz-opus-audio".to_owned())
            .spawn(move || {
                let _audio_ring_reservation = worker_audio_ring_reservation;

                decode_audio_file_from(
                    decoder,
                    producer,
                    ready_sender,
                    output_rate,
                    output_channels,
                    start_seconds,
                );
            })?;

        // Start the device only after the decoder has queued initial audio.
        ready_receiver
            .recv_timeout(Duration::from_secs(3))
            .map_err(|error| {
                io::Error::other(format!(
                    "Opus audio decoder did not prebuffer playback: {error}"
                ))
            })?;

        let underrun_stats = Arc::new(AudioUnderrunStats::default());
        let clock = AudioPlaybackClock::with_media_start(
            Arc::clone(&underrun_stats.output_frames),
            output_rate,
            start_seconds,
        );

        let stream_result = match sample_format {
            cpal::SampleFormat::F32 => build_audio_stream::<f32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I16 => build_audio_stream::<i16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U16 => build_audio_stream::<u16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I32 => build_audio_stream::<i32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U32 => build_audio_stream::<u32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I8 => build_audio_stream::<i8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U8 => build_audio_stream::<u8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::F64 => build_audio_stream::<f64>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            format => {
                return Err(io::Error::other(format!(
                    "Unsupported audio output sample format: {format}"
                ))
                .into());
            }
        };

        let stream = stream_result?;

        if start_paused {
            stream.pause()?;
        } else {
            stream.play()?;
        }

        eprintln!(
            "Audio output started: {output_rate} Hz, {output_channels} channels, {sample_format}, media offset {start_seconds:.3}s, paused={start_paused}"
        );

        Ok(Some(Self {
            _stream: stream,
            _worker_thread: worker_thread,
            _audio_ring_reservation: audio_ring_reservation,
            underrun_stats,
            output_rate,
            clock,
            paused: start_paused,
        }))
    }

    /// Starts the trusted audio device from bounded PCM packets supplied by
    /// the isolated renderer. No container or codec parsing occurs here.
    pub(super) fn spawn_pcm_frames_at(
        receiver: Receiver<AudioFrame>,
        start_seconds: f64,
        start_paused: bool,
        media_budget: Option<RendererHtmlVideoMediaBudget>,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        if !start_seconds.is_finite() || !(0.0..=86_400.0).contains(&start_seconds) {
            return Err(io::Error::other("PCM audio start timestamp is outside policy.").into());
        }

        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| io::Error::other("No default audio output device found."))?;

        let supported_config = device.default_output_config()?;
        let sample_format = supported_config.sample_format();
        let config: cpal::StreamConfig = supported_config.into();
        let output_rate = config.sample_rate;
        let output_channels = usize::from(config.channels);

        if output_rate == 0 || output_channels == 0 || output_channels > 8 {
            return Err(io::Error::other("Unsupported audio output dimensions.").into());
        }

        let ring_capacity = usize::try_from(output_rate)
            .ok()
            .and_then(|rate| rate.checked_mul(output_channels))
            .and_then(|samples_per_second| {
                samples_per_second.checked_mul(AUDIO_RING_BUFFER_SECONDS)
            })
            .ok_or_else(|| io::Error::other("Audio ring buffer capacity overflow."))?;

        let ring_buffer_bytes = ring_capacity
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or_else(|| io::Error::other("Audio ring buffer byte size overflow."))?;

        let audio_ring_reservation = match media_budget.as_ref() {
            Some(budget) => Some(budget.try_reserve_audio_ring_buffer(ring_buffer_bytes)?),
            None => None,
        };

        let (producer, consumer) = RingBuffer::<f32>::new(ring_capacity);
        let (ready_sender, ready_receiver) = sync_channel(1);
        let worker_audio_ring_reservation = audio_ring_reservation.clone();

        let worker_thread = thread::Builder::new()
            .name("katz-isolated-pcm-output".to_owned())
            .spawn(move || {
                let _audio_ring_reservation = worker_audio_ring_reservation;
                decode_pcm_frames(
                    receiver,
                    producer,
                    ready_sender,
                    output_rate,
                    output_channels,
                    start_seconds,
                );
            })?;

        ready_receiver
            .recv_timeout(Duration::from_secs(3))
            .map_err(|error| {
                io::Error::other(format!(
                    "Isolated HTML video PCM did not prebuffer playback: {error}"
                ))
            })?;

        let underrun_stats = Arc::new(AudioUnderrunStats::default());
        let clock = AudioPlaybackClock::with_media_start(
            Arc::clone(&underrun_stats.output_frames),
            output_rate,
            start_seconds,
        );

        let stream_result = match sample_format {
            cpal::SampleFormat::F32 => build_audio_stream::<f32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I16 => build_audio_stream::<i16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U16 => build_audio_stream::<u16>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I32 => build_audio_stream::<i32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U32 => build_audio_stream::<u32>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::I8 => build_audio_stream::<i8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::U8 => build_audio_stream::<u8>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            cpal::SampleFormat::F64 => build_audio_stream::<f64>(
                &device,
                config,
                consumer,
                Arc::clone(&underrun_stats),
                output_channels,
            ),
            format => {
                return Err(io::Error::other(format!(
                    "Unsupported audio output sample format: {format}"
                ))
                .into());
            }
        };

        let stream = stream_result?;

        if start_paused {
            stream.pause()?;
        } else {
            stream.play()?;
        }

        eprintln!(
            "Isolated PCM audio output started: {output_rate} Hz, {output_channels} channels, {sample_format}, media offset {start_seconds:.3}s, paused={start_paused}"
        );

        Ok(Some(Self {
            _stream: stream,
            _worker_thread: worker_thread,
            _audio_ring_reservation: audio_ring_reservation,
            underrun_stats,
            output_rate,
            clock,
            paused: start_paused,
        }))
    }
}

impl LocalAudioPlayback {
    pub(super) fn set_paused(&mut self, paused: bool) -> Result<(), String> {
        if self.paused == paused {
            return Ok(());
        }

        if paused {
            self._stream
                .pause()
                .map_err(|error| format!("Could not pause Opus output: {error}"))?;
        } else {
            self._stream
                .play()
                .map_err(|error| format!("Could not resume Opus output: {error}"))?;
        }

        self.paused = paused;
        Ok(())
    }

    pub(super) fn is_paused(&self) -> bool {
        self.paused
    }

    /// The producer is closed and the device callback has observed an empty ring.
    pub(super) fn is_drained(&self) -> bool {
        self.underrun_stats
            .producer_finished
            .load(Ordering::Acquire)
    }
}

impl Drop for LocalAudioPlayback {
    fn drop(&mut self) {
        let _ = self._stream.pause();

        let (silent_frames, underrun_callbacks) = self.underrun_stats.snapshot();
        let (output_callbacks, output_frames, max_callback_frames) =
            self.underrun_stats.callback_snapshot();

        let silent_ms = silent_frames as f64 * 1_000.0 / f64::from(self.output_rate);
        let max_callback_ms = max_callback_frames as f64 * 1_000.0 / f64::from(self.output_rate);

        let average_callback_frames = output_frames
            .checked_div(output_callbacks)
            .unwrap_or_default();
        let average_callback_ms =
            average_callback_frames as f64 * 1_000.0 / f64::from(self.output_rate);

        eprintln!(
            "Audio playback diagnostics: {underrun_callbacks} underrun callbacks, {silent_frames} silent frames ({silent_ms:.2} ms); {output_callbacks} total callbacks, average {average_callback_frames} frames ({average_callback_ms:.2} ms), maximum {max_callback_frames} frames ({max_callback_ms:.2} ms) per callback."
        );
    }
}

/// Creates a CPAL stream whose callback consumes samples from an SPSC ring.
fn build_audio_stream<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    consumer: Consumer<f32>,
    underrun_stats: Arc<AudioUnderrunStats>,
    output_channels: usize,
) -> Result<cpal::Stream, cpal::Error>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    let mut consumer = consumer;

    device.build_output_stream::<T, _, _>(
        config,
        move |output: &mut [T], _| {
            fill_audio_output(output, &mut consumer, &underrun_stats, output_channels);
        },
        |error| {
            eprintln!("Audio output stream error: {error}");
        },
        None,
    )
}

/// Reads from the ring without allocating or waiting for the producer.
pub(super) fn fill_audio_output<T>(
    output: &mut [T],
    consumer: &mut Consumer<f32>,
    underrun_stats: &AudioUnderrunStats,
    output_channels: usize,
) where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    underrun_stats.record_output_callback(output.len(), output_channels);

    let mut written = 0_usize;

    while written < output.len() {
        match consumer.pop() {
            Ok(value) => {
                output[written] = T::from_sample(value.clamp(-1.0, 1.0));
                written += 1;
            }
            Err(_) => {
                if consumer.is_abandoned() {
                    underrun_stats
                        .producer_finished
                        .store(true, Ordering::Release);
                } else {
                    underrun_stats.record_underrun(output.len() - written, output_channels);
                }

                for sample in &mut output[written..] {
                    *sample = T::from_sample(0.0_f32);
                }
                return;
            }
        }
    }
}

/// Writes samples into the ring on the decoder worker thread.
fn push_audio_samples(producer: &mut Producer<f32>, mut samples: &[f32]) -> Result<(), String> {
    while !samples.is_empty() {
        if producer.is_abandoned() {
            return Err("Audio output consumer was closed.".to_owned());
        }

        let (written, remaining) = producer.push_partial_slice(samples);

        if written.is_empty() {
            // Only the background worker waits when the ring is full.
            thread::sleep(Duration::from_millis(1));
        } else {
            samples = remaining;
        }
    }

    Ok(())
}

/// Discard decoded packets before the requested media timestamp and trim the
/// first packet that overlaps it. Returns false when the whole packet is earlier.
pub(super) fn trim_audio_frame_to_start(frame: &mut AudioFrame, start_seconds: f64) -> bool {
    if !start_seconds.is_finite()
        || start_seconds < 0.0
        || frame.sample_rate == 0
        || frame.channels == 0
        || frame.samples.len() % frame.channels != 0
    {
        return false;
    }

    let frame_count = frame.samples.len() / frame.channels;
    if frame_count == 0 {
        return false;
    }

    let frame_start = frame
        .timestamp_seconds
        .filter(|value| value.is_finite())
        .unwrap_or(0.0);

    if !frame_start.is_finite() {
        return false;
    }

    if start_seconds <= frame_start {
        return true;
    }

    let frames_to_skip = ((start_seconds - frame_start) * f64::from(frame.sample_rate))
        .ceil()
        .clamp(0.0, frame_count as f64) as usize;

    if frames_to_skip >= frame_count {
        return false;
    }

    let samples_to_skip = frames_to_skip * frame.channels;
    frame.samples.drain(..samples_to_skip);
    frame.timestamp_seconds =
        Some(frame_start + frames_to_skip as f64 / f64::from(frame.sample_rate));

    !frame.samples.is_empty()
}

/// Existing zero-offset audio worker entry point.
#[cfg(test)]
pub(super) fn decode_audio_file(
    decoder: WebmOpusDecoder,
    producer: Producer<f32>,
    ready_sender: SyncSender<()>,
    output_rate: u32,
    output_channels: usize,
) {
    decode_audio_file_from(
        decoder,
        producer,
        ready_sender,
        output_rate,
        output_channels,
        0.0,
    );
}

/// Decodes Opus packets from a media timestamp and writes interleaved samples
/// to the SPSC ring. The output clock begins at the same media timestamp.
fn decode_audio_file_from(
    mut decoder: WebmOpusDecoder,
    mut producer: Producer<f32>,
    ready_sender: SyncSender<()>,
    output_rate: u32,
    output_channels: usize,
    start_seconds: f64,
) {
    let mut ready_sender = Some(ready_sender);
    let mut queued_frames = 0_u64;
    let startup_frames = u64::from(output_rate) * AUDIO_STARTUP_BUFFER_MS / 1_000;
    let mut pending_samples = Vec::new();

    let fade_samples = audio_fade_frames(output_rate).saturating_mul(output_channels);

    let result = (|| -> Result<(), String> {
        if !start_seconds.is_finite() || start_seconds < 0.0 {
            return Err("Audio start timestamp is invalid.".to_owned());
        }

        while let Some(mut frame) = decoder.next_frame().map_err(|error| error.to_string())? {
            if !trim_audio_frame_to_start(&mut frame, start_seconds) {
                continue;
            }

            let samples = convert_audio_frame(frame, output_rate, output_channels)?;

            if samples.is_empty() {
                continue;
            }

            // Retain the final 80 ms for a smooth fade across packet boundaries.
            pending_samples.extend(samples);

            if pending_samples.len() > fade_samples {
                let send_sample_count = pending_samples.len() - fade_samples;
                let outgoing_samples: Vec<f32> =
                    pending_samples.drain(..send_sample_count).collect();
                let outgoing_frames = (outgoing_samples.len() / output_channels) as u64;

                push_audio_samples(&mut producer, &outgoing_samples)?;

                queued_frames = queued_frames.saturating_add(outgoing_frames);

                if queued_frames >= startup_frames {
                    if let Some(ready) = ready_sender.take() {
                        let _ = ready.send(());
                    }
                }
            }
        }

        Ok(())
    })();

    if !pending_samples.is_empty() {
        let final_frames = (pending_samples.len() / output_channels) as u64;
        fade_out_audio(&mut pending_samples, output_rate, output_channels);

        if let Err(error) = push_audio_samples(&mut producer, &pending_samples) {
            eprintln!("Opus audio worker stopped: {error}");
            return;
        }

        queued_frames = queued_frames.saturating_add(final_frames);

        if queued_frames >= startup_frames {
            if let Some(ready) = ready_sender.take() {
                let _ = ready.send(());
            }
        }
    }

    // Dropping the producer marks end-of-stream for the audio callback.
    drop(producer);

    if let Some(ready) = ready_sender.take() {
        let _ = ready.send(());
    }

    if let Err(error) = result {
        eprintln!("Opus audio worker stopped: {error}");
    }
}

/// Converts already-decoded PCM packets into the trusted output ring.
///
/// The receiver bounds queued decoded audio. The final 80 ms are retained for
/// a smooth end-of-stream fade, matching the local-file decoder path.
fn decode_pcm_frames(
    receiver: Receiver<AudioFrame>,
    mut producer: Producer<f32>,
    ready_sender: SyncSender<()>,
    output_rate: u32,
    output_channels: usize,
    start_seconds: f64,
) {
    let mut ready_sender = Some(ready_sender);
    let mut queued_frames = 0_u64;
    let startup_frames = u64::from(output_rate) * AUDIO_STARTUP_BUFFER_MS / 1_000;
    let mut pending_samples = Vec::new();
    let fade_samples = audio_fade_frames(output_rate).saturating_mul(output_channels);

    let result = (|| -> Result<(), String> {
        if !start_seconds.is_finite() || !(0.0..=86_400.0).contains(&start_seconds) {
            return Err("PCM audio start timestamp is outside policy.".to_owned());
        }

        while let Ok(mut frame) = receiver.recv() {
            if !trim_audio_frame_to_start(&mut frame, start_seconds) {
                continue;
            }

            let samples = convert_audio_frame(frame, output_rate, output_channels)?;
            if samples.is_empty() {
                continue;
            }

            pending_samples.extend(samples);

            if pending_samples.len() > fade_samples {
                let send_sample_count = pending_samples.len() - fade_samples;
                let outgoing_samples: Vec<f32> =
                    pending_samples.drain(..send_sample_count).collect();
                let outgoing_frames = (outgoing_samples.len() / output_channels) as u64;

                push_audio_samples(&mut producer, &outgoing_samples)?;
                queued_frames = queued_frames.saturating_add(outgoing_frames);

                if queued_frames >= startup_frames {
                    if let Some(ready) = ready_sender.take() {
                        let _ = ready.send(());
                    }
                }
            }
        }

        Ok(())
    })();

    if !pending_samples.is_empty() {
        let final_frames = (pending_samples.len() / output_channels) as u64;
        fade_out_audio(&mut pending_samples, output_rate, output_channels);

        if let Err(error) = push_audio_samples(&mut producer, &pending_samples) {
            eprintln!("Isolated PCM output worker stopped: {error}");
            return;
        }

        queued_frames = queued_frames.saturating_add(final_frames);

        if queued_frames >= startup_frames {
            if let Some(ready) = ready_sender.take() {
                let _ = ready.send(());
            }
        }
    }

    drop(producer);

    if let Some(ready) = ready_sender.take() {
        let _ = ready.send(());
    }

    if let Err(error) = result {
        eprintln!("Isolated PCM output worker stopped: {error}");
    }
}

/// Returns the number of frames in an 80 ms audio fade.
fn audio_fade_frames(sample_rate: u32) -> usize {
    (sample_rate as usize * 80 / 1_000).max(1)
}

/// Smoothly fades the end of interleaved audio over 80 ms.
pub(super) fn fade_out_audio(samples: &mut [f32], sample_rate: u32, channels: usize) {
    if channels == 0 {
        return;
    }

    let total_frames = samples.len() / channels;
    let fade_frames = audio_fade_frames(sample_rate).min(total_frames);

    if fade_frames == 0 {
        return;
    }

    let fade_start = total_frames - fade_frames;

    for frame in 0..fade_frames {
        let progress = (frame + 1) as f32 / fade_frames as f32;
        let gain = 0.5 * (1.0 + (std::f32::consts::PI * progress).cos());

        for channel in 0..channels {
            samples[(fade_start + frame) * channels + channel] *= gain;
        }
    }
}

/// Resamples an interleaved Opus packet and maps it to the output channel layout.
pub(super) fn convert_audio_frame(
    frame: AudioFrame,
    output_rate: u32,
    output_channels: usize,
) -> Result<Vec<f32>, String> {
    if frame.sample_rate == 0
        || frame.channels == 0
        || frame.channels > 8
        || output_rate == 0
        || output_channels == 0
        || output_channels > 8
        || frame.samples.len() % frame.channels != 0
    {
        return Err("Invalid decoded audio dimensions.".to_owned());
    }

    let source_frames = frame.samples.len() / frame.channels;

    if source_frames == 0 {
        return Ok(Vec::new());
    }

    let output_frames = ((source_frames as u64 * u64::from(output_rate)
        + u64::from(frame.sample_rate) / 2)
        / u64::from(frame.sample_rate)) as usize;

    let output_len = output_frames
        .checked_mul(output_channels)
        .ok_or_else(|| "Resampled audio buffer size overflow.".to_owned())?;

    let mut output = Vec::with_capacity(output_len);

    for output_frame in 0..output_frames {
        let source_position =
            output_frame as f64 * f64::from(frame.sample_rate) / f64::from(output_rate);

        let first = (source_position.floor() as usize).min(source_frames - 1);
        let second = (first + 1).min(source_frames - 1);
        let fraction = (source_position - first as f64) as f32;

        let mut interpolated = [0.0_f32; 8];

        for (channel, sample) in interpolated.iter_mut().enumerate().take(frame.channels) {
            let a = frame.samples[first * frame.channels + channel];
            let b = frame.samples[second * frame.channels + channel];
            let value = a + (b - a) * fraction;

            if !value.is_finite() {
                return Err("Decoded audio contains a non-finite sample.".to_owned());
            }

            *sample = value.clamp(-1.0, 1.0);
        }

        if output_channels == 1 {
            let mono = interpolated[..frame.channels].iter().sum::<f32>() / frame.channels as f32;

            output.push(mono);
        } else {
            for channel in 0..output_channels {
                let source_channel = if frame.channels == 1 {
                    0
                } else {
                    channel.min(frame.channels - 1)
                };

                output.push(interpolated[source_channel]);
            }
        }
    }

    Ok(output)
}

#[cfg(test)]
mod audio_producer_lifecycle_tests {
    use super::*;

    #[test]
    fn pcm_producer_stops_when_output_consumer_is_abandoned() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(8);
        drop(consumer);

        let error = push_audio_samples(&mut producer, &[0.25; 32])
            .expect_err("an abandoned output consumer must stop the producer");

        assert!(
            error.contains("consumer was closed"),
            "unexpected producer shutdown reason: {error}"
        );
    }
}
