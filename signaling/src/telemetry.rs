//! Where the apps send their log, so nobody has to copy it by hand when a
//! broadcast goes wrong. Each app has a random id and its lines are appended
//! to `<id>.log` in a folder, each batch under a header with the nickname,
//! version and time. Off unless a folder is given (`TELINHAS_TELEMETRY_DIR`).
//!
//! Anyone who reaches the server can send, so it takes care not to be a way
//! to fill the disk: small batches, one per address every few seconds, a cap
//! on each file (the older half is kept as `<id>.old.log`) and on how many
//! ids there are.

use std::collections::HashMap;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path as UrlPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;

use crate::hub::Config;

/// The most one batch may carry.
pub const MAX_BATCH: usize = 256 * 1024;
/// Past this a file is moved to `<id>.old.log` and started again.
const MAX_FILE: u64 = 4 * 1024 * 1024;
/// How many apps may have a file.
const MAX_IDS: usize = 500;

pub struct Telemetry {
    dir: PathBuf,
    config: Config,
    /// The least time between two batches from one address.
    gap: Duration,
    last: Mutex<HashMap<IpAddr, Instant>>,
}

impl Telemetry {
    pub fn new(dir: PathBuf, config: Config, gap: Duration) -> Arc<Self> {
        Arc::new(Self {
            dir,
            config,
            gap,
            last: Mutex::new(HashMap::new()),
        })
    }

    /// `POST /telemetria/{id}`.
    pub fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/telemetria/{id}", post(upload))
            .layer(DefaultBodyLimit::max(MAX_BATCH))
            .with_state(self)
    }

    /// Whether `ip` may send now; remembers that it did.
    fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.len() > 10_000 {
            last.retain(|_, at| now.duration_since(*at) < self.gap);
        }
        match last.get(&ip) {
            Some(at) if now.duration_since(*at) < self.gap => false,
            _ => {
                last.insert(ip, now);
                true
            }
        }
    }
}

/// An id is what the app makes up: lowercase hex, 16 to 64 of it.
pub fn valid_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Undoes the app's percent-encoding (a nickname may have accents, which a
/// header cannot carry as they are). Anything malformed is kept as it came.
pub fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A header value fit for one line of the file: printable, at most `max` chars.
fn clean(headers: &HeaderMap, name: &str, max: usize) -> String {
    let text = headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map_or_else(|| "?".to_owned(), percent_decode);
    let text: String = text.chars().filter(|c| !c.is_control()).take(max).collect();
    if text.trim().is_empty() {
        "?".to_owned()
    } else {
        text
    }
}

async fn upload(
    State(telemetry): State<Arc<Telemetry>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    UrlPath(id): UrlPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> StatusCode {
    if !valid_id(&id) {
        return StatusCode::BAD_REQUEST;
    }
    let ip = crate::server::client_ip(&telemetry.config, peer, &headers);
    if !telemetry.allow(ip, Instant::now()) {
        return StatusCode::TOO_MANY_REQUESTS;
    }
    if body.is_empty() {
        return StatusCode::NO_CONTENT;
    }
    let header = format!(
        "=== {} UTC · {} · {} · {} · {ip} ===\n",
        utc_now(),
        clean(&headers, "x-telinhas-nome", 24),
        clean(&headers, "x-telinhas-versao", 16),
        clean(&headers, "x-telinhas-sistema", 16),
    );
    let dir = telemetry.dir.clone();
    let written =
        tokio::task::spawn_blocking(move || append(&dir, &id, header.as_bytes(), &body)).await;
    match written {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        Ok(Err(Refused::TooMany)) => StatusCode::INSUFFICIENT_STORAGE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

enum Refused {
    TooMany,
    Io,
}

fn append(dir: &Path, id: &str, header: &[u8], body: &[u8]) -> Result<(), Refused> {
    let file = dir.join(format!("{id}.log"));
    let exists = file.exists();
    if !exists {
        let count = std::fs::read_dir(dir)
            .map_err(|_| Refused::Io)?
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.ends_with(".log") && !name.ends_with(".old.log")
            })
            .count();
        if count >= MAX_IDS {
            return Err(Refused::TooMany);
        }
    } else if std::fs::metadata(&file).is_ok_and(|m| m.len() > MAX_FILE) {
        let _ = std::fs::rename(&file, dir.join(format!("{id}.old.log")));
    }
    let mut out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|_| Refused::Io)?;
    out.write_all(header).map_err(|_| Refused::Io)?;
    out.write_all(body).map_err(|_| Refused::Io)?;
    if !body.ends_with(b"\n") {
        out.write_all(b"\n").map_err(|_| Refused::Io)?;
    }
    Ok(())
}

/// `YYYY-MM-DD HH:MM:SS`, now, in UTC.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (y, m, d) = civil(secs / 86_400);
    let t = secs % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        t / 3600,
        t % 3600 / 60,
        t % 60
    )
}

/// The calendar date of a count of days since 1970-01-01 (Howard Hinnant's
/// `civil_from_days`).
fn civil(days: u64) -> (i64, u64, u64) {
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe as i64 + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_hex_of_a_sane_length() {
        assert!(valid_id("0123456789abcdef"));
        assert!(!valid_id("0123456789ABCDEF"));
        assert!(!valid_id("short"));
        assert!(!valid_id("../../etc/passwd0000"));
        assert!(!valid_id(&"a".repeat(65)));
    }

    #[test]
    fn names_with_accents_come_back() {
        assert_eq!(percent_decode("Jo%C3%A3o"), "João");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("a%zzb"), "a%zzb");
    }

    #[test]
    fn dates_come_out_right() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(20_442), (2025, 12, 20));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn one_batch_per_address_per_gap() {
        let t = Telemetry::new(PathBuf::new(), Config::default(), Duration::from_secs(5));
        let ip: IpAddr = [10, 0, 0, 1].into();
        let now = Instant::now();
        assert!(t.allow(ip, now));
        assert!(!t.allow(ip, now + Duration::from_secs(1)));
        assert!(t.allow([10, 0, 0, 2].into(), now));
        assert!(t.allow(ip, now + Duration::from_secs(6)));
    }
}
