//! The sounds of messages and calls: the app's own, those of Windows, or any file.
use crate::av::{Hold, hold};
use crate::{media, settings};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

type Error = Box<dyn std::error::Error + Send + Sync>;

const APP: &str = "app:";
const WINDOWS: &str = "windows:";
pub const FILE: &str = "file:";
const RATE: u32 = 48_000;
/// Longer files are cut off here.
const LONGEST: &str = "30";

#[derive(Clone, Copy, PartialEq)]
pub enum Slot {
    Message,
    Ring,
    End,
}

impl Slot {
    pub fn default(self) -> String {
        self.own().swap_remove(0)
    }

    pub fn own(self) -> Vec<String> {
        let names = match self {
            Self::Message => ["Drop", "Chime", "Knock"],
            Self::Ring => ["Melody", "Pulse", "Bells"],
            Self::End => ["Falling", "Soft", "Click"],
        };
        names.map(|name| format!("{APP}{name}")).into()
    }

    /// Those of Windows' sounds that suit this and are on this PC.
    pub fn windows(self) -> Vec<String> {
        let names: Vec<String> = match self {
            Self::Message => [
                "Windows Notify Messaging",
                "Windows Notify System Generic",
                "Windows Notify Email",
                "Windows Notify Calendar",
                "Windows Notify",
                "Windows Message Nudge",
                "Windows Proximity Notification",
                "Windows Ding",
                "chimes",
                "chord",
                "notify",
            ]
            .map(String::from)
            .into(),
            Self::Ring => ["Ring", "Alarm"].iter().flat_map(|kind| (1..=10).map(move |i| format!("{kind}{i:02}"))).collect(),
            Self::End => {
                ["Windows Hardware Remove", "Windows Background", "Windows Default", "Windows Ding", "Speech Off", "Speech Sleep"].map(String::from).into()
            }
        };
        names.into_iter().filter(|name| windows_file(name).is_file()).map(|name| format!("{WINDOWS}{name}")).collect()
    }
}

fn windows_file(name: &str) -> PathBuf {
    let windows = std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into());
    Path::new(&windows).join("Media").join(format!("{name}.wav"))
}

/// What to call a sound on screen.
pub fn label(id: &str) -> String {
    if let Some(name) = id.strip_prefix(APP) {
        name.to_owned()
    } else if let Some(name) = id.strip_prefix(WINDOWS) {
        let name = name.strip_prefix("Windows ").unwrap_or(name);
        let mut letters = name.chars();
        let name: String = letters.next().into_iter().flat_map(char::to_uppercase).chain(letters).collect();
        // "Ring01" reads better as "Ring 1".
        match name.find(|c: char| c.is_ascii_digit()) {
            Some(at) => format!("{} {}", &name[..at], name[at..].trim_start_matches('0')),
            None => name,
        }
    } else if let Some(path) = id.strip_prefix(FILE) {
        Path::new(path).file_name().unwrap_or_default().to_string_lossy().into_owned()
    } else {
        "No sound".into()
    }
}

/// Mono samples.
#[derive(Debug)]
pub struct Clip {
    rate: u32,
    samples: Vec<f32>,
}

impl Clip {
    fn length(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / f64::from(self.rate))
    }
}

/// `None` for no sound.
pub fn load(id: &str) -> Result<Option<Clip>, Error> {
    let clip = if let Some(name) = id.strip_prefix(APP) {
        make(name).ok_or("This sound does not exist")?
    } else if let Some(name) = id.strip_prefix(WINDOWS) {
        let bytes = std::fs::read(windows_file(name))?;
        wav(&bytes).ok_or("Windows' sound has an unknown format")?
    } else if let Some(path) = id.strip_prefix(FILE) {
        any(Path::new(path))?
    } else {
        return Ok(None);
    };
    Ok(Some(clip))
}

/// The chosen sound, or the usual one if that is gone.
fn chosen(slot: Slot) -> Option<Clip> {
    let id = settings::get().sound(slot).clone();
    load(&id).unwrap_or_else(|e| {
        eprintln!("could not load the sound {id}: {e}");
        load(&slot.default()).ok().flatten()
    })
}

/// The app's own sounds are played notes, so they need no files.
fn make(name: &str) -> Option<Clip> {
    // Start in seconds, pitch in Hz, loudness, and how fast it fades.
    let (length, notes): (f32, &[(f32, f32, f32, f32)]) = match name {
        "Drop" => (0.5, &[(0.0, 659.3, 0.7, 0.05), (0.08, 987.8, 1.0, 0.08)]),
        "Chime" => (1.1, &[(0.0, 784.0, 0.8, 0.16), (0.13, 1174.7, 1.0, 0.2)]),
        "Knock" => (0.45, &[(0.0, 196.0, 1.0, 0.03), (0.14, 220.0, 0.9, 0.03)]),
        "Melody" => (
            2.8,
            &[
                (0.0, 587.3, 0.9, 0.16),
                (0.2, 784.0, 0.9, 0.16),
                (0.4, 987.8, 1.0, 0.16),
                (0.8, 784.0, 0.9, 0.16),
                (1.0, 987.8, 1.0, 0.16),
                (1.2, 1174.7, 1.0, 0.24),
            ],
        ),
        "Pulse" => (
            2.4,
            &[(0.0, 523.3, 1.0, 0.1), (0.0, 659.3, 0.7, 0.1), (0.25, 523.3, 1.0, 0.1), (0.25, 659.3, 0.7, 0.1), (0.5, 523.3, 1.0, 0.2), (0.5, 784.0, 0.7, 0.2)],
        ),
        "Bells" => (3.2, &[(0.0, 880.0, 1.0, 0.4), (0.35, 1108.7, 0.9, 0.4), (0.7, 1318.5, 0.9, 0.5)]),
        "Falling" => (0.8, &[(0.0, 493.9, 0.9, 0.09), (0.18, 370.0, 1.0, 0.12)]),
        "Soft" => (0.8, &[(0.0, 329.6, 1.0, 0.14)]),
        "Click" => (0.15, &[(0.0, 740.0, 1.0, 0.015)]),
        _ => return None,
    };
    let mut samples = vec![0.0; (length * RATE as f32) as usize];
    for &(start, hz, loud, fade) in notes {
        for (i, sample) in samples[(start * RATE as f32) as usize..].iter_mut().enumerate() {
            let t = i as f32 / RATE as f32;
            let wave = |times: f32| (t * hz * times * std::f32::consts::TAU).sin();
            // An abrupt start would click.
            *sample += loud * (t / 0.004).min(1.0) * (-t / fade).exp() * (wave(1.0) + 0.25 * wave(2.0) * (-t / fade).exp());
        }
    }
    let peak = samples.iter().fold(0.0, |a: f32, b| a.max(b.abs()));
    let (count, end) = (samples.len(), RATE as usize / 50);
    for (i, sample) in samples.iter_mut().enumerate() {
        *sample *= 0.3 / peak * ((count - i) as f32 / end as f32).min(1.0);
    }
    Some(Clip { rate: RATE, samples })
}

/// Reads the plain 16-bit files that Windows comes with.
fn wav(bytes: &[u8]) -> Option<Clip> {
    let short = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let long = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let (mut at, mut format) = (12, None);
    loop {
        let size = long(at + 4)? as usize;
        let body = at + 8;
        match bytes.get(at..at + 4)? {
            b"fmt " => {
                // Kind 1 is plain samples. 0xFFFE says the same in a longer way.
                let plain = matches!(short(body)?, 1 | 0xFFFE) && short(body + 14)? == 16;
                format = Some((short(body + 2)?, long(body + 4)?)).filter(|(channels, rate)| plain && *channels > 0 && (8_000..=192_000).contains(rate));
                format?;
            }
            b"data" => {
                let (channels, rate) = format?;
                let data = &bytes[body..body.saturating_add(size).min(bytes.len())];
                let value = |s: &[u8]| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0;
                let samples = data.chunks_exact(2 * usize::from(channels)).map(|f| f.chunks_exact(2).map(value).sum::<f32>() / f32::from(channels));
                return Some(Clip { rate, samples: samples.collect() }).filter(|clip| !clip.samples.is_empty());
            }
            _ => {}
        }
        // Parts begin at even places.
        at = body.checked_add(size)?.checked_add(size % 2)?;
    }
}

fn any(path: &Path) -> Result<Clip, Error> {
    let mut command = media::tool("ffmpeg");
    command.args(["-v", "error", "-t", LONGEST]);
    media::input(&mut command, path);
    let out = command.args(["-vn", "-ac", "1", "-ar", &RATE.to_string(), "-f", "s16le", "pipe:1"]).stderr(Stdio::null()).output().map_err(media::missing)?;
    let samples: Vec<f32> = out.stdout.chunks_exact(2).map(|s| f32::from(i16::from_le_bytes([s[0], s[1]])) / 32768.0).collect();
    if samples.is_empty() { Err("There is no sound in this file.".into()) } else { Ok(Clip { rate: RATE, samples }) }
}

fn start(clip: Clip, again: bool) -> Result<Hold, Error> {
    hold(move || {
        let device = cpal::default_host().default_output_device().ok_or("No speakers found")?;
        let channels = device.default_output_config()?.channels();
        // Windows converts from this rate to the device's own.
        let config = cpal::StreamConfig { channels, sample_rate: clip.rate, buffer_size: cpal::BufferSize::Default };
        // A short sound needs a pause before it repeats.
        let round = clip.samples.len().max(if again { clip.rate as usize * 2 } else { 0 });
        let mut at = 0;
        let stream = device.build_output_stream::<f32, _, _>(
            config,
            move |data, _| {
                for out in data.chunks_exact_mut(usize::from(channels)) {
                    out.fill(clip.samples.get(at).copied().unwrap_or(0.0));
                    at += 1;
                    if again && at == round {
                        at = 0;
                    }
                }
            },
            |e| eprintln!("sound: {e}"),
            None,
        )?;
        stream.play()?;
        Ok(stream)
    })
}

/// Longer than the sound, since the speakers run a little behind.
fn wait(clip: &Clip) -> Duration {
    clip.length() + Duration::from_millis(300)
}

/// Plays the chosen sound once.
pub fn play(slot: Slot) {
    std::thread::spawn(move || {
        let Some(clip) = chosen(slot) else { return };
        let long = wait(&clip);
        match start(clip, false) {
            Ok(_playing) => std::thread::sleep(long),
            Err(e) => eprintln!("could not play a sound: {e}"),
        }
    });
}

/// Rings until dropped.
pub struct Ringing(#[allow(dead_code)] Option<Hold>);

pub fn ring() -> Result<Ringing, Error> {
    Ok(Ringing(chosen(Slot::Ring).map(|clip| start(clip, true)).transpose()?))
}

/// Plays a sound once, in place of the one being tried before. Returns when it is over.
pub fn preview(id: &str) -> Result<(), Error> {
    static LAST: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);
    let (keep, replaced) = mpsc::channel();
    *LAST.lock().unwrap() = Some(keep);
    let Some(clip) = load(id)? else { return Ok(()) };
    let long = wait(&clip);
    let _playing = start(clip, false)?;
    let _ = replaced.recv_timeout(long);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_offered_sound_can_be_played() {
        for slot in [Slot::Message, Slot::Ring, Slot::End] {
            for id in slot.own().into_iter().chain(slot.windows()) {
                let clip = load(&id).unwrap().unwrap();
                let peak = clip.samples.iter().fold(0.0, |a: f32, b| a.max(b.abs()));
                assert!(peak > 0.01 && peak <= 1.0, "{id}: {peak}");
                let longest = if slot == Slot::Ring { 60.0 } else { 5.0 };
                assert!((0.1..longest).contains(&clip.length().as_secs_f64()), "{id}: {:?}", clip.length());
                if id.starts_with(APP) {
                    assert!(clip.samples[0].abs() < 0.01 && clip.samples.last().unwrap().abs() < 0.01, "{id} clicks");
                }
            }
        }
        assert!(load("").unwrap().is_none());
        assert_eq!((label("windows:Ring01"), label("windows:Windows Ding"), label("windows:chimes")), ("Ring 1".into(), "Ding".into(), "Chimes".into()));
    }

    #[test]
    fn damaged_files_are_refused() {
        let mut file = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\0\0\0\x04\0\x10\0data\x04\0\0\0\0\x40\0\0".to_vec();
        assert_eq!(wav(&file).unwrap().samples, [0.25]);
        for end in 0..file.len() - 4 {
            assert!(wav(&file[..end]).is_none(), "{end}");
        }
        file[16..20].fill(0xFF);
        assert!(wav(&file).is_none());
    }
}
