//! Microphone, speaker, camera and the H.264 video of a call. Knows nothing about WhatsApp.
use crate::media;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{Color32, ColorImage};
use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Level, Profile, RateControlMode};
use openh264::formats::{YUVSlices, YUVSource};
use sonora::config::EchoCanceller;
use sonora::{AudioProcessing, Config, StreamConfig};
use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, mpsc};
use whatsapp_rust::async_channel::{self, Receiver, Sender, TrySendError};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// What WhatsApp calls carry: 60 ms of mono sound at 16 kHz per frame.
const RATE: u32 = 16_000;
const FRAME: usize = 960;
/// The echo canceller works in steps of 10 ms.
const STEP: usize = 160;
/// Sound waiting longer than this only adds delay to the conversation.
const MAX_QUEUE: usize = RATE as usize * 3 / 10;

/// The library assumes 15 pictures a second.
const FPS: u32 = 15;
const WIDTH: usize = 640;
const HEIGHT: usize = 360;

/// Keeps a sound stream on a thread of its own until dropped.
struct Hold(#[allow(dead_code)] mpsc::Sender<()>);

fn hold(open: impl FnOnce() -> Result<cpal::Stream, Error> + Send + 'static) -> Result<Hold, Error> {
    let (opened, result) = mpsc::channel();
    let (keep, dropped) = mpsc::channel::<()>();
    std::thread::spawn(move || match open() {
        Ok(_stream) => {
            let _ = opened.send(Ok(()));
            let _ = dropped.recv();
        }
        Err(e) => drop(opened.send(Err(e))),
    });
    result.recv()??;
    Ok(Hold(keep))
}

/// Turns any sample rate into 16 kHz, removing what 16 kHz cannot carry so that it does not turn into noise.
struct Resampler {
    /// Input samples per output sample.
    step: f64,
    input: VecDeque<f32>,
    /// Where in `input` the next output sample lies.
    at: f64,
}

impl Resampler {
    const LOBES: f64 = 8.0;

    fn new(rate: u32) -> Self {
        let step = f64::from(rate) / f64::from(RATE);
        let reach = Self::LOBES * step.max(1.0);
        Self { step, input: std::iter::repeat_n(0.0, reach.ceil() as usize).collect(), at: reach.ceil() }
    }

    fn push(&mut self, sample: f32) {
        self.input.push_back(sample);
    }

    /// The next output sample, once enough input for it is there.
    fn next(&mut self) -> Option<f32> {
        let stretch = self.step.max(1.0);
        let reach = Self::LOBES * stretch;
        if self.at + reach >= self.input.len() as f64 {
            return None;
        }
        let (mut sum, mut total) = (0.0, 0.0);
        for i in (self.at - reach).ceil() as usize..=(self.at + reach).floor() as usize {
            let x = (i as f64 - self.at) / stretch * std::f64::consts::PI;
            let window = 0.5 + 0.5 * (x / Self::LOBES).cos();
            let weight = window * if x == 0.0 { 1.0 } else { x.sin() / x };
            sum += weight * f64::from(self.input[i]);
            total += weight;
        }
        self.at += self.step;
        while self.at - reach >= 1.0 {
            self.input.pop_front();
            self.at -= 1.0;
        }
        Some((sum / total) as f32)
    }
}

/// Removes from the microphone what the speakers play.
struct Echo {
    cancel: AudioProcessing,
    /// Everything played, in steps.
    heard: Receiver<Vec<i16>>,
}

impl Echo {
    fn new(heard: Receiver<Vec<i16>>) -> Self {
        let config = Config { echo_canceller: Some(EchoCanceller::default()), ..Default::default() };
        let mono = StreamConfig::new(RATE, 1);
        Self { cancel: AudioProcessing::builder().config(config).capture_config(mono).render_config(mono).build(), heard }
    }

    fn clean(&mut self, step: &[i16]) -> Vec<i16> {
        let mut out = vec![0; STEP];
        while let Ok(played) = self.heard.try_recv() {
            if let Err(e) = self.cancel.process_render_i16(&played, &mut out) {
                eprintln!("echo cancellation: {e:?}");
            }
        }
        if let Err(e) = self.cancel.process_capture_i16(step, &mut out) {
            eprintln!("echo cancellation: {e:?}");
            out.copy_from_slice(step);
        }
        out
    }
}

pub struct Mic(#[allow(dead_code)] Hold);

impl Mic {
    /// `heard` is what the speaker plays, from [`Speaker::heard`].
    pub fn open(heard: Receiver<Vec<i16>>) -> Result<(Self, Receiver<Vec<i16>>), Error> {
        let (frames, receiver) = async_channel::bounded(4);
        let hold = hold(move || {
            let device = cpal::default_host().default_input_device().ok_or("No microphone found")?;
            let config = device.default_input_config()?.config();
            let channels = usize::from(config.channels);
            let mut resampler = Resampler::new(config.sample_rate);
            let mut echo = Echo::new(heard.clone());
            let (mut step, mut frame) = (Vec::with_capacity(STEP), Vec::with_capacity(FRAME));
            let stream = device.build_input_stream::<f32, _, _>(
                config,
                move |data, _| {
                    for samples in data.chunks_exact(channels) {
                        let mono = samples.iter().sum::<f32>() / channels as f32;
                        resampler.push(mono);
                        while let Some(sample) = resampler.next() {
                            step.push((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16);
                            if step.len() < STEP {
                                continue;
                            }
                            frame.extend(echo.clean(&step));
                            step.clear();
                            if frame.len() == FRAME {
                                let _ = frames.try_send(std::mem::replace(&mut frame, Vec::with_capacity(FRAME)));
                            }
                        }
                    }
                },
                |e| eprintln!("microphone: {e}"),
                None,
            )?;
            // What played before now, such as the ringtone, no longer matters.
            while heard.try_recv().is_ok() {}
            stream.play()?;
            Ok(stream)
        })
        .map_err(|e| format!("The microphone is not available: {e}"))?;
        Ok((Self(hold), receiver))
    }
}

#[derive(Clone, Copy, PartialEq)]
#[repr(u8)]
pub enum Tone {
    None,
    /// Someone is calling.
    Ring,
    /// The other phone is ringing.
    Waiting,
    /// The call is over. Plays once.
    End,
}

/// One sample of the tone, `t` samples after it began.
fn tone(kind: u8, t: u64) -> f32 {
    let seconds = t as f32 / RATE as f32;
    let wave = |hz: f32| (seconds * hz * std::f32::consts::TAU).sin();
    // Fades in and out over 20 ms, because an abrupt edge clicks.
    let pulse = |at: f32, long: f32| (at.min(long - at) / 0.02).clamp(0.0, 1.0);
    if kind == Tone::Ring as u8 {
        let at = seconds % 2.4;
        0.16 * (pulse(at, 0.35) * wave(587.3) + pulse(at - 0.4, 0.6) * wave(784.0))
    } else if kind == Tone::Waiting as u8 {
        0.06 * pulse(seconds % 4.0, 1.0) * wave(425.0)
    } else if kind == Tone::End as u8 {
        0.14 * (pulse(seconds, 0.16) * wave(493.9) + pulse(seconds - 0.2, 0.26) * wave(370.0))
    } else {
        0.0
    }
}

pub struct Speaker {
    pub frames: Sender<Vec<i16>>,
    pub heard: Receiver<Vec<i16>>,
    tone: Arc<AtomicU8>,
    _hold: Hold,
}

impl Speaker {
    pub fn open(first: Tone) -> Result<Self, Error> {
        let (frames, receiver) = async_channel::bounded::<Vec<i16>>(16);
        let (played, heard) = async_channel::bounded(50);
        let kind = Arc::new(AtomicU8::new(first as u8));
        let shared = kind.clone();
        let hold = hold(move || {
            let device = cpal::default_host().default_output_device().ok_or("No speakers found")?;
            let channels = device.default_output_config()?.channels();
            // Windows converts from this rate to the device's own.
            let config = cpal::StreamConfig { channels, sample_rate: RATE, buffer_size: cpal::BufferSize::Default };
            let (mut queue, mut playing, mut t, mut last) = (VecDeque::<i16>::new(), false, 0, Tone::None as u8);
            let mut step = Vec::with_capacity(STEP);
            let stream = device.build_output_stream::<f32, _, _>(
                config,
                move |data, _| {
                    while let Ok(frame) = receiver.try_recv() {
                        queue.extend(frame);
                    }
                    if queue.len() > MAX_QUEUE {
                        queue.drain(..queue.len() - MAX_QUEUE);
                    }
                    let kind = shared.load(Ordering::Relaxed);
                    // Each tone begins at its start.
                    if kind != last {
                        (last, t) = (kind, 0);
                    }
                    for out in data.chunks_exact_mut(usize::from(channels)) {
                        // One frame in reserve covers the uneven arrival of the next.
                        playing = queue.len() > if playing { 0 } else { FRAME };
                        let voice = if playing { queue.pop_front().unwrap_or(0) } else { 0 };
                        let sample = f32::from(voice) / 32768.0 + tone(kind, t);
                        out.fill(sample);
                        step.push((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16);
                        if step.len() == STEP {
                            let _ = played.try_send(std::mem::replace(&mut step, Vec::with_capacity(STEP)));
                        }
                        t += 1;
                    }
                },
                |e| eprintln!("speaker: {e}"),
                None,
            )?;
            stream.play()?;
            Ok(stream)
        })
        .map_err(|e| format!("The speakers are not available: {e}"))?;
        Ok(Self { frames, heard, tone: kind, _hold: hold })
    }

    pub fn tone(&self, tone: Tone) {
        self.tone.store(tone as u8, Ordering::Relaxed);
    }
}

/// The name FFmpeg lists for the first camera that is running or can be started.
fn camera_name(listing: &str) -> Option<&str> {
    let line = listing.lines().find(|l| l.trim_end().ends_with("\" (video)"))?;
    let (name, _) = line.split_once('"')?.1.rsplit_once('"')?;
    Some(name)
}

/// Films until dropped.
pub struct Camera {
    process: Child,
    keyframe: Arc<AtomicBool>,
}

impl Camera {
    /// Hands every picture to `preview`, mirrored and at half size.
    pub fn open(preview: impl Fn(ColorImage) + Send + 'static) -> Result<(Self, Receiver<Vec<u8>>), Error> {
        let listing = media::tool("ffmpeg").args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"]).output().map_err(media::missing)?;
        let listing = String::from_utf8_lossy(&listing.stderr);
        let name = camera_name(&listing).ok_or("No camera found")?;
        Self::film(&["-f", "dshow", "-rtbufsize", "64M", "-i", &format!("video={name}")], preview)
    }

    fn film(input: &[&str], preview: impl Fn(ColorImage) + Send + 'static) -> Result<(Self, Receiver<Vec<u8>>), Error> {
        let filter = format!("fps={FPS},scale={WIDTH}:{HEIGHT}:force_original_aspect_ratio=increase,crop={WIDTH}:{HEIGHT}");
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(900_000))
            .max_frame_rate(FrameRate::from_hz(FPS as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .profile(Profile::Baseline)
            .level(Level::Level_3_1)
            .intra_frame_period(IntraFramePeriod::from_num_frames(FPS * 4));
        let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config)?;
        let mut process = media::tool("ffmpeg")
            .args(["-v", "error", "-fflags", "nobuffer"])
            .args(input)
            .args(["-an", "-vf", &filter, "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"])
            .stdout(Stdio::piped())
            .spawn()
            .map_err(media::missing)?;
        let mut pictures = process.stdout.take().ok_or("The camera has no output")?;
        let keyframe = Arc::new(AtomicBool::new(true));
        let (sender, receiver) = async_channel::bounded(4);
        let wanted = keyframe.clone();
        std::thread::spawn(move || {
            let mut raw = vec![0; WIDTH * HEIGHT * 3 / 2];
            while pictures.read_exact(&mut raw).is_ok() {
                let (y, rest) = raw.split_at(WIDTH * HEIGHT);
                let (u, v) = rest.split_at(rest.len() / 2);
                preview(small(y, u, v));
                if wanted.swap(false, Ordering::Relaxed) {
                    encoder.force_intra_frame();
                }
                let picture = YUVSlices::new((y, u, v), (WIDTH, HEIGHT), (WIDTH, WIDTH / 2, WIDTH / 2));
                match encoder.encode(&picture).map(|stream| stream.to_vec()) {
                    // The encoder skips a picture now and then to keep to its bitrate.
                    Ok(data) if data.is_empty() => {}
                    Ok(data) => match sender.try_send(data) {
                        Ok(()) => {}
                        // Later pictures build on the one lost here, so start over.
                        Err(TrySendError::Full(_)) => wanted.store(true, Ordering::Relaxed),
                        Err(TrySendError::Closed(_)) => break,
                    },
                    Err(e) => eprintln!("could not encode the camera: {e}"),
                }
            }
        });
        Ok((Self { process, keyframe }, receiver))
    }

    /// Makes the next picture one that can be shown without those before it.
    pub fn restart(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn small(y: &[u8], u: &[u8], v: &[u8]) -> ColorImage {
    let (w, h) = (WIDTH / 2, HEIGHT / 2);
    let mut pixels = Vec::with_capacity(w * h);
    for row in 0..h {
        for column in (0..w).rev() {
            let light = 1.164 * (f32::from(y[row * 2 * WIDTH + column * 2]) - 16.0);
            let (u, v) = (f32::from(u[row * w + column]) - 128.0, f32::from(v[row * w + column]) - 128.0);
            pixels.push(Color32::from_rgb((light + 1.596 * v) as u8, (light - 0.392 * u - 0.813 * v) as u8, (light + 2.017 * u) as u8));
        }
    }
    ColorImage::new([w, h], pixels)
}

/// Decodes the other side's video.
pub struct Screen(Decoder);

impl Screen {
    pub fn new() -> Result<Self, Error> {
        Ok(Self(Decoder::new()?))
    }

    /// `Ok(None)` when there is nothing to show yet. After an error the sender must start over with a full picture.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<ColorImage>, Error> {
        let Some(picture) = self.0.decode(data)? else { return Ok(None) };
        let (w, h) = picture.dimensions();
        let mut rgba = vec![0; w * h * 4];
        picture.write_rgba8(&mut rgba);
        Ok(Some(ColorImage::from_rgba_unmultiplied([w, h], &rgba)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loudness(hz: f64, rate: u32) -> f64 {
        let mut resampler = Resampler::new(rate);
        let mut out = vec![];
        for i in 0..rate {
            resampler.push((f64::from(i) / f64::from(rate) * hz * std::f64::consts::TAU).sin() as f32);
            out.extend(std::iter::from_fn(|| resampler.next()));
        }
        assert!(out.len().abs_diff(RATE as usize) < 20, "{} samples", out.len());
        let middle = &out[1000..15000];
        (middle.iter().map(|s| f64::from(s * s)).sum::<f64>() / middle.len() as f64 * 2.0).sqrt()
    }

    #[test]
    fn the_end_tone_plays_once() {
        let loud = |from: f32, to: f32| {
            let at = |s: f32| (s * RATE as f32) as u64;
            (at(from)..at(to)).map(|t| tone(Tone::End as u8, t).abs()).fold(0.0, f32::max)
        };
        assert!(loud(0.0, 0.16) > 0.1 && loud(0.2, 0.46) > 0.1);
        assert_eq!((loud(0.165, 0.195), loud(0.47, 10.0)), (0.0, 0.0));
    }

    #[test]
    fn resampling_keeps_speech_and_removes_what_would_fold_back() {
        for rate in [8_000, 44_100, 48_000, 96_000, 16_000] {
            assert!((loudness(1000.0, rate) - 1.0).abs() < 0.03, "{rate}: {}", loudness(1000.0, rate));
        }
        assert!(loudness(11_000.0, 48_000) < 0.02, "{}", loudness(11_000.0, 48_000));
    }

    #[test]
    fn echo_is_removed_and_the_voice_stays() {
        let (played, heard) = async_channel::unbounded();
        let mut echo = Echo::new(heard);
        // Noise that comes and goes like speech, from a fixed recipe so that every run is the same.
        let mut seed = 7u32;
        let mut far = |i: usize| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = (seed >> 16) as f32 / 32768.0 - 1.0;
            if i % 8000 < 5600 { noise * 9000.0 } else { 0.0 }
        };
        let voice = |i: usize| (i as f32 / RATE as f32 * 300.0 * std::f32::consts::TAU).sin() * 5000.0;
        let power = |s: &[f32]| s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32;
        let (mut sound, mut before, mut after) = (vec![], vec![], vec![]);
        // Ten seconds of echo alone, then three of the voice alone.
        for step in 0..1300 {
            let range = step * STEP..(step + 1) * STEP;
            sound.extend(range.clone().map(|i| if step < 1000 { far(i) } else { 0.0 }));
            played.try_send(sound[range.clone()].iter().map(|s| *s as i16).collect()).unwrap();
            // The room returns the sound twice, 40 and 47 ms later.
            let room = |i: usize| i.checked_sub(640).map_or(0.0, |i| sound[i] * 0.4) + i.checked_sub(752).map_or(0.0, |i| sound[i] * 0.2);
            let mic: Vec<f32> = range.map(|i| room(i) + if step >= 1010 { voice(i) } else { 0.0 }).collect();
            after.extend(echo.clean(&mic.iter().map(|s| *s as i16).collect::<Vec<_>>()).into_iter().map(f32::from));
            before.extend(mic);
        }
        let decibels = |range: std::ops::Range<usize>| 10.0 * (power(&after[range.clone()]) / power(&before[range])).log10();
        assert!(decibels(5 * 16_000..10 * 16_000) < -25.0, "echo {} dB", decibels(5 * 16_000..10 * 16_000));
        assert!(decibels(11 * 16_000..13 * 16_000).abs() < 3.0, "voice {} dB", decibels(11 * 16_000..13 * 16_000));
    }

    #[test]
    fn finds_the_first_usable_camera() {
        let listing = "[dshow @ 1] \"OBS Virtual Camera\" (none)\n[dshow @ 1]   Alternative name \"x\"\n[dshow @ 1] \"My \"HD\" Cam\" (video)\n[dshow @ 1] \"Mic\" (audio)\n";
        assert_eq!(camera_name(listing), Some("My \"HD\" Cam"));
        assert_eq!(camera_name("\"Mic\" (audio)"), None);
    }

    #[test]
    fn camera_pictures_survive_the_trip() {
        let (previews, preview) = mpsc::channel();
        let input = ["-re", "-f", "lavfi", "-i", "color=c=0xC02040:s=800x600:r=30"];
        let (camera, frames) = Camera::film(&input, move |p| drop(previews.send(p))).unwrap();
        let mut screen = Screen::new().unwrap();
        let (mut shown, mut full) = (None, vec![]);
        for i in 0..12 {
            let data = frames.recv_blocking().unwrap();
            assert!(data.starts_with(&[0, 0, 0, 1]));
            // NAL type 7 holds the settings a decoder needs before anything else.
            full.extend((data[4] & 31 == 7).then_some(i));
            if i == 4 {
                camera.restart();
            }
            shown = screen.decode(&data).unwrap().or(shown);
        }
        assert!(full.len() == 2 && full[0] == 0 && full[1] > 4, "{full:?}");
        let near = |c: Color32| [(c.r(), 0xC0), (c.g(), 0x20), (c.b(), 0x40)].iter().all(|(a, b)| a.abs_diff(*b) < 14);
        let shown = shown.expect("nothing decoded");
        assert_eq!(shown.resolution(), [WIDTH, HEIGHT]);
        assert!(near(shown[(320, 180)]), "{:?}", shown[(320, 180)]);
        let own = preview.recv().unwrap();
        assert!(near(own[(160, 90)]), "{:?}", own[(160, 90)]);
        drop(camera);
        while frames.recv_blocking().is_ok() {}
    }
}
