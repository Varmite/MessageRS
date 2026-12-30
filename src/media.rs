//! Pictures and videos: converting files to what WhatsApp accepts, and showing them.
use eframe::egui;
use image::{DynamicImage, ImageDecoder, ImageReader, imageops::FilterType};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use whatsapp_rust::prelude::*;
use whatsapp_rust::serde_json::Value;

type Error = Box<dyn std::error::Error + Send + Sync>;

pub const IMAGES: &[&str] = &["jpg", "jpeg", "jfif", "png", "webp", "bmp", "tif", "tiff", "heic", "heif", "avif"];
pub const VIDEOS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "ogv", "vob", "gif"];
/// Voice notes are recorded at this rate, in mono.
pub const VOICE_RATE: u32 = 16_000;
/// Long side of a picture as shown between the messages: twice the size there, for high-density displays.
const SMALL: u32 = 660;
/// Long side of a picture that fills the window.
const LARGE: u32 = 2560;
/// Bigger videos risk being refused by the server or by older phones.
const VIDEO_BYTES: f64 = 64e6;
const AUDIO_RATE: f64 = 128e3;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Image,
    Video,
    Sticker,
    /// Voice notes and other sound.
    Sound,
}

/// How to send a photo or video.
#[derive(Clone, Copy, Default)]
pub struct Format {
    pub hd: bool,
    /// The part of a video to keep, in seconds.
    pub trim: Option<[f64; 2]>,
}

impl Format {
    /// Long side in pixels.
    fn side(self, video: bool) -> u32 {
        match (video, self.hd) {
            (false, false) => 1600,
            (false, true) => 4096,
            (true, false) => 848,
            (true, true) => 1920,
        }
    }
}

/// What the interface needs to draw a media message.
pub struct Media {
    pub kind: Kind,
    /// Name inside the media folder: the content's hash, never anything the sender chose.
    pub file: String,
    pub thumb: Vec<u8>,
    pub size: [u32; 2],
    pub seconds: u32,
    pub caption: String,
    /// Loudness over time of a voice note, from 0 to 100.
    pub waveform: Vec<u8>,
}

impl Media {
    pub fn of(message: &wa::Message) -> Option<Self> {
        if message.is_view_once() {
            return None;
        }
        let m = message.get_base_message();
        let name = |hash: &Option<Vec<u8>>, ext: &str| {
            let hash = hash.as_ref().filter(|h| h.len() == 32)?;
            Some(format!("{}.{ext}", hex(hash)))
        };
        let caption = message.get_caption().unwrap_or_default().to_owned();
        if let Some(i) = m.image_message.as_option() {
            Some(Self {
                kind: Kind::Image,
                file: name(&i.file_sha256, "jpg")?,
                thumb: i.jpeg_thumbnail.clone().unwrap_or_default(),
                size: [i.width.unwrap_or(0), i.height.unwrap_or(0)],
                seconds: 0,
                caption,
                waveform: vec![],
            })
        } else if let Some(v) = m.video_message.as_option() {
            Some(Self {
                kind: Kind::Video,
                file: name(&v.file_sha256, "mp4")?,
                thumb: v.jpeg_thumbnail.clone().unwrap_or_default(),
                size: [v.width.unwrap_or(0), v.height.unwrap_or(0)],
                seconds: v.seconds.unwrap_or(0),
                caption,
                waveform: vec![],
            })
        } else if let Some(a) = m.audio_message.as_option() {
            let ext = match a.mimetype.as_deref().unwrap_or_default() {
                t if t.starts_with("audio/mpeg") => "mp3",
                t if t.starts_with("audio/mp4") || t.starts_with("audio/aac") => "m4a",
                _ => "ogg",
            };
            Some(Self {
                kind: Kind::Sound,
                file: name(&a.file_sha256, ext)?,
                thumb: vec![],
                size: [0, 0],
                seconds: a.seconds.unwrap_or(0),
                caption,
                waveform: a.waveform.clone().unwrap_or_default(),
            })
        } else {
            let s = m.sticker_message.as_option()?;
            Some(Self {
                kind: Kind::Sticker,
                file: name(&s.file_sha256, "webp")?,
                thumb: s.png_thumbnail.clone().unwrap_or_default(),
                size: [1, 1],
                seconds: 0,
                caption,
                waveform: vec![],
            })
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn is_video(path: &Path) -> bool {
    has_ext(path, VIDEOS)
}

pub fn has_ext(path: &Path, list: &[&str]) -> bool {
    path.extension().is_some_and(|e| list.contains(&e.to_string_lossy().to_lowercase().as_str()))
}

/// The still picture kept next to a video.
pub fn poster(video: &Path) -> PathBuf {
    video.with_extension("mp4.jpg")
}

pub fn tool(name: &str) -> Command {
    let mut command = Command::new(crate::ffmpeg::find(name).unwrap_or_else(|| name.into()));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command.stdin(Stdio::null());
    command
}

pub fn missing(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound { "This needs FFmpeg. You can install it in Settings.".into() } else { e.into() }
}

/// Reads one local file only: a playlist must not make FFmpeg open other addresses.
pub fn input(command: &mut Command, path: &Path) {
    let mut file = std::ffi::OsString::from("file:");
    file.push(path);
    command.args(["-protocol_whitelist", "file", "-i"]).arg(file);
}

#[derive(Clone)]
pub struct Probe {
    size: [u32; 2],
    pub seconds: Option<f64>,
    pub hdr: bool,
}

/// `None` when the file has no moving or still picture in it.
pub fn probe(path: &Path) -> Result<Option<Probe>, Error> {
    let mut command = tool("ffprobe");
    command.args(["-v", "error", "-of", "json", "-show_entries"]);
    command.arg("stream=codec_type,width,height,color_transfer:stream_disposition=attached_pic:format=duration");
    input(&mut command, path);
    let out = command.output().map_err(missing)?;
    let json: Value = whatsapp_rust::serde_json::from_slice(&out.stdout).unwrap_or_default();
    let streams = json["streams"].as_array().cloned().unwrap_or_default();
    let Some(video) = streams.iter().find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1) else {
        return Ok(None);
    };
    Ok(Some(Probe {
        size: ["width", "height"].map(|k| video[k].as_u64().unwrap_or(0) as u32),
        seconds: json["format"]["duration"].as_str().and_then(|d| d.parse().ok()),
        hdr: matches!(video["color_transfer"].as_str(), Some("smpte2084" | "arib-std-b67")),
    }))
}

/// Runs FFmpeg. `progress` gets the seconds done so far and returns false to stop.
fn ffmpeg(mut command: Command, progress: &dyn Fn(f64) -> bool) -> Result<(), Error> {
    let mut child = command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(missing)?;
    let mut errors = child.stderr.take().expect("stderr is piped");
    // Read on its own thread, so that a chatty failure cannot fill the pipe and block.
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = errors.read_to_end(&mut text);
        String::from_utf8_lossy(&text).into_owned()
    });
    for line in BufReader::new(child.stdout.take().expect("stdout is piped")).lines() {
        let Ok(line) = line else { break };
        let done = line.strip_prefix("out_time_us=").and_then(|us| us.parse::<f64>().ok());
        if done.is_some_and(|us| !progress(us / 1e6)) {
            child.kill()?;
            child.wait()?;
            return Err("Canceled".into());
        }
    }
    if child.wait()?.success() {
        return Ok(());
    }
    let errors = errors.join().unwrap_or_default();
    eprintln!("ffmpeg failed: {errors}");
    Err(format!("FFmpeg could not convert this file. {}", errors.lines().last().unwrap_or_default()).into())
}

/// FFmpeg filters that make any picture upright, square-pixeled and at most `side` long, with even sides as H.264 needs.
pub fn fit(side: u32, hdr: bool) -> String {
    // Phones record HDR, which looks washed out unless its brightness is mapped down.
    let tone = if hdr { "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv," } else { "" };
    let fit = format!("min(1,{side}/max(iw*sar,ih))");
    format!("{tone}scale=w='max(2,trunc(iw*sar*{fit}/2)*2)':h='max(2,trunc(ih*{fit}/2)*2)',setsar=1")
}

fn convert(from: &Path, to: &Path, info: &Probe, format: Format, progress: &dyn Fn(f64) -> bool) -> Result<(), Error> {
    let mut rate = if format.hd { 6e6 } else { 1.5e6 };
    if let Some(seconds) = format.trim.map(|[a, b]| b - a).or(info.seconds).filter(|s| *s > 0.0) {
        rate = f64::min(rate, VIDEO_BYTES * 8.0 * 0.94 / seconds - AUDIO_RATE);
        if rate < 200e3 {
            let minutes = VIDEO_BYTES * 8.0 * 0.94 / (200e3 + AUDIO_RATE) / 60.0;
            return Err(format!("This video is too long to send. Trim it to under {minutes:.0} minutes.").into());
        }
    }
    let filter = format!("{},format=yuv420p", fit(format.side(true), info.hdr));
    let mut command = tool("ffmpeg");
    command.args(["-v", "error", "-y"]);
    if let Some([start, end]) = format.trim {
        command.args(["-ss", &format!("{start:.3}"), "-t", &format!("{:.3}", end - start)]);
    }
    input(&mut command, from);
    command.args(["-map", "0:V:0", "-map", "0:a:0?", "-map_metadata", "-1", "-map_chapters", "-1", "-vf", &filter, "-fpsmax", "30"]);
    command.args(["-c:v", "libx264", "-profile:v", "main", "-preset", "veryfast", "-crf", "23"]);
    command.args(["-maxrate", &format!("{rate:.0}"), "-bufsize", &format!("{:.0}", rate * 2.0)]);
    command.args(["-c:a", "aac", "-b:a", &format!("{AUDIO_RATE:.0}"), "-ac", "2", "-ar", "48000"]);
    command.args(["-movflags", "+faststart", "-progress", "pipe:1", "-f", "mp4"]).arg(to);
    ffmpeg(command, progress)?;
    if std::fs::metadata(to)?.len() as f64 > VIDEO_BYTES {
        return Err("This video is too large to send, even converted. Trim it first.".into());
    }
    Ok(())
}

/// One frame of any picture or video FFmpeg can read.
fn frame(from: &Path, at: f64) -> Result<DynamicImage, Error> {
    let mut command = tool("ffmpeg");
    command.args(["-v", "error", "-ss", &format!("{at:.2}")]);
    input(&mut command, from);
    command.args(["-map", "0:V:0", "-frames:v", "1", "-f", "image2pipe", "-c:v", "png", "pipe:1"]);
    let out = command.output().map_err(missing)?;
    if out.stdout.is_empty() {
        eprintln!("ffmpeg failed: {}", String::from_utf8_lossy(&out.stderr));
        return Err("This picture could not be read".into());
    }
    decode(&out.stdout)
}

/// Decodes and turns the picture upright.
fn decode(bytes: &[u8]) -> Result<DynamicImage, Error> {
    let mut decoder = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn jpeg(image: &DynamicImage, side: u32, quality: u8) -> Result<(Vec<u8>, [u32; 2]), Error> {
    let small = if image.width().max(image.height()) > side { image.resize(side, side, FilterType::Triangle) } else { image.clone() };
    // JPEG has no transparency: put the picture on white.
    let mut rgb = small.to_rgba8();
    for p in rgb.pixels_mut() {
        let a = u32::from(p[3]);
        for c in 0..3 {
            p[c] = ((u32::from(p[c]) * a + 255 * (255 - a)) / 255) as u8;
        }
    }
    let rgb = DynamicImage::from(rgb).to_rgb8();
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
    Ok((out, [rgb.width(), rgb.height()]))
}

/// The middle of a picture, as a square of the size WhatsApp uses for profiles.
pub fn profile_photo(path: &Path) -> Result<Vec<u8>, Error> {
    let image = still(path)?;
    let side = image.width().min(image.height());
    let square = image.crop_imm((image.width() - side) / 2, (image.height() - side) / 2, side, side);
    Ok(jpeg(&square, 640, 90)?.0)
}

/// These bytes if they are a JPEG already, else the picture as one.
pub fn as_jpeg(bytes: Vec<u8>) -> Result<Vec<u8>, Error> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) { Ok(bytes) } else { Ok(jpeg(&decode(&bytes)?, u32::MAX, 95)?.0) }
}

/// Saves the poster of a video that is already in the media folder.
pub fn make_poster(video: &Path, seconds: f64) -> Result<DynamicImage, Error> {
    // The sound can outlast the picture, which leaves no frame at that time.
    let image = frame(video, f64::min(1.0, seconds / 2.0)).or_else(|_| frame(video, 0.0))?;
    std::fs::write(poster(video), jpeg(&image, 640, 80)?.0)?;
    Ok(image)
}

/// A picture file, or the first picture of a video.
pub fn still(path: &Path) -> Result<DynamicImage, Error> {
    if is_video(path) {
        return frame(path, 0.0);
    }
    // FFmpeg covers what the image library lacks, such as an iPhone's HEIC.
    decode(&std::fs::read(path)?).or_else(|_| frame(path, 0.0))
}

fn partial(folder: &Path, ext: &str) -> PathBuf {
    folder.join(format!("partial-{:?}.{ext}", std::thread::current().id()).replace(['(', ')'], ""))
}

/// How the files of pasted pictures start.
pub const PASTED: &str = "partial-pasted-";

/// Keeps a pasted picture until it is sent. Cleared at the next start, like every partial file.
pub fn save_pasted(picture: &egui::ColorImage, folder: &Path) -> Result<PathBuf, Error> {
    let stamp = std::time::UNIX_EPOCH.elapsed()?.as_nanos();
    let path = folder.join(format!("{PASTED}{stamp}.png"));
    let bytes: Vec<u8> = picture.pixels().iter().flat_map(|p| p.to_srgba_unmultiplied()).collect();
    let [width, height] = picture.resolution().map(|side| side as u32);
    image::save_buffer(&path, &bytes, width, height, image::ColorType::Rgba8)?;
    Ok(path)
}

/// The 64 loudness values WhatsApp draws a voice note with.
fn waveform(samples: &[i16]) -> Vec<u8> {
    let loud: Vec<f64> = (0..64)
        .map(|i| {
            let part = &samples[i * samples.len() / 64..(i + 1) * samples.len() / 64];
            (part.iter().map(|s| f64::from(*s).powi(2)).sum::<f64>() / part.len().max(1) as f64).sqrt()
        })
        .collect();
    let peak = loud.iter().copied().fold(1.0, f64::max);
    loud.iter().map(|l| (l / peak * 100.0) as u8).collect()
}

/// Turns a recording into a voice note in the media folder, as a message that only lacks its upload.
pub fn prepare_voice(samples: &[i16], folder: &Path) -> Result<wa::Message, Error> {
    let (raw, partial) = (partial(folder, "raw"), partial(folder, "ogg"));
    let result = (|| {
        std::fs::write(&raw, samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>())?;
        let mut command = tool("ffmpeg");
        command.args(["-v", "error", "-y", "-f", "s16le", "-ar", &VOICE_RATE.to_string(), "-ac", "1"]);
        input(&mut command, &raw);
        command.args(["-c:a", "libopus", "-b:a", "32k", "-application", "voip", "-f", "ogg"]).arg(&partial);
        ffmpeg(command, &|_| true)?;
        let bytes = std::fs::read(&partial)?;
        let hash = Sha256::digest(&bytes).to_vec();
        std::fs::rename(&partial, folder.join(format!("{}.ogg", hex(&hash))))?;
        let mut proto = wa::message::AudioMessage::default();
        proto.mimetype = Some("audio/ogg; codecs=opus".into());
        proto.ptt = Some(true);
        proto.seconds = Some((samples.len() as f64 / f64::from(VOICE_RATE)).round().max(1.0) as u32);
        proto.waveform = Some(waveform(samples));
        proto.file_length = Some(bytes.len() as u64);
        proto.file_sha256 = Some(hash);
        let mut message = wa::Message::default();
        message.audio_message = Some(proto).into();
        Ok(message)
    })();
    for file in [raw, partial] {
        let _ = std::fs::remove_file(file);
    }
    result
}

/// Converts a file into the media folder and describes it as a message that only lacks its upload.
pub fn prepare(from: &Path, format: Format, caption: &str, folder: &Path, progress: &dyn Fn(f32) -> bool) -> Result<wa::Message, Error> {
    let caption = Some(caption.to_owned()).filter(|c| !c.is_empty());
    let mut message = wa::Message::default();
    if has_ext(from, IMAGES) {
        let image = still(from)?;
        let (bytes, [width, height]) = jpeg(&image, format.side(false), if format.hd { 90 } else { 85 })?;
        let hash = Sha256::digest(&bytes).to_vec();
        std::fs::write(folder.join(format!("{}.jpg", hex(&hash))), &bytes)?;
        let mut proto = wa::message::ImageMessage::default();
        proto.mimetype = Some("image/jpeg".into());
        proto.caption = caption;
        proto.file_sha256 = Some(hash);
        proto.file_length = Some(bytes.len() as u64);
        (proto.width, proto.height) = (Some(width), Some(height));
        proto.jpeg_thumbnail = Some(jpeg(&image, 100, 60)?.0);
        message.image_message = Some(proto).into();
        return Ok(message);
    }
    let info = probe(from)?.ok_or("This file is not a photo or video")?;
    let total = format.trim.map(|[a, b]| b - a).or(info.seconds).unwrap_or(0.0);
    let partial = partial(folder, "mp4");
    let result = convert(from, &partial, &info, format, &|done| progress(if total > 0.0 { (done / total).clamp(0.0, 1.0) as f32 } else { 0.0 }));
    let result = result.and_then(|()| {
        let hash = Sha256::digest(std::fs::read(&partial)?).to_vec();
        let file = folder.join(format!("{}.mp4", hex(&hash)));
        std::fs::rename(&partial, &file)?;
        let made = probe(&file)?.ok_or("The converted video is empty")?;
        let seconds = made.seconds.unwrap_or(total);
        let image = make_poster(&file, seconds)?;
        let mut proto = wa::message::VideoMessage::default();
        proto.mimetype = Some("video/mp4".into());
        proto.caption = caption;
        proto.file_length = Some(std::fs::metadata(&file)?.len());
        proto.file_sha256 = Some(hash);
        (proto.width, proto.height) = (Some(made.size[0]), Some(made.size[1]));
        proto.seconds = Some(seconds.round().max(1.0) as u32);
        proto.jpeg_thumbnail = Some(jpeg(&image, 100, 60)?.0);
        proto.gif_playback = has_ext(from, &["gif"]).then_some(true);
        message.video_message = Some(proto).into();
        Ok(message)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result
}

/// `None` until decoded, with the frame it was last drawn in.
type Loaded = (Option<egui::TextureHandle>, u64);

/// Pictures on the graphics card, decoded in the background.
#[derive(Clone)]
pub struct Textures {
    map: Arc<Mutex<HashMap<String, Loaded>>>,
    ctx: egui::Context,
    rt: tokio::runtime::Handle,
}

impl Textures {
    /// Bytes of pictures to keep, enough to go back and forth between chats without loading anything twice.
    const KEEP: usize = 64 << 20;

    pub fn new(ctx: egui::Context, rt: tokio::runtime::Handle) -> Self {
        Self { map: Arc::default(), ctx, rt }
    }

    /// `None` while loading, and for good when the picture is broken.
    fn load(&self, key: &str, side: u32, read: impl FnOnce() -> Result<DynamicImage, Error> + Send + 'static) -> Option<egui::TextureHandle> {
        let now = self.ctx.cumulative_frame_nr();
        let mut map = self.map.lock().unwrap();
        if let Some((known, used)) = map.get_mut(key) {
            *used = now;
            return known.clone();
        }
        map.insert(key.to_owned(), (None, now));
        // Old graphics cards have a low limit.
        let side = side.min(self.ctx.input(|i| i.max_texture_side) as u32);
        let (this, key) = (self.clone(), key.to_owned());
        self.rt.spawn_blocking(move || {
            let Ok(image) = read() else { return };
            let image = if image.width().max(image.height()) > side { image.resize(side, side, FilterType::Triangle) } else { image };
            let size = [image.width() as usize, image.height() as usize];
            let pixels = egui::ColorImage::from_rgba_unmultiplied(size, &image.to_rgba8());
            let texture = this.ctx.load_texture(&key, pixels, egui::TextureOptions::LINEAR);
            // Dropped if it was forgotten meanwhile.
            if let Some(slot) = this.map.lock().unwrap().get_mut(&key) {
                slot.0 = Some(texture);
            }
            this.ctx.request_repaint();
        });
        None
    }

    pub fn bytes(&self, key: &str, bytes: impl FnOnce() -> Vec<u8>) -> Option<egui::TextureHandle> {
        let known = self.map.lock().unwrap().contains_key(key);
        let bytes = if known { vec![] } else { bytes() };
        self.load(key, SMALL, move || decode(&bytes))
    }

    pub fn file(&self, path: &Path) -> Option<egui::TextureHandle> {
        let owned = path.to_owned();
        self.load(&path.to_string_lossy(), SMALL, move || still(&owned))
    }

    /// Sharp enough to fill the window.
    pub fn large(&self, path: &Path) -> Option<egui::TextureHandle> {
        let owned = path.to_owned();
        self.load(&format!("large {}", path.display()), LARGE, move || still(&owned))
    }

    pub fn forget(&self, drop: impl Fn(&str) -> bool) {
        self.map.lock().unwrap().retain(|key, _| !drop(key));
    }

    /// Drops what was not drawn for the longest time.
    pub fn tidy(&self) {
        let mut map = self.map.lock().unwrap();
        let sizes = map.values().map(|(picture, used)| (*used, picture.as_ref().map_or(0, |p| p.byte_size())));
        // What is on screen stays, however large.
        if let Some(oldest) = oldest_kept(sizes.collect(), Self::KEEP) {
            let oldest = oldest.min(self.ctx.cumulative_frame_nr().saturating_sub(1));
            map.retain(|_, (_, used)| *used >= oldest);
        }
    }
}

/// When more than `most` bytes are in use, since when a picture must have been used to stay. `pictures` are (last use, bytes).
fn oldest_kept(mut pictures: Vec<(u64, usize)>, most: usize) -> Option<u64> {
    if pictures.iter().map(|(_, bytes)| bytes).sum::<usize>() <= most {
        return None;
    }
    pictures.sort_unstable_by(|a, b| b.cmp(a));
    let mut total = 0;
    // Some room to spare, so that this does not happen again with the next picture.
    let first_out = pictures.into_iter().find(|(_, bytes)| {
        total += bytes;
        total > most / 4 * 3
    });
    first_out.map(|(used, _)| used + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_photos_are_square_jpegs() {
        let path = std::env::temp_dir().join(format!("messagers-profile-{}.png", std::process::id()));
        // Red on both sides of a blue middle.
        let picture = image::RgbImage::from_fn(900, 300, |x, _| if (300..600).contains(&x) { image::Rgb([0, 0, 255]) } else { image::Rgb([255, 0, 0]) });
        picture.save(&path).unwrap();
        let photo = profile_photo(&path).unwrap();
        let jpeg = as_jpeg(std::fs::read(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        let square = decode(&photo).unwrap().to_rgb8();
        assert_eq!(square.dimensions(), (300, 300));
        assert!(square.pixels().all(|p| p[2] > 200 && p[0] < 60), "only the middle is left");
        assert!(jpeg.starts_with(&[0xFF, 0xD8, 0xFF]) && as_jpeg(jpeg.clone()).unwrap() == jpeg);
    }

    const SD: Format = Format { hd: false, trim: None };
    const HD: Format = Format { hd: true, trim: None };

    #[test]
    fn the_pictures_used_last_stay() {
        assert_eq!(oldest_kept(vec![(1, 40), (2, 60)], 100), None);
        assert_eq!(oldest_kept(vec![(3, 40), (1, 40), (2, 30)], 100), Some(2));
        assert_eq!(oldest_kept(vec![(5, 500)], 100), Some(6));
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("messagers-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(dir.join("out")).unwrap();
        dir
    }

    /// Makes a file with FFmpeg's own test pictures and tones.
    fn sample(dir: &Path, name: &str, args: &str) -> PathBuf {
        let path = dir.join(name);
        let ok = tool("ffmpeg").args(["-v", "error", "-y"]).args(args.split(' ')).arg(&path).status().expect("these tests need FFmpeg").success();
        assert!(ok, "could not make {name}");
        path
    }

    fn streams(path: &Path) -> Vec<String> {
        let out = tool("ffprobe").args(["-v", "error", "-show_entries", "stream=codec_name,pix_fmt", "-of", "csv=p=0"]).arg(path).output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().map(|l| l.trim_end_matches(',').to_owned()).collect()
    }

    #[test]
    fn any_video_becomes_h264_aac_mp4() {
        let dir = folder("video");
        let tone = "-f lavfi -i sine=d=2";
        let cases = [
            ("vp9 opus.webm", format!("-f lavfi -i testsrc2=d=2:s=640x360:r=60 {tone} -c:v libvpx-vp9 -deadline realtime -c:a libopus"), [640, 360], true),
            ("odd-size.avi", format!("-f lavfi -i testsrc2=d=2:s=321x241 {tone} -c:v ffv1 -c:a pcm_s16le"), [320, 240], true),
            ("big-hevc.mkv", format!("-f lavfi -i testsrc2=d=1:s=1920x1080 {tone} -c:v libx265 -preset ultrafast -x265-params log-level=none -pix_fmt yuv420p10le -c:a flac"), [1920, 1080], true),
            ("hdr.mov", "-f lavfi -i testsrc2=d=1:s=640x360 -vf setparams=color_trc=arib-std-b67:color_primaries=bt2020:colorspace=bt2020nc:range=tv -c:v libx265 -preset ultrafast -x265-params log-level=none:transfer=arib-std-b67:colorprim=bt2020:colormatrix=bt2020nc -pix_fmt yuv420p10le".into(), [640, 360], false),
            ("wide-pixels.mpg", format!("-f lavfi -i testsrc2=d=2:s=720x576:r=25 {tone} -vf setsar=16/11 -c:v mpeg2video -c:a mp2"), [1024, 576], true),
            ("silent.gif", "-f lavfi -i testsrc2=d=1:s=200x100:r=10".into(), [200, 100], false),
        ];
        std::thread::scope(|s| {
            for (name, args, size, sound) in &cases {
                let dir = &dir;
                s.spawn(move || {
                    let message = prepare(&sample(dir, name, args), HD, "hello", &dir.join("out"), &|_| true).unwrap_or_else(|e| panic!("{name}: {e}"));
                    let media = Media::of(&message).unwrap();
                    assert_eq!((media.kind, media.size, media.caption.as_str()), (Kind::Video, *size, "hello"), "{name}");
                    assert!((1..=2).contains(&media.seconds), "{name}");
                    let file = dir.join("out").join(&media.file);
                    let mut want = vec!["h264,yuv420p"];
                    want.extend(sound.then_some("aac"));
                    assert_eq!(streams(&file), want, "{name}");
                    // The index has to come first for playback to start before the download ends.
                    let bytes = std::fs::read(&file).unwrap();
                    let find = |tag: &[u8]| bytes.windows(4).position(|w| w == tag).unwrap();
                    assert!(find(b"moov") < find(b"mdat"), "{name}");
                    assert!(decode(&media.thumb).is_ok() && poster(&file).exists(), "{name}");
                    assert_eq!(message.video_message.gif_playback, name.ends_with("gif").then_some(true));
                });
            }
        });
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn photos_become_upright_flat_jpegs() {
        let dir = folder("photo");
        let clear = dir.join("clear.PNG");
        image::RgbaImage::from_pixel(2000, 1000, image::Rgba([255, 0, 0, 0])).save_with_format(&clear, image::ImageFormat::Png).unwrap();
        // A sideways photo: the same JPEG with an EXIF block saying "rotate 90°".
        let mut plain = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut plain).encode_image(&image::RgbImage::new(40, 20)).unwrap();
        let exif = b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let sideways = dir.join("sideways.jpg");
        std::fs::write(&sideways, [&plain[..2], exif, &plain[2..]].concat()).unwrap();
        let avif = sample(&dir, "still.avif", "-f lavfi -i testsrc2=s=320x200:d=1 -frames:v 1 -c:v libaom-av1 -cpu-used 8");
        for (path, size) in [(&clear, [1600, 800]), (&sideways, [20, 40]), (&avif, [320, 200])] {
            let media = Media::of(&prepare(path, SD, "", &dir.join("out"), &|_| true).unwrap()).unwrap();
            assert_eq!((media.kind, media.size), (Kind::Image, size), "{path:?}");
            let bytes = std::fs::read(dir.join("out").join(&media.file)).unwrap();
            assert!(!bytes.windows(4).any(|w| w == b"Exif"), "metadata must not be sent");
            if path == &clear {
                assert_eq!(decode(&bytes).unwrap().to_rgb8()[(5, 5)].0, [255, 255, 255]);
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pasted_picture_can_be_sent() {
        let dir = folder("pasted");
        let picture = egui::ColorImage::filled([300, 200], egui::Color32::from_rgb(200, 40, 40));
        let path = save_pasted(&picture, &dir).unwrap();
        let media = Media::of(&prepare(&path, SD, "", &dir.join("out"), &|_| true).unwrap()).unwrap();
        assert_eq!((media.kind, media.size), (Kind::Image, [300, 200]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn trims_and_shrinks() {
        let dir = folder("trim");
        // One brightness per second tells which part was kept.
        let clip = sample(
            &dir,
            "clip.mp4",
            "-f lavfi -i color=black:s=1280x720:d=6:r=10,geq=lum='16+30*floor(T)':cb=128:cr=128 -f lavfi -i sine=d=6 -preset ultrafast",
        );
        let trimmed = Format { hd: false, trim: Some([2.0, 4.0]) };
        let media = Media::of(&prepare(&clip, trimmed, "", &dir.join("out"), &|_| true).unwrap()).unwrap();
        assert_eq!((media.seconds, media.size), (2, [848, 476]));
        let file = dir.join("out").join(&media.file);
        for (at, want) in [(0.5, 60.0), (1.5, 90.0)] {
            let got = f64::from(frame(&file, at).unwrap().to_luma8()[(100, 100)].0[0]) * 219.0 / 255.0;
            assert!((got - want).abs() < 8.0, "{got} at {at}, not {want}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_recording_becomes_a_voice_note() {
        let dir = folder("voice");
        // Silent at first, then a tone.
        let samples: Vec<i16> = (0..VOICE_RATE * 3).map(|i| if i < VOICE_RATE { 0 } else { ((i as f32 * 0.2).sin() * 9000.0) as i16 }).collect();
        let media = Media::of(&prepare_voice(&samples, &dir.join("out")).unwrap()).unwrap();
        assert_eq!((media.kind, media.seconds, media.waveform.len()), (Kind::Sound, 3, 64));
        assert!(media.waveform[5] == 0 && media.waveform[50] > 90, "{:?}", media.waveform);
        let mut out = tool("ffprobe");
        out.args(["-v", "error", "-show_entries", "stream=codec_name,channels", "-of", "csv=p=0"]).arg(dir.join("out").join(&media.file));
        assert_eq!(String::from_utf8(out.output().unwrap().stdout).unwrap().trim(), "opus,1");
        assert_eq!(std::fs::read_dir(dir.join("out")).unwrap().count(), 1, "nothing else may be left behind");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_other_files_and_cancels_cleanly() {
        let dir = folder("refuse");
        let out = dir.join("out");
        let song = sample(&dir, "song.mp3", "-f lavfi -i sine=d=1");
        let text = dir.join("notes.txt");
        std::fs::write(&text, "hello").unwrap();
        for path in [&song, &text] {
            assert_eq!(prepare(path, SD, "", &out, &|_| true).unwrap_err().to_string(), "This file is not a photo or video");
        }
        let long = sample(&dir, "long.mp4", "-f lavfi -i testsrc2=d=20:s=1280x720 -preset ultrafast");
        assert_eq!(prepare(&long, SD, "", &out, &|_| false).unwrap_err().to_string(), "Canceled");
        assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0, "nothing may be left behind");
        let hours = Probe { size: [640, 360], seconds: Some(7200.0), hdr: false };
        assert!(convert(&long, &out.join("x.mp4"), &hours, SD, &|_| true).unwrap_err().to_string().contains("too long"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
