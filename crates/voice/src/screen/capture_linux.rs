// RustCord: Go Live capture on Linux (not from Serein).
//
// Wayland compositors don't let applications read the screen: the desktop portal
// (org.freedesktop.portal.ScreenCast, xdg-desktop-portal-{hyprland,gnome,kde,wlr}) shows
// its own picker and hands over a PipeWire stream of what the user chose. It works the same
// under X11 desktops whose portal backend supports ScreenCast (GNOME, KDE).
//
// Because the portal asks the user, the choice happens *before* Discord is asked for a
// stream (see `prepare`): the picked session waits in `PREPARED` until the share starts.
//
// System audio ("Share audio") is captured from PipeWire too: a capture node that is linked
// to every application's playback stream except RustCord's own, so viewers don't hear the
// call (their own voices) back. That is what Discord's own client and Vesktop's venmic do.
//! Screen and window capture through the desktop portal and PipeWire.
use super::{AudioChunk, MAX_AUDIO_SAMPLES, NativeSource, RawFrame, Settings, SourceId};
use pipewire as pw;
use pw::spa;
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    mpsc::{Receiver, SyncSender},
};
use std::time::{Duration, Instant};

const MAX_FRAME_WIDTH: u32 = super::MAX_SHARE_WIDTH;
const MAX_FRAME_HEIGHT: u32 = super::MAX_SHARE_HEIGHT;
/// The placeholder id the picker lists; a prepared session gets a fresh id instead.
const PICK: u64 = 1;
/// Prepared session ids start here, far from the placeholder.
static NEXT_ID: AtomicU64 = AtomicU64::new(1 << 32);
/// How long the PipeWire stream gets to agree on a picture format after the portal answers.
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

/// The picker's two entries: the portal decides what exactly gets shared.
pub(crate) fn sources() -> Result<Vec<NativeSource>, &'static str> {
    Ok(vec![
        NativeSource {
            id: SourceId::Display(PICK),
            name: "Choose a screen…".to_owned(),
        },
        NativeSource {
            id: SourceId::Window(PICK),
            name: "Choose a window…".to_owned(),
        },
    ])
}

/// The prepared source's negotiated size.
pub(crate) fn source_size(id: SourceId) -> Result<(u32, u32), &'static str> {
    let token = token(id)?;
    let prepared = PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let session = prepared
        .iter()
        .find(|session| session.id == token)
        .ok_or("Choose the screen or window to share again")?;
    session.shared.size().ok_or("Selected source dimensions are unavailable")
}

fn token(id: SourceId) -> Result<u64, &'static str> {
    match id {
        SourceId::Display(id) | SourceId::Window(id) if id != PICK => Ok(id),
        SourceId::Display(_) | SourceId::Window(_) => {
            Err("Choose the screen or window to share first")
        }
        SourceId::Camera(_) => Err("A camera is not a screen source"),
    }
}

// ---- portal ---------------------------------------------------------------------------

/// An open ScreenCast session. Closing it ends the share (the compositor's indicator goes).
struct Portal {
    proxy: ashpd::desktop::screencast::Screencast<'static>,
    session: Option<ashpd::desktop::Session<'static, ashpd::desktop::screencast::Screencast<'static>>>,
}

impl Drop for Portal {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = pollster::block_on(session.close());
        }
        let _ = &self.proxy;
    }
}

/// Ask the portal for one monitor or window. Blocks while its picker is open.
fn open_portal(window: bool) -> Result<(Portal, OwnedFd, u32), &'static str> {
    use ashpd::desktop::{
        PersistMode, ResponseError,
        screencast::{CursorMode, Screencast, SourceType},
    };
    let refused = |error: ashpd::Error| -> &'static str {
        log::warn!("go live: screen-cast portal: {error}");
        match error {
            ashpd::Error::Response(ResponseError::Cancelled) => "Screen sharing was cancelled",
            ashpd::Error::PortalNotFound(_) => {
                "No screen-sharing portal is running (install xdg-desktop-portal and your desktop's backend)"
            }
            _ => "The desktop portal refused to share the screen",
        }
    };
    pollster::block_on(async {
        let proxy = Screencast::new().await.map_err(refused)?;
        let session = proxy.create_session().await.map_err(refused)?;
        let cursors = proxy.available_cursor_modes().await.unwrap_or_default();
        let cursor = if cursors.contains(CursorMode::Embedded) {
            CursorMode::Embedded
        } else {
            CursorMode::Hidden
        };
        let available = proxy.available_source_types().await.unwrap_or_default();
        let mut types = if window {
            SourceType::Window.into()
        } else {
            SourceType::Monitor.into()
        };
        // A portal without window capture still shows its picker for monitors.
        if !available.is_empty() && !available.intersects(types) {
            types = available;
        }
        proxy
            .select_sources(&session, cursor, types, false, None, PersistMode::DoNot)
            .await
            .map_err(refused)?
            .response()
            .map_err(refused)?;
        let streams = proxy
            .start(&session, None)
            .await
            .map_err(refused)?
            .response()
            .map_err(refused)?;
        let node = streams
            .streams()
            .first()
            .map(|stream| stream.pipe_wire_node_id())
            .ok_or("Nothing was selected to share")?;
        let fd = proxy.open_pipe_wire_remote(&session).await.map_err(refused)?;
        log::info!(
            "go live: portal shares PipeWire node {node} ({}, cursor {cursor:?})",
            if window { "window" } else { "screen" }
        );
        Ok((
            Portal {
                proxy,
                session: Some(session),
            },
            fd,
            node,
        ))
    })
}

// ---- prepared sessions ---------------------------------------------------------------

/// A picked source, already streaming into PipeWire, waiting for its share to start.
struct Prepared {
    id: u64,
    shared: Arc<Shared>,
    /// The capture thread, which owns the PipeWire objects.
    thread: Option<std::thread::JoinHandle<()>>,
    _portal: Portal,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

static PREPARED: Mutex<Vec<Prepared>> = Mutex::new(Vec::new());

/// Let the user pick what to share (the portal's dialog) and start receiving it. Returns
/// the id to share it with. Blocking: call it off the UI thread.
/// `fps` caps what the compositor sends: copying a 240 Hz desktop into memory 240 times a
/// second for a 60 fps stream makes the whole desktop stutter.
pub(crate) fn prepare(source: SourceId, fps: u32) -> Result<SourceId, &'static str> {
    let window = match source {
        SourceId::Display(_) => false,
        SourceId::Window(_) => true,
        SourceId::Camera(_) => return Err("A camera is not a screen source"),
    };
    // One share at a time: a session nobody claimed (Discord refused the stream, the user
    // gave up) ends here.
    let stale = std::mem::take(&mut *PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    drop(stale);
    let (portal, fd, node) = open_portal(window)?;
    let shared = Arc::new(Shared::default());
    let (negotiated, wait) = std::sync::mpsc::sync_channel(1);
    let thread_shared = shared.clone();
    let thread = std::thread::Builder::new()
        .name("rustcord-pipewire".into())
        .spawn(move || {
            if let Err(error) = run(fd, node, fps, &thread_shared, &negotiated) {
                log::warn!("go live: PipeWire capture ended: {error}");
                let _ = negotiated.try_send(Err(error));
            }
            thread_shared.ended.store(true, Ordering::Release);
            thread_shared.stop_sink();
        })
        .map_err(|_| "Could not start screen capture")?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let prepared = Prepared {
        id,
        shared,
        thread: Some(thread),
        _portal: portal,
    };
    match wait.recv_timeout(NEGOTIATION_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err("The screen-cast stream never started"),
    }
    PREPARED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(prepared);
    Ok(if window {
        SourceId::Window(id)
    } else {
        SourceId::Display(id)
    })
}

/// End a prepared session that will not be shared after all.
pub(crate) fn release(source: SourceId) {
    let Ok(id) = token(source) else { return };
    let removed: Vec<Prepared> = {
        let mut prepared = PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (gone, kept) = std::mem::take(&mut *prepared)
            .into_iter()
            .partition(|session| session.id == id);
        *prepared = kept;
        gone
    };
    drop(removed);
}

// ---- the share ------------------------------------------------------------------------

/// What one capture session needs besides its settings (as on Windows).
pub(crate) struct Outputs {
    pub frames: SyncSender<RawFrame>,
    pub recycle: Receiver<Vec<u8>>,
    pub audio: Option<tokio::sync::mpsc::Sender<AudioChunk>>,
    /// Set by capture when the source closes or fails.
    pub stop: Arc<AtomicBool>,
    /// Secure stream media (gates system audio).
    pub ready: Arc<AtomicBool>,
    pub audio_epoch: Arc<AtomicU64>,
    /// A frame the encoder has not taken yet; capture skips frames meanwhile.
    pub pending: Arc<AtomicBool>,
    /// The worker's cancellation.
    #[allow(dead_code)]
    pub cancel: Arc<AtomicBool>,
}

/// A running share: dropping it ends capture and closes the portal session.
pub(crate) struct Capture {
    _prepared: Prepared,
}

impl Capture {
    pub(crate) fn start(settings: Settings, outputs: Outputs) -> Result<Self, &'static str> {
        if settings.width == 0
            || settings.height == 0
            || settings.width > MAX_FRAME_WIDTH
            || settings.height > MAX_FRAME_HEIGHT
            || settings.fps == 0
        {
            return Err("Invalid screen capture settings");
        }
        let id = token(settings.source)?;
        let prepared = {
            let mut prepared = PREPARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let index = prepared
                .iter()
                .position(|session| session.id == id)
                .ok_or("Choose the screen or window to share again")?;
            prepared.remove(index)
        };
        if prepared.shared.ended.load(Ordering::Acquire) {
            return Err("The selected screen or window stopped sharing");
        }
        let Outputs {
            frames,
            recycle,
            audio,
            stop,
            ready,
            audio_epoch,
            pending,
            cancel: _,
        } = outputs;
        *prepared.shared.audio.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            audio.map(|send| AudioSink {
                send,
                ready,
                epoch: audio_epoch,
            });
        *prepared.shared.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Sink {
            frames,
            recycle,
            stop,
            pending,
            next_frame: Instant::now(),
            interval: Duration::from_secs_f64(1.0 / f64::from(settings.fps)),
        });
        Ok(Self {
            _prepared: prepared,
        })
    }
}

/// Where pictures go once the share has started.
struct Sink {
    frames: SyncSender<RawFrame>,
    recycle: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    pending: Arc<AtomicBool>,
    next_frame: Instant,
    interval: Duration,
}

struct AudioSink {
    send: tokio::sync::mpsc::Sender<AudioChunk>,
    ready: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}

impl AudioSink {
    /// Queue interleaved stereo samples for the stream (dropped while it isn't secure yet
    /// or the transport is behind).
    fn push(&self, data: &[f32]) {
        if !self.ready.load(Ordering::Acquire) {
            return;
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        for part in data.chunks(MAX_AUDIO_SAMPLES) {
            let part = &part[..part.len() & !1];
            if part.is_empty() {
                continue;
            }
            let Ok(permit) = self.send.try_reserve() else {
                return;
            };
            let samples = part
                .iter()
                .map(|&sample| {
                    if sample.is_finite() {
                        sample.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    }
                })
                .collect();
            permit.send(AudioChunk { samples, epoch });
        }
    }
}

#[derive(Default)]
struct Shared {
    quit: AtomicBool,
    ended: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
    sink: Mutex<Option<Sink>>,
    audio: Mutex<Option<AudioSink>>,
}

impl Shared {
    fn size(&self) -> Option<(u32, u32)> {
        let (width, height) = (
            self.width.load(Ordering::Acquire),
            self.height.load(Ordering::Acquire),
        );
        (width > 0 && height > 0).then(|| fit_4k(width, height))
    }

    fn stop_sink(&self) {
        if let Some(sink) = self.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            sink.stop.store(true, Ordering::Release);
        }
    }

    fn wants_audio(&self) -> bool {
        self.audio
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }
}

/// The size a picture is delivered at: halved (thirded…) until it fits 3840x2160.
fn fit_4k(width: u32, height: u32) -> (u32, u32) {
    let factor = shrink_factor(width, height);
    (width / factor, height / factor)
}

fn shrink_factor(width: u32, height: u32) -> u32 {
    width
        .div_ceil(MAX_FRAME_WIDTH)
        .max(height.div_ceil(MAX_FRAME_HEIGHT))
        .max(1)
}

// ---- PipeWire -------------------------------------------------------------------------

fn pw_init() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(pw::init);
}

/// The negotiated picture format.
#[derive(Default)]
struct VideoState {
    format: spa::param::video::VideoInfoRaw,
    /// Red first in memory (RGBx/RGBA): swapped into BGRA.
    rgb_order: bool,
}

/// Capture until `shared.quit`. Reports the first negotiated format (or a failure) once.
fn run(
    fd: OwnedFd,
    node: u32,
    fps: u32,
    shared: &Arc<Shared>,
    negotiated: &SyncSender<Result<(), &'static str>>,
) -> Result<(), &'static str> {
    pw_init();
    let main_loop = pw::main_loop::MainLoopRc::new(None).map_err(|_| "PipeWire is unavailable")?;
    let context = pw::context::ContextRc::new(&main_loop, None).map_err(|_| "PipeWire is unavailable")?;
    let core = context
        .connect_fd_rc(fd, None)
        .map_err(|_| "Could not connect to the screen-cast stream")?;
    let stream = pw::stream::StreamRc::new(
        core,
        "RustCord Go Live",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|_| "Could not create the screen-cast stream")?;

    let reported = Rc::new(std::cell::Cell::new(false));
    let failed: Rc<std::cell::Cell<Option<&'static str>>> = Rc::new(std::cell::Cell::new(None));
    let (param_shared, process_shared, state_shared) = (shared.clone(), shared.clone(), shared.clone());
    let (param_reported, state_reported) = (reported.clone(), reported.clone());
    let (param_negotiated, state_negotiated) = (negotiated.clone(), negotiated.clone());
    let state_failed = failed.clone();
    let _listener = stream
        .add_local_listener_with_user_data(VideoState::default())
        .state_changed(move |_, _, old, new| {
            log::info!("go live: PipeWire stream {old:?} -> {new:?}");
            match new {
                pw::stream::StreamState::Error(_) => {
                    state_failed.set(Some("The screen-cast stream failed"));
                }
                // The portal session ended (the share was stopped from the desktop, the
                // window closed) after it had been streaming.
                pw::stream::StreamState::Unconnected if state_reported.get() => {
                    state_failed.set(Some("The selected screen or window stopped sharing"));
                }
                _ => {}
            }
            if let Some(error) = state_failed.get() {
                state_shared.ended.store(true, Ordering::Release);
                if !state_reported.replace(true) {
                    let _ = state_negotiated.try_send(Err(error));
                }
            }
        })
        .param_changed(move |_, state, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = spa::param::format_utils::parse_format(param) else {
                return;
            };
            if media_type != spa::param::format::MediaType::Video
                || media_subtype != spa::param::format::MediaSubtype::Raw
                || state.format.parse(param).is_err()
            {
                return;
            }
            let format = state.format.format();
            state.rgb_order = matches!(
                format,
                spa::param::video::VideoFormat::RGBx | spa::param::video::VideoFormat::RGBA
            );
            let size = state.format.size();
            log::info!(
                "go live: PipeWire picture {}x{} {:?}",
                size.width,
                size.height,
                format
            );
            param_shared.width.store(size.width, Ordering::Release);
            param_shared.height.store(size.height, Ordering::Release);
            if size.width > 0 && size.height > 0 && !param_reported.replace(true) {
                let _ = param_negotiated.try_send(Ok(()));
            }
        })
        .process(move |stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let size = state.format.size();
            let rgb_order = state.rgb_order;
            let Some(data) = buffer.datas_mut().first_mut() else { return };
            deliver(&process_shared, data, size.width, size.height, rgb_order);
        })
        .register()
        .map_err(|_| "Could not listen to the screen-cast stream")?;

    let format = video_format_pod(fps).ok_or("Could not describe the picture format")?;
    let mut params = [spa::pod::Pod::from_bytes(&format).ok_or("Could not describe the picture format")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|_| "Could not connect to the screen-cast stream")?;

    // System audio lives on the ordinary PipeWire connection (the portal's one only sees
    // the screen), started once the share asks for it.
    let mut audio: Option<SystemAudio> = None;
    while !shared.quit.load(Ordering::Acquire) {
        main_loop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
        if let Some(error) = failed.get() {
            return Err(error);
        }
        if audio.is_none() && shared.wants_audio() {
            audio = match SystemAudio::start(&context, shared.clone()) {
                Ok(audio) => Some(audio),
                Err(error) => {
                    // Best effort, as on Windows: the picture goes on without sound.
                    log::warn!("go live: system audio unavailable: {error}");
                    shared.audio.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                    None
                }
            };
        }
    }
    let _ = stream.disconnect();
    drop(audio);
    Ok(())
}

/// BGRx/BGRA/RGBx/RGBA in shared memory (no DMA-BUF modifiers, so compositors send
/// mappable buffers), any size, any rate.
fn video_format_pod(fps: u32) -> Option<Vec<u8>> {
    let fps = fps.clamp(1, 240);
    use spa::param::{format::FormatProperties, video::VideoFormat};
    let object = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, spa::param::format::MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: fps, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: fps, denom: 1 }
        ),
    );
    spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(object),
    )
    .ok()
    .map(|(cursor, _)| cursor.into_inner())
}

/// Hand one PipeWire picture to the encoder as BGRA, if the share wants one now.
fn deliver(shared: &Shared, data: &mut spa::buffer::Data, width: u32, height: u32, rgb_order: bool) {
    let mut guard = shared.sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(sink) = guard.as_mut() else { return };
    let now = Instant::now();
    if now + Duration::from_millis(2) < sink.next_frame || sink.pending.load(Ordering::Acquire) {
        return;
    }
    let chunk = data.chunk();
    if chunk.flags().contains(spa::buffer::ChunkFlags::CORRUPTED) || chunk.size() == 0 {
        return;
    }
    let (offset, stride) = (chunk.offset() as usize, chunk.stride());
    let Some(bytes) = data.data() else { return };
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return;
    }
    let row_bytes = width as usize * 4;
    let stride = if stride > 0 { stride as usize } else { row_bytes };
    let Some(end) = stride
        .checked_mul(height as usize - 1)
        .and_then(|rows| rows.checked_add(offset + row_bytes))
    else {
        return;
    };
    if stride < row_bytes || end > bytes.len() {
        return;
    }
    let source = &bytes[offset..end];
    let factor = shrink_factor(width, height) as usize;
    let (out_width, out_height) = (width as usize / factor, height as usize / factor);
    let out_row = out_width * 4;
    let mut frame = sink.recycle.try_recv().unwrap_or_default();
    frame.clear();
    frame.reserve_exact(out_row * out_height);
    for y in 0..out_height {
        let row = &source[y * factor * stride..][..row_bytes];
        if factor == 1 {
            frame.extend_from_slice(row);
        } else {
            for x in 0..out_width {
                frame.extend_from_slice(&row[x * factor * 4..][..4]);
            }
        }
    }
    if rgb_order {
        for pixel in frame.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
    }
    sink.next_frame = (sink.next_frame + sink.interval).max(now + sink.interval / 2);
    sink.pending.store(true, Ordering::Release);
    if sink
        .frames
        .try_send(RawFrame {
            width: out_width as u32,
            height: out_height as u32,
            stride: out_row,
            data: frame,
        })
        .is_err()
    {
        sink.pending.store(false, Ordering::Release);
    }
}

// ---- system audio ---------------------------------------------------------------------

/// A capture node fed by every application's playback except RustCord's.
struct SystemAudio {
    _core: pw::core::CoreRc,
    _stream: pw::stream::StreamRc,
    _stream_listener: pw::stream::StreamListener<()>,
    _registry: pw::registry::RegistryRc,
    _registry_listener: pw::registry::Listener,
    _graph: Rc<RefCell<Graph>>,
}

/// What the registry has told us about audio streams and their ports.
#[derive(Default)]
struct Graph {
    /// Our capture node's name, and its id once the registry lists it.
    name: String,
    node: Option<u32>,
    /// Our input ports by channel ("FL", "FR").
    inputs: HashMap<String, u32>,
    /// Other applications' playback nodes, with the PipeWire client that made each.
    sources: HashMap<u32, Option<u32>>,
    /// PipeWire clients that are RustCord (its audio goes through the ALSA plugin, whose
    /// nodes carry no process id: only their client does).
    own_clients: std::collections::HashSet<u32>,
    /// Every audio port seen: port id -> (node id, output?, channel). Kept whatever the
    /// order the registry lists nodes and ports in.
    ports: HashMap<u32, (u32, bool, String)>,
    /// Playback ports to link: port id -> (node id, channel).
    outputs: HashMap<u32, (u32, String)>,
    /// Links made, by output port.
    links: HashMap<u32, Vec<pw::link::Link>>,
}

impl Graph {
    /// Sort the ports seen so far into our inputs and the playback outputs to link.
    fn classify(&mut self) {
        for (port, (owner, output, channel)) in &self.ports {
            if Some(*owner) == self.node && !*output {
                self.inputs.insert(channel.clone(), *port);
            } else if *output && self.sources.contains_key(owner) {
                self.outputs.entry(*port).or_insert_with(|| (*owner, channel.clone()));
            }
        }
    }

    /// Link every known playback port to our matching input (left, right; mono to both).
    fn link_all(&mut self, core: &pw::core::CoreRc) {
        let Some(node) = self.node else { return };
        if self.inputs.is_empty() {
            return;
        }
        let pending: Vec<(u32, u32, String)> = self
            .outputs
            .iter()
            .filter(|(port, _)| !self.links.contains_key(port))
            .map(|(port, (owner, channel))| (*port, *owner, channel.clone()))
            .collect();
        for (port, owner, channel) in pending {
            let targets: Vec<&str> = match channel.as_str() {
                "FL" | "RL" | "SL" | "AUX0" => vec!["FL"],
                "FR" | "RR" | "SR" | "AUX1" => vec!["FR"],
                "MONO" | "FC" | "" => vec!["FL", "FR"],
                _ => continue,
            };
            let mut made = Vec::new();
            for target in targets {
                let Some(input) = self.inputs.get(target) else { continue };
                match core.create_object::<pw::link::Link>(
                    "link-factory",
                    &pw::properties::properties! {
                        "link.output.node" => owner.to_string(),
                        "link.output.port" => port.to_string(),
                        "link.input.node" => node.to_string(),
                        "link.input.port" => input.to_string(),
                        "object.linger" => "false",
                    },
                ) {
                    Ok(link) => made.push(link),
                    Err(error) => log::warn!("go live: could not link audio port {port}: {error}"),
                }
            }
            self.links.insert(port, made);
        }
    }
}

impl SystemAudio {
    fn start(context: &pw::context::ContextRc, shared: Arc<Shared>) -> Result<Self, &'static str> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let core = context.connect_rc(None).map_err(|_| "could not connect to PipeWire")?;
        let name = format!(
            "rustcord-golive-audio-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        );
        let stream = pw::stream::StreamRc::new(
            core.clone(),
            "RustCord Go Live audio",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Screen",
                *pw::keys::NODE_NAME => name.as_str(),
                *pw::keys::NODE_DESCRIPTION => "RustCord Go Live (system audio)",
                // Linked by hand below: never to the default microphone.
                *pw::keys::NODE_AUTOCONNECT => "false",
                *pw::keys::AUDIO_CHANNELS => "2",
                "audio.position" => "FL,FR",
            },
        )
        .map_err(|_| "could not create the audio stream")?;
        let listener = stream
            .add_local_listener_with_user_data(())
            .process(move |stream, _| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data() else { return };
                let Some(bytes) = bytes.get(offset..offset.saturating_add(size)) else { return };
                let samples: Vec<f32> = bytes
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                    .collect();
                if let Some(sink) = shared.audio.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
                    sink.push(&samples);
                }
            })
            .register()
            .map_err(|_| "could not listen to the audio stream")?;
        let mut info = spa::param::audio::AudioInfoRaw::new();
        info.set_format(spa::param::audio::AudioFormat::F32LE);
        info.set_rate(48_000);
        info.set_channels(2);
        let mut position = [0; spa::sys::SPA_AUDIO_MAX_CHANNELS as usize];
        position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
        position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
        info.set_position(position);
        let format = spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &spa::pod::Value::Object(spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: spa::param::ParamType::EnumFormat.as_raw(),
                properties: info.into(),
            }),
        )
        .map_err(|_| "could not describe the audio format")?
        .0
        .into_inner();
        let mut params = [spa::pod::Pod::from_bytes(&format).ok_or("could not describe the audio format")?];
        stream
            .connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )
            .map_err(|_| "could not connect the audio stream")?;

        let graph = Rc::new(RefCell::new(Graph {
            name,
            ..Graph::default()
        }));
        let registry = core.get_registry_rc().map_err(|_| "could not read the PipeWire graph")?;
        let me = std::process::id().to_string();
        let (global_graph, remove_graph) = (graph.clone(), graph.clone());
        let link_core = core.clone();
        let registry_listener = registry
            .add_listener_local()
            .global(move |global| {
                let Some(props) = global.props else { return };
                let mut graph = global_graph.borrow_mut();
                // RustCord's own sound (the call, its sounds), from this or another copy.
                let ours = |props: &spa::utils::dict::DictRef| {
                    props.get("application.process.id") == Some(me.as_str())
                        || props.get("application.process.binary") == Some("rustcord")
                        // The registry often leaves the process out: "PipeWire ALSA [rustcord]".
                        || props.get("application.name").is_some_and(|n| n.ends_with("[rustcord]") || n.eq_ignore_ascii_case("rustcord"))
                };
                match global.type_ {
                    pw::types::ObjectType::Client => {
                        if !ours(props) {
                            return;
                        }
                        graph.own_clients.insert(global.id);
                        // Nodes listed before their client: unlink them now.
                        let theirs: Vec<u32> = graph.sources.iter().filter(|(_, c)| **c == Some(global.id)).map(|(n, _)| *n).collect();
                        for node in theirs {
                            graph.sources.remove(&node);
                            let ports: Vec<u32> = graph.outputs.iter().filter(|(_, (o, _))| *o == node).map(|(p, _)| *p).collect();
                            for port in ports {
                                graph.outputs.remove(&port);
                                for link in graph.links.remove(&port).unwrap_or_default() {
                                    let _ = link_core.destroy_object(link);
                                }
                            }
                        }
                        return;
                    }
                    pw::types::ObjectType::Node => {
                        let client = props.get("client.id").and_then(|id| id.parse::<u32>().ok());
                        let name = props.get("node.name").unwrap_or_default();
                        if name == graph.name {
                            graph.node = Some(global.id);
                        } else if props.get("media.class") == Some("Stream/Output/Audio")
                            && !ours(props)
                            && !client.is_some_and(|c| graph.own_clients.contains(&c))
                            && !name.starts_with("alsa_playback.rustcord")
                        {
                            graph.sources.insert(global.id, client);
                        }
                    }
                    pw::types::ObjectType::Port => {
                        let Some(owner) = props.get("node.id").and_then(|id| id.parse::<u32>().ok()) else {
                            return;
                        };
                        if props.get("port.monitor") == Some("true") {
                            return;
                        }
                        let channel = props.get("audio.channel").unwrap_or_default().to_owned();
                        let output = props.get("port.direction") == Some("out");
                        graph.ports.insert(global.id, (owner, output, channel));
                    }
                    _ => return,
                }
                graph.classify();
                graph.link_all(&link_core);
            })
            .global_remove(move |id| {
                let mut graph = remove_graph.borrow_mut();
                graph.sources.remove(&id);
                graph.own_clients.remove(&id);
                graph.ports.remove(&id);
                graph.outputs.remove(&id);
                graph.links.remove(&id);
            })
            .register();
        log::info!("go live: capturing system audio (without RustCord's own sound)");
        Ok(Self {
            _core: core,
            _stream: stream,
            _stream_listener: listener,
            _registry: registry,
            _registry_listener: registry_listener,
            _graph: graph,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_sources_shrink_to_fit_4k() {
        assert_eq!(fit_4k(2560, 1440), (2560, 1440));
        assert_eq!(fit_4k(3840, 2160), (3840, 2160));
        assert_eq!(fit_4k(5120, 2880), (2560, 1440));
        assert_eq!(fit_4k(7680, 2160), (3840, 1080));
    }

    /// The whole Linux share without Discord: the portal's picker (click a screen), PipeWire
    /// pictures, OpenH264, and system audio. Run by hand on a desktop:
    /// `cargo test -p voice --release --lib -- --ignored --nocapture portal_capture`
    #[test]
    #[ignore]
    fn portal_capture_encodes_frames_and_audio() {
        let source = prepare(SourceId::Display(PICK), 60).expect("the portal gave no screen");
        let size = source_size(source).expect("negotiated size");
        eprintln!("picked {source:?}, {}x{}", size.0, size.1);
        let quality = crate::StreamQuality { max_height: 1080, fps: 60 };
        let settings = Settings::new(source, size, quality, true).expect("settings");
        let preview = crate::video_receive::Output::new(|| {});
        let wanted = Arc::new(AtomicBool::new(true));
        let (worker, mut video) = super::super::Worker::start(settings, preview.clone(), wanted.clone()).expect("worker");
        // The transport would set this once the stream is encrypted.
        video.ready.store(true, Ordering::Release);
        let started = Instant::now();
        let (mut frames, mut keyframes, mut bytes, mut samples, mut previews) = (0u32, 0u32, 0usize, 0usize, 0u32);
        while started.elapsed() < Duration::from_secs(6) {
            match video.frames.try_recv() {
                Ok(frame) => {
                    frames += 1;
                    keyframes += u32::from(frame.keyframe);
                    bytes += frame.data.len();
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(2)),
                Err(_) => panic!("capture ended: {:?}", video.failure.get()),
            }
            if let Some(audio) = video.audio.as_mut() {
                while let Ok(chunk) = audio.try_recv() {
                    samples += chunk.samples.len();
                }
            }
            if preview.latest().is_some() && wanted.swap(true, Ordering::AcqRel) == false {
                previews += 1;
            }
        }
        let stats = preview.stats.snapshot();
        eprintln!(
            "{frames} pictures ({keyframes} keyframes) in 6 s, {:.1} Mbit/s, encoder {}, {}x{}; {previews} previews; {} ms of system audio",
            bytes as f64 * 8.0 / 6.0 / 1e6,
            stats.engine,
            settings.width,
            settings.height,
            samples / 2 / 48
        );
        drop(worker);
        assert!(frames >= 10, "too few pictures: {frames}");
        assert!(keyframes >= 1);
    }

    /// System audio alone (no portal): which playback streams get linked. Run by hand
    /// while RustCord plays something, and check `pw-link -l` meanwhile:
    /// `cargo test -p voice --release --lib -- --ignored --nocapture system_audio_links`
    #[test]
    #[ignore]
    fn system_audio_links_others_only() {
        pw_init();
        let main_loop = pw::main_loop::MainLoopRc::new(None).unwrap();
        let context = pw::context::ContextRc::new(&main_loop, None).unwrap();
        let shared = Arc::new(Shared::default());
        let (send, mut receive) = tokio::sync::mpsc::channel(64);
        *shared.audio.lock().unwrap() = Some(AudioSink {
            send,
            ready: Arc::new(AtomicBool::new(true)),
            epoch: Arc::new(AtomicU64::new(0)),
        });
        let audio = SystemAudio::start(&context, shared).unwrap();
        let started = Instant::now();
        let mut samples = 0;
        while started.elapsed() < Duration::from_secs(5) {
            main_loop.loop_().iterate(pw::loop_::Timeout::Finite(Duration::from_millis(20)));
            while let Ok(chunk) = receive.try_recv() {
                samples += chunk.samples.len();
            }
        }
        let graph = audio._graph.borrow();
        let mut sources: Vec<u32> = graph.sources.keys().copied().collect();
        sources.sort();
        eprintln!("linked playback nodes {sources:?}; own clients {:?}; {} ms captured", graph.own_clients, samples / 96);
    }

    #[test]
    fn placeholders_need_the_portal_first() {
        assert!(token(SourceId::Display(PICK)).is_err());
        assert_eq!(token(SourceId::Window(1 << 32)), Ok(1 << 32));
        assert!(token(SourceId::Camera(5)).is_err());
    }
}
