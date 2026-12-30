//! Voice and video calls with one person or a group. The library carries the call; this connects it to the devices and the interface.
use crate::av::{Camera, Mic, Screen, Speaker, Tone};
use crate::notify::New;
use crate::sound::{self, Ringing, Slot};
use crate::store::{self, Msg};
use crate::wa::{Error, Status, Wa};
use eframe::egui::{self, ColorImage, UserAttentionType, ViewportCommand};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use whatsapp_rust::Jid;
use whatsapp_rust::async_channel::{self, Receiver, Sender};
use whatsapp_rust::types::call::{CallAction, IncomingCall, MissedCall};
use whatsapp_rust::voip::{CallEvent, CallHandle, KeyframeUrgency, VideoFrame, VideoState, VideoUpgradeToken};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    /// Someone is calling and this side has not answered.
    Incoming,
    /// The other phone is ringing.
    Calling,
    Connecting,
    Active(Instant),
    /// Stays on screen for a moment to say why.
    Ended,
}

/// Someone else in a group call.
#[derive(Clone)]
pub struct Person {
    /// As the library names them, which is also the key of their pictures.
    pub id: String,
    pub chat: String,
    pub name: String,
    pub muted: bool,
}

/// What the interface shows.
#[derive(Clone)]
pub struct Call {
    pub chat: String,
    pub name: String,
    pub group: bool,
    /// Who else is in the group call right now.
    pub people: Vec<Person>,
    /// Who started a group call that is ringing here.
    pub caller: Option<String>,
    pub video: bool,
    pub phase: Phase,
    pub muted: bool,
    pub peer_muted: bool,
    pub camera: bool,
    pub peer_camera: bool,
    /// The other side asked to add video.
    pub asked: bool,
    /// Why it ended, or what went wrong on the way.
    pub note: Option<String>,
}

struct Live {
    /// Tells this call from the ones before it when slow work finishes.
    n: u64,
    call: Call,
    offer: Option<IncomingCall>,
    id: Option<String>,
    handle: Option<CallHandle>,
    request: Option<VideoUpgradeToken>,
    /// The connection for sound and video is up. In a group call that says nothing about others being there.
    linked: bool,
    /// Opening or closing the camera takes a moment, during which the button must not start another.
    switching: bool,
    /// This side has no camera but asked for theirs.
    only_theirs: bool,
    /// Stands in for a missing camera: never sends a picture, but must stay open.
    no_pictures: Option<Sender<Vec<u8>>>,
    ringing: Option<Ringing>,
    speaker: Option<Speaker>,
    mic: Option<Mic>,
    camera: Option<Camera>,
}

/// The newest pictures not yet drawn, by [`Person::id`], or under an empty name in a call with one person.
/// The number is the quarter turns that set the picture upright.
pub type Pictures = HashMap<String, (ColorImage, u8)>;

/// WhatsApp's limit, this side included.
const MOST_PEOPLE: usize = 32;

#[derive(Default)]
pub struct Calls {
    live: Mutex<Option<Live>>,
    peers: Mutex<Pictures>,
    own: Mutex<Option<ColorImage>>,
}

/// How long the other phone may ring.
const PATIENCE: Duration = Duration::from_secs(60);

impl Calls {
    fn live(&self) -> MutexGuard<'_, Option<Live>> {
        self.live.lock().unwrap()
    }

    /// Runs `f` unless call `n` is over.
    fn with<T>(&self, n: u64, f: impl FnOnce(&mut Live) -> T) -> Option<T> {
        self.live().as_mut().filter(|l| l.n == n && l.call.phase != Phase::Ended).map(f)
    }
}

/// Keeps slow device calls off the threads that carry the network.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Result<T, Error> {
    tokio::task::spawn_blocking(f).await?
}

impl Wa {
    pub fn call(&self) -> Option<Call> {
        self.calls.live().as_ref().map(|l| l.call.clone())
    }

    /// The newest pictures of the others and of this side, when they changed.
    pub fn call_pictures(&self) -> (Pictures, Option<ColorImage>) {
        (std::mem::take(&mut *self.calls.peers.lock().unwrap()), self.calls.own.lock().unwrap().take())
    }

    /// Fails while another call is going on.
    fn begin(&self, chat: String, video: bool, phase: Phase, offer: Option<IncomingCall>) -> Result<u64, Error> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let chats = self.store.chats("")?;
        let name = chats.into_iter().find(|c| c.jid == chat).map(|c| c.name);
        let group = store::is_group(&chat) || offer.as_ref().is_some_and(|o| o.group.is_some());
        let caller = match &offer {
            Some(offer) if group => Some(self.store.name(&offer.action.call_creator().to_non_ad_string())?),
            _ => None,
        };
        let name = name.or_else(|| offer.as_ref()?.notify.clone()).unwrap_or_else(|| store::fallback_name(&chat));
        let mut live = self.calls.live();
        if live.as_ref().is_some_and(|l| l.call.phase != Phase::Ended) {
            return Err("You are already in a call".into());
        }
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        *live = Some(Live {
            n,
            call: Call {
                chat,
                name,
                group,
                people: vec![],
                caller,
                video,
                phase,
                muted: false,
                peer_muted: false,
                camera: false,
                peer_camera: video,
                asked: false,
                note: None,
            },
            id: offer.as_ref().map(|o| o.action.call_id().to_owned()),
            offer,
            handle: None,
            request: None,
            linked: false,
            switching: false,
            only_theirs: false,
            no_pictures: None,
            ringing: None,
            speaker: None,
            mic: None,
            camera: None,
        });
        drop(live);
        self.call_pictures();
        self.ctx.request_repaint();
        Ok(n)
    }

    pub fn start_call(self: &Arc<Self>, chat: &str, video: bool) -> Result<(), Error> {
        if self.status() != Status::Online {
            return Err("Not connected yet".into());
        }
        let n = self.begin(chat.to_owned(), video, Phase::Calling, None)?;
        self.rt.spawn(self.clone().connect(n, chat.to_owned(), video, None));
        Ok(())
    }

    pub fn answer(self: &Arc<Self>) {
        let mut live = self.calls.live();
        let Some(l) = live.as_mut().filter(|l| l.call.phase == Phase::Incoming) else { return };
        l.call.phase = Phase::Connecting;
        l.ringing = None;
        Self::forget_call();
        self.rt.spawn(self.clone().connect(l.n, l.call.chat.clone(), l.call.video, l.offer.clone()));
    }

    async fn connect(self: Arc<Self>, n: u64, chat: String, video: bool, offer: Option<IncomingCall>) {
        if let Err(e) = self.try_connect(n, &chat, video, offer).await {
            eprintln!("call failed: {e}");
            self.end(n, &e.to_string());
        }
    }

    async fn try_connect(self: &Arc<Self>, n: u64, chat: &str, video: bool, offer: Option<IncomingCall>) -> Result<(), Error> {
        let client = self.client().ok_or("Not connected yet")?;
        let jid: Jid = chat.parse()?;
        if offer.is_none() && store::is_group(chat) {
            match client.groups().routing_info(&jid).await?.participants.len() {
                0 | 1 => return Err("There is nobody else in this group".into()),
                2..=MOST_PEOPLE => {}
                _ => return Err(format!("This group is too big. A call can have {MOST_PEOPLE} people.").into()),
            }
        }
        let speaker = blocking(|| Speaker::open(Tone::None)).await?;
        let (sound_out, heard) = (speaker.frames.clone(), speaker.heard.clone());
        let (mic, sound_in) = blocking(move || Mic::open(heard)).await?;
        // Without a camera, a video call still shows the other side.
        let filming = if video { self.open_camera(n).await } else { None };
        let kept = self.calls.with(n, |l| {
            (l.mic, l.speaker) = (Some(mic), Some(speaker));
            // A missing camera is no problem here, and the button shows that it is off.
            l.call.note = None;
        });
        if kept.is_none() {
            return Ok(()); // hung up meanwhile
        }
        let pictures = filming.unwrap_or_else(|| self.no_pictures(n));
        let handle = match &offer {
            Some(offer) => {
                let accept = client.voip();
                let accept = accept.accept(offer).audio_opus(sound_in, sound_out);
                if video { accept.video(pictures, self.screen(n)) } else { accept }.start().await
            }
            None if store::is_group(chat) => {
                let call = client.voip();
                let call = call.group_call_by_id(&jid).audio_opus(sound_in, sound_out);
                if video { call.video(pictures, self.screen(n)) } else { call }.start().await
            }
            None => {
                let call = client.voip();
                let call = call.call(&jid).audio_opus(sound_in, sound_out);
                if video { call.video(pictures, self.screen(n)) } else { call }.start().await
            }
        }
        .map_err(|e| format!("Could not connect the call: {e}"))?;
        let kept = self.calls.with(n, |l| {
            l.id = Some(handle.call_id().to_owned());
            l.handle = Some(handle.clone());
            if let (Phase::Calling, Some(speaker)) = (l.call.phase, &l.speaker) {
                speaker.tone(Tone::Waiting);
            }
            l.call.muted
        });
        match kept {
            // The button was pressed before there was a call to mute.
            Some(true) => drop(handle.set_muted(true).await),
            Some(false) => {}
            None => {
                handle.terminate().await;
                return Ok(());
            }
        }
        let (this, watched) = (self.clone(), handle.clone());
        self.rt.spawn(async move { this.watch(n, watched).await });
        if offer.is_none() {
            let this = self.clone();
            self.rt.spawn(async move {
                tokio::time::sleep(PATIENCE).await;
                if this.calls.with(n, |l| l.call.phase == Phase::Calling) == Some(true) {
                    this.end(n, "No answer");
                    handle.terminate().await;
                }
            });
        }
        Ok(())
    }

    async fn watch(self: &Arc<Self>, n: u64, handle: CallHandle) {
        let Some(mut events) = handle.take_events() else { return };
        self.roll_call(n, &handle).await;
        loop {
            let event = tokio::select! {
                event = events.recv() => event,
                () = handle.wait_ended() => break,
            };
            let Ok(event) = event else { break };
            match event {
                CallEvent::MediaConnected => self.talk(n, &handle).await,
                CallEvent::RelayAllocated => {
                    self.calls.with(n, |l| l.linked = true);
                    self.roll_call(n, &handle).await;
                }
                // Also arrives when someone adds a third person to a call between two.
                CallEvent::GroupUpdated(_) => self.roll_call(n, &handle).await,
                // In a group, this only says that one of the others switched a camera. Their pictures show that by themselves.
                CallEvent::PeerVideoStateChanged { .. } if handle.group_state().is_some() => continue,
                CallEvent::PeerVideoStateChanged { state, upgrade_token, .. } => {
                    let stop = self.calls.with(n, |l| {
                        l.request = upgrade_token;
                        l.call.asked = l.request.is_some();
                        l.call.peer_camera = match state {
                            VideoState::Enabled | VideoState::UpgradeAccept => true,
                            // A request only turns into a picture once it is accepted.
                            VideoState::Paused => l.call.peer_camera,
                            _ => false,
                        };
                        l.call.video |= l.call.peer_camera;
                        if matches!(state, VideoState::UpgradeReject | VideoState::UpgradeRejectByTimeout) {
                            l.camera = None;
                            l.call.camera = false;
                            l.call.note = Some("They did not turn on video".into());
                            l.only_theirs = false;
                        }
                        let accepted = matches!(state, VideoState::UpgradeAccept | VideoState::Enabled) && std::mem::take(&mut l.only_theirs);
                        if accepted {
                            l.call.note = None;
                        }
                        accepted && !l.call.camera
                    });
                    // Shows them a photo rather than a black picture. Theirs keeps coming.
                    if stop == Some(true)
                        && let Err(e) = handle.stop_video().await
                    {
                        eprintln!("could not say that there is no camera: {e}");
                    }
                }
                CallEvent::PeerMuteChanged { participant, muted } => {
                    let id = participant.to_non_ad_string();
                    self.calls.with(n, |l| {
                        l.call.peer_muted = muted;
                        l.call.people.iter_mut().filter(|p| p.id == id).for_each(|p| p.muted = muted);
                    });
                }
                CallEvent::VideoKeyframeNeeded => drop(self.calls.with(n, |l| l.camera.as_ref().map(Camera::restart))),
                CallEvent::RelayAllocateFailed(_) | CallEvent::RelayAllocateTimedOut | CallEvent::RelayReconnectTimedOut | CallEvent::MediaSetupFailed(_) => {
                    eprintln!("call failed: {event:?}");
                    self.end(n, "The connection failed");
                    handle.terminate().await;
                }
                _ => continue,
            }
            self.ctx.request_repaint();
        }
        handle.wait_ended().await;
        self.end(n, "Call ended");
    }

    /// The others can be heard now.
    async fn talk(&self, n: u64, handle: &CallHandle) {
        let blind = self.calls.with(n, |l| {
            if matches!(l.call.phase, Phase::Active(_)) {
                return false;
            }
            l.call.phase = Phase::Active(Instant::now());
            if let Some(speaker) = &l.speaker {
                speaker.tone(Tone::None);
            }
            l.call.video && !l.call.camera
        });
        if blind == Some(true) {
            let _ = handle.stop_video().await;
        }
    }

    /// Notes who is in a group call.
    async fn roll_call(&self, n: u64, handle: &CallHandle) {
        let Some(roster) = handle.group_state().and_then(|g| g.snapshot().cloned()) else { return };
        let own = self.client().and_then(|c| c.lid()).map(|jid| jid.to_non_ad_string());
        let mut people = vec![];
        for person in roster.participants.iter().filter(|p| p.is_connected()) {
            let id = person.jid.to_non_ad_string();
            if own.as_ref() == Some(&id) {
                continue;
            }
            if let Some(pn) = &person.pn
                && let Err(e) = self.store.write(|tx| tx.link(&id, &pn.to_non_ad_string()))
            {
                eprintln!("could not save a phone number: {e}");
            }
            let chat = self.store.canonical(&id).unwrap_or_else(|_| id.clone());
            let name = self.store.name(&id).unwrap_or_else(|_| store::fallback_name(&chat));
            people.push(Person { id, chat, name, muted: false });
        }
        let ready = self.calls.with(n, |l| {
            for person in &mut people {
                person.muted = l.call.people.iter().any(|p| p.id == person.id && p.muted);
            }
            l.call.group = true;
            l.call.video = roster.media == "video";
            l.call.people = people;
            l.linked && !l.call.people.is_empty()
        });
        if ready == Some(true) {
            self.talk(n, handle).await;
        }
    }

    /// Says why the call is over, frees the devices, and clears the screen a little later.
    fn end(self: &Arc<Self>, n: u64, why: &str) {
        let ended = self.calls.with(n, |l| {
            let rang = l.call.phase == Phase::Incoming;
            l.call.phase = Phase::Ended;
            l.call.note = Some(why.to_owned());
            (l.call.camera, l.call.peer_camera, l.call.asked) = (false, false, false);
            (rang, (l.ringing.take(), l.speaker.take(), l.handle.take(), l.mic.take(), l.camera.take()))
        });
        let Some((rang, rest)) = ended else { return };
        Self::forget_call();
        // A call nobody answered only stops ringing.
        if !rang {
            sound::play(Slot::End);
        }
        self.ctx.request_repaint();
        let this = self.clone();
        self.rt.spawn(async move {
            drop(rest);
            tokio::time::sleep(Duration::from_secs(4)).await;
            this.calls.live().take_if(|l| l.n == n);
            this.ctx.request_repaint();
        });
    }

    /// Declines, cancels or ends the call.
    pub fn hang_up(self: &Arc<Self>) {
        let mut live = self.calls.live();
        let Some(l) = live.as_mut() else { return };
        let (n, handle) = (l.n, l.handle.clone());
        // Also when answering has begun but the call does not exist yet: the caller must not keep ringing.
        let declined = if l.call.phase == Phase::Ended { None } else { l.offer.clone() };
        drop(live);
        self.end(n, "Call ended");
        let client = self.client();
        self.rt.spawn(async move {
            if let Some(handle) = handle {
                handle.terminate().await;
            } else if let (Some(offer), Some(client)) = (declined, client)
                && let Err(e) = client.voip().reject(&offer).await
            {
                eprintln!("could not decline the call: {e}");
            }
        });
    }

    /// Tells the other side before the app closes.
    pub(crate) async fn leave_call(&self) {
        let live = self.calls.live().take();
        if let Some(handle) = live.and_then(|l| l.handle) {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle.terminate()).await;
        }
    }

    pub fn toggle_mute(self: &Arc<Self>) {
        let mut live = self.calls.live();
        let Some(l) = live.as_mut() else { return };
        l.call.muted = !l.call.muted;
        let (n, muted) = (l.n, l.call.muted);
        let Some(handle) = l.handle.clone() else { return };
        let this = self.clone();
        self.rt.spawn(async move {
            if let Err(e) = handle.set_muted(muted).await {
                eprintln!("could not tell the other side about muting: {e}");
            }
            // Show what the microphone really does.
            this.calls.with(n, |l| l.call.muted = handle.is_muted());
            this.ctx.request_repaint();
        });
    }

    /// Also accepts the other side's request to add video.
    pub fn toggle_camera(self: &Arc<Self>) {
        let mut live = self.calls.live();
        let Some(l) = live.as_mut().filter(|l| matches!(l.call.phase, Phase::Active(_)) && !l.switching && (l.call.video || !l.call.group)) else { return };
        let (n, on, Some(handle)) = (l.n, !l.call.camera, l.handle.clone()) else { return };
        l.switching = true;
        l.call.note = None;
        let this = self.clone();
        self.rt.spawn(async move {
            let result = this.switch_camera(n, on, &handle).await;
            this.calls.with(n, |l| {
                l.switching = false;
                if let Err(e) = result {
                    eprintln!("camera: {e}");
                    l.camera = None;
                    l.call.camera = false;
                    l.call.note = Some("Could not turn on video".into());
                }
            });
            this.ctx.request_repaint();
        });
    }

    async fn switch_camera(self: &Arc<Self>, n: u64, on: bool, handle: &CallHandle) -> Result<(), Error> {
        if !on {
            self.calls.with(n, |l| {
                l.call.camera = false;
                l.camera.take()
            });
            return Ok(handle.stop_video().await?);
        }
        let pictures = self.open_camera(n).await;
        let blind = pictures.is_none();
        let states = handle.video_states();
        let peer_films = states.is_some_and(|(_, peer)| peer == VideoState::Enabled);
        let waiting = states.is_some_and(|(own, _)| matches!(own, VideoState::UpgradeRequest | VideoState::UpgradeRequestV2));
        if blind {
            let asked = self.calls.with(n, |l| l.request.is_some()) == Some(true);
            if waiting && !asked {
                self.calls.with(n, |l| l.call.note = Some("Asked them to turn on video".into()));
                return Ok(());
            }
            // Their picture is here already, so only the note about the camera is left to show.
            if !asked && (peer_films || handle.group_state().is_some()) {
                return Ok(());
            }
        }
        let pictures = pictures.unwrap_or_else(|| self.no_pictures(n));
        let request = self.calls.with(n, |l| {
            // Without a camera here, it depends on them.
            l.call.video |= !blind || l.request.is_some();
            l.call.asked = false;
            l.request.take()
        });
        match request.flatten() {
            Some(token) => {
                handle.accept_video(token, pictures, self.screen(n)).await?;
                self.calls.with(n, |l| {
                    l.call.peer_camera = true;
                    if blind {
                        l.call.note = None;
                    }
                });
                if blind {
                    handle.stop_video().await?;
                }
            }
            None if peer_films => handle.resume_video(pictures, self.screen(n)).await?,
            None => {
                // Set first, since the answer can come before this returns.
                self.calls.with(n, |l| l.only_theirs = blind);
                if let Err(e) = handle.start_video(pictures, self.screen(n)).await {
                    self.calls.with(n, |l| l.only_theirs = false);
                    return Err(e.into());
                }
                if blind {
                    self.calls.with(n, |l| {
                        if l.only_theirs {
                            l.call.note = Some("Asked them to turn on video".into());
                        }
                    });
                }
            }
        }
        Ok(())
    }

    /// Takes the place of a camera that is not there.
    fn no_pictures(&self, n: u64) -> Receiver<Vec<u8>> {
        let (sender, nothing) = async_channel::bounded(1);
        self.calls.with(n, |l| l.no_pictures = Some(sender));
        nothing
    }

    async fn open_camera(self: &Arc<Self>, n: u64) -> Option<Receiver<Vec<u8>>> {
        let this = self.clone();
        let preview = move |picture| {
            *this.calls.own.lock().unwrap() = Some(picture);
            this.ctx.request_repaint();
        };
        let opened = blocking(move || Camera::open(preview)).await;
        self.calls.with(n, |l| match opened {
            Ok((camera, pictures)) => {
                l.camera = Some(camera);
                l.call.camera = true;
                Some(pictures)
            }
            Err(e) => {
                l.call.note = Some(e.to_string());
                None
            }
        })?
    }

    /// Where the library puts the other side's video.
    fn screen(self: &Arc<Self>, n: u64) -> Sender<VideoFrame> {
        let (sender, frames) = async_channel::bounded::<VideoFrame>(128);
        let this = self.clone();
        std::thread::spawn(move || {
            // Each person's video builds on their own earlier pictures.
            let mut screens = HashMap::new();
            while let Ok(frame) = frames.recv_blocking() {
                let who = frame.sender.as_ref().map(|jid| jid.to_non_ad_string()).unwrap_or_default();
                if !screens.contains_key(&who) {
                    match Screen::new() {
                        Ok(screen) => drop(screens.insert(who.clone(), screen)),
                        Err(e) => return eprintln!("no video decoder: {e}"),
                    }
                }
                let Some(screen) = screens.get_mut(&who) else { continue };
                match screen.decode(&frame.data) {
                    Ok(Some(picture)) => {
                        this.calls.peers.lock().unwrap().insert(who, (picture, frame.orientation & 3));
                        this.ctx.request_repaint();
                    }
                    Ok(None) => {}
                    Err(_) => {
                        this.calls.with(n, |l| l.handle.as_ref().map(|h| h.request_peer_keyframe(KeyframeUrgency::Immediate)));
                    }
                }
            }
        });
        sender
    }

    pub(crate) fn on_call(self: &Arc<Self>, call: &IncomingCall) -> Result<(), Error> {
        let id = call.action.call_id();
        match &call.action {
            CallAction::Offer { caller_pn, is_video, group_jid, .. } => {
                // A group call comes from the call itself; its creator is the person behind it.
                let group = group_jid.is_some() || call.group.is_some();
                let from = if group { call.action.call_creator() } else { &call.from };
                let own = self.client().and_then(|c| c.lid());
                if call.is_stale_offer() || own.is_some_and(|own| own.to_non_ad() == from.to_non_ad()) {
                    return Ok(());
                }
                let from = from.to_non_ad_string();
                let chat = match group_jid {
                    Some(jid) => jid.to_non_ad_string(),
                    None => from.clone(),
                };
                if let Some(pn) = caller_pn {
                    self.store.write(|tx| tx.link(&from, &pn.to_non_ad_string()))?;
                }
                // While in another call, this one keeps ringing on the phone.
                let Ok(n) = self.begin(self.store.canonical(&chat)?, *is_video, Phase::Incoming, Some(call.clone())) else { return Ok(()) };
                self.ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Critical));
                if let Some(call) = self.call() {
                    let kind = if call.video { "video" } else { "voice" };
                    let kind = match &call.caller {
                        Some(caller) => format!("{caller} started a group {kind} call"),
                        None => format!("Incoming {kind} call"),
                    };
                    self.announce_call(&call.chat, &call.name, &kind);
                }
                match sound::ring() {
                    // Dropped at once if it was answered in the meantime.
                    Ok(ringing) => drop(self.calls.with(n, |l| l.ringing = (l.call.phase == Phase::Incoming).then_some(ringing))),
                    Err(e) => eprintln!("cannot ring: {e}"),
                }
            }
            CallAction::Reject { reason, .. } => self.explain(id, if reason.as_deref() == Some("busy") { "Busy" } else { "Declined" }),
            CallAction::Terminate { .. } => self.end_by_id(id, "Call ended"),
            _ => {}
        }
        Ok(())
    }

    /// The library ends the call by itself, sometimes just before the reason arrives here.
    fn explain(&self, id: &str, why: &str) {
        if let Some(l) = self.calls.live().as_mut().filter(|l| l.id.as_deref() == Some(id) && l.offer.is_none() && !l.call.group) {
            l.call.note = Some(why.to_owned());
        }
        self.ctx.request_repaint();
    }

    pub(crate) fn on_missed(self: &Arc<Self>, missed: &MissedCall) -> Result<(), Error> {
        let known = self.calls.live().as_ref().filter(|l| l.id.as_deref() == Some(&missed.call_id)).map(|l| {
            let caller = l.offer.as_ref().filter(|_| l.call.group).map(|o| o.action.call_creator().to_non_ad_string());
            (l.call.video, l.call.chat.clone(), caller)
        });
        self.end_by_id(&missed.call_id, "Missed call");
        let from = missed.from.to_non_ad_string();
        let (video, chat, caller) = known.unwrap_or((false, from.clone(), None));
        let sender = caller.unwrap_or(from);
        if !store::is_chat(&chat) {
            return Ok(());
        }
        let ts = missed.timestamp.as_secs();
        let text = if video { "Missed video call" } else { "Missed call" };
        let new = New { chat: chat.clone(), sender: sender.clone(), text: text.into() };
        let msg = Msg { id: missed.call_id.clone(), sender, ts, text: text.into(), status: store::CALL, ..Default::default() };
        let added = self.store.write(|tx| {
            let added = tx.add_message(&chat, &msg)?;
            if added {
                tx.touch_chat(&chat, None, ts, 1)?;
            }
            Ok(added)
        })?;
        if added {
            // Not at once: the phone may have been the one to answer or decline.
            self.tell_late(new);
        }
        Ok(())
    }

    pub(crate) fn end_by_id(self: &Arc<Self>, id: &str, why: &str) {
        let n = self.calls.live().as_ref().filter(|l| l.id.as_deref() == Some(id)).map(|l| l.n);
        if let Some(n) = n {
            self.end(n, why);
        }
    }
}

/// How long the call has lasted, as `1:05` or `1:02:05`.
pub fn clock(since: Instant) -> String {
    let s = since.elapsed().as_secs();
    if s < 3600 { format!("{}:{:02}", s / 60, s % 60) } else { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) }
}

/// The corners of a picture in the order top left, top right, bottom right, bottom left, after `turns` clockwise quarter turns.
pub fn turned(turns: u8) -> [egui::Pos2; 4] {
    let mut corners = [egui::pos2(0.0, 0.0), egui::pos2(1.0, 0.0), egui::pos2(1.0, 1.0), egui::pos2(0.0, 1.0)];
    corners.rotate_right(usize::from(turns & 3));
    corners
}
