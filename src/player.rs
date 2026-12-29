//! Plays videos and voice notes inside the window, decoded by FFmpeg, and records voice notes.
use crate::av::Mic;
use crate::media;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Error = Box<dyn std::error::Error + Send + Sync>;

const RATE: u32 = 48_000;
const FPS: f64 = 30.0;
/// Long side of the pictures: sharp in the window without being slow to unpack.
const SIDE: u32 = 1280;
/// A forgotten recording must not fill the memory.
const LONGEST_NOTE: usize = media::VOICE_RATE as usize * 60 * 30;

#[derive(Clone)]
pub struct Source {
    pub path: PathBuf,
    pub video: bool,
    pub hdr: bool,
    /// The part to play, in seconds.
    pub start: f64,
    pub end: f64,
}

#[derive(Default)]
struct Shared {
    paused: AtomicBool,
    /// Sound samples played so far. The pictures follow this clock.
    played: AtomicU64,
    sound_over: AtomicBool,
    pictures_over: AtomicBool,
    error: Mutex<Option<String>>,
}

pub struct Player {
    pub source: Source,
    from: f64,
    shared: Arc<Shared>,
    pictures: Receiver<(f64, ColorImage)>,
    next: Option<(f64, ColorImage)>,
    /// Shows the first picture after a jump, even while paused.
    fresh: bool,
    picture: Option<TextureHandle>,
    ctx: egui::Context,
    /// Everything stops once this is dropped.
    _stop: mpsc::Sender<()>,
}

impl Player {
    pub fn open(ctx: &egui::Context, source: Source, at: f64, paused: bool) -> Self {
        let shared = Arc::new(Shared::default());
        shared.paused.store(paused, Ordering::Relaxed);
        shared.pictures_over.store(!source.video, Ordering::Relaxed);
        let (stop, stopped) = mpsc::channel();
        let (picture_out, pictures) = mpsc::sync_channel(4);
        let (clip, state, wake) = (source.clone(), shared.clone(), ctx.clone());
        std::thread::spawn(move || {
            let (sound_out, sound) = mpsc::sync_channel(24);
            if clip.video {
                let (clip, state, wake) = (clip.clone(), state.clone(), wake.clone());
                std::thread::spawn(move || {
                    if let Err(e) = pictures_of(&clip, at, &picture_out, &wake) {
                        *state.error.lock().unwrap() = Some(e.to_string());
                    }
                    state.pictures_over.store(true, Ordering::Relaxed);
                    wake.request_repaint();
                });
            }
            let reader = state.clone();
            std::thread::spawn(move || {
                if let Err(e) = sound_of(&clip, at, &sound_out) {
                    *reader.error.lock().unwrap() = Some(e.to_string());
                }
            });
            let _stream = match speaker(sound, state.clone()) {
                Ok(stream) => stream,
                Err(e) => {
                    // Without speakers a video can still play in silence.
                    eprintln!("playing without sound: {e}");
                    state.sound_over.store(true, Ordering::Relaxed);
                    while let Err(RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_millis(10)) {
                        if !state.paused.load(Ordering::Relaxed) {
                            state.played.fetch_add(u64::from(RATE) / 100, Ordering::Relaxed);
                        }
                    }
                    return;
                }
            };
            let _ = stopped.recv();
        });
        Self { from: at, source, shared, pictures, next: None, fresh: true, picture: None, ctx: ctx.clone(), _stop: stop }
    }

    /// Where playback is, in seconds from the start of the file.
    pub fn at(&self) -> f64 {
        (self.from + self.shared.played.load(Ordering::Relaxed) as f64 / f64::from(RATE)).min(self.source.end)
    }

    pub fn over(&self) -> bool {
        let done = self.shared.sound_over.load(Ordering::Relaxed) && self.shared.pictures_over.load(Ordering::Relaxed) && self.next.is_none();
        self.at() >= self.source.end || done && !self.fresh
    }

    pub fn playing(&self) -> bool {
        !self.shared.paused.load(Ordering::Relaxed) && !self.over()
    }

    pub fn toggle(&mut self) {
        if self.over() {
            self.jump(self.source.start, false);
        } else {
            self.shared.paused.fetch_xor(true, Ordering::Relaxed);
        }
    }

    pub fn jump(&mut self, at: f64, paused: bool) {
        let old = self.picture.take();
        *self = Self::open(&self.ctx, self.source.clone(), at.clamp(self.source.start, self.source.end), paused);
        // Stays until the first new one, so that the video does not blink.
        self.picture = old;
    }

    /// Whether the picture of the last jump is still on its way.
    pub fn seeking(&self) -> bool {
        self.source.video && self.fresh && !self.shared.pictures_over.load(Ordering::Relaxed)
    }

    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }

    /// The picture for this moment. Call once per frame while on screen.
    pub fn picture(&mut self) -> Option<&TextureHandle> {
        let now = self.at();
        let mut show = None;
        loop {
            if self.next.is_none() {
                self.next = self.pictures.try_recv().ok();
            }
            match self.next.take() {
                Some((at, image)) if self.fresh || at <= now => {
                    self.fresh = false;
                    show = Some(image);
                }
                later => {
                    self.next = later;
                    break;
                }
            }
        }
        if let Some(image) = show {
            match &mut self.picture {
                Some(texture) => texture.set(image, TextureOptions::LINEAR),
                None => self.picture = Some(self.ctx.load_texture("video", image, TextureOptions::LINEAR)),
            }
        }
        self.keep_drawing();
        self.picture.as_ref()
    }

    /// Asks for another frame soon, while something moves.
    pub fn keep_drawing(&self) {
        if self.playing() {
            self.ctx.request_repaint_after(Duration::from_millis(if self.source.video { 12 } else { 60 }));
        }
    }
}

/// Runs FFmpeg on part of a file and hands its output to `read`.
fn decode(source: &Source, at: f64, output: &[&str], read: impl FnOnce(ChildStdout) -> std::io::Result<()>) -> Result<(), Error> {
    let mut command = media::tool("ffmpeg");
    command.args(["-v", "error", "-ss", &format!("{at:.3}"), "-t", &format!("{:.3}", (source.end - at).max(0.05))]);
    media::input(&mut command, &source.path);
    let mut child = command.args(output).arg("pipe:1").stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(media::missing)?;
    let result = read(child.stdout.take().ok_or("FFmpeg has no output")?);
    // Still running when playback stopped early.
    let _ = child.kill();
    child.wait()?;
    // Running out of data is how each file ends.
    result.or_else(|e| if e.kind() == std::io::ErrorKind::UnexpectedEof { Ok(()) } else { Err(e.into()) })
}

fn pictures_of(source: &Source, at: f64, out: &SyncSender<(f64, ColorImage)>, wake: &egui::Context) -> Result<(), Error> {
    let filter = format!("{},fps={FPS}", media::fit(SIDE, source.hdr));
    let mut count = 0;
    decode(source, at, &["-map", "0:V:0", "-an", "-vf", &filter, "-c:v", "ppm", "-f", "image2pipe"], |pipe| {
        let mut pipe = BufReader::with_capacity(1 << 20, pipe);
        // Each picture says how large it is, which FFmpeg alone knows for a turned video.
        while let Some(image) = read_ppm(&mut pipe)? {
            if out.send((at + f64::from(count) / FPS, image)).is_err() {
                return Ok(());
            }
            if count == 0 {
                wake.request_repaint();
            }
            count += 1;
        }
        Ok(())
    })?;
    if count == 0 { Err("This video could not be played".into()) } else { Ok(()) }
}

/// `None` at the end.
fn read_ppm(pipe: &mut impl BufRead) -> std::io::Result<Option<ColorImage>> {
    let mut line = || -> std::io::Result<String> {
        let mut text = String::new();
        pipe.take(64).read_line(&mut text)?;
        Ok(text.trim().to_owned())
    };
    if line()? != "P6" {
        return Ok(None);
    }
    let size = line()?;
    line()?; // the highest color value, always 255
    let size: Vec<usize> = size.split(' ').filter_map(|n| n.parse().ok()).collect();
    let &[width, height] = size.as_slice() else { return Ok(None) };
    if width.max(height) > SIDE as usize {
        return Ok(None);
    }
    let mut rgb = vec![0; width * height * 3];
    pipe.read_exact(&mut rgb)?;
    Ok(Some(ColorImage::from_rgb([width, height], &rgb)))
}

fn sound_of(source: &Source, at: f64, out: &SyncSender<Vec<f32>>) -> Result<(), Error> {
    decode(source, at, &["-map", "0:a:0", "-vn", "-ar", &RATE.to_string(), "-ac", "2", "-f", "f32le"], |mut pipe| {
        let mut bytes = vec![0; 1920 * 4];
        loop {
            pipe.read_exact(&mut bytes)?;
            let samples = bytes.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            if out.send(samples).is_err() {
                return Ok(());
            }
        }
    })
}

/// Plays stereo samples and counts them. Once they run out, silence keeps the clock going.
fn speaker(sound: Receiver<Vec<f32>>, shared: Arc<Shared>) -> Result<cpal::Stream, Error> {
    let device = cpal::default_host().default_output_device().ok_or("No speakers found")?;
    let channels = device.default_output_config()?.channels();
    let config = cpal::StreamConfig { channels, sample_rate: RATE, buffer_size: cpal::BufferSize::Default };
    let mut source = Samples { sound, chunk: vec![], next: 0 };
    let stream = device.build_output_stream::<f32, _, _>(
        config,
        move |data, _| {
            let mut played = 0;
            for out in data.chunks_exact_mut(usize::from(channels)) {
                let paused = shared.paused.load(Ordering::Relaxed);
                let sample = if paused { Next::Wait } else { source.next() };
                out.fill(0.0);
                match sample {
                    Next::Play([left, right]) if out.len() == 1 => out[0] = (left + right) / 2.0,
                    Next::Play(both) => out[..2].copy_from_slice(&both),
                    Next::Over => shared.sound_over.store(true, Ordering::Relaxed),
                    Next::Wait => continue,
                }
                played += 1;
            }
            shared.played.fetch_add(played, Ordering::Relaxed);
        },
        |e| eprintln!("speaker: {e}"),
        None,
    )?;
    stream.play()?;
    Ok(stream)
}

struct Samples {
    sound: Receiver<Vec<f32>>,
    chunk: Vec<f32>,
    next: usize,
}

#[derive(Debug, PartialEq)]
enum Next {
    Play([f32; 2]),
    /// Not decoded yet.
    Wait,
    Over,
}

impl Samples {
    fn next(&mut self) -> Next {
        if self.next >= self.chunk.len() {
            match self.sound.try_recv() {
                Ok(chunk) => (self.chunk, self.next) = (chunk, 0),
                Err(TryRecvError::Empty) => return Next::Wait,
                Err(TryRecvError::Disconnected) => return Next::Over,
            }
        }
        self.next += 2;
        Next::Play([self.chunk[self.next - 2], self.chunk[self.next - 1]])
    }
}

/// Records from the microphone until dropped.
pub struct Recorder {
    samples: Arc<Mutex<Vec<i16>>>,
    error: Arc<Mutex<Option<String>>>,
    stop: Arc<AtomicBool>,
}

impl Recorder {
    pub fn start(ctx: &egui::Context) -> Self {
        let this = Self { samples: Arc::default(), error: Arc::default(), stop: Arc::default() };
        let (samples, error, stop, ctx) = (this.samples.clone(), this.error.clone(), this.stop.clone(), ctx.clone());
        // Opening a microphone takes a moment, which the window must not wait for.
        std::thread::spawn(move || {
            // Nothing plays while recording, so there is no echo to remove.
            let (_mic, sound) = match Mic::open(whatsapp_rust::async_channel::bounded(1).1) {
                Ok(open) => open,
                Err(e) => {
                    *error.lock().unwrap() = Some(e.to_string());
                    return ctx.request_repaint();
                }
            };
            while let Ok(frame) = sound.recv_blocking() {
                let mut samples = samples.lock().unwrap();
                if stop.load(Ordering::Relaxed) || samples.len() > LONGEST_NOTE {
                    break;
                }
                samples.extend(frame);
                ctx.request_repaint();
            }
        });
        this
    }

    pub fn seconds(&self) -> f64 {
        self.samples.lock().unwrap().len() as f64 / f64::from(media::VOICE_RATE)
    }

    /// How loud the last moments were, from 0 to 1, the newest last.
    pub fn levels(&self, count: usize) -> Vec<f32> {
        const PART: usize = media::VOICE_RATE as usize / 16;
        let samples = self.samples.lock().unwrap();
        // Whole parts from the start, so that the bars move on rather than flicker.
        let first = (samples.len() / PART).saturating_sub(count);
        let peak = |part: &[i16]| part.iter().map(|s| f32::from(s.unsigned_abs())).fold(0.0, f32::max) / 32768.0;
        samples.as_chunks::<PART>().0.iter().skip(first).map(|part| peak(part).sqrt()).collect()
    }

    pub fn samples(&self) -> Vec<i16> {
        self.samples.lock().unwrap().clone()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The length of a file and whether its colors are HDR, looked up in the background.
#[derive(Clone, Default)]
pub struct Info(Arc<Mutex<Option<Result<media::Probe, String>>>>);

impl Info {
    pub fn of(path: &Path, ctx: &egui::Context) -> Self {
        let this = Self::default();
        let (slot, path, ctx) = (this.0.clone(), path.to_owned(), ctx.clone());
        std::thread::spawn(move || {
            let found = media::probe(&path).map_err(|e| e.to_string()).and_then(|p| p.ok_or("This file is not a video".into()));
            *slot.lock().unwrap() = Some(found);
            ctx.request_repaint();
        });
        this
    }

    pub fn get(&self) -> Option<Result<media::Probe, String>> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_and_sound_of_a_clip_arrive_from_the_right_place() {
        let path = std::env::temp_dir().join(format!("messagers-player-{}.mp4", std::process::id()));
        // Turned on its side, as phones film, and brighter with every second.
        let ok = media::tool("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=black:s=320x180:d=4:r=10,geq=lum='16+50*floor(T)':cb=128:cr=128",
                "-f",
                "lavfi",
                "-i",
                "sine=d=4",
            ])
            .args(["-preset", "ultrafast"])
            .arg(&path)
            .status()
            .expect("these tests need FFmpeg");
        assert!(ok.success());
        let source = Source { path: path.clone(), video: true, hdr: false, start: 0.0, end: 3.0 };
        let (out, pictures) = mpsc::sync_channel(1000);
        pictures_of(&source, 2.0, &out, &egui::Context::default()).unwrap();
        drop(out);
        let pictures: Vec<_> = pictures.iter().collect();
        assert!((29..=31).contains(&pictures.len()), "one second at 30 a second, not {}", pictures.len());
        assert_eq!((pictures[0].0, pictures[0].1.resolution()), (2.0, [320, 180]));
        assert!((100..150).contains(&pictures[15].1[(9, 9)].r()), "the third second is mid-gray: {:?}", pictures[15].1[(9, 9)]);
        let (out, sound) = mpsc::sync_channel(1000);
        sound_of(&source, 2.0, &out).unwrap();
        drop(out);
        let samples: usize = sound.iter().map(|s| s.len()).sum();
        assert!((90_000..=96_000).contains(&samples), "{samples}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_clock_waits_for_sound_but_not_after_its_end() {
        let (out, sound) = mpsc::sync_channel(2);
        let mut samples = Samples { sound, chunk: vec![], next: 0 };
        assert_eq!(samples.next(), Next::Wait);
        out.send(vec![0.1, 0.2, 0.3, 0.4]).unwrap();
        assert_eq!([samples.next(), samples.next(), samples.next()], [Next::Play([0.1, 0.2]), Next::Play([0.3, 0.4]), Next::Wait]);
        drop(out);
        assert_eq!(samples.next(), Next::Over);
    }
}
