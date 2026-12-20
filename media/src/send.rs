//! The broadcaster's loop: capture (or a generated picture), encode once, and
//! hand the H.264 to every viewer's link.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use bytes::Bytes;
use telinhas_capture::{self as capture, Options as CaptureOptions};
pub use telinhas_codec::Backend;
use telinhas_codec::{Format, Frame, Options, Rate};
use telinhas_protocol::PeerId;
use tokio::sync::broadcast;

use crate::Event;
use crate::link::BWE_INITIAL;
use crate::scale::{downscale, preview_i420, target_size};

/// The preview is renewed this often: enough to see that it moves, cheap
/// enough not to be noticed.
const PREVIEW_EVERY: Duration = Duration::from_millis(100);
/// Lines of the preview: it is shown in a tile, not full screen.
const PREVIEW_HEIGHT: u32 = 360;
use crate::stamp;
use crate::stats::{Sending, Stats, smooth};

/// What to broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastSource {
    /// A moving test pattern of this size, for tests and machines without capture.
    Synthetic { width: u32, height: u32 },
    /// A monitor, by the index of `telinhas_capture::list_monitors`.
    Monitor(usize),
    /// A window, by the handle of `telinhas_capture::list_windows`.
    Window(isize),
    /// What the person picks in the desktop's own dialog (Linux). Starting
    /// waits for that choice.
    Portal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadcastSpec {
    pub source: BroadcastSource,
    pub fps: u32,
    /// Constant quality, lower is better (23 is high quality).
    pub quality: u32,
    /// The most to send, in kbps, whatever the network estimate says.
    pub max_kbps: u32,
    pub backend: Backend,
    /// Send at most this many lines (shrinking, never enlarging).
    pub max_height: Option<u32>,
    /// The sound to send with the picture, if any.
    pub audio: Option<crate::AudioInput>,
    /// Mix the default microphone into the sound (DEC-64).
    pub mic: bool,
    pub cursor: bool,
    /// Leave the system's capture border on.
    pub border: bool,
    /// Capture by desktop duplication instead of Graphics Capture (Windows),
    /// for the games whose pointer vanishes on the player's screen otherwise.
    pub compatible_capture: bool,
}

impl BroadcastSpec {
    pub fn new(source: BroadcastSource, fps: u32, max_kbps: u32) -> Self {
        Self {
            source,
            fps,
            // Lower is better. 23 gave about 8.8 Mbps at 1080p on a game and
            // looked soft; the ceiling was not the limit. `TELINHAS_CQ` is for
            // trying values without rebuilding.
            quality: std::env::var("TELINHAS_CQ")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
            max_kbps,
            backend: Backend::Auto,
            max_height: None,
            audio: None,
            mic: false,
            cursor: true,
            border: false,
            compatible_capture: false,
        }
    }
}

/// One encoded picture on its way to every viewer.
pub(crate) struct Encoded {
    /// The access unit, with its frame number stamped in front.
    pub data: Bytes,
    pub duration: Duration,
    pub counter: u32,
    /// When the picture was taken from the screen.
    pub captured_at: Instant,
}

/// The congestion estimate of each viewer's path, for the encoder to follow.
pub(crate) type Targets = Arc<Mutex<HashMap<PeerId, Arc<AtomicU64>>>>;

/// The weakest path decides: the encoder runs once for everybody.
fn weakest(targets: &Targets) -> f64 {
    let targets = targets.lock().unwrap();
    let lowest = targets
        .values()
        .map(|t| f64::from_bits(t.load(Ordering::Relaxed)))
        .filter(|t| *t > 0.0)
        .fold(f64::INFINITY, f64::min);
    // Nobody connected yet: start from the initial guess.
    if lowest.is_finite() {
        lowest
    } else {
        BWE_INITIAL
    }
}

/// A ceiling must move this much to be changed, and not more often than
/// `MIN_CEILING_INTERVAL`: NVENC settles over several seconds, so following
/// every report would only churn.
const CEILING_STEP_PERCENT: u32 = 25;
const MIN_CEILING_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Latest {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

// One exists per broadcast: the size of its variants does not matter.
#[allow(clippy::large_enum_variant)]
enum Frames {
    Synthetic {
        width: u32,
        height: u32,
    },
    Capture {
        latest: Arc<Mutex<Latest>>,
        /// How many pictures the capture has delivered so far, across restarts.
        delivered: Arc<AtomicU64>,
        /// `None` only between stopping a dead session and starting the next.
        session: Option<capture::Session>,
        source: capture::Source,
        options: CaptureOptions,
        /// The captured window's program and title, to find it again if the
        /// program replaces its window (games do, when switching to full screen).
        window: Option<(u32, String)>,
    },
}

/// Starts a capture that keeps the newest picture in `latest`.
fn start_capture(
    source: capture::Source,
    options: CaptureOptions,
    latest: &Arc<Mutex<Latest>>,
    delivered: &Arc<AtomicU64>,
) -> capture::Result<capture::Session> {
    let sink = Arc::clone(latest);
    let counter = Arc::clone(delivered);
    capture::start(source, options, move |frame| {
        // Even sizes only: H.264 needs them.
        counter.fetch_add(1, Ordering::Relaxed);
        let (w, h) = (frame.width & !1, frame.height & !1);
        let mut latest = sink.lock().unwrap();
        latest.width = w;
        latest.height = h;
        latest.bgra.clear();
        let row = w as usize * 4;
        for line in frame.bgra.chunks(frame.stride).take(h as usize) {
            latest.bgra.extend_from_slice(&line[..row]);
        }
    })
}

/// The window that took the place of a closed one: same program, the same
/// title if there is one, otherwise the program's biggest window.
fn successor(pid: u32, title: &str) -> Option<isize> {
    let windows = capture::list_windows().ok()?;
    let mine: Vec<_> = windows
        .iter()
        .filter(|w| w.pid == pid && !w.minimized)
        .collect();
    mine.iter()
        .find(|w| w.title == title)
        .or_else(|| {
            mine.iter()
                .max_by_key(|w| u64::from(w.width) * u64::from(w.height))
        })
        .map(|w| w.handle)
}

impl Frames {
    fn open(spec: &BroadcastSpec) -> Result<Self> {
        let source = match spec.source {
            BroadcastSource::Synthetic { width, height } => {
                return Ok(Self::Synthetic {
                    width: width & !1,
                    height: height & !1,
                });
            }
            BroadcastSource::Monitor(index) => capture::Source::Monitor(index),
            BroadcastSource::Window(handle) => capture::Source::Window(handle),
            BroadcastSource::Portal => capture::Source::Portal,
        };
        capture::init_dpi_awareness();
        let latest: Arc<Mutex<Latest>> = Arc::default();
        let delivered = Arc::new(AtomicU64::new(0));
        let options = CaptureOptions {
            cursor: spec.cursor,
            border: spec.border,
            max_fps: Some(spec.fps),
            method: if spec.compatible_capture {
                capture::Method::Duplication
            } else {
                capture::Method::GraphicsCapture
            },
        };
        let window = match source {
            capture::Source::Window(handle) => capture::list_windows()
                .ok()
                .and_then(|all| all.into_iter().find(|w| w.handle == handle))
                .filter(|w| w.pid != 0)
                .map(|w| (w.pid, w.title)),
            _ => None,
        };
        let session = start_capture(source, options, &latest, &delivered)?;
        // What Windows accepted, to tell from the log whether a cursor that
        // vanished in a game was asked to be drawn into the capture.
        crate::log::line(&format!(
            "captura: {source:?}, cursor pedido {}, aceito {}; borda: {}; taxa: {}; em primeiro plano: {}",
            if spec.cursor { "sim" } else { "não" },
            if session.cursor_applied() {
                "sim"
            } else {
                "não"
            },
            session.border_status(),
            session.max_fps_status(),
            capture::foreground_process().as_deref().unwrap_or("?"),
        ));
        let waited = Instant::now();
        while latest.lock().unwrap().bgra.is_empty() {
            if waited.elapsed() > Duration::from_secs(5) {
                bail!("no picture arrived in 5 s: the source is still or cannot be captured");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(Self::Capture {
            latest,
            delivered,
            session: Some(session),
            source,
            options,
            window,
        })
    }

    /// What the system says about the capture.
    fn health(&self) -> capture::Health {
        match self {
            Self::Capture {
                session: Some(session),
                ..
            } => session.health(),
            Self::Capture { session: None, .. } => capture::Health {
                closed: true,
                ..capture::Health::default()
            },
            Self::Synthetic { .. } => capture::Health::default(),
        }
    }

    /// Stops the capture and starts it again, following the window to its
    /// replacement if it is gone. The last picture stays until a new one comes.
    /// Says what it did.
    fn restart(&mut self) -> std::result::Result<String, String> {
        let Self::Capture {
            latest,
            delivered,
            session,
            source,
            options,
            window,
        } = self
        else {
            return Ok(String::new());
        };
        // The old session goes first: two captures of one window fight.
        drop(session.take());
        match start_capture(*source, *options, latest, delivered) {
            Ok(started) => {
                *session = Some(started);
                Ok("recomeçou".to_owned())
            }
            Err(error) => {
                let Some(handle) = window
                    .as_ref()
                    .and_then(|(pid, title)| successor(*pid, title))
                else {
                    return Err(error.to_string());
                };
                let started =
                    start_capture(capture::Source::Window(handle), *options, latest, delivered)
                        .map_err(|e| format!("{error}; a janela nova também falhou: {e}"))?;
                *source = capture::Source::Window(handle);
                *session = Some(started);
                Ok("a janela foi recriada pelo programa; seguindo a nova".to_owned())
            }
        }
    }

    fn delivered(&self) -> u64 {
        match self {
            Self::Synthetic { .. } => 0,
            Self::Capture { delivered, .. } => delivered.load(Ordering::Relaxed),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Self::Synthetic { width, height } => (*width, *height),
            Self::Capture { latest, .. } => {
                let latest = latest.lock().unwrap();
                (latest.width, latest.height)
            }
        }
    }

    /// The current picture as BGRA. A still screen is repeated, as it delivers
    /// no frames.
    fn fill(&self, tick: u64, out: &mut Vec<u8>) -> (u32, u32) {
        match self {
            Self::Synthetic { width, height } => {
                synthetic(*width, *height, tick, out);
                (*width, *height)
            }
            Self::Capture { latest, .. } => {
                let latest = latest.lock().unwrap();
                out.clear();
                out.extend_from_slice(&latest.bgra);
                (latest.width, latest.height)
            }
        }
    }
}

/// A gradient with a bar sweeping across it, so motion is easy to see.
fn synthetic(width: u32, height: u32, tick: u64, out: &mut Vec<u8>) {
    let (w, h) = (width as usize, height as usize);
    out.clear();
    out.reserve(w * h * 4);
    let bar = (tick as usize * 8) % w.max(1);
    for y in 0..h {
        for x in 0..w {
            let on_bar = x >= bar && x < bar + 24;
            let (b, g, r) = if on_bar {
                (255, 255, 255)
            } else {
                ((x * 255 / w.max(1)) as u8, (y * 255 / h.max(1)) as u8, 96)
            };
            out.extend_from_slice(&[b, g, r, 255]);
        }
    }
}

/// Starts capturing and encoding. Encoded pictures go to `out`; the loop ends
/// when `stop` is set or nobody listens any more.
pub(crate) fn spawn_broadcast(
    spec: BroadcastSpec,
    out: broadcast::Sender<Arc<Encoded>>,
    stop: Arc<AtomicBool>,
    need_key: Arc<AtomicBool>,
    targets: Targets,
    stats: Arc<Mutex<Stats>>,
    tell: Arc<dyn Fn(Event) + Send + Sync>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        // A broadcast runs while a game is in front: without this, Windows
        // slows the app down as a background program, and the game takes the
        // CPU the encoder needs.
        let background = capture::keep_up_in_background();
        let priority = capture::raise_thread_priority();
        crate::log::line(&format!(
            "envio: sem economia de energia em segundo plano: {}; prioridade alta: {}",
            background.map_or_else(|e| format!("não ({e})"), |()| "sim".to_owned()),
            priority.map_or_else(|e| format!("não ({e})"), |()| "sim".to_owned()),
        ));
        if let Err(error) = run(spec, &out, &stop, &need_key, &targets, &stats, &*tell) {
            tell(Event::BroadcastFailed(error.to_string()));
        }
        stats.lock().unwrap().sending = None;
    })
}

fn run(
    spec: BroadcastSpec,
    out: &broadcast::Sender<Arc<Encoded>>,
    stop: &AtomicBool,
    need_key: &AtomicBool,
    targets: &Targets,
    stats: &Mutex<Stats>,
    tell: &dyn Fn(Event),
) -> Result<()> {
    let mut frames = Frames::open(&spec)?;
    // Stay under the estimate, with a low floor: a floor above the estimate
    // piles up a queue whose delay grows without bound.
    let pick = |headroom: f64| -> u32 {
        ((weakest(targets) * headroom / 1000.0) as u32).clamp(100, spec.max_kbps.max(100))
    };
    let options = |width, height, kbps| Options {
        format: Format {
            width,
            height,
            fps: spec.fps,
        },
        rate: Rate {
            quality: spec.quality,
            max_kbps: kbps,
        },
        keyframe_every: 0,
    };
    let (source_w, source_h) = frames.size();
    let (mut width, mut height) = target_size(source_w, source_h, spec.max_height);
    let mut kbps = pick(0.5);
    let created = telinhas_codec::create(spec.backend, options(width, height, kbps))?;
    let mut encoder = created.encoder;
    let info = encoder.info();
    // NVENC was measured to overshoot its ceiling by up to about 50%, and what
    // it sends beyond the estimate waits in the pacer's queue as latency
    // (0.8 gave about 380 ms in loopback, 0.5 gave 107 ms).
    let mut on_hardware = info.hardware;
    let headroom = if info.hardware { 0.5 } else { 0.8 };
    if pick(headroom) != kbps {
        kbps = pick(headroom);
        encoder.set_max_kbps(kbps)?;
    }
    stats.lock().unwrap().sending = Some(Sending {
        encoder: info.name.clone(),
        hardware: info.hardware,
        width,
        height,
        ..Sending::default()
    });
    tell(Event::Encoder {
        name: info.name,
        hardware: info.hardware,
        fallback_reason: created.fallback_reason,
        width,
        height,
    });

    let period = Duration::from_secs_f64(1.0 / f64::from(spec.fps.max(1)));
    let mut next = Instant::now();
    let mut last_ceiling_change = Instant::now();
    let mut tick = 0u64;
    let mut picture = Vec::new();
    let mut scaled = Vec::new();
    // The capture's picture last taken, by its count: a picture already
    // taken (and shrunk) is encoded again as it is, without copying it again.
    let mut taken: Option<u64> = None;
    let (mut source_w, mut source_h) = (0u32, 0u32);
    let (mut window, mut window_frames, mut window_bytes) = (Instant::now(), 0u32, 0usize);
    let mut window_delivered = 0u64;
    let mut watchdog = Watchdog::new(frames.delivered());
    let mut preview_at: Option<Instant> = None;
    let mut hitches = Hitches::new(spec.fps);
    while !stop.load(Ordering::Relaxed) {
        watchdog.check(&mut frames);
        let wanted = pick(headroom);
        if wanted.abs_diff(kbps) * 100 / kbps.max(1) > CEILING_STEP_PERCENT
            && last_ceiling_change.elapsed() >= MIN_CEILING_INTERVAL
        {
            kbps = wanted;
            encoder.set_max_kbps(kbps)?;
            last_ceiling_change = Instant::now();
        }
        if need_key.swap(false, Ordering::Relaxed) {
            encoder.request_keyframe();
        }

        let captured_at = Instant::now();
        let delivered = frames.delivered();
        let fresh = matches!(frames, Frames::Synthetic { .. }) || taken != Some(delivered);
        if fresh {
            taken = Some(delivered);
            (source_w, source_h) = frames.fill(tick, &mut picture);
        }
        let (w, h) = target_size(source_w, source_h, spec.max_height);
        if fresh && (w, h) != (source_w, source_h) {
            downscale(
                &picture,
                source_w as usize,
                source_h as usize,
                w as usize,
                h as usize,
                &mut scaled,
            );
        }
        let pixels: &[u8] = if (w, h) == (source_w, source_h) {
            &picture
        } else {
            &scaled
        };
        let copy_ms = captured_at.elapsed().as_secs_f32() * 1000.0;
        // Made from what the encoder gets, after any shrinking, so it shows
        // the framing and size the others receive.
        let preview = if preview_at.is_none_or(|at| at.elapsed() >= PREVIEW_EVERY) {
            preview_at = Some(Instant::now());
            preview_i420(pixels, w, h, PREVIEW_HEIGHT, tick).map(Arc::new)
        } else {
            None
        };
        if (w, h) != (width, height) {
            // The source changed size (a window was resized): open the
            // encoder again at the new size. It starts with a keyframe.
            (width, height) = (w, h);
            encoder = telinhas_codec::create(spec.backend, options(width, height, kbps))?.encoder;
        }
        let encode_started = Instant::now();
        let frame = Frame {
            width: w,
            height: h,
            stride: w as usize * 4,
            bgra: pixels,
        };
        let packets = match encoder.encode(&frame) {
            Ok(packets) => packets,
            Err(error) if on_hardware => {
                // The hardware encoder opened but cannot encode (a driver
                // that lies about what it supports): carry on in software
                // instead of ending the broadcast.
                on_hardware = false;
                kbps = pick(0.8);
                let options = options(width, height, kbps);
                encoder = telinhas_codec::create(Backend::Software, options)?.encoder;
                let info = encoder.info();
                tell(Event::Encoder {
                    name: info.name,
                    hardware: false,
                    fallback_reason: Some(error.to_string()),
                    width,
                    height,
                });
                encoder.encode(&frame)?
            }
            Err(error) => return Err(error.into()),
        };
        let encode_ms = encode_started.elapsed().as_secs_f32() * 1000.0;
        let counter = tick as u32;
        for packet in packets {
            let data = Bytes::from(stamp::prepend(counter, &packet.data));
            window_bytes += data.len();
            // No receiver means nobody is connected yet: the picture is
            // dropped, and a keyframe is asked for when someone connects.
            let _ = out.send(Arc::new(Encoded {
                data,
                duration: period,
                counter,
                captured_at,
            }));
        }
        window_frames += 1;
        let elapsed = window.elapsed().as_secs_f32();
        let mut stats = stats.lock().unwrap();
        if let Some(sending) = stats.sending.as_mut() {
            sending.width = w;
            sending.height = h;
            sending.encode_ms = smooth(sending.encode_ms, encode_ms);
            sending.copy_ms = smooth(sending.copy_ms, copy_ms);
            sending.capture_age_ms = watchdog.age().as_secs_f32() * 1000.0;
            sending.capture_restarts = watchdog.restarts;
            sending.capture_problem.clone_from(&watchdog.problem);
            if preview.is_some() {
                sending.preview = preview;
            }
            if elapsed >= 1.0 {
                let delivered = frames.delivered();
                sending.capture_fps = (delivered - window_delivered) as f32 / elapsed;
                window_delivered = delivered;
                sending.fps = window_frames as f32 / elapsed;
                hitches.second(sending);
                sending.kbps = window_bytes as f32 * 8.0 / 1000.0 / elapsed;
                (window, window_frames, window_bytes) = (Instant::now(), 0, 0);
            }
        }
        drop(stats);
        tick += 1;

        next += period;
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > period * 5 {
            next = now; // fell far behind; do not try to catch up
            hitches.fell_behind += 1;
        }
    }
    if let Frames::Capture {
        session: Some(session),
        ..
    } = frames
    {
        session.stop();
    }
    Ok(())
}

/// Writes down, once per streak, the seconds in which the loop could not keep
/// its rate, with what was in front: a hitch a viewer saw can then be matched
/// to an Alt-Tab, a slow encoder or a slow capture.
struct Hitches {
    fps: u32,
    /// Times the loop fell so far behind that it gave up catching up.
    fell_behind: u32,
    /// The current streak of slow seconds.
    streak: u32,
}

impl Hitches {
    fn new(fps: u32) -> Self {
        Self {
            fps,
            fell_behind: 0,
            streak: 0,
        }
    }

    /// Called once a second, with that second's numbers.
    fn second(&mut self, sending: &Sending) {
        let slow = sending.fps < self.fps as f32 * 0.8 || self.fell_behind > 0;
        if slow {
            if self.streak == 0 || self.streak.is_multiple_of(10) {
                crate::log::line(&format!(
                    "envio: travada, {:.0} de {} fps (atrasou {} vezes; codifica {:.1} ms, cópia {:.1} ms, captura {:.0} fps), em primeiro plano: {}{}",
                    sending.fps,
                    self.fps,
                    self.fell_behind,
                    sending.encode_ms,
                    sending.copy_ms,
                    sending.capture_fps,
                    capture::foreground_process().as_deref().unwrap_or("?"),
                    if capture::exclusive_full_screen() {
                        " (tela cheia exclusiva)"
                    } else {
                        ""
                    },
                ));
            }
            self.streak += 1;
        } else if self.streak > 0 {
            crate::log::line(&format!(
                "envio: voltou ao normal depois de {} s, em primeiro plano: {}",
                self.streak,
                capture::foreground_process().as_deref().unwrap_or("?"),
            ));
            self.streak = 0;
        }
        self.fell_behind = 0;
    }
}

/// A capture that has delivered nothing for this long is started again,
/// which is what stopping and starting the broadcast by hand used to fix.
const STALL_FIRST: Duration = Duration::from_secs(3);
/// The wait doubles after each restart, up to this, so a screen that is only
/// still (it delivers nothing either) is not restarted all the time.
const STALL_MAX: Duration = Duration::from_secs(30);
/// Pictures arriving steadily this long mean the capture is well again.
const HEALTHY_AFTER: Duration = Duration::from_secs(10);
/// A gap longer than this between pictures is not "arriving steadily".
const STEADY_GAP: Duration = Duration::from_secs(1);
const CHECK_EVERY: Duration = Duration::from_millis(250);

/// Watches the capture: notices when it stops delivering, says why if the
/// system knows, and starts it again.
struct Watchdog {
    seen: u64,
    /// When the newest picture arrived.
    fresh_at: Instant,
    /// Since when pictures have been arriving without long gaps.
    steady_since: Instant,
    wait: Duration,
    tried_at: Option<Instant>,
    checked_at: Instant,
    restarts: u32,
    /// What is wrong, in words for the person broadcasting.
    problem: Option<String>,
    minimized: bool,
}

impl Watchdog {
    fn new(delivered: u64) -> Self {
        let now = Instant::now();
        Self {
            seen: delivered,
            fresh_at: now,
            steady_since: now,
            wait: STALL_FIRST,
            tried_at: None,
            checked_at: now,
            restarts: 0,
            problem: None,
            minimized: false,
        }
    }

    /// How long ago the newest picture arrived.
    fn age(&self) -> Duration {
        self.fresh_at.elapsed()
    }

    fn check(&mut self, frames: &mut Frames) {
        if matches!(frames, Frames::Synthetic { .. }) {
            return;
        }
        let now = Instant::now();
        if now.duration_since(self.checked_at) < CHECK_EVERY {
            return;
        }
        self.checked_at = now;

        let delivered = frames.delivered();
        if delivered != self.seen {
            self.seen = delivered;
            if now.duration_since(self.fresh_at) > STEADY_GAP {
                self.steady_since = now;
            }
            self.fresh_at = now;
            if now.duration_since(self.steady_since) >= HEALTHY_AFTER {
                self.wait = STALL_FIRST;
            }
            if self.problem.is_some() {
                crate::log::line("captura: as imagens voltaram");
                self.problem = None;
            }
        }

        let health = frames.health();
        if health.minimized != self.minimized {
            self.minimized = health.minimized;
            crate::log::line(if health.minimized {
                "captura: a janela foi minimizada, o Windows não manda imagem dela"
            } else {
                "captura: a janela voltou do minimizado"
            });
        }
        let age = now.duration_since(self.fresh_at);
        let reason = if health.closed {
            "a janela transmitida foi fechada".to_owned()
        } else if health.device_lost {
            format!(
                "a placa de vídeo perdeu a captura ({})",
                health.last_error.as_deref().unwrap_or("sem detalhe")
            )
        } else if health.minimized {
            // Nothing to restart: Windows sends a minimized window's picture
            // again once it is restored.
            self.problem = Some(
                "A janela transmitida está minimizada: os outros veem a imagem parada.".to_owned(),
            );
            return;
        } else if age >= self.wait && capture::exclusive_full_screen() {
            // Restarting does not help: say what does.
            if self.problem.is_none() {
                crate::log::line(&format!(
                    "captura: nada há {} s com um programa em tela cheia exclusiva ({})",
                    age.as_secs(),
                    capture::foreground_process().as_deref().unwrap_or("?"),
                ));
            }
            self.problem = Some(
                "O jogo está em tela cheia exclusiva e o Windows não deixa capturá-lo. Use \"janela sem bordas\" nas opções de vídeo do jogo."
                    .to_owned(),
            );
            return;
        } else if age >= self.wait {
            match health.errors {
                0 => format!("nenhuma imagem nova há {} s", age.as_secs()),
                n => format!(
                    "nenhuma imagem nova há {} s, {n} erros de leitura (último: {})",
                    age.as_secs(),
                    health.last_error.as_deref().unwrap_or("sem detalhe")
                ),
            }
        } else {
            return;
        };
        if self
            .tried_at
            .is_some_and(|tried| now.duration_since(tried) < self.wait)
        {
            return;
        }
        self.tried_at = Some(now);
        self.restarts += 1;
        self.wait = (self.wait * 2).min(STALL_MAX);
        match frames.restart() {
            Ok(note) => {
                crate::log::line(&format!(
                    "captura: {reason}; {note} (vez {})",
                    self.restarts
                ));
                // A still screen also gets here; it is only a problem if the
                // system said something was wrong.
                if health.dead() {
                    self.problem = Some(format!("A captura caiu ({reason}) e foi retomada."));
                }
            }
            Err(error) => {
                crate::log::line(&format!(
                    "captura: {reason}; não deu para recomeçar: {error} (vez {})",
                    self.restarts
                ));
                self.problem = Some(format!(
                    "A captura parou ({reason}). Tentando de novo a cada {} s.",
                    self.wait.as_secs()
                ));
            }
        }
    }
}
