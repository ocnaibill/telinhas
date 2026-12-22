//! What the interface shows. For now it is fed with test data; the signaling,
//! media and capture layers will fill the same types later.

use telinhas_capture as capture;
use telinhas_net::RoomSnapshot;
use telinhas_protocol::{Map, PeerId, PeerInfo, StreamKind, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// First launch: ask for a nickname (DEC-14).
    FirstRun,
    Home,
    Room,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Grid,
    Focus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quality {
    Original,
    Economy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryMode {
    /// Microphone and screen off (DEC-35).
    Watching,
    /// Opens the broadcast setup right away.
    Broadcasting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connected,
    Reconnecting,
}

#[derive(Debug, Clone)]
pub struct Participant {
    /// The server's id; `None` for the made-up people of the demo.
    pub peer_id: Option<PeerId>,
    pub name: String,
    pub admin: bool,
    /// Zero while not measured yet.
    pub latency_ms: u32,
    pub state: ConnectionState,
    pub is_me: bool,
}

#[derive(Debug, Clone)]
pub struct StreamInfo {
    /// The server's id for who streams, and the stream's own id.
    pub owner_id: Option<PeerId>,
    pub stream_id: String,
    pub owner: String,
    /// What is being shared, such as a program or a screen.
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Encoded by hardware; software may stutter (DEC-15).
    pub hardware: bool,
    pub volume: f32,
    pub visible: bool,
    pub quality: Quality,
    pub has_webcam: bool,
}

/// A stream that will go live once the capture is open (see `pending_stream`).
pub struct PendingStream {
    pub info: StreamInfo,
    pub title: String,
    pub webcam: bool,
    /// The setup was changed while live: the stream is replaced, not added.
    pub switching: bool,
}

pub struct Room {
    pub code: String,
    pub require_approval: bool,
    pub participants: Vec<Participant>,
    pub streams: Vec<StreamInfo>,
    pub layout: Layout,
    /// Index into `streams` of the stream shown large in the focus layout.
    pub focus: usize,
    /// Whether I am broadcasting.
    pub broadcasting: bool,
    pub mic_on: bool,
    pub camera_on: bool,
}

impl Room {
    pub fn me(&self) -> Option<&Participant> {
        self.participants.iter().find(|p| p.is_me)
    }

    pub fn me_id(&self) -> Option<PeerId> {
        self.me().and_then(|p| p.peer_id)
    }

    pub fn i_am_admin(&self) -> bool {
        self.me().is_some_and(|p| p.admin)
    }

    pub fn live_count(&self) -> usize {
        self.streams.len()
    }

    pub fn average_latency(&self) -> u32 {
        let others: Vec<u32> = self
            .participants
            .iter()
            .filter(|p| !p.is_me && p.state == ConnectionState::Connected)
            .map(|p| p.latency_ms)
            .collect();
        if others.is_empty() || others.iter().all(|ms| *ms == 0) {
            0
        } else {
            others.iter().sum::<u32>() / others.len() as u32
        }
    }

    /// The room as the server described it.
    pub fn from_snapshot(snapshot: &RoomSnapshot) -> Self {
        let person = |info: &PeerInfo, is_me: bool| Participant {
            peer_id: Some(info.peer_id),
            name: info.nickname.clone(),
            admin: info.peer_id == snapshot.admin,
            latency_ms: 0,
            state: match info.state {
                telinhas_protocol::ConnectionState::Connected => ConnectionState::Connected,
                telinhas_protocol::ConnectionState::Reconnecting => ConnectionState::Reconnecting,
            },
            is_me,
        };
        let mut participants = vec![person(&snapshot.you, true)];
        participants.extend(snapshot.peers.iter().map(|p| person(p, false)));
        let mut room = Self {
            code: snapshot.code.clone(),
            require_approval: snapshot.require_approval,
            participants,
            streams: Vec::new(),
            layout: Layout::Grid,
            focus: 0,
            broadcasting: false,
            mic_on: false,
            camera_on: false,
        };
        for stream in &snapshot.streams {
            room.apply_stream(
                stream.from,
                &stream.stream_id,
                stream.kind,
                true,
                &stream.meta,
            );
        }
        room
    }

    pub fn name_of(&self, id: PeerId) -> Option<&str> {
        self.participants
            .iter()
            .find(|p| p.peer_id == Some(id))
            .map(|p| p.name.as_str())
    }

    /// A stream appeared, changed or ended. A webcam is not a tile of its own:
    /// it marks its owner's screen as having a picture-in-picture.
    pub fn apply_stream(
        &mut self,
        from: PeerId,
        stream_id: &str,
        kind: StreamKind,
        live: bool,
        meta: &Value,
    ) {
        let owner = self.name_of(from).unwrap_or("?").to_owned();
        match kind {
            StreamKind::Webcam => {
                for stream in self.streams.iter_mut().filter(|s| s.owner_id == Some(from)) {
                    stream.has_webcam = live;
                }
            }
            StreamKind::Screen => {
                self.streams
                    .retain(|s| !(s.owner_id == Some(from) && s.stream_id == stream_id));
                if live {
                    let number = |key: &str, default: u64| {
                        meta.get(key).and_then(Value::as_u64).unwrap_or(default) as u32
                    };
                    self.streams.push(StreamInfo {
                        owner_id: Some(from),
                        stream_id: stream_id.to_owned(),
                        owner,
                        title: meta
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Tela")
                            .to_owned(),
                        width: number("width", 1920),
                        height: number("height", 1080),
                        fps: number("fps", 30),
                        hardware: meta
                            .get("hardware")
                            .and_then(Value::as_bool)
                            .unwrap_or(true),
                        volume: 0.8,
                        visible: true,
                        quality: Quality::Original,
                        has_webcam: meta.get("webcam").and_then(Value::as_bool).unwrap_or(false),
                    });
                }
                if self.focus >= self.streams.len() {
                    self.focus = 0;
                }
            }
        }
    }

    /// A room with a few people and streams, for trying the interface.
    pub fn demo(code: &str, my_name: &str) -> Self {
        let person = |name: &str, admin: bool, latency_ms: u32, is_me: bool| Participant {
            peer_id: None,
            name: name.to_owned(),
            admin,
            latency_ms,
            state: ConnectionState::Connected,
            is_me,
        };
        let stream = |owner: &str, title: &str, width, height, fps, hardware, webcam| StreamInfo {
            owner_id: None,
            stream_id: "screen".to_owned(),
            owner: owner.to_owned(),
            title: title.to_owned(),
            width,
            height,
            fps,
            hardware,
            volume: 0.8,
            visible: true,
            quality: Quality::Original,
            has_webcam: webcam,
        };
        Self {
            code: code.to_owned(),
            require_approval: false,
            participants: vec![
                person("Lucas", true, 14, false),
                person("Mariana", false, 22, false),
                person("Pedro", false, 31, false),
                person(my_name, false, 0, true),
            ],
            streams: vec![
                stream("Lucas", "Cyberpunk 2077", 1920, 1080, 60, true, true),
                stream("Mariana", "VS Code", 2560, 1440, 30, true, false),
                stream("Pedro", "Figma", 1920, 1080, 30, false, false),
            ],
            layout: Layout::Grid,
            focus: 0,
            broadcasting: false,
            mic_on: false,
            camera_on: false,
        }
    }
}

// ----- codes ----------------------------------------------------------------------

/// Crockford base32 without `I L O U` (DEC-07).
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A code like `K7QM-2X9D`, for the home screen's preview. The real code is
/// drawn by the server.
pub fn preview_code(seed: u64) -> String {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        ALPHABET[(state % 32) as usize] as char
    };
    let first: String = (0..4).map(|_| next()).collect();
    let second: String = (0..4).map(|_| next()).collect();
    format!("{first}-{second}")
}

/// Whether `text` could be a room code (8 symbols, hyphen optional).
pub fn looks_like_code(text: &str) -> bool {
    let cleaned: Vec<char> = text
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .collect();
    cleaned.len() == 8 && cleaned.iter().all(|c| c.is_ascii_alphanumeric())
}

pub fn valid_nickname(text: &str) -> bool {
    let trimmed = text.trim();
    (1..=24).contains(&trimmed.chars().count()) && !trimmed.chars().any(char::is_control)
}

// ----- bandwidth (RF-06) --------------------------------------------------------------

/// Bitrate ceiling for a picture size and rate, in kbps. Fitted to the NVENC
/// measurements in `docs/PLANO-M3.md` (about 8 Mbps for 1080p60, 3 Mbps for
/// 720p30). Provisional until the presets are chosen.
pub fn target_kbps(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = f64::from(width) * f64::from(height) / (1920.0 * 1080.0);
    let rate = f64::from(fps) / 60.0;
    (20_000.0 * pixels.powf(0.75) * rate.powf(0.6)).round() as u32
}

/// What the sender's uplink needs: the ceiling plus 25% for bursts (the
/// measured overshoot), for each viewer.
pub fn upload_kbps(per_viewer_kbps: u32, viewers: u32) -> u32 {
    (f64::from(per_viewer_kbps) * 1.25 * f64::from(viewers)).round() as u32
}

// ----- broadcast setup (DEC-36) -----------------------------------------------------------

/// The programs that have an audio session on any output device (so a program
/// that plays through a virtual mixer shows up), and as a fallback the programs
/// that have a window.
fn audio_app_names(windows: &[capture::Window]) -> Vec<String> {
    let mut names: Vec<String> = match capture::audio::list_audio_apps() {
        Ok(apps) if !apps.is_empty() => apps.into_iter().map(|a| a.process).collect(),
        _ => windows.iter().map(|w| w.process.clone()).collect(),
    };
    names.retain(|n| !n.is_empty());
    names.sort_by_key(|n| n.to_lowercase());
    names.dedup_by_key(|n| n.to_lowercase());
    names
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceTab {
    Screens,
    Windows,
}

#[derive(Debug, Clone)]
pub struct Sources {
    pub monitors: Vec<capture::Monitor>,
    pub windows: Vec<capture::Window>,
    /// Programs that make sound, to leave out of the audio (DEC-16).
    pub audio_apps: Vec<String>,
    /// Set when the lists are test data because the system could not be asked.
    pub is_demo: bool,
    /// The system has no way to capture yet (the Linux and macOS backends are
    /// not done), so the app must not offer to broadcast: the test data would
    /// send a test picture and a tone to a real room.
    pub capture_unavailable: bool,
    /// The desktop picks the screen or window in its own dialog (Linux, DEC-29),
    /// so there are no lists to show: the choice is made when the broadcast starts.
    pub portal: bool,
}

impl Sources {
    pub fn load() -> Self {
        capture::init_dpi_awareness();
        let monitors = capture::list_monitors();
        let windows = capture::list_windows();
        match (monitors, windows) {
            (Ok(monitors), Ok(windows)) if !monitors.is_empty() => {
                let audio_apps = audio_app_names(&windows);
                Self {
                    monitors,
                    windows,
                    audio_apps,
                    is_demo: false,
                    capture_unavailable: false,
                    portal: false,
                }
            }
            // No lists to ask for: on Linux the portal picks the source.
            _ if capture::capture_support().is_ok() && cfg!(target_os = "linux") => Self {
                monitors: Vec::new(),
                windows: Vec::new(),
                audio_apps: audio_app_names(&[]),
                is_demo: false,
                capture_unavailable: false,
                portal: true,
            },
            _ => Self {
                capture_unavailable: true,
                ..Self::demo()
            },
        }
    }

    /// Windows open and close, and programs start and stop making sound,
    /// while the app runs: asks the system again. Test data and the portal
    /// (which has no lists) stay as they are.
    pub fn refresh(&mut self) {
        if self.is_demo || self.portal || self.capture_unavailable {
            return;
        }
        if let (Ok(monitors), Ok(windows)) = (capture::list_monitors(), capture::list_windows())
            && !monitors.is_empty()
        {
            self.monitors = monitors;
            self.windows = windows;
        }
        self.audio_apps = audio_app_names(&self.windows);
    }

    pub fn demo() -> Self {
        let monitor = |index, device: &str, width, height, refresh_hz, primary| capture::Monitor {
            index,
            device: device.to_owned(),
            x: 0,
            y: 0,
            width,
            height,
            refresh_hz,
            primary,
        };
        let window = |handle, title: &str, process: &str, width, height| capture::Window {
            handle,
            title: title.to_owned(),
            process: process.to_owned(),
            pid: 0,
            width,
            height,
            minimized: false,
        };
        Self {
            monitors: vec![
                monitor(0, "DISPLAY1", 1920, 1080, 144, true),
                monitor(1, "DISPLAY2", 2560, 1080, 60, false),
            ],
            windows: vec![
                window(1, "Cyberpunk 2077", "Cyberpunk2077.exe", 1920, 1080),
                window(2, "VS Code", "Code.exe", 1600, 900),
                window(3, "Discord", "Discord.exe", 1280, 720),
                window(4, "Navegador", "firefox.exe", 1920, 1032),
            ],
            audio_apps: vec![
                "Discord.exe".into(),
                "Spotify.exe".into(),
                "firefox.exe".into(),
            ],
            is_demo: true,
            capture_unavailable: false,
            portal: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BroadcastDraft {
    pub tab: SourceTab,
    pub monitor: usize,
    pub window: usize,
    /// Output height in pixels; the width follows the source's proportions.
    pub height: u32,
    pub fps: u32,
    pub mouse: bool,
    /// Capture by desktop duplication (Windows): for the full-screen games
    /// whose pointer vanishes on the player's screen during a broadcast.
    pub compatible_capture: bool,
    pub system_audio: bool,
    pub mic: bool,
    pub excluded_apps: Vec<String>,
    pub webcam: bool,
}

/// Browsers that capture the mouse by default (DEC-27). The real list will be
/// an editable file.
pub const BROWSERS: [&str; 8] = [
    "chrome", "firefox", "msedge", "safari", "brave", "arc", "opera", "vivaldi",
];

pub fn is_browser(process: &str) -> bool {
    let lower = process.to_lowercase();
    BROWSERS.iter().any(|b| lower.contains(b)) || lower.contains("zen")
}

impl BroadcastDraft {
    pub fn new() -> Self {
        Self {
            tab: SourceTab::Screens,
            monitor: 0,
            window: 0,
            height: 1080,
            fps: 60,
            mouse: true,
            compatible_capture: false,
            system_audio: true,
            mic: false,
            excluded_apps: Vec::new(),
            webcam: false,
        }
    }

    /// The picture size of the chosen source, before scaling.
    pub fn source_size(&self, sources: &Sources) -> (u32, u32) {
        if sources.portal {
            // Not known before the person chooses: offer up to 4K, and the
            // broadcast never enlarges whatever turns out to be chosen.
            return (3840, 2160);
        }
        match self.tab {
            SourceTab::Screens => sources
                .monitors
                .get(self.monitor)
                .map_or((1920, 1080), |m| (m.width, m.height)),
            SourceTab::Windows => sources
                .windows
                .get(self.window)
                .map_or((1920, 1080), |w| (w.width, w.height)),
        }
    }

    /// The source's refresh rate, for a screen; windows follow their screen.
    pub fn source_refresh(&self, sources: &Sources) -> u32 {
        if sources.portal {
            return 60;
        }
        sources
            .monitors
            .iter()
            .find(|m| m.primary)
            .or_else(|| sources.monitors.first())
            .map_or(60, |m| m.refresh_hz.max(1))
            .min(match self.tab {
                SourceTab::Screens => sources
                    .monitors
                    .get(self.monitor)
                    .map_or(60, |m| m.refresh_hz.max(1)),
                SourceTab::Windows => u32::MAX,
            })
    }

    /// Heights offered: the source's own and the usual steps below it (RF-22).
    pub fn height_options(&self, sources: &Sources) -> Vec<u32> {
        let (_, source_height) = self.source_size(sources);
        let mut heights: Vec<u32> = [source_height, 1440, 1080, 720, 480]
            .into_iter()
            .filter(|h| *h <= source_height)
            .collect();
        heights.sort_unstable_by(|a, b| b.cmp(a));
        heights.dedup();
        heights.truncate(4);
        heights
    }

    /// Rates offered: 60 at most (DEC-59), and never above the screen's own.
    pub fn fps_options(&self, sources: &Sources) -> Vec<u32> {
        let limit = self.source_refresh(sources).min(60);
        let mut rates: Vec<u32> = [30, 60].into_iter().filter(|f| *f <= limit).collect();
        if rates.is_empty() {
            rates.push(limit.max(15));
        }
        rates
    }

    /// The output size after scaling to `height`.
    pub fn output_size(&self, sources: &Sources) -> (u32, u32) {
        let (w, h) = self.source_size(sources);
        let width = (u64::from(self.height) * u64::from(w) / u64::from(h.max(1))) as u32;
        (width & !1, self.height & !1)
    }

    /// Keeps the choices valid after the source changes.
    /// After the lists were asked again (`before` → `after`), points the
    /// choice at the same screen or window, which may have moved in the list.
    /// True when the chosen source is not the same any more (it closed, or its
    /// size changed), so the options that depend on it must be checked again.
    pub fn follow(&mut self, before: &Sources, after: &Sources) -> bool {
        match self.tab {
            SourceTab::Screens => {
                let old = before.monitors.get(self.monitor);
                let found =
                    old.and_then(|old| after.monitors.iter().position(|m| m.device == old.device));
                if let Some(index) = found {
                    self.monitor = index;
                }
                let new = after.monitors.get(self.monitor);
                found.is_none()
                    || old.map(|m| (m.width, m.height)) != new.map(|m| (m.width, m.height))
            }
            SourceTab::Windows => {
                let old = before.windows.get(self.window);
                let found =
                    old.and_then(|old| after.windows.iter().position(|w| w.handle == old.handle));
                match found {
                    Some(index) => self.window = index,
                    None => self.window = self.window.min(after.windows.len().saturating_sub(1)),
                }
                let new = after.windows.get(self.window);
                found.is_none()
                    || old.map(|w| (w.width, w.height)) != new.map(|w| (w.width, w.height))
            }
        }
    }

    pub fn clamp(&mut self, sources: &Sources) {
        let heights = self.height_options(sources);
        if !heights.contains(&self.height) {
            self.height = heights.first().copied().unwrap_or(720);
            if heights.contains(&1080) {
                self.height = 1080;
            }
        }
        let rates = self.fps_options(sources);
        if !rates.contains(&self.fps) {
            self.fps = rates.last().copied().unwrap_or(30);
        }
        self.mouse = match self.tab {
            SourceTab::Screens => true,
            SourceTab::Windows => sources
                .windows
                .get(self.window)
                .is_some_and(|w| is_browser(&w.process)),
        };
    }
}

/// What a stream announces about itself, for the others to draw it.
pub fn stream_meta(
    title: &str,
    width: u32,
    height: u32,
    fps: u32,
    hardware: bool,
    webcam: bool,
) -> Value {
    let mut map = Map::new();
    map.insert("title".to_owned(), Value::from(title));
    map.insert("width".to_owned(), Value::from(width));
    map.insert("height".to_owned(), Value::from(height));
    map.insert("fps".to_owned(), Value::from(fps));
    map.insert("hardware".to_owned(), Value::from(hardware));
    map.insert("webcam".to_owned(), Value::from(webcam));
    Value::Object(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_choice_follows_its_window_when_the_list_changes() {
        let before = Sources::demo();
        let mut draft = BroadcastDraft::new();
        draft.tab = SourceTab::Windows;
        draft.window = 1;
        let chosen = before.windows[1].handle;
        // A new window opens at the top of the list.
        let mut after = before.clone();
        let mut opened = after.windows[0].clone();
        opened.handle = 999_999;
        opened.title = "Jogo novo".to_owned();
        after.windows.insert(0, opened);
        assert!(!draft.follow(&before, &after), "same window, same size");
        assert_eq!(after.windows[draft.window].handle, chosen);
        // The chosen window closes.
        let mut closed = after.clone();
        closed.windows.retain(|w| w.handle != chosen);
        let again = after.clone();
        assert!(draft.follow(&again, &closed));
        assert!(draft.window < closed.windows.len());
    }

    #[test]
    fn preview_codes_use_the_alphabet() {
        for seed in 1..50 {
            let code = preview_code(seed);
            assert_eq!(code.len(), 9);
            assert!(looks_like_code(&code));
            assert!(
                code.chars()
                    .filter(|c| *c != '-')
                    .all(|c| ALPHABET.contains(&(c as u8)))
            );
        }
    }

    #[test]
    fn codes_and_nicknames_are_checked() {
        assert!(looks_like_code("ABCD-2345"));
        assert!(looks_like_code("abcd2345"));
        assert!(!looks_like_code("ABCD-234"));
        assert!(valid_nickname("Bianco"));
        assert!(!valid_nickname("   "));
        assert!(!valid_nickname(&"x".repeat(25)));
    }

    #[test]
    fn bitrate_ceiling_follows_the_measurements() {
        assert_eq!(target_kbps(1920, 1080, 60), 20_000);
        let eco = target_kbps(1280, 720, 30);
        assert!((6000..9000).contains(&eco), "{eco}");
        assert!(target_kbps(1920, 1080, 30) < target_kbps(1920, 1080, 60));
        assert_eq!(upload_kbps(8000, 11), 110_000);
    }

    #[test]
    fn options_come_from_the_source_and_stop_at_60() {
        let sources = Sources::demo();
        let mut draft = BroadcastDraft::new();
        // The 144 Hz screen is offered 30 and 60, never more.
        assert_eq!(draft.fps_options(&sources), vec![30, 60]);
        assert_eq!(draft.height_options(&sources), vec![1080, 720, 480]);
        // The ultrawide at 1080 high.
        draft.monitor = 1;
        assert_eq!(draft.output_size(&sources), (2560, 1080));
        draft.height = 720;
        assert_eq!(draft.output_size(&sources), (1706, 720));
    }

    #[test]
    fn mouse_default_follows_the_source() {
        let sources = Sources::demo();
        let mut draft = BroadcastDraft::new();
        draft.clamp(&sources);
        assert!(draft.mouse, "a whole screen captures the mouse");
        draft.tab = SourceTab::Windows;
        draft.window = 1; // a code editor
        draft.clamp(&sources);
        assert!(!draft.mouse);
        draft.window = 3; // a browser
        draft.clamp(&sources);
        assert!(draft.mouse);
    }
}
