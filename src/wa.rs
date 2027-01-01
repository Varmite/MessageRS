//! Connection to WhatsApp: linking, receiving into the store, sending.
use crate::call::Calls;
use crate::media::{self, Format, Kind, Media};
use crate::notify::{self, New, Viewing};
use crate::profile::Profile;
use crate::store::{self, Msg, READ, Revoker, STATUS, Store, WAITING};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use whatsapp_rust::download::DownloadLimits;
use whatsapp_rust::features::PresencePolicy;
use whatsapp_rust::prelude::*;
use whatsapp_rust::types::events::{DecryptFailMode, UnavailableType};
use whatsapp_rust::types::message::EditAttribute;
use whatsapp_rust::types::message::EncMediaType;
use whatsapp_rust::types::presence::{ChatActivity, PresenceStatus, ReceiptType};
use whatsapp_rust::wacore::download::{Downloadable, MediaType};
use whatsapp_rust::wacore::iq::contacts::ProfilePictureLookup;
use whatsapp_rust::wacore::net::HttpRequest;
use whatsapp_rust::wacore::proto_helpers::build_quote_context;
use whatsapp_rust::wacore_binary::Node;
use whatsapp_rust::waproto::codec;
use whatsapp_rust::waproto::whatsapp::message::{pin_in_chat_message, protocol_message};
use whatsapp_rust::{AppStateResyncMode, InboundDurabilityHook, ProfilePictureRequest, ProfilePictureTarget, ProfilePictureType};
use whatsapp_rust::{MessageRef, NodeBuilder, PinDuration, RetryReason, RetryRequestOptions, RevokeType, StatusSendOptions, WAPatchName};

#[derive(Clone, PartialEq)]
pub enum Status {
    Connecting,
    Qr(String),
    /// Nobody scanned in time. Waits for the user before asking for new codes.
    QrExpired,
    Syncing,
    Online,
    Offline,
    Error(String),
}

/// A file being converted, or one that could not be.
#[derive(Clone)]
pub struct Job {
    pub id: u64,
    pub chat: String,
    pub name: String,
    pub progress: f32,
    pub error: Option<String>,
}

#[derive(Clone, PartialEq)]
pub enum Fetch {
    Running,
    Failed,
}

/// Something to send that must be converted first.
pub enum Outgoing {
    File(PathBuf, Format),
    /// Samples from the microphone.
    Voice(Vec<i16>),
}

/// The message another one answers.
pub struct Quote {
    pub id: String,
    pub name: String,
    pub text: String,
}

/// A message and what is inside it, ready to draw.
pub struct Row {
    pub msg: Msg,
    pub media: Option<Media>,
    pub quote: Option<Quote>,
    pub forwarded: bool,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Presence {
    Online,
    /// The time in Unix seconds.
    Seen(i64),
    /// Offline, without saying since when.
    Hidden,
}

/// How long someone counts as typing without word from their phone.
const TYPING: Duration = Duration::from_secs(20);
/// The server deletes files after some weeks. Older ones are uploaded anew when forwarded.
const FRESH_MEDIA: i64 = 14 * 24 * 3600;

/// More than any photo or video WhatsApp lets people send as such.
const DOWNLOAD_LIMIT: u64 = 256 << 20;
/// Messages older than this many seconds were missed at first, and the phone may have told of them already.
const NEWS: i64 = 120;

pub struct Wa {
    dir: PathBuf,
    pub(crate) rt: tokio::runtime::Runtime,
    pub(crate) store: Arc<Store>,
    client: Mutex<Option<Arc<Client>>>,
    status: Mutex<Status>,
    revision: AtomicU64,
    logged_out: AtomicBool,
    retry: tokio::sync::Notify,
    pub(crate) ctx: egui::Context,
    pub(crate) calls: Calls,
    jobs: Mutex<Vec<Job>>,
    /// One conversion at a time: each already uses every core.
    converting: tokio::sync::Mutex<()>,
    fetches: Mutex<HashMap<String, Fetch>>,
    /// Chats whose photo was asked for since the app started.
    avatars: Mutex<HashSet<String>>,
    /// Photos that changed on disk and must be drawn anew.
    pub(crate) new_avatars: Mutex<Vec<PathBuf>>,
    /// Whether a photo or video is on disk. Asking the disk for each on every frame is slow.
    pub(crate) files: Mutex<HashMap<PathBuf, bool>>,
    /// Who is typing or recording, by chat and person.
    typing: Mutex<HashMap<(String, String), (ChatActivity, Instant)>>,
    /// Who is online, and otherwise when they were last, for those who share it.
    presence: Mutex<HashMap<String, Presence>>,
    /// Messages the phone was asked to send again since the app started, and when it last got new keys for that.
    asked: Mutex<(HashSet<String>, Option<Instant>)>,
    /// Messages to notify about once it is clear that they are still unread, by chat.
    pub(crate) late: Mutex<HashMap<String, New>>,
    /// Whether others were told that this account is online, and when. `None` after connecting.
    announced: Mutex<Option<(bool, Instant)>>,
    /// Something to tell the user that no message on screen can show.
    notice: Mutex<Option<String>>,
    /// What the user sees right now, which needs no notification.
    pub viewing: Mutex<Viewing>,
    /// The chat of a notification that was clicked.
    pub wanted: Mutex<Option<String>>,
    pub(crate) profiles: Mutex<HashMap<String, Profile>>,
    /// Keeps a long chat list from flooding the server with photo requests.
    avatar_slots: tokio::sync::Semaphore,
}

pub type Error = Box<dyn std::error::Error + Send + Sync>;

fn now() -> Duration {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default()
}

/// One line for a message, or `None` for protocol traffic that is not a chat message.
fn describe(message: &wa::Message) -> Option<String> {
    if let Some(text) = message.text_content() {
        return Some(text.to_owned());
    }
    let m = message.get_base_message();
    let kind = if m.image_message.is_set() {
        "Photo"
    } else if m.video_message.is_set() {
        "Video"
    } else if let Some(audio) = m.audio_message.as_option() {
        if audio.ptt == Some(true) { "Voice message" } else { "Audio" }
    } else if m.document_message.is_set() {
        "Document"
    } else if m.sticker_message.is_set() {
        "Sticker"
    } else if m.location_message.is_set() || m.live_location_message.is_set() {
        "Location"
    } else if m.contact_message.is_set() || m.contacts_array_message.is_set() {
        "Contact"
    } else if m.poll_creation_message.is_set() || m.poll_creation_message_v2.is_set() || m.poll_creation_message_v3.is_set() {
        "Poll"
    } else if message.is_view_once() {
        "Message"
    } else {
        return None;
    };
    if message.is_view_once() {
        return Some(view_once(kind));
    }
    Some(match message.get_caption() {
        Some(caption) if !caption.is_empty() => format!("{kind}: {caption}"),
        _ => kind.to_owned(),
    })
}

fn view_once(kind: &str) -> String {
    format!("View once {}", kind.to_lowercase())
}

/// The encoded message, unless it is plain text or meant to be seen only once.
fn keep_bytes(message: &wa::Message) -> Option<Vec<u8>> {
    let context = message.context_info();
    let plain = message.text_content().is_some() && context.is_none_or(|c| c.stanza_id.is_none() && c.is_forwarded != Some(true));
    (!plain && !message.is_view_once()).then(|| codec::message_to_vec(message))
}

/// The whole message behind a stored one. `None` when only a description of it was kept.
pub(crate) fn whole(m: &Msg) -> Option<wa::Message> {
    const KINDS: [&str; 9] = ["Photo", "Video", "Voice message", "Audio", "Document", "Sticker", "Location", "Contact", "Poll"];
    match &m.media {
        Some(bytes) => codec::message_decode(bytes).ok(),
        None if m.status >= store::CALL || m.text == WAITING || store::VIEW_ONCE.contains(&m.text.as_str()) => None,
        None if KINDS.iter().any(|k| m.text.strip_prefix(k).is_some_and(|rest| rest.is_empty() || rest.starts_with(": "))) => None,
        None => Some(wa::Message::text(&m.text)),
    }
}

/// The same message with other words, if it is text, or a photo or file with room for a caption.
fn reword(message: &wa::Message, words: &str) -> Option<wa::Message> {
    let mut m = message.clone().into_base_message();
    // The secret belongs to the first version.
    m.message_context_info = Default::default();
    let caption = if m.text_content().is_some() {
        let Some(old) = m.extended_text_message.as_option_mut() else { return Some(wa::Message::text(words)) };
        // Without the preview of a link that may be gone.
        let mut text = wa::message::ExtendedTextMessage::default();
        text.context_info = std::mem::take(&mut old.context_info);
        text.text = Some(words.to_owned());
        *old = text;
        return Some(m);
    } else if let Some(image) = m.image_message.as_option_mut() {
        &mut image.caption
    } else if let Some(video) = m.video_message.as_option_mut() {
        &mut video.caption
    } else {
        &mut m.document_message.as_option_mut()?.caption
    };
    *caption = Some(words.to_owned());
    Some(m)
}

/// Whether WhatsApp lets this account edit the message, at the time `now`.
pub fn editable(m: &Msg, now: i64) -> bool {
    /// WhatsApp stops accepting edits after 15 minutes.
    const EDIT_WINDOW: i64 = 15 * 60;
    let sent = m.from_me && (store::SENT..=READ).contains(&m.status) && now - m.ts < EDIT_WINDOW;
    sent && whole(m).is_some_and(|message| {
        let words = message.text_content().or_else(|| message.get_caption().filter(|_| !message.get_base_message().document_message.is_set()));
        words.is_some_and(|w| !w.is_empty()) && message.context_info().is_none_or(|c| c.is_forwarded != Some(true))
    })
}

/// The id of the message that this one edits, its new version and the time in milliseconds.
fn edit_of(message: &wa::Message) -> Option<(&str, &wa::Message, Option<i64>)> {
    let edit = message.get_base_message().protocol_message.as_option().filter(|p| p.r#type == Some(protocol_message::Type::MESSAGE_EDIT))?;
    Some((edit.key.as_option()?.id.as_deref()?, edit.edited_message.as_option()?, edit.timestamp_ms))
}

fn apply_edit(tx: &store::Tx, chat: &str, id: &str, by: Revoker, at: i64, edited: &wa::Message) -> rusqlite::Result<()> {
    tx.edit(chat, id, by, at, |old| {
        if store::VIEW_ONCE.contains(&old.text.as_str()) {
            return None;
        }
        // Edits may leave out the file or the quote, so only the words are taken over.
        let words = edited.text_content().or_else(|| edited.get_caption())?;
        let new = whole(old).and_then(|m| reword(&m, words)).unwrap_or_else(|| edited.clone());
        Some((describe(&new)?, keep_bytes(&new)))
    })
}

/// A message as the server delivers it when this account's phone sent it to someone, without its content.
fn fanout(from: &Jid, recipient: &Jid, id: &str, ts: i64) -> Node {
    NodeBuilder::new("message").attr("id", id).attr("from", from).attr("recipient", recipient).attr("t", ts).attr("type", "text").build()
}

/// The id of the message that this one pins or unpins, and until when, in seconds.
fn pin_of(message: &wa::Message, at: i64) -> Option<(&str, i64)> {
    let base = message.get_base_message();
    let pin = base.pin_in_chat_message.as_option()?;
    let context = base.message_context_info.as_option().or(message.message_context_info.as_option());
    let on = pin.r#type == Some(pin_in_chat_message::Type::PIN_FOR_ALL);
    let until = if on { pin_end(at, context.and_then(|c| c.message_add_on_duration_in_secs)) } else { 0 };
    Some((pin.key.as_option()?.id.as_deref()?, until))
}

/// When a pin ends. WhatsApp's usual time is a week, and 0 means never.
fn pin_end(at: i64, seconds: Option<u32>) -> i64 {
    match seconds.unwrap_or(7 * 24 * 3600) {
        0 => i64::MAX,
        seconds => at + i64::from(seconds),
    }
}

/// Stores a message, or carries out what it does to an earlier one. Returns whether it is new.
fn receive(tx: &store::Tx, info: &MessageInfo, message: &wa::Message) -> rusqlite::Result<bool> {
    let status = info.source.chat.to_non_ad_string() == STATUS;
    if let Some(text) = describe(message) {
        // A status in plain text has colors to keep.
        return incoming(tx, info, text, if status { Some(codec::message_to_vec(message)) } else { keep_bytes(message) });
    }
    let (src, m) = (&info.source, message.get_base_message());
    let (chat, sender) = (src.chat.to_non_ad_string(), src.sender.to_non_ad_string());
    if !store::is_chat(&chat) && !status {
        return Ok(false);
    }
    if let Some(reaction) = m.reaction_message.as_option() {
        let id = reaction.key.as_option().and_then(|k| k.id.as_deref()).unwrap_or_default();
        let ts = reaction.sender_timestamp_ms.unwrap_or(info.timestamp.as_secs() * 1000);
        return tx.react(&chat, id, if src.is_from_me { "" } else { &sender }, reaction.text.as_deref().unwrap_or_default(), ts).map(|()| false);
    }
    let ts = info.timestamp.as_secs();
    if let Some((id, until)) = pin_of(message, ts).filter(|_| !status) {
        return tx.pin(&chat, id, ts, until).map(|()| false);
    }
    if let Some((id, edited, at)) = edit_of(message) {
        let by = if src.is_from_me { Revoker::Me } else { Revoker::Person(&sender) };
        return apply_edit(tx, &chat, id, by, at.unwrap_or(info.timestamp.as_secs() * 1000), edited).map(|()| false);
    }
    if let Some(protocol) = m.protocol_message.as_option()
        && protocol.r#type == Some(protocol_message::Type::REVOKE)
    {
        let by = match info.edit {
            EditAttribute::AdminRevoke => Revoker::Admin,
            _ if src.is_from_me => Revoker::Me,
            _ => Revoker::Person(&sender),
        };
        return tx.revoke(&chat, protocol.key.as_option().and_then(|k| k.id.as_deref()).unwrap_or_default(), by).map(|()| false);
    }
    Ok(false)
}

fn incoming(tx: &store::Tx, info: &MessageInfo, text: String, media: Option<Vec<u8>>) -> rusqlite::Result<bool> {
    let src = &info.source;
    let chat = src.chat.to_non_ad_string();
    let status = chat == STATUS;
    if !store::is_chat(&chat) && !status {
        return Ok(false);
    }
    let sender = src.sender.to_non_ad_string();
    for (a, b) in [(&src.sender, &src.sender_alt), (&src.chat, &src.recipient_alt)] {
        if let Some(b) = b {
            let (a, b) = (a.to_non_ad_string(), b.to_non_ad_string());
            tx.link(&a, &b)?;
            tx.link(&b, &a)?;
        }
    }
    if !src.is_from_me {
        tx.push_name(&sender, &info.push_name)?;
    }
    let ts = info.timestamp.as_secs();
    let new =
        tx.add_message(&chat, &Msg { id: info.id.to_string(), sender, from_me: src.is_from_me, ts, text, status: store::SENT, media, ..Default::default() })?;
    if status {
        return Ok(false); // no message to notify about
    }
    if new {
        tx.touch_chat(&chat, None, ts, !src.is_from_me as i64)?;
        if src.is_from_me {
            // Whoever answers on the phone has read what came before.
            tx.read_until(&chat, ts)?;
        }
    }
    Ok(new)
}

fn history(store: &Store, sync: &whatsapp_rust::types::events::LazyHistorySync) -> Result<(), Error> {
    let mut stream = sync.stream();
    // One transaction per chat keeps the interface responsive during a long import.
    while let Some(conv) = stream.next_conversation()? {
        if !store::is_chat(&conv.id) {
            continue;
        }
        store.write(|tx| {
            for (lid, pn) in [(Some(&conv.id), conv.pn_jid.as_ref()), (conv.lid_jid.as_ref(), Some(&conv.id))] {
                if let (Some(lid), Some(pn)) = (lid, pn) {
                    tx.link(lid, pn)?;
                }
            }
            if let Some(at) = conv.pinned.filter(|at| *at > 0) {
                tx.was_pinned(&conv.id, i64::from(at) * 1000)?;
            }
            let (mut last, mut added) = (0, 0);
            // The phone lists the newest message first.
            for info in conv.messages.iter().rev().filter_map(|m| m.message.as_option()) {
                let (Some(key), Some(message)) = (info.key.as_option(), info.message.as_option()) else { continue };
                let ts = info.message_timestamp.unwrap_or(0) as i64;
                if let Some((id, until)) = pin_of(message, ts) {
                    tx.pin(&conv.id, id, ts, until)?;
                }
                if let (Some(pin), Some(id)) = (info.pin_in_chat.as_option(), &key.id)
                    && pin.r#type.is_some_and(|t| t as i32 == 1)
                {
                    let at = pin.sender_timestamp_ms.map_or(ts, |ms| ms / 1000);
                    let seconds = pin.message_add_on_context_info.as_option().and_then(|c| c.message_add_on_duration_in_secs);
                    tx.pin(&conv.id, id, at, pin_end(at, seconds))?;
                }
                // The phone hands over edited messages as their last edit.
                let edit = edit_of(message);
                let message = edit.map_or(message, |(_, new, _)| new);
                let Some(text) = describe(message) else { continue };
                let Some(id) = edit.map(|(id, ..)| id.to_owned()).or_else(|| key.id.clone()) else { continue };
                let from_me = key.from_me == Some(true);
                let sender = info.participant.as_ref().or(key.participant.as_ref()).unwrap_or(&conv.id);
                if let (false, Some(name)) = (from_me, &info.push_name) {
                    tx.push_name(sender, name)?;
                }
                last = last.max(ts);
                let msg = Msg {
                    id,
                    sender: sender.clone(),
                    from_me,
                    ts,
                    text,
                    // The phone counts error=0, pending=1, server=2, delivered=3, read=4, played=5.
                    status: info.status.map_or(store::SENT, |s| (s as i64 - 1).clamp(store::SENT, READ)),
                    media: keep_bytes(message),
                    ..Default::default()
                };
                added += tx.add_message(&conv.id, &msg)? as i64;
                if let Some((id, new, at)) = edit {
                    apply_edit(tx, &conv.id, id, if from_me { Revoker::Me } else { Revoker::Person(sender) }, at.unwrap_or(ts * 1000), new)?;
                }
                for reaction in &info.reactions {
                    let Some(key) = reaction.key.as_option() else { continue };
                    let who = if key.from_me == Some(true) { "" } else { key.participant.as_ref().unwrap_or(&conv.id) };
                    tx.react(&conv.id, &msg.id, who, reaction.text.as_deref().unwrap_or_default(), reaction.sender_timestamp_ms.unwrap_or(0))?;
                }
            }
            if last > 0 {
                let unread = i64::from(conv.unread_count.unwrap_or(0)).min(added);
                tx.touch_chat(&conv.id, conv.name.as_deref(), last, unread)?;
            }
            Ok(())
        })?;
    }
    let rest = stream.remainder()?;
    store.write(|tx| {
        for info in &rest.status_v3_messages {
            let (Some(key), Some(message)) = (info.key.as_option(), info.message.as_option()) else { continue };
            let (Some(id), Some(text)) = (key.id.clone(), describe(message)) else { continue };
            let from_me = key.from_me == Some(true);
            let sender = info.participant.clone().or_else(|| key.participant.clone()).unwrap_or_default();
            if sender.is_empty() && !from_me {
                continue;
            }
            let status = info.status.map_or(store::SENT, |s| (s as i64 - 1).clamp(store::SENT, READ));
            let ts = info.message_timestamp.unwrap_or(0) as i64;
            tx.add_message(STATUS, &Msg { id, sender, from_me, ts, text, status, media: Some(codec::message_to_vec(message)), ..Default::default() })?;
        }
        for m in &rest.phone_number_to_lid_mappings {
            if let (Some(pn), Some(lid)) = (&m.pn_jid, &m.lid_jid) {
                tx.link(lid, pn)?;
            }
        }
        for p in &rest.pushnames {
            if let (Some(id), Some(name)) = (&p.id, &p.pushname) {
                tx.push_name(id, name)?;
            }
        }
        Ok(())
    })?;
    Ok(())
}

/// Under its final name only once complete, so that a crash cannot leave half a file.
pub(crate) fn save_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let partial = path.with_file_name(format!("partial-{name}"));
    std::fs::write(&partial, bytes)?;
    std::fs::rename(partial, path)
}

/// `None` when there is no photo, or its owner hides it.
async fn load_avatar(client: &Client, jid: &str, size: ProfilePictureType) -> Result<Option<Vec<u8>>, Error> {
    let jid: Jid = jid.parse()?;
    let target = if store::is_group(&jid.to_string()) { ProfilePictureTarget::Group(&jid) } else { ProfilePictureTarget::Contact(&jid) };
    let request = ProfilePictureRequest::new(target, size);
    let ProfilePictureLookup::Found(picture) = client.pictures().lookup(request).await? else { return Ok(None) };
    let response = client.http_client().execute(HttpRequest::get(picture.url)).await?;
    if response.status_code != 200 {
        return Err(format!("the server answered {}", response.status_code).into());
    }
    Ok(Some(response.body))
}

/// Commits messages to disk before the server is told they arrived, so a crash cannot lose one.
struct SaveFirst(Arc<Wa>);

#[whatsapp_rust::async_trait]
impl InboundDurabilityHook for SaveFirst {
    async fn on_messages(&self, _: Arc<Client>, batch: &[InboundMessage]) -> Result<(), Error> {
        self.0.save(batch)?;
        Ok(())
    }
}

/// Hands events to one worker thread, in order and without the bounded queue that drops on overflow.
struct Forward(Mutex<mpsc::Sender<Arc<Event>>>);

impl EventHandler for Forward {
    fn handle_event(&self, event: Arc<Event>) {
        let _ = self.0.lock().unwrap_or_else(|e| e.into_inner()).send(event);
    }
}

impl Wa {
    pub fn start(dir: PathBuf, ctx: egui::Context) -> Result<Arc<Self>, Error> {
        let store = Arc::new(Store::open(&dir.join("messages.db"))?);
        store.fail_pending()?;
        for folder in ["media", "avatars"] {
            std::fs::create_dir_all(dir.join(folder))?;
        }
        // Left behind when the app closed in the middle of a conversion or download.
        for file in std::fs::read_dir(dir.join("media"))?.flatten() {
            if file.file_name().to_string_lossy().starts_with("partial-") {
                let _ = std::fs::remove_file(file.path());
            }
        }
        let this = Arc::new(Self {
            dir: dir.clone(),
            rt: tokio::runtime::Runtime::new()?,
            store,
            client: Mutex::new(None),
            status: Mutex::new(Status::Connecting),
            revision: AtomicU64::new(1),
            logged_out: AtomicBool::new(false),
            retry: tokio::sync::Notify::new(),
            ctx,
            calls: Calls::default(),
            jobs: Mutex::default(),
            converting: tokio::sync::Mutex::new(()),
            fetches: Mutex::default(),
            avatars: Mutex::default(),
            new_avatars: Mutex::default(),
            files: Mutex::default(),
            typing: Mutex::default(),
            presence: Mutex::default(),
            asked: Mutex::default(),
            late: Mutex::default(),
            announced: Mutex::default(),
            notice: Mutex::default(),
            viewing: Mutex::default(),
            wanted: Mutex::default(),
            profiles: Mutex::default(),
            avatar_slots: tokio::sync::Semaphore::new(2),
        });
        let (tx, rx) = mpsc::channel::<Arc<Event>>();
        this.end_statuses();
        let worker = this.clone();
        std::thread::spawn(move || {
            for event in rx {
                if let Err(e) = worker.on_event(&event) {
                    eprintln!("could not store an event: {e}");
                    worker.set_status(Status::Error(format!("Could not save data: {e}")));
                }
            }
        });
        this.rt.spawn(this.clone().run(dir.join("session.db"), tx));
        Ok(this)
    }

    async fn run(self: Arc<Self>, session: PathBuf, events: mpsc::Sender<Arc<Event>>) {
        loop {
            self.set_status(Status::Connecting);
            if let Err(e) = self.session(&session, &events).await {
                self.set_status(Status::Error(e.to_string()));
            }
            *self.client.lock().unwrap() = None;
            if self.logged_out.swap(false, Ordering::SeqCst) {
                // The server revoked these keys. A new link needs a new identity.
                for suffix in ["", "-wal", "-shm"] {
                    let mut file = session.clone().into_os_string();
                    file.push(suffix);
                    if let Err(e) = std::fs::remove_file(&file)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        self.logged_out.store(true, Ordering::SeqCst);
                        eprintln!("could not remove the old session yet: {e}");
                    }
                }
            }
            if self.status() == Status::QrExpired {
                self.retry.notified().await;
            } else {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }

    async fn session(self: &Arc<Self>, session: &std::path::Path, events: &mpsc::Sender<Arc<Event>>) -> Result<(), Error> {
        let bot = Bot::builder()
            .with_backend(SqliteStore::open(&session.to_string_lossy()).await?)
            .with_device_props(whatsapp_rust::wacore::store::DevicePropsOverride::new().with_os("MessageRS"))
            // The library would show this account as online for as long as the app runs, even from the tray.
            .with_presence_policy(PresencePolicy::Manual)
            .with_inbound_durability_hook(SaveFirst(self.clone()))
            .with_event_handler(Forward(Mutex::new(events.clone())))
            .build()
            .await?;
        *self.client.lock().unwrap() = Some(bot.client());
        bot.run().await;
        Ok(())
    }

    fn save(self: &Arc<Self>, batch: &[InboundMessage]) -> rusqlite::Result<()> {
        let (mut news, mut late) = (vec![], vec![]);
        let recent = now().as_secs() as i64 - NEWS;
        self.store.write(|tx| {
            for m in batch {
                let src = &m.info.source;
                if receive(tx, &m.info, &m.message)?
                    && !src.is_from_me
                    && let Some(text) = describe(&m.message)
                {
                    let list = if m.info.timestamp.as_secs() > recent { &mut news } else { &mut late };
                    list.push(New { chat: src.chat.to_non_ad_string(), sender: src.sender.to_non_ad_string(), text });
                }
            }
            Ok(())
        })?;
        // Whoever sent something is no longer typing it.
        for m in batch {
            let chat = self.store.canonical(&m.info.source.chat.to_non_ad_string())?;
            if m.info.source.is_from_me && describe(&m.message).is_some() {
                self.rt.spawn(self.clone().note_members(chat.clone(), m.info.id.to_string()));
            }
            self.typing.lock().unwrap().remove(&(chat, m.info.source.sender.to_non_ad_string()));
        }
        self.changed();
        late.into_iter().for_each(|new| self.tell_late(new));
        self.tell_now(news);
        Ok(())
    }

    /// Takes back the notification of a chat that was read on another device.
    fn seen_elsewhere(&self, chat: &str, all: bool) -> rusqlite::Result<()> {
        if all {
            notify::hide(&self.store.canonical(chat)?);
        }
        Ok(())
    }

    fn on_event(self: &Arc<Self>, event: &Event) -> Result<(), Error> {
        match event {
            Event::PairingQrCode(qr) => self.set_status(Status::Qr(qr.code.clone())),
            Event::PairingQrCodesExhausted(_) => self.set_status(Status::QrExpired),
            Event::PairSuccess(p) => {
                if self.store.use_account(&p.id.to_non_ad_string())? {
                    for folder in ["media", "avatars"] {
                        std::fs::remove_dir_all(self.dir.join(folder))?;
                        std::fs::create_dir_all(self.dir.join(folder))?;
                    }
                }
                self.set_status(Status::Syncing);
            }
            Event::PairError(e) => self.set_status(Status::Error(format!("Linking failed: {}", e.error))),
            Event::ClientOutdated(_) => self.set_status(Status::Error("WhatsApp no longer accepts this version of MessageRS.".into())),
            Event::Connected(_) => {
                *self.announced.lock().unwrap() = None;
                self.set_status(Status::Online);
                self.rt.spawn(self.clone().load_groups());
                self.rt.spawn(self.clone().load_pinned());
                self.rt.spawn(self.clone().ask_for_waiting());
            }
            Event::Disconnected(_) => self.set_status(Status::Offline),
            Event::LoggedOut(_) => {
                self.logged_out.store(true, Ordering::SeqCst);
                self.set_status(Status::Connecting);
            }
            // Messages recovered from the phone skip the hook and only arrive here.
            Event::Messages(batch) if !batch.hook_committed => self.save(&batch.messages)?,
            Event::UndecryptableMessage(m) if m.decrypt_fail_mode == DecryptFailMode::Show => {
                let text = if m.unavailable_type == UnavailableType::ViewOnce {
                    // WhatsApp keeps these from linked devices, and does not always say what they are.
                    view_once(match m.info.media_type {
                        Some(EncMediaType::Image) => "Photo",
                        Some(EncMediaType::Video) => "Video",
                        Some(EncMediaType::Ptt) => "Voice message",
                        Some(EncMediaType::Audio) => "Audio",
                        _ => "Message",
                    })
                } else {
                    WAITING.into()
                };
                let src = &m.info.source;
                if let (true, true, Some(recipient)) = (text == WAITING, src.is_self_fanout(), &src.recipient) {
                    self.rt.spawn(self.clone().ask_again(fanout(&src.sender, recipient, &m.info.id, m.info.timestamp.as_secs()), m.info.id.to_string()));
                }
                let new = New { chat: src.chat.to_non_ad_string(), sender: src.sender.to_non_ad_string(), text: text.clone() };
                if self.store.write(|tx| incoming(tx, &m.info, text, None))? && !src.is_from_me {
                    if new.text == WAITING {
                        // The message itself often follows within a second.
                        self.tell_late(New { text: "New message".into(), ..new });
                    } else {
                        self.tell_now(vec![new]);
                    }
                }
            }
            Event::HistorySync(sync) => history(&self.store, sync)?,
            Event::ContactUpdate(c) => {
                let jid = c.jid.to_non_ad_string();
                self.store.write(|tx| {
                    if let Some(lid) = &c.action.lid_jid {
                        tx.link(lid, &jid)?;
                    }
                    if let Some(pn) = &c.action.pn_jid {
                        tx.link(&jid, pn)?;
                    }
                    tx.saved_name(&jid, c.action.full_name.as_deref().unwrap_or_default())
                })?;
            }
            Event::IncomingCall(call) => self.on_call(call)?,
            Event::MissedCall(missed) => self.on_missed(missed)?,
            Event::CallEndedElsewhere(call) => self.end_by_id(&call.call_id, "Answered on another device"),
            Event::Presence(p) => {
                let now = match p.status {
                    PresenceStatus::Available => Presence::Online,
                    _ => match p.last_seen {
                        Some(at) => Presence::Seen(at.as_secs()),
                        None => Presence::Hidden,
                    },
                };
                self.presence.lock().unwrap().insert(self.store.canonical(&p.from.to_non_ad_string())?, now);
                self.ctx.request_repaint();
                return Ok(());
            }
            Event::ChatPresence(p) => {
                let key = (self.store.canonical(&p.source.chat.to_non_ad_string())?, p.source.sender.to_non_ad_string());
                if !p.source.is_from_me {
                    match p.state {
                        ChatActivity::Idle => self.typing.lock().unwrap().remove(&key),
                        state => self.typing.lock().unwrap().insert(key, (state, Instant::now())),
                    };
                    self.ctx.request_repaint();
                }
                return Ok(());
            }
            Event::DeleteMessageForMeUpdate(d) => {
                self.store.write(|tx| tx.hide(&d.chat_jid.to_non_ad_string(), &d.message_id))?;
            }
            // Also tells what was read while this device was offline.
            Event::MarkChatAsReadUpdate(m) => {
                let Some(at) = m.action_timestamp.filter(|_| m.action.read == Some(true)) else { return Ok(()) };
                let chat = m.jid.to_non_ad_string();
                self.seen_elsewhere(&chat, self.store.read_until(&chat, at.as_secs())?)?;
            }
            Event::PinUpdate(p) => {
                let at = if p.action.pinned == Some(true) { p.timestamp.as_millis().max(1) } else { 0 };
                self.store.pin_chat(&p.jid.to_non_ad_string(), at)?;
            }
            Event::MuteUpdate(m) => {
                let until = match (m.action.muted, m.action.mute_end_timestamp) {
                    (Some(true), Some(until)) if until > 0 => until,
                    (Some(true), _) => i64::MAX,
                    _ => 0,
                };
                self.store.mute(&m.jid.to_non_ad_string(), until)?;
            }
            Event::PictureUpdate(p) => {
                let jid = self.store.canonical(&p.jid.to_non_ad_string())?;
                for path in [self.avatar_path(&jid), self.full_photo_path(&jid)] {
                    let _ = std::fs::remove_file(&path);
                    self.files.lock().unwrap().remove(&path);
                    self.new_avatars.lock().unwrap().push(path);
                }
                self.avatars.lock().unwrap().remove(&jid);
            }
            Event::Receipt(r) => {
                let chat = r.source.chat.to_non_ad_string();
                let ids: Vec<String> = r.message_ids.iter().map(|id| id.to_string()).collect();
                let own = r.source.is_from_me || r.r#type == ReceiptType::ReadSelf;
                match r.r#type {
                    _ if chat == STATUS && own => self.store.watched(&ids)?,
                    ReceiptType::ReadSelf => self.seen_elsewhere(&chat, self.store.read_elsewhere(&chat, &ids, r.timestamp.as_secs())?)?,
                    ReceiptType::Read if r.source.is_from_me => self.seen_elsewhere(&chat, self.store.read_elsewhere(&chat, &ids, r.timestamp.as_secs())?)?,
                    _ if r.source.is_from_me => return Ok(()),
                    ReceiptType::Delivered | ReceiptType::Read | ReceiptType::Played => {
                        let person = r.source.sender.to_non_ad_string();
                        if let Some(other) = r.source.sender_alt.as_ref().map(|jid| jid.to_non_ad_string()) {
                            self.store.write(|tx| tx.link(&person, &other).and_then(|()| tx.link(&other, &person)))?;
                        }
                        let status = match r.r#type {
                            ReceiptType::Delivered => store::DELIVERED,
                            ReceiptType::Read => READ,
                            _ => store::PLAYED,
                        };
                        self.store.receipt(&chat, &person, &ids, status, r.timestamp.as_secs())?;
                    }
                    _ => return Ok(()),
                }
            }
            _ => return Ok(()),
        }
        self.changed();
        Ok(())
    }

    /// Asks the phone for a message of this account again that could not be decrypted.
    /// The library only does so for messages of others, so without this a broken session with the phone stays broken.
    async fn ask_again(self: Arc<Self>, message: Node, id: String) {
        /// One set of keys gives the phone a new session, which the requests after it can use as well.
        const KEYS: Duration = Duration::from_secs(60);
        let Some(client) = self.client() else { return };
        let keys = {
            let (ids, last) = &mut *self.asked.lock().unwrap();
            if !ids.insert(id.clone()) {
                return;
            }
            let due = last.is_none_or(|at| at.elapsed() > KEYS);
            if due {
                *last = Some(Instant::now());
            }
            due
        };
        let options = RetryRequestOptions::new().with_reason(RetryReason::BadMac).with_force_include_keys(keys);
        if let Err(e) = client.request_message_retry(&message.as_node_ref(), options).await {
            eprintln!("could not ask the phone for a message again: {e}");
            let (ids, last) = &mut *self.asked.lock().unwrap();
            ids.remove(&id);
            if keys {
                *last = None;
            }
        }
    }

    /// Asks for everything that is still waiting, as far back as the phone answers.
    async fn ask_for_waiting(self: Arc<Self>) {
        let waiting = match self.store.waiting(now().as_secs() as i64 - 14 * 24 * 3600) {
            Ok(waiting) => waiting,
            Err(e) => return eprintln!("could not look for waiting messages: {e}"),
        };
        for (chat, sender, id, ts) in waiting {
            if let (Ok(chat), Ok(sender)) = (chat.parse(), sender.parse()) {
                self.clone().ask_again(fanout(&sender, &chat, &id, ts), id).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    /// Asks once for the chats that were pinned before version 1.1.12, which did not listen for them.
    async fn load_pinned(self: Arc<Self>) {
        let Some(client) = self.client().filter(|_| !self.store.knows_pinned().unwrap_or(true)) else { return };
        // They arrive as the same events as any later change. When this fails, the next connection tries again.
        match client.resync_app_state([WAPatchName::RegularLow], AppStateResyncMode::Snapshot).await {
            Ok(report) if report.all_synced() => {
                if let Err(e) = self.store.now_knows_pinned() {
                    eprintln!("could not note that pinned chats are known: {e}");
                }
            }
            Ok(_) => eprintln!("could not load pinned chats yet"),
            Err(e) => eprintln!("could not load pinned chats: {e}"),
        }
    }

    /// Moves a chat to the top of the list on all of this account's devices, or back.
    pub fn pin_chat(self: &Arc<Self>, chat: &str, on: bool) -> Result<(), Error> {
        /// WhatsApp's limit.
        const MOST: i64 = 3;
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        if on && self.store.count_pinned()? >= MOST {
            return Err("You can pin up to 3 chats. Unpin one first.".into());
        }
        let before = self.store.pinned(chat)?;
        let wire = before.as_ref().map_or_else(|| self.store.wire(chat), |(wire, _)| Ok(wire.clone()))?;
        let jid: Jid = wire.parse()?;
        self.store.pin_chat(&wire, if on { now().as_millis() as i64 } else { 0 })?;
        self.changed();
        let this = self.clone();
        self.rt.spawn(async move {
            let actions = client.chat_actions();
            if let Err(e) = if on { actions.pin_chat(&jid).await } else { actions.unpin_chat(&jid).await } {
                let _ = this.store.pin_chat(&wire, before.map_or(0, |(_, at)| at));
                this.changed();
                this.tell(format!("Could not {} the chat: {e}", if on { "pin" } else { "unpin" }));
            }
        });
        Ok(())
    }

    // shortcut: subjects load once per connection, handle GroupUpdate when renames must show live.
    async fn load_groups(self: Arc<Self>) {
        let Some(client) = self.client() else { return };
        let saved = match client.groups().list_participating().await {
            Ok(groups) => {
                self.store.write(|tx| groups.iter().try_for_each(|g| tx.group_name(&g.id.to_non_ad_string(), g.subject.as_deref().unwrap_or_default())))
            }
            Err(e) => return eprintln!("could not load group names: {e}"),
        };
        if let Err(e) = saved {
            eprintln!("could not save group names: {e}");
        }
        self.changed();
    }

    pub fn send_text(self: &Arc<Self>, chat: &str, text: &str, answers: Option<&Msg>) -> Result<(), Error> {
        let client = self.client().ok_or("Not connected yet")?;
        let mut message = wa::Message::text(text);
        if let Some(m) = answers {
            // Plain text has no room for a quote.
            let mut long = wa::message::ExtendedTextMessage::default();
            long.text = Some(text.to_owned());
            message = wa::Message::default();
            message.extended_text_message = Some(long).into();
            self.quote(&client, chat, &mut message, m)?;
        }
        self.queue(&client, chat, message)
    }

    /// Makes `message` an answer to `m`.
    fn quote(&self, client: &Client, chat: &str, message: &mut wa::Message, m: &Msg) -> Result<(), Error> {
        let quoted = whole(m).unwrap_or_else(|| wa::Message::text(&m.text));
        let author = self.author(client, chat, m)?;
        message.set_context_info(build_quote_context(m.id.clone(), author.to_string(), &quoted));
        Ok(())
    }

    /// Who wrote a message, in the kind of address its chat uses.
    pub(crate) fn author(&self, client: &Client, chat: &str, m: &Msg) -> Result<Jid, Error> {
        if !m.from_me {
            return Ok(m.sender.parse()?);
        }
        let lid = if store::is_group(chat) { self.store.uses_lids(chat)? } else { self.store.wire(chat)?.ends_with("@lid") };
        let own = client.lid().filter(|_| lid).or_else(|| client.pn()).ok_or("Not linked yet")?;
        Ok(own.to_non_ad())
    }

    /// Shows a reaction at once, then sends it. An empty emoji takes it back.
    pub fn react(self: &Arc<Self>, chat: &str, m: &Msg, emoji: &str) -> Result<(), Error> {
        let client = self.client().ok_or("Not connected yet")?;
        let before = m.reactions.iter().find(|r| r.from_me).map(|r| r.emoji.clone()).unwrap_or_default();
        self.store.write(|tx| tx.react(chat, &m.id, "", emoji, now().as_millis() as i64))?;
        self.changed();
        let (this, chat, m, emoji) = (self.clone(), chat.to_owned(), m.clone(), emoji.to_owned());
        self.rt.spawn(async move {
            let sent = async {
                let (jid, author): (Jid, Jid) = (chat.parse()?, this.author(&client, &chat, &m)?);
                client.send_reaction(&MessageRef::new(&jid, m.id.parse()?, Some(&author), m.from_me)?, &emoji).await?;
                Ok::<_, Error>(())
            };
            if let Err(e) = sent.await {
                let _ = this.store.write(|tx| tx.react(&chat, &m.id, "", &before, now().as_millis() as i64));
                this.changed();
                this.tell(format!("The reaction was not sent: {e}"));
            }
        });
        Ok(())
    }

    /// Changes the words of a message for everyone, once the server has taken the request.
    pub fn edit(self: &Arc<Self>, chat: &str, m: &Msg, words: &str) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        if !editable(m, now().as_secs() as i64) {
            return Err("WhatsApp only allows edits within 15 minutes of sending.".into());
        }
        let edited = whole(m).and_then(|message| reword(&message, words)).ok_or("This message cannot be edited.")?;
        let (this, chat, m) = (self.clone(), chat.to_owned(), m.clone());
        self.rt.spawn(async move {
            let done = async {
                let (jid, author): (Jid, Jid) = (chat.parse()?, this.author(&client, &chat, &m)?);
                let target = MessageRef::new(&jid, m.id.parse()?, Some(&author), true)?;
                client.edit_message(EditRequest::new(target, edited.clone())).await?;
                this.store.write(|tx| apply_edit(tx, &chat, &m.id, Revoker::Me, now().as_millis() as i64, &edited))?;
                Ok::<_, Error>(())
            };
            if let Err(e) = done.await {
                this.tell(format!("Could not edit the message: {e}"));
            }
            this.changed();
        });
        Ok(())
    }

    /// Pins a message for everyone in the chat for 1, 7 or 30 days, or unpins it with 0.
    pub fn pin(self: &Arc<Self>, chat: &str, m: &Msg, days: i64) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        let (this, chat, m) = (self.clone(), chat.to_owned(), m.clone());
        self.rt.spawn(async move {
            let done = async {
                let (jid, author): (Jid, Jid) = (chat.parse()?, this.author(&client, &chat, &m)?);
                let target = MessageRef::new(&jid, m.id.parse()?, Some(&author), m.from_me)?;
                match days {
                    0 => client.unpin_message(&target).await?,
                    1 => client.pin_message(&target, PinDuration::Hours24).await?,
                    7 => client.pin_message(&target, PinDuration::Days7).await?,
                    _ => client.pin_message(&target, PinDuration::Days30).await?,
                };
                let at = now().as_secs() as i64;
                this.store.write(|tx| tx.pin(&chat, &m.id, at, if days == 0 { 0 } else { at + days * 24 * 3600 }))?;
                Ok::<_, Error>(())
            };
            if let Err(e) = done.await {
                this.tell(format!("Could not {} the message: {e}", if days == 0 { "unpin" } else { "pin" }));
            }
            this.changed();
        });
        Ok(())
    }

    /// Deletes messages on this account's devices only.
    pub fn delete_for_me(self: &Arc<Self>, chat: &str, msgs: Vec<Msg>) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        self.store.write(|tx| msgs.iter().try_for_each(|m| tx.hide(chat, &m.id)))?;
        self.remove_files(&msgs);
        self.changed();
        let (this, wire) = (self.clone(), self.store.wire(chat)?);
        self.rt.spawn(async move {
            // Missed calls, and messages that never left, exist nowhere else.
            for m in msgs.iter().filter(|m| m.status >= store::SENT && m.status != store::CALL) {
                let done = async {
                    let (jid, author) = (wire.parse::<Jid>()?, m.sender.parse::<Jid>().ok());
                    let target = MessageRef::new(&jid, m.id.parse()?, author.as_ref(), m.from_me)?;
                    client.chat_actions().delete_message_for_me(&target, true, Some(m.ts)).await?;
                    Ok::<_, Error>(())
                };
                if let Err(e) = done.await {
                    this.tell(format!("Deleted here, but not on your phone: {e}"));
                }
            }
        });
        Ok(())
    }

    /// Deletes this side's own messages for everyone. Each one goes once the server has taken the request.
    pub fn delete_for_everyone(self: &Arc<Self>, chat: &str, msgs: Vec<Msg>) -> Result<(), Error> {
        let client = self.client().filter(|_| self.status() == Status::Online).ok_or("Not connected yet")?;
        let (this, chat) = (self.clone(), chat.to_owned());
        self.rt.spawn(async move {
            for m in msgs {
                let done = async {
                    client.revoke_message_raw(chat.parse::<Jid>()?, m.id.as_str(), RevokeType::Sender).await?;
                    this.store.write(|tx| tx.revoke(&chat, &m.id, Revoker::Me))?;
                    Ok::<_, Error>(())
                };
                match done.await {
                    Ok(()) => this.remove_files(std::slice::from_ref(&m)),
                    Err(e) => this.tell(format!("Could not delete this for everyone: {e}")),
                }
                this.changed();
            }
        });
        Ok(())
    }

    /// Deletes the files of deleted messages, unless another message shows the same one.
    pub(crate) fn remove_files(&self, msgs: &[Msg]) {
        for m in msgs {
            let Some(message) = m.media.as_deref().and_then(|b| codec::message_decode(b).ok()) else { continue };
            let Some(media) = Media::of(&message) else { continue };
            let base = message.get_base_message();
            let hash = (base.image_message.as_option().and_then(|m| m.file_sha256.as_deref()))
                .or_else(|| base.video_message.as_option().and_then(|m| m.file_sha256.as_deref()))
                .or_else(|| base.audio_message.as_option().and_then(|m| m.file_sha256.as_deref()))
                .or_else(|| base.sticker_message.as_option().and_then(|m| m.file_sha256.as_deref()));
            if hash.is_some_and(|hash| self.store.uses_file(hash).is_ok_and(|used| !used)) {
                let path = self.media_path(&media);
                for file in [media::poster(&path), path] {
                    let _ = std::fs::remove_file(&file);
                    self.files.lock().unwrap().remove(&file);
                }
            }
        }
    }

    pub fn forward(self: &Arc<Self>, msgs: &[Msg], chats: &[String]) -> Result<(), Error> {
        let client = self.client().ok_or("Not connected yet")?;
        let found: Option<Vec<_>> = msgs.iter().map(whole).collect();
        let found = found.ok_or("One of these messages cannot be forwarded, because its content is only on your phone.")?;
        for chat in chats {
            for message in &found {
                let mut copy = message.get_base_message().prepare_for_forward();
                let have = Media::of(&copy).is_some_and(|m| self.media_path(&m).exists());
                let old = |stamp: Option<i64>| have && stamp.is_none_or(|at| now().as_secs() as i64 - at > FRESH_MEDIA);
                if let Some(m) = copy.image_message.as_option_mut().filter(|m| old(m.media_key_timestamp)) {
                    m.direct_path = None;
                }
                if let Some(m) = copy.video_message.as_option_mut().filter(|m| old(m.media_key_timestamp)) {
                    m.direct_path = None;
                }
                if let Some(m) = copy.audio_message.as_option_mut().filter(|m| old(m.media_key_timestamp)) {
                    m.direct_path = None;
                }
                self.queue(&client, chat, copy)?;
            }
        }
        Ok(())
    }

    /// Tells the other side what this one is doing.
    pub fn show_activity(&self, chat: &str, activity: ChatActivity) {
        let (Some(client), Ok(jid)) = (self.client(), chat.parse::<Jid>()) else { return };
        // A status has nobody waiting for it.
        if self.status() == Status::Online && chat != STATUS {
            self.rt.spawn(async move {
                if let Err(e) = client.chatstate().send(&jid, activity).await {
                    eprintln!("could not send the typing state: {e}");
                }
            });
        }
    }

    /// Shows others that this account is online while `here`. The phone keeps quiet for that long, so this must end when the user leaves.
    pub fn announce_presence(self: &Arc<Self>, here: bool) {
        /// Fails until the server has told the name of a new account.
        const RETRY: Duration = Duration::from_secs(5);
        let Some(client) = self.client().filter(|_| self.status() == Status::Online) else { return };
        let mut announced = self.announced.lock().unwrap();
        if announced.is_some_and(|(told, _)| told == here) {
            return;
        }
        *announced = Some((here, Instant::now()));
        drop(announced);
        // Others are heard of only while online.
        self.presence.lock().unwrap().clear();
        let this = self.clone();
        self.rt.spawn(async move {
            let status = if here { PresenceStatus::Available } else { PresenceStatus::Unavailable };
            if let Err(e) = client.presence().set(status).await {
                eprintln!("could not tell others about being online: {e}");
                tokio::time::sleep(RETRY).await;
                *this.announced.lock().unwrap() = None;
                this.ctx.request_repaint();
            } else if here && let Some(open) = this.viewing.lock().unwrap().chat.clone() {
                this.watch_person(&open);
            }
        });
    }

    pub fn presence(&self, jid: &str) -> Option<Presence> {
        self.presence.lock().unwrap().get(jid).copied()
    }

    /// Asks to hear when this person is online or types.
    pub fn watch_person(&self, chat: &str) {
        let (Some(client), Ok(jid)) = (self.client(), chat.parse::<Jid>()) else { return };
        if self.status() == Status::Online && !store::is_group(chat) {
            self.rt.spawn(async move {
                if let Err(e) = client.presence().subscribe(&jid).await {
                    eprintln!("could not ask who is online: {e}");
                }
            });
        }
    }

    /// Who is typing or recording in this chat, with the address their photo has.
    pub fn typers(&self, chat: &str) -> Vec<(String, ChatActivity)> {
        let typing = self.typing.lock().unwrap();
        let here = typing.iter().filter(|((c, _), (_, since))| c == chat && since.elapsed() < TYPING);
        let mut all: Vec<_> = here.map(|((_, person), (activity, _))| (self.store.canonical(person).unwrap_or_else(|_| person.clone()), *activity)).collect();
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all
    }

    /// Who is typing in each chat right now, in words.
    pub fn typing(&self) -> HashMap<String, String> {
        let mut typing = self.typing.lock().unwrap();
        typing.retain(|_, (_, since)| since.elapsed() < TYPING);
        let mut out = HashMap::new();
        for ((chat, person), (activity, _)) in typing.iter() {
            let doing = if *activity == ChatActivity::RecordingAudio { "recording a voice message…" } else { "typing…" };
            let text = if store::is_group(chat) { format!("{} is {doing}", self.store.name(person).unwrap_or_default()) } else { doing.to_owned() };
            out.insert(chat.clone(), text);
        }
        out
    }

    /// Unpacks a stored message for drawing.
    pub fn row(&self, chat: &str, msg: Msg) -> Row {
        let message = msg.media.as_deref().and_then(|bytes| codec::message_decode(bytes).ok());
        let context = message.as_ref().and_then(|m| m.context_info());
        let quote = context.and_then(|c| {
            let (id, quoted) = (c.stanza_id.clone()?, c.quoted_message.as_option()?);
            let author = c.participant.as_deref().unwrap_or_default();
            let own = self.store.is_own(chat, &id).ok().flatten().unwrap_or(false);
            let status = c.remote_jid.as_deref() == Some(STATUS);
            let own = own || self.client().is_some_and(|c| [c.pn(), c.lid()].into_iter().flatten().any(|jid| jid.to_non_ad_string() == author));
            let mut name = if own { "You".into() } else { self.store.name(author).unwrap_or_default() };
            if status {
                name += " · Status";
            }
            Some(Quote { id, name, text: describe(quoted).unwrap_or_else(|| "Message".into()) })
        });
        Row { media: message.as_ref().and_then(Media::of), forwarded: context.is_some_and(|c| c.is_forwarded == Some(true)), quote, msg }
    }

    /// Copies photos and videos out of the app, downloading what is missing first.
    pub fn save_as(self: &Arc<Self>, items: Vec<(Msg, PathBuf)>) {
        let this = self.clone();
        self.rt.spawn(async move {
            let (mut saved, mut problem) = (0, None);
            for (m, to) in &items {
                let done = async {
                    let message = whole(m).ok_or("This file is only on your phone")?;
                    let from = this.media_path(&Media::of(&message).ok_or("This is not a file")?);
                    if !from.exists() {
                        let client = this.client().ok_or("Not connected yet")?;
                        this.download(&client, &message, &from, None).await?;
                    }
                    tokio::fs::copy(&from, to).await?;
                    Ok::<_, Error>(())
                };
                match done.await {
                    Ok(()) => saved += 1,
                    Err(e) => problem = Some(e),
                }
            }
            let folder = items.first().and_then(|(_, to)| to.parent()).map(|p| p.display().to_string()).unwrap_or_default();
            this.tell(match problem {
                Some(e) => format!("Saved {saved} of {}: {e}", items.len()),
                None if saved == 1 => format!("Saved to {folder}"),
                None => format!("Saved {saved} files to {folder}"),
            });
        });
    }

    /// Shows a line to the user.
    fn tell(&self, text: String) {
        *self.notice.lock().unwrap() = Some(text);
        self.ctx.request_repaint();
    }

    pub fn take_notice(&self) -> Option<String> {
        self.notice.lock().unwrap().take()
    }

    /// Whether a photo or video is on disk.
    pub fn has(&self, path: &Path) -> bool {
        if let Some(known) = self.files.lock().unwrap().get(path) {
            return *known;
        }
        let there = path.exists();
        self.files.lock().unwrap().insert(path.to_owned(), there);
        there
    }

    /// Resends a failed message under its old id, so the recipient cannot get it twice.
    pub fn retry(self: &Arc<Self>, chat: &str, m: &Msg) -> Result<(), Error> {
        let client = self.client().ok_or("Not connected yet")?;
        let message = match &m.media {
            Some(bytes) => codec::message_decode(bytes)?,
            None => wa::Message::text(&m.text),
        };
        self.store.set_status(chat, &m.id, store::PENDING)?;
        self.changed();
        self.rt.spawn(self.clone().deliver(client, chat.to_owned(), m.id.parse()?, message));
        Ok(())
    }

    /// Shows the message at once, then sends it.
    pub(crate) fn queue(self: &Arc<Self>, client: &Arc<Client>, chat: &str, message: wa::Message) -> Result<(), Error> {
        let id = client.generate_message_id();
        let mut msg = Msg {
            id: id.to_string(),
            from_me: true,
            text: describe(&message).unwrap_or_default(),
            status: store::PENDING,
            media: if chat == STATUS { Some(codec::message_to_vec(&message)) } else { keep_bytes(&message) },
            ..Default::default()
        };
        let wire = self.store.wire(chat)?;
        self.store.write(|tx| {
            msg.ts = tx.time_to_send(chat, now().as_secs() as i64)?;
            tx.add_message(chat, &msg)?;
            if chat == STATUS { Ok(()) } else { tx.touch_chat(&wire, None, msg.ts, 0) }
        })?;
        self.changed();
        self.rt.spawn(self.clone().deliver(client.clone(), chat.to_owned(), id, message));
        Ok(())
    }

    async fn deliver(self: Arc<Self>, client: Arc<Client>, chat: String, id: MessageId, message: wa::Message) {
        let status = match self.upload_and_send(&client, &chat, &id, message).await {
            Ok(()) => store::SENT,
            Err(e) => {
                eprintln!("send failed: {e}");
                store::FAILED
            }
        };
        if status == store::SENT {
            self.rt.spawn(self.clone().note_members(chat.clone(), id.to_string()));
        }
        // Learning the contact's phone number meanwhile moves the chat to a new key.
        let chat = self.store.canonical(&chat).unwrap_or(chat);
        if let Err(e) = self.store.set_status(&chat, id.as_ref(), status) {
            eprintln!("could not save the send result: {e}");
        }
        self.changed();
    }

    /// Notes who is in a group when a message goes there, as people join and leave later.
    async fn note_members(self: Arc<Self>, chat: String, id: String) {
        let Some(client) = self.client().filter(|_| store::is_group(&chat)) else { return };
        let noted = async {
            let own = [client.pn(), client.lid()].map(|jid| jid.map(|jid| jid.to_non_ad_string()));
            let group = client.groups().routing_info(&chat.parse()?).await?;
            let people: Vec<String> = group.participants.iter().map(|p| p.to_non_ad_string()).filter(|p| !own.contains(&Some(p.clone()))).collect();
            Ok::<_, Error>(self.store.sent_to(&chat, &id, &people)?)
        };
        match noted.await {
            Ok(()) => self.changed(),
            Err(e) => eprintln!("could not note who a message went to: {e}"),
        }
    }

    async fn upload_and_send(&self, client: &Arc<Client>, chat: &str, id: &MessageId, mut message: wa::Message) -> Result<(), Error> {
        let jid: Jid = chat.parse()?;
        // Pictures, videos and sound name these fields alike but share no trait for setting them.
        macro_rules! upload {
            ($field:ident, $kind:expr) => {
                if message.$field.as_option().is_some_and(|m| m.direct_path.is_none()) {
                    let media = Media::of(&message).ok_or("This file is damaged")?;
                    let bytes = tokio::fs::read(self.media_path(&media)).await?;
                    let up = client.upload(bytes, $kind, Default::default()).await?;
                    if let Some(m) = message.$field.as_option_mut() {
                        m.url = Some(up.url);
                        m.direct_path = Some(up.direct_path);
                        m.media_key = Some(up.media_key.to_vec());
                        m.file_sha256 = Some(up.file_sha256.to_vec());
                        m.file_enc_sha256 = Some(up.file_enc_sha256.to_vec());
                        m.file_length = Some(up.file_length);
                        m.media_key_timestamp = Some(up.media_key_timestamp);
                        up.streaming_sidecar
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
        }
        let before = message.clone();
        upload!(image_message, MediaType::Image);
        let sidecar = upload!(video_message, MediaType::Video);
        if let Some(video) = message.video_message.as_option_mut().filter(|_| sidecar.is_some()) {
            video.streaming_sidecar = sidecar;
        }
        let sidecar = upload!(audio_message, MediaType::Audio);
        if let Some(audio) = message.audio_message.as_option_mut().filter(|_| sidecar.is_some()) {
            audio.streaming_sidecar = sidecar;
        }
        if message != before {
            self.store.set_media(chat, id.as_ref(), &codec::message_to_vec(&message))?;
        }
        if chat == STATUS {
            let audience = self.audience()?;
            let options = StatusSendOptions::default().with_message_id(id.clone()).with_privacy(audience.privacy);
            client.status().send_raw(message, &audience.people, options).await?;
            return Ok(());
        }
        let options = SendOptions::default().with_message_id(id.clone());
        client.send(SendRequest::new(&jid, message).with_options(options)).await?;
        Ok(())
    }

    /// Converts files one after the other, sending each as soon as it is ready.
    /// The caption and the quote go with the first.
    pub fn send_files(self: &Arc<Self>, chat: &str, files: Vec<Outgoing>, caption: &str, answers: Option<&Msg>) -> Result<(), Error> {
        self.client().ok_or("Not connected yet")?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let jobs: Vec<_> = files.into_iter().map(|file| (NEXT.fetch_add(1, Ordering::SeqCst), file)).collect();
        self.jobs.lock().unwrap().extend(jobs.iter().map(|(id, file)| Job {
            id: *id,
            chat: chat.to_owned(),
            name: match file {
                Outgoing::File(path, _) => path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                Outgoing::Voice(_) => "Voice message".into(),
            },
            progress: 0.0,
            error: None,
        }));
        let (this, chat, mut caption, mut answers) = (self.clone(), chat.to_owned(), caption.to_owned(), answers.cloned());
        self.rt.spawn(async move {
            for (id, file) in jobs {
                let (caption, answers) = (std::mem::take(&mut caption), answers.take());
                let _turn = this.converting.lock().await;
                if !this.progress(id, 0.0) {
                    continue; // canceled while waiting
                }
                let worker = this.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let folder = worker.dir.join("media");
                    match file {
                        Outgoing::File(path, format) => media::prepare(&path, format, &caption, &folder, &|done| worker.progress(id, done)),
                        Outgoing::Voice(samples) => media::prepare_voice(&samples, &folder),
                    }
                })
                .await
                .map_err(Error::from)
                .flatten();
                if !this.progress(id, 1.0) {
                    continue; // canceled at the last moment
                }
                // The connection may have been replaced during a long conversion.
                let result = result.and_then(|mut message| {
                    let client = this.client().ok_or("The connection was lost. Attach the file again.")?;
                    // The chat may have moved from its LID to its phone number, too.
                    let chat = this.store.canonical(&chat)?;
                    if let Some(m) = &answers {
                        this.quote(&client, &chat, &mut message, m)?;
                    }
                    this.queue(&client, &chat, message)
                });
                let mut jobs = this.jobs.lock().unwrap();
                match (result, jobs.iter_mut().find(|j| j.id == id)) {
                    (Err(e), Some(job)) => job.error = Some(e.to_string()),
                    _ => jobs.retain(|j| j.id != id),
                }
                drop(jobs);
                this.ctx.request_repaint();
            }
        });
        Ok(())
    }

    /// Returns false once the job was canceled.
    fn progress(&self, id: u64, done: f32) -> bool {
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs.iter_mut().find(|j| j.id == id);
        self.ctx.request_repaint();
        job.map(|j| j.progress = done).is_some()
    }

    pub fn jobs(&self, chat: &str) -> Vec<Job> {
        self.jobs.lock().unwrap().iter().filter(|j| j.chat == chat).cloned().collect()
    }

    /// Cancels a conversion, or dismisses its error.
    pub fn drop_job(&self, id: u64) {
        self.jobs.lock().unwrap().retain(|j| j.id != id);
    }

    pub fn media_dir(&self) -> PathBuf {
        self.dir.join("media")
    }

    pub fn media_path(&self, media: &Media) -> PathBuf {
        self.media_dir().join(&media.file)
    }

    pub fn fetch_state(&self, media: &Media) -> Option<Fetch> {
        self.fetches.lock().unwrap().get(&media.file).cloned()
    }

    /// Downloads a received picture or video. The library checks it against the hash in its name.
    pub fn fetch(self: &Arc<Self>, media: &Media, message: &[u8]) {
        let (Some(client), Ok(message)) = (self.client(), codec::message_decode(message)) else { return };
        if self.status() != Status::Online || self.fetches.lock().unwrap().insert(media.file.clone(), Fetch::Running) == Some(Fetch::Running) {
            return;
        }
        let (this, name, path) = (self.clone(), media.file.clone(), self.media_path(media));
        let video = (media.kind == Kind::Video).then_some(f64::from(media.seconds));
        self.rt.spawn(async move {
            match this.download(&client, &message, &path, video).await {
                Ok(()) => {
                    this.files.lock().unwrap().clear();
                    this.fetches.lock().unwrap().remove(&name)
                }
                Err(e) => {
                    eprintln!("download failed: {e}");
                    this.fetches.lock().unwrap().insert(name, Fetch::Failed)
                }
            };
            this.ctx.request_repaint();
        });
    }

    async fn download(&self, client: &Client, message: &wa::Message, path: &Path, video: Option<f64>) -> Result<(), Error> {
        let m = message.get_base_message();
        let source: &(dyn Downloadable + Sync) = if let Some(image) = m.image_message.as_option() {
            image
        } else if let Some(video) = m.video_message.as_option() {
            video
        } else if let Some(sound) = m.audio_message.as_option() {
            sound
        } else {
            m.sticker_message.as_option().ok_or("Nothing to download")?
        };
        let bytes = client.download(source, DownloadLimits::new(DOWNLOAD_LIMIT, DOWNLOAD_LIMIT)).await?;
        save_whole(path, &bytes)?;
        if let Some(seconds) = video {
            let path = path.to_owned();
            // Only for looks: without FFmpeg the small preview in the message stays.
            tokio::task::spawn_blocking(move || media::make_poster(&path, seconds).map(drop).map_err(|e| eprintln!("no poster: {e}"))).await.ok();
        }
        Ok(())
    }

    pub(crate) fn avatar_path(&self, jid: &str) -> PathBuf {
        let safe = jid.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        self.dir.join("avatars").join(format!("{safe}.jpg"))
    }

    /// Where a chat's photo is. The first call for each chat also looks for one online.
    pub fn avatar(self: &Arc<Self>, jid: &str) -> Option<PathBuf> {
        let path = self.avatar_path(jid);
        if self.has(&path) {
            return Some(path);
        }
        if self.status() == Status::Online
            && let Some(client) = self.client()
            && self.avatars.lock().unwrap().insert(jid.to_owned())
        {
            let (this, jid, path) = (self.clone(), jid.to_owned(), path.clone());
            self.rt.spawn(async move {
                let _slot = this.avatar_slots.acquire().await;
                match load_avatar(&client, &jid, ProfilePictureType::Preview).await {
                    Ok(Some(bytes)) => {
                        if let Err(e) = save_whole(&path, &bytes) {
                            eprintln!("could not save a profile photo: {e}");
                        }
                        this.files.lock().unwrap().remove(&path);
                        this.ctx.request_repaint();
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("could not load a profile photo: {e}"),
                }
            });
        }
        None
    }

    pub fn full_photo_path(&self, jid: &str) -> PathBuf {
        self.avatar_path(&format!("full_{jid}"))
    }

    pub(crate) async fn load_full_photo(&self, jid: &str) -> Result<(), Error> {
        let path = self.full_photo_path(jid);
        let Some(client) = self.client().filter(|_| !self.has(&path)) else { return Ok(()) };
        if let Some(bytes) = load_avatar(&client, jid, ProfilePictureType::Full).await? {
            save_whole(&path, &bytes)?;
            self.files.lock().unwrap().remove(&path);
        }
        Ok(())
    }

    pub fn own_name(&self) -> String {
        self.client().map(|c| c.push_name()).filter(|name| !name.is_empty()).unwrap_or_else(|| "You".into())
    }

    /// Shows a note that goes away by itself.
    pub fn say(&self, text: String) {
        *self.notice.lock().unwrap() = Some(text);
        self.ctx.request_repaint();
    }

    pub fn take_new_avatars(&self) -> Vec<PathBuf> {
        std::mem::take(&mut self.new_avatars.lock().unwrap())
    }

    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// Clears the badge and sends read receipts, following the account's privacy setting.
    pub fn mark_read(self: &Arc<Self>, chat: &str) -> Result<(), Error> {
        let Some(client) = self.client() else { return Ok(()) };
        let Some(unread) = self.store.take_unread(chat)? else { return Ok(()) };
        notify::hide(chat);
        self.changed();
        let jid: Jid = unread.wire.parse()?;
        let (this, chat, count) = (self.clone(), chat.to_owned(), unread.ids.len());
        let mut by_sender: HashMap<String, Vec<String>> = HashMap::new();
        for (sender, id) in unread.ids {
            by_sender.entry(sender).or_default().push(id);
        }
        self.rt.spawn(async move {
            for (sender, ids) in by_sender {
                let sender = sender.parse::<Jid>().ok().filter(|_| store::is_group(&unread.wire));
                let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                if let Err(e) = client.mark_as_read(&jid, sender.as_ref(), &ids).await {
                    eprintln!("could not send read receipts: {e}");
                    // Unread again, so that they are sent when the chat is next looked at. The wait keeps this from going in circles.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    if let Err(e) = this.store.untake(&chat, count) {
                        eprintln!("could not mark a chat as unread: {e}");
                    }
                    return this.changed();
                }
            }
        });
        Ok(())
    }

    pub fn new_qr(&self) {
        self.retry.notify_one();
    }

    /// Flushes the encryption state before the process ends.
    pub fn shutdown(&self) {
        // Stops a running conversion.
        self.jobs.lock().unwrap().clear();
        if let Some(client) = self.client() {
            self.rt.block_on(async {
                self.leave_call().await;
                // Cutting this short loses the newest encryption state, and with it the session with the phone.
                let _ = tokio::time::timeout(Duration::from_secs(20), client.shutdown()).await;
            });
        }
    }

    pub(crate) fn client(&self) -> Option<Arc<Client>> {
        self.client.lock().unwrap().clone()
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn set_status(&self, status: Status) {
        *self.status.lock().unwrap() = status;
        self.ctx.request_repaint();
    }

    /// Grows on every stored change, so the interface knows when to reload.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst)
    }

    pub(crate) fn changed(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.ctx.request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_is_asked_for_as_one_of_the_phone() {
        let (own, own_lid, friend): (Jid, Jid, Jid) = ("1@s.whatsapp.net".parse().unwrap(), "9@lid".parse().unwrap(), "5@lid".parse().unwrap());
        let node = fanout(&own_lid, &friend, "M", 7);
        let info = whatsapp_rust::wacore::messages::parse_message_info(&node.as_node_ref(), &own, Some(&own_lid)).unwrap();
        assert!(info.source.is_self_fanout());
        assert_eq!((info.id.as_str(), info.timestamp.as_secs(), info.source.recipient.as_ref()), ("M", 7, Some(&friend)));
    }

    #[test]
    fn a_pin_names_its_message_and_its_end() {
        let pin = |kind, seconds| {
            let (mut message, mut pin) = (wa::Message::default(), a_pin());
            pin.r#type = Some(kind);
            message.pin_in_chat_message = Some(pin).into();
            let mut context = wa::MessageContextInfo::default();
            context.message_add_on_duration_in_secs = seconds;
            message.message_context_info = Some(context).into();
            assert_eq!(describe(&message), None, "a pin is no message of its own");
            pin_of(&message, 100).map(|(id, until)| (id.to_owned(), until))
        };
        use pin_in_chat_message::Type;
        assert_eq!(pin(Type::PIN_FOR_ALL, Some(60)), Some(("M".into(), 160)));
        assert_eq!(pin(Type::PIN_FOR_ALL, Some(0)), Some(("M".into(), i64::MAX)));
        assert_eq!(pin(Type::UNPIN_FOR_ALL, Some(0)), Some(("M".into(), 0)));
        assert_eq!(pin_of(&wa::Message::text("hi"), 100), None);
    }

    fn a_pin() -> wa::message::PinInChatMessage {
        let (mut pin, mut key) = (wa::message::PinInChatMessage::default(), wa::MessageKey::default());
        key.id = Some("M".into());
        pin.key = Some(key).into();
        pin
    }

    #[test]
    fn describes_content_and_skips_protocol_traffic() {
        assert_eq!(describe(&wa::Message::text("hi 👋")).as_deref(), Some("hi 👋"));
        let mut photo = wa::Message::default();
        photo.image_message = Some(wa::message::ImageMessage::default()).into();
        assert_eq!(describe(&photo).as_deref(), Some("Photo"));
        photo.image_message.as_option_mut().unwrap().caption = Some("beach".into());
        assert_eq!(describe(&photo).as_deref(), Some("Photo: beach"));
        let mut reaction = wa::Message::default();
        reaction.reaction_message = Some(wa::message::ReactionMessage::default()).into();
        assert_eq!(describe(&reaction), None);
    }

    #[test]
    fn an_edit_changes_only_the_words() {
        let stored = |message: &wa::Message| Msg {
            from_me: true,
            ts: 1000,
            status: store::SENT,
            text: describe(message).unwrap(),
            media: keep_bytes(message),
            ..Default::default()
        };
        let mut photo = wa::Message::default();
        let mut image = wa::message::ImageMessage::default();
        (image.caption, image.url) = (Some("beech".into()), Some("file".into()));
        photo.image_message = Some(image).into();
        let mut answer = wa::Message::default();
        let mut long = wa::message::ExtendedTextMessage::default();
        long.text = Some("yse".into());
        answer.extended_text_message = Some(long).into();
        answer.set_context_info(build_quote_context("ID", "1@s.whatsapp.net", &wa::Message::text("coming?")));
        for message in [&photo, &answer, &wa::Message::text("hi")] {
            assert!(editable(&stored(message), 1899) && !editable(&stored(message), 1900));
        }
        let new = reword(&photo, "beach").unwrap();
        assert_eq!((describe(&new).as_deref(), new.image_message.as_option().unwrap().url.as_deref()), (Some("Photo: beach"), Some("file")));
        let new = reword(&answer, "yes").unwrap();
        assert_eq!((new.text_content(), new.context_info().unwrap().stanza_id.as_deref()), (Some("yes"), Some("ID")));
        assert!(!editable(&stored(&answer.prepare_for_forward()), 1001), "forwarded messages stay as they are");
        assert!(!editable(&Msg { from_me: false, ..stored(&photo) }, 1001));
        photo.image_message.as_option_mut().unwrap().caption = None;
        assert!(!editable(&stored(&photo), 1001), "nothing to edit");

        let store = Store::open(Path::new(":memory:")).unwrap();
        let chat = "1@s.whatsapp.net";
        store.write(|tx| tx.add_message(chat, &Msg { id: "A".into(), ..stored(&answer) })).unwrap();
        store.write(|tx| apply_edit(tx, chat, "A", Revoker::Me, 5, &wa::Message::text("yes"))).unwrap();
        let after = store.messages(chat, 1, "").unwrap().remove(0);
        assert_eq!((after.text.as_str(), after.edited), ("yes", true));
        assert!(whole(&after).unwrap().context_info().is_some(), "the quote stays");
    }

    #[test]
    fn only_whole_messages_are_forwarded() {
        let msg = |text: &str, status| Msg { text: text.into(), status, ..Default::default() };
        assert!(whole(&msg("hello", store::SENT)).is_some());
        assert!(whole(&msg("Photos are great", store::SENT)).is_some());
        for (text, status) in [("Photo: beach", store::SENT), ("Document", store::SENT), (WAITING, store::SENT), ("Missed voice call", store::CALL)] {
            assert!(whole(&msg(text, status)).is_none(), "{text}");
        }
    }

    #[test]
    fn plain_text_is_stored_without_its_encoding() {
        let mut long = wa::message::ExtendedTextMessage::default();
        long.text = Some("yes".into());
        let mut answer = wa::Message::default();
        answer.extended_text_message = Some(long).into();
        assert!(keep_bytes(&wa::Message::text("hi")).is_none() && keep_bytes(&answer).is_none());
        let forwarded = answer.prepare_for_forward();
        assert!(keep_bytes(&forwarded).is_some());
        answer.set_context_info(build_quote_context("ID", "1@s.whatsapp.net", &wa::Message::text("coming?")));
        let back: wa::Message = codec::message_decode(&keep_bytes(&answer).unwrap()).unwrap();
        let context = back.context_info().unwrap();
        assert_eq!((context.stanza_id.as_deref(), describe(context.quoted_message.as_option().unwrap()).as_deref()), (Some("ID"), Some("coming?")));
        let mut once = wa::Message::default();
        let mut image = wa::message::ImageMessage::default();
        image.view_once = Some(true);
        once.image_message = Some(image).into();
        assert!(keep_bytes(&once).is_none(), "a view-once picture must not be kept");
        assert_eq!(describe(&once).as_deref(), Some("View once photo"));
        for kind in ["Photo", "Video", "Voice message", "Audio", "Message"] {
            let text = view_once(kind);
            assert!(store::VIEW_ONCE.contains(&text.as_str()));
            assert!(whole(&Msg { text, status: store::SENT, ..Default::default() }).is_none(), "nothing to forward");
        }
    }
}
