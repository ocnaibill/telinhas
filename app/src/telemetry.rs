//! Sends the log to the server this app talks to, a little at a time, so that
//! when a broadcast goes wrong nobody has to find and copy `telinhas.log`.
//! The server keeps it in one file per app (see the signaling server's
//! `telemetry` module). It can be switched off on the home screen.
//!
//! Only lines not yet sent go: how far it got is kept next to the log, and
//! when the log starts afresh it starts from the top again.

use std::hash::{BuildHasher, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

/// How often new lines go.
const EVERY: Duration = Duration::from_secs(20);
/// The most one batch carries (the server takes up to 256 KiB).
const BATCH: u64 = 200 * 1024;
/// On the very first send, only this much of an old log goes.
const FIRST: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Default)]
struct Target {
    /// `https://host/telemetria/<id>`, or `None` while there is nowhere to send.
    url: Option<String>,
    name: String,
    on: bool,
}

static TARGET: Mutex<Target> = Mutex::new(Target {
    url: None,
    name: String::new(),
    on: false,
});

/// Says where and whether to send; starts the sender the first time. Cheap
/// enough to call every frame.
pub(crate) fn configure(server: &str, name: &str, on: bool) {
    let url = endpoint(server).and_then(|base| Some(format!("{base}/{}", id()?)));
    let mut target = TARGET.lock().unwrap_or_else(PoisonError::into_inner);
    if target.url != url || target.name != name || target.on != on {
        *target = Target {
            url,
            name: name.to_owned(),
            on,
        };
    }
    drop(target);
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("telinhas-telemetry".to_owned())
            .spawn(run);
    });
}

/// `wss://host/ws` → `https://host/telemetria` (and `ws://` → `http://`).
/// The demonstration mode, with no server, has nowhere to send.
fn endpoint(server: &str) -> Option<String> {
    let server = server.trim();
    let (scheme, rest) = match server.strip_prefix("wss://") {
        Some(rest) => ("https", rest),
        None => ("http", server.strip_prefix("ws://")?),
    };
    let host = rest.split('/').next().filter(|h| !h.is_empty())?;
    Some(format!("{scheme}://{host}/telemetria"))
}

/// The folder of the log, where this module keeps its two small files.
fn folder() -> Option<PathBuf> {
    telinhas_media::log_path()?.parent().map(Path::to_path_buf)
}

/// A random id made once and kept: it tells one app's file from another's.
fn id() -> Option<String> {
    static ID: OnceLock<Option<String>> = OnceLock::new();
    ID.get_or_init(|| {
        let file = folder()?.join("telemetria.id");
        if let Ok(text) = std::fs::read_to_string(&file) {
            let text = text.trim().to_owned();
            if text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(text.to_ascii_lowercase());
            }
        }
        // `RandomState` is seeded from the system's randomness.
        let random = || {
            std::collections::hash_map::RandomState::new()
                .build_hasher()
                .finish()
        };
        let id = format!("{:016x}{:016x}", random(), random());
        std::fs::write(&file, &id).ok()?;
        Some(id)
    })
    .clone()
}

/// A nickname as a header can carry it.
fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b' ') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn run() {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(15)))
        .http_status_as_error(false)
        .build()
        .into();
    loop {
        std::thread::sleep(EVERY);
        let target = TARGET
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (Some(url), true) = (target.url, target.on) else {
            continue;
        };
        let (Some(log), Some(dir)) = (telinhas_media::log_path(), folder()) else {
            continue;
        };
        let _ = send(
            &agent,
            &url,
            &target.name,
            &log,
            &dir.join("telemetria.pos"),
        );
    }
}

/// Sends what the log gained since the last time, if anything.
fn send(agent: &ureq::Agent, url: &str, name: &str, log: &Path, pos: &Path) -> Option<()> {
    let len = std::fs::metadata(log).ok()?.len();
    let from = match std::fs::read_to_string(pos)
        .ok()
        .and_then(|t| t.trim().parse::<u64>().ok())
    {
        // The log started afresh.
        Some(at) if at > len => 0,
        Some(at) => at,
        None => len.saturating_sub(FIRST),
    };
    if from >= len {
        return Some(());
    }
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut chunk = Vec::new();
    file.take(BATCH.min(len - from))
        .read_to_end(&mut chunk)
        .ok()?;
    // Whole lines only: a line still being written waits for the next time.
    let end = chunk.iter().rposition(|&b| b == b'\n').map(|i| i + 1)?;
    chunk.truncate(end);
    let status = agent
        .post(url)
        .header("x-telinhas-nome", percent_encode(name))
        .header("x-telinhas-versao", env!("CARGO_PKG_VERSION"))
        .header("x-telinhas-sistema", std::env::consts::OS)
        .header("content-type", "text/plain; charset=utf-8")
        .send(&chunk[..])
        .ok()?
        .status();
    if status.is_success() {
        std::fs::write(pos, (from + end as u64).to_string()).ok()?;
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_address_gives_the_telemetry_one() {
        assert_eq!(
            endpoint("wss://teste-telinhas.ocnaibill.dev/ws").as_deref(),
            Some("https://teste-telinhas.ocnaibill.dev/telemetria")
        );
        assert_eq!(
            endpoint("ws://127.0.0.1:8080/ws").as_deref(),
            Some("http://127.0.0.1:8080/telemetria")
        );
        assert_eq!(endpoint(""), None);
        assert_eq!(endpoint("wss:///ws"), None);
    }

    #[test]
    fn names_are_header_safe() {
        assert_eq!(percent_encode("João 2"), "Jo%C3%A3o 2");
        assert_eq!(percent_encode("a\nb"), "a%0Ab");
    }
}
