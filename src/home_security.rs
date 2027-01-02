//! Client for the home-security notification feed (`GET /api/v1/notifications`).
//!
//! Plain HTTP only. One background thread polls the feed, another fetches and downscales
//! pictures; the UI thread only reads snapshots and never waits on the network.

use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use url::Url;
use zeroize::Zeroizing;

/// Largest JSON feed accepted. 200 items of about 1 KiB each is ~200 KiB; this is 10x that.
const MAX_FEED_BYTES: usize = 2 * 1024 * 1024;
/// Largest picture accepted (snapshots are a few hundred KiB).
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_KEY_FILE_BYTES: u64 = 4 * 1024;
const MAX_ITEMS: usize = 500;
/// Pushed items remembered for de-duplication; far more than can be fresh at once.
const MAX_KNOWN: usize = 2000;
const FETCH_LIMIT: &str = "200";
const MAX_PENDING_ALERTS: usize = 64;
const MAX_IMAGE_QUEUE: usize = 32;
/// Longest edge of a decoded thumbnail, about 2x the on-screen size.
pub const THUMB_EDGE: u32 = 192;
const IMAGE_PATH_PREFIX: &str = "/api/v1/notifications/image/";
/// A pushed item older than this never makes noise. It covers one maximum backoff plus a
/// request timeout, so a short network hiccup does not swallow an alert.
pub const FRESH_SECS: f64 = 30.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Red,
    Yellow,
    Blue,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Person,
    Animal,
    Car,
    Bus,
    System,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub id: String,
    /// When it was first sent.
    pub epoch: f64,
    pub updated: f64,
    /// When the event itself began, if the server knows.
    pub started: Option<f64>,
    pub level: Level,
    pub ring: Option<u8>,
    pub kind: Kind,
    pub camera: String,
    pub channel: Option<usize>,
    pub title: String,
    pub message: String,
    pub pushed: bool,
    pub repeats: u32,
    pub cleared: bool,
    pub image: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnState {
    NotConfigured(String),
    Connecting,
    Connected,
    Reconnecting(String),
    WrongKey,
}

/// Something that deserves the user's attention now.
#[derive(Debug, Clone)]
pub struct Alert {
    pub item: Arc<Item>,
    /// A ring 1 repeat of an item already shown: sound again, no new popup.
    pub repeat_only: bool,
}

#[derive(Debug)]
pub struct Feed {
    pub cursor: String,
    pub reset: bool,
    pub items: Vec<Item>,
    /// Items dropped because they lack an id or an epoch.
    pub invalid: usize,
    /// The server's clock when it answered.
    pub now: Option<f64>,
}

#[derive(Deserialize)]
struct RawFeed {
    ok: bool,
    cursor: String,
    reset: bool,
    items: Vec<serde_json::Value>,
    #[serde(default)]
    now: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RawItem {
    id: String,
    epoch: f64,
    #[serde(default)]
    updated: Option<f64>,
    #[serde(default)]
    started: serde_json::Value,
    #[serde(default)]
    level: Option<String>,
    #[serde(default)]
    ring: Option<i64>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    camera: Option<String>,
    #[serde(default)]
    channel: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    pushed: Option<bool>,
    #[serde(default)]
    repeats: Option<i64>,
    #[serde(default)]
    cleared: Option<bool>,
    #[serde(default)]
    image: Option<String>,
}

fn clip(s: Option<String>, max_chars: usize) -> String {
    let s = s.unwrap_or_default();
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => s[..i].to_string(),
        None => s,
    }
}

fn convert_item(value: serde_json::Value) -> Option<Item> {
    let r: RawItem = serde_json::from_value(value).ok()?;
    if r.id.is_empty() || r.id.len() > 256 || !r.epoch.is_finite() {
        return None;
    }
    let image = r.image.unwrap_or_default();
    // Only same-server picture paths: anything else would send the key elsewhere.
    let image_ok = image.starts_with(IMAGE_PATH_PREFIX)
        && image.len() <= 512
        && !image.contains("..")
        && image.bytes().all(|b| b.is_ascii_graphic());
    Some(Item {
        id: r.id,
        epoch: r.epoch,
        updated: r.updated.filter(|u| u.is_finite()).unwrap_or(r.epoch),
        started: r.started.as_f64(),
        level: match r.level.as_deref() {
            Some("red") => Level::Red,
            Some("yellow") => Level::Yellow,
            Some("system") => Level::System,
            _ => Level::Blue,
        },
        ring: r.ring.and_then(|v| u8::try_from(v).ok()),
        kind: match r.kind.as_deref() {
            Some("person") => Kind::Person,
            Some("animal") => Kind::Animal,
            Some("car") => Kind::Car,
            Some("bus") => Kind::Bus,
            Some("system") => Kind::System,
            _ => Kind::Other,
        },
        camera: clip(r.camera, 64),
        channel: r.channel.and_then(|c| usize::try_from(c).ok()).filter(|c| *c >= 1),
        title: clip(r.title, 200),
        message: clip(r.message, 500),
        pushed: r.pushed.unwrap_or(false),
        repeats: r.repeats.map(|v| v.clamp(0, 9999) as u32).unwrap_or(0),
        cleared: r.cleared.unwrap_or(false),
        image: if image_ok { image } else { String::new() },
    })
}

pub fn parse_feed(body: &[u8]) -> Result<Feed, String> {
    let raw: RawFeed =
        serde_json::from_slice(body).map_err(|_| "resposta inválida do servidor".to_string())?;
    if !raw.ok {
        return Err("o servidor respondeu com erro".to_string());
    }
    let total = raw.items.len();
    let items: Vec<Item> = raw.items.into_iter().filter_map(convert_item).collect();
    Ok(Feed {
        cursor: raw.cursor,
        reset: raw.reset,
        invalid: total - items.len(),
        now: raw.now.and_then(|v| v.as_f64()),
        items,
    })
}

/// Identity that survives a changed id: when it happened, where and what it said.
type Fingerprint = (u64, String, String);

fn fingerprint(item: &Item) -> Fingerprint {
    (item.epoch.to_bits(), item.camera.clone(), item.title.clone())
}

/// Pushed items already accounted for, so none makes noise twice. Bounded, oldest out.
#[derive(Default)]
struct Known {
    repeats: HashMap<String, u32>,
    prints: HashMap<Fingerprint, u32>,
    order: VecDeque<(String, Fingerprint)>,
}

impl Known {
    /// Records the item and returns the repeat count it had before, if it was known.
    /// `new_ids` also matches by fingerprint, for a reset where ids may have changed; in
    /// a delta two notifications of the same instant stay two.
    fn remember(&mut self, item: &Item, new_ids: bool) -> Option<u32> {
        let print = fingerprint(item);
        let before = self
            .repeats
            .get(&item.id)
            .or_else(|| self.prints.get(&print).filter(|_| new_ids))
            .copied();
        let repeats = before.unwrap_or(0).max(item.repeats);
        if !self.repeats.contains_key(&item.id) {
            self.order.push_back((item.id.clone(), print.clone()));
            if self.order.len() > MAX_KNOWN {
                if let Some((id, old)) = self.order.pop_front() {
                    self.repeats.remove(&id);
                    self.prints.remove(&old);
                }
            }
        }
        self.repeats.insert(item.id.clone(), repeats);
        self.prints.insert(print, repeats);
        before
    }
}

/// The list as the client knows it, newest first.
#[derive(Default)]
pub struct Store {
    pub items: Vec<Arc<Item>>,
    cursor: Option<String>,
    loaded: bool,
    known: Known,
}

impl Store {
    /// Merges a feed and returns what should make noise. Only the first load is silent:
    /// after a reset, fresh items not known before still alert. Age is measured on the
    /// server's clock; `local_now` is used only when the feed does not carry it.
    pub fn apply(&mut self, feed: Feed, local_now: f64) -> Vec<Alert> {
        let now = feed.now.unwrap_or(local_now);
        let first_load = !self.loaded;
        self.loaded = true;
        if feed.reset {
            self.items.clear();
        }
        let reset = feed.reset;
        self.cursor = Some(feed.cursor).filter(|c| !c.is_empty());
        let mut alerts = Vec::new();
        for item in feed.items {
            let item = Arc::new(item);
            match self.items.iter().position(|i| i.id == item.id) {
                Some(pos) => self.items[pos] = item.clone(),
                None => self.items.push(item.clone()),
            }
            if !item.pushed {
                continue;
            }
            let before = self.known.remember(&item, reset);
            if first_load || item.cleared {
                continue;
            }
            match before {
                Some(before) => {
                    if item.ring == Some(1)
                        && item.repeats > before
                        && now - item.updated <= FRESH_SECS
                    {
                        alerts.push(Alert { item, repeat_only: true });
                    }
                }
                None => {
                    if now - item.epoch <= FRESH_SECS {
                        alerts.push(Alert { item, repeat_only: false });
                    }
                }
            }
        }
        self.items
            .sort_by(|a, b| b.epoch.total_cmp(&a.epoch).then_with(|| b.id.cmp(&a.id)));
        self.items.truncate(MAX_ITEMS);
        alerts
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Forces the next request to fetch the whole list again.
    pub fn drop_cursor(&mut self) {
        self.cursor = None;
    }
}

/// Which items the user has already looked at.
#[derive(Default)]
pub struct Seen {
    ids: HashSet<String>,
    prints: HashSet<Fingerprint>,
    /// Everything up to this epoch was marked as seen.
    pub up_to: f64,
}

impl Seen {
    pub fn with_watermark(up_to: f64) -> Self {
        Self { up_to, ..Self::default() }
    }

    pub fn is_unseen_red(&self, item: &Item) -> bool {
        item.level == Level::Red && item.pushed && !self.is_seen(item)
    }

    /// Opened by a click or covered by "mark all as seen".
    pub fn is_seen(&self, item: &Item) -> bool {
        item.epoch <= self.up_to || self.was_opened(item)
    }

    pub fn was_opened(&self, item: &Item) -> bool {
        self.ids.contains(&item.id) || self.prints.contains(&fingerprint(item))
    }

    pub fn mark(&mut self, item: &Item) {
        self.ids.insert(item.id.clone());
        self.prints.insert(fingerprint(item));
    }

    pub fn mark_all(&mut self, items: &[Arc<Item>]) {
        self.up_to = items.iter().fold(self.up_to, |m, i| m.max(i.epoch));
        self.ids.clear();
        self.prints.clear();
    }
}

/// Parses and checks the configured base address.
pub fn parse_base_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "endereço inválido (use http://host:porta)")?;
    match url.scheme() {
        "http" => {}
        "https" => return Err("https não é suportado, use http://".to_string()),
        _ => return Err("o endereço deve começar com http://".to_string()),
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err("endereço inválido (use http://host:porta)".to_string());
    }
    Ok(url)
}

fn join_url(base: &Url, path: &str) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    let prefix = base.path().trim_end_matches('/').to_string();
    url.set_path(&format!("{prefix}{path}"));
    url
}

/// Reads the access key. The value is never logged and never part of an error message.
fn read_key(path: &str) -> Result<Zeroizing<String>, String> {
    let path = crate::config::expand_tilde(path.trim());
    let meta = std::fs::metadata(&path).map_err(|_| "arquivo da chave não encontrado")?;
    if !meta.is_file() || meta.len() > MAX_KEY_FILE_BYTES {
        return Err("arquivo da chave inválido".to_string());
    }
    let raw = Zeroizing::new(
        std::fs::read_to_string(&path).map_err(|_| "não foi possível ler o arquivo da chave")?,
    );
    let key = Zeroizing::new(raw.trim().to_string());
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic() && b != b';' && b != b',') {
        return Err("o arquivo da chave não contém uma chave válida".to_string());
    }
    Ok(key)
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll: Duration,
    pub max_backoff: Duration,
    pub connect_timeout: Duration,
    /// Deadline for a whole request, so a server that trickles bytes cannot hang the poller.
    pub request_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            max_backoff: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(4),
            request_timeout: Duration::from_secs(10),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decodes a chunked body; `Ok(None)` means more bytes are needed.
fn dechunk(mut data: &[u8], max: usize) -> Result<Option<Vec<u8>>, String> {
    let bad = || "resposta inválida do servidor".to_string();
    let mut out = Vec::new();
    loop {
        let Some(eol) = find(data, b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&data[..eol]).map_err(|_| bad())?;
        let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| bad())?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if size > max || out.len() + size > max {
            return Err("resposta grande demais".to_string());
        }
        if data.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

/// One `GET` with the key as the `rv` cookie. Redirects are not followed.
fn http_get(url: &Url, key: &str, max_body: usize, timing: &Timing) -> Result<(u16, Vec<u8>), String> {
    let host = url.host_str().ok_or("endereço inválido")?;
    let port = url.port_or_known_default().unwrap_or(80);
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = (bare, port)
        .to_socket_addrs()
        .map_err(|_| "servidor não encontrado")?;
    let deadline = Instant::now() + timing.request_timeout;
    let mut stream = None;
    for addr in addrs {
        if let Ok(s) = TcpStream::connect_timeout(&addr, timing.connect_timeout) {
            stream = Some(s);
            break;
        }
    }
    let mut stream = stream.ok_or("não foi possível conectar")?;
    let mut target = url.path().to_string();
    if let Some(q) = url.query() {
        target.push('?');
        target.push_str(q);
    }
    let request = Zeroizing::new(format!(
        "GET {target} HTTP/1.1\r\nHost: {host}:{port}\r\nCookie: rv={key}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    ));
    stream
        .set_write_timeout(Some(timing.request_timeout))
        .and_then(|_| stream.write_all(request.as_bytes()))
        .map_err(|_| "falha ao enviar o pedido")?;

    let mut buf = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let mut read_more = |buf: &mut Vec<u8>| -> Result<bool, String> {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or("tempo esgotado esperando o servidor")?;
        stream.set_read_timeout(Some(left)).map_err(|_| "falha de rede")?;
        match stream.read(&mut chunk) {
            Ok(0) => Ok(false),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Err("tempo esgotado esperando o servidor".to_string())
            }
            Err(_) => Err("conexão interrompida".to_string()),
        }
    };

    let header_end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEADER_BYTES || !read_more(&mut buf)? {
            return Err("resposta inválida do servidor".to_string());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut body = buf.split_off(header_end + 4);
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .filter(|l| l.starts_with("HTTP/1."))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or("resposta inválida do servidor")?;
    if status != 200 {
        return Ok((status, Vec::new()));
    }
    let mut length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-length") {
            length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| "resposta inválida do servidor")?,
            );
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            chunked = value.to_ascii_lowercase().contains("chunked");
        }
    }
    let too_big = || "resposta grande demais".to_string();
    let truncated = || "resposta incompleta".to_string();
    if chunked {
        loop {
            if let Some(out) = dechunk(&body, max_body)? {
                return Ok((status, out));
            }
            // Chunk framing adds overhead on top of the payload limit.
            if body.len() > max_body * 2 {
                return Err(too_big());
            }
            if !read_more(&mut body)? {
                return Err(truncated());
            }
        }
    }
    if length.is_some_and(|l| l > max_body) {
        return Err(too_big());
    }
    loop {
        if body.len() > max_body {
            return Err(too_big());
        }
        if let Some(l) = length {
            if body.len() >= l {
                body.truncate(l);
                return Ok((status, body));
            }
        }
        if !read_more(&mut body)? {
            return match length {
                Some(_) => Err(truncated()),
                None => Ok((status, body)),
            };
        }
    }
}

/// A downscaled picture ready to become a texture.
#[derive(Debug)]
pub struct Thumb {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub fn decode_thumb(bytes: &[u8]) -> Result<Thumb, String> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "imagem inválida")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().map_err(|_| "imagem inválida")?;
    let small = img.thumbnail(THUMB_EDGE, THUMB_EDGE).into_rgba8();
    Ok(Thumb {
        width: small.width() as usize,
        height: small.height() as usize,
        rgba: small.into_raw(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRequest {
    pub id: String,
    pub path: String,
}

pub struct ImageResult {
    pub id: String,
    pub thumb: Result<Thumb, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub url: String,
    pub key_file: String,
}

#[derive(Clone)]
pub struct Snapshot {
    pub conn: ConnState,
    pub items: Vec<Arc<Item>>,
    pub records: bool,
    pub last_ok: Option<chrono::DateTime<chrono::Local>>,
    pub invalid: usize,
}

struct State {
    conn: ConnState,
    store: Store,
    records: bool,
    last_ok: Option<chrono::DateTime<chrono::Local>>,
    invalid: usize,
}

#[derive(Default)]
struct Images {
    queue: VecDeque<ImageRequest>,
    done: Vec<ImageResult>,
}

struct Shared {
    settings: Settings,
    timing: Timing,
    stop: AtomicBool,
    state: Mutex<State>,
    alerts: Mutex<VecDeque<Alert>>,
    images: Mutex<Images>,
    wake: Condvar,
    sleep: Mutex<()>,
    image_wake: Condvar,
    repaint: Box<dyn Fn() + Send + Sync>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Called on the polling thread for every alert, so sound works while the window is hidden.
pub type Sink = Box<dyn Fn(&Alert) + Send>;

pub struct Client {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Client {
    pub fn start(
        settings: Settings,
        timing: Timing,
        sink: Sink,
        repaint: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        let shared = Arc::new(Shared {
            settings,
            timing,
            stop: AtomicBool::new(false),
            state: Mutex::new(State {
                conn: ConnState::Connecting,
                store: Store::default(),
                records: false,
                last_ok: None,
                invalid: 0,
            }),
            alerts: Mutex::new(VecDeque::new()),
            images: Mutex::new(Images::default()),
            wake: Condvar::new(),
            sleep: Mutex::new(()),
            image_wake: Condvar::new(),
            repaint,
        });
        let poll = Arc::clone(&shared);
        let pictures = Arc::clone(&shared);
        let threads = [
            std::thread::Builder::new()
                .name("home-security-poll".into())
                .spawn(move || poll_loop(poll, sink)),
            std::thread::Builder::new()
                .name("home-security-images".into())
                .spawn(move || image_loop(pictures)),
        ]
        .into_iter()
        .filter_map(Result::ok)
        .collect();
        Self { shared, threads }
    }

    pub fn snapshot(&self) -> Snapshot {
        let s = lock(&self.shared.state);
        Snapshot {
            conn: s.conn.clone(),
            items: s.store.items.clone(),
            records: s.records,
            last_ok: s.last_ok,
            invalid: s.invalid,
        }
    }

    pub fn drain_alerts(&self) -> Vec<Alert> {
        lock(&self.shared.alerts).drain(..).collect()
    }

    /// Switches record rows on or off; the cursor only holds for one value, so refetch.
    pub fn set_records(&self, records: bool) {
        let mut s = lock(&self.shared.state);
        if s.records != records {
            s.records = records;
            s.store.drop_cursor();
            drop(s);
            let _guard = lock(&self.shared.sleep);
            self.shared.wake.notify_all();
        }
    }

    pub fn request_image(&self, id: &str, path: &str) {
        let mut images = lock(&self.shared.images);
        images.queue.retain(|r| r.id != id);
        // Newest request first: it is the row on screen now.
        images.queue.push_front(ImageRequest {
            id: id.to_string(),
            path: path.to_string(),
        });
        images.queue.truncate(MAX_IMAGE_QUEUE);
        self.shared.image_wake.notify_all();
    }

    pub fn drain_images(&self) -> Vec<ImageResult> {
        std::mem::take(&mut lock(&self.shared.images).done)
    }

    fn signal_stop(&self) {
        self.shared.stop.store(true, Ordering::Release);
        {
            let _guard = lock(&self.shared.sleep);
            self.shared.wake.notify_all();
        }
        let _guard = lock(&self.shared.images);
        self.shared.image_wake.notify_all();
    }

    /// Stops and waits for both threads (may take up to one request timeout).
    #[cfg(test)]
    pub fn stop_and_join(mut self) {
        self.signal_stop();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for Client {
    /// Never waits: a thread stuck in a request exits on its own and discards the result.
    fn drop(&mut self) {
        self.signal_stop();
        self.threads.clear();
    }
}

enum PollError {
    WrongKey,
    NotConfigured(String),
    Failed(String),
}

fn fetch_feed(shared: &Shared, cursor: Option<&str>, records: bool) -> Result<Feed, PollError> {
    let base = parse_base_url(&shared.settings.url).map_err(PollError::NotConfigured)?;
    if shared.settings.key_file.trim().is_empty() {
        return Err(PollError::NotConfigured("informe o arquivo da chave".into()));
    }
    let key = read_key(&shared.settings.key_file).map_err(PollError::NotConfigured)?;
    let mut url = join_url(&base, "/api/v1/notifications");
    {
        let mut q = url.query_pairs_mut();
        if let Some(c) = cursor {
            q.append_pair("cursor", c);
        }
        q.append_pair("records", if records { "1" } else { "0" });
        q.append_pair("limit", FETCH_LIMIT);
    }
    let (status, body) =
        http_get(&url, &key, MAX_FEED_BYTES, &shared.timing).map_err(PollError::Failed)?;
    match status {
        200 => parse_feed(&body).map_err(PollError::Failed),
        401 => Err(PollError::WrongKey),
        other => Err(PollError::Failed(format!("o servidor respondeu HTTP {other}"))),
    }
}

fn poll_loop(shared: Arc<Shared>, sink: Sink) {
    let mut delay = shared.timing.poll;
    while !shared.stop.load(Ordering::Acquire) {
        let (cursor, records) = {
            let s = lock(&shared.state);
            (s.store.cursor().map(str::to_string), s.records)
        };
        let result = fetch_feed(&shared, cursor.as_deref(), records);
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        let mut alerts = Vec::new();
        let changed = {
            let mut s = lock(&shared.state);
            if s.records != records {
                // Toggled while the request was in flight: this answer is for the old view.
                continue;
            }
            match result {
                Ok(feed) => {
                    delay = shared.timing.poll;
                    let now = chrono::Local::now();
                    if feed.invalid > 0 {
                        eprintln!("home-security: {} invalid item(s) skipped", feed.invalid);
                    }
                    s.invalid = if feed.reset { feed.invalid } else { s.invalid + feed.invalid };
                    let changed = feed.reset
                        || !feed.items.is_empty()
                        || s.conn != ConnState::Connected;
                    alerts = s.store.apply(feed, now.timestamp_millis() as f64 / 1000.0);
                    s.conn = ConnState::Connected;
                    s.last_ok = Some(now);
                    changed
                }
                Err(err) => {
                    delay = (delay * 2).min(shared.timing.max_backoff);
                    let conn = match err {
                        PollError::WrongKey => ConnState::WrongKey,
                        PollError::NotConfigured(why) => ConnState::NotConfigured(why),
                        PollError::Failed(why) => ConnState::Reconnecting(why),
                    };
                    let changed = s.conn != conn;
                    if changed {
                        eprintln!("home-security: {conn:?}");
                    }
                    s.conn = conn;
                    changed
                }
            }
        };
        if !alerts.is_empty() {
            // Most severe first: the sound cooldown lets only the first one of a batch play.
            alerts.sort_by_key(|a| a.item.level as u8);
            for alert in &alerts {
                sink(alert);
            }
            let mut queue = lock(&shared.alerts);
            queue.extend(alerts);
            while queue.len() > MAX_PENDING_ALERTS {
                queue.pop_front();
            }
        }
        if changed {
            (shared.repaint)();
        }
        let guard = lock(&shared.sleep);
        if !shared.stop.load(Ordering::Acquire) && lock(&shared.state).records == records {
            let _ = shared.wake.wait_timeout(guard, delay);
        }
    }
}

fn fetch_image(shared: &Shared, path: &str) -> Result<Thumb, String> {
    let base = parse_base_url(&shared.settings.url)?;
    let key = read_key(&shared.settings.key_file)?;
    let url = join_url(&base, path);
    match http_get(&url, &key, MAX_IMAGE_BYTES, &shared.timing)? {
        (200, body) => decode_thumb(&body),
        (status, _) => Err(format!("HTTP {status}")),
    }
}

fn image_loop(shared: Arc<Shared>) {
    loop {
        let request = {
            let mut images = lock(&shared.images);
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    return;
                }
                if let Some(r) = images.queue.pop_front() {
                    break r;
                }
                images = shared
                    .image_wake
                    .wait(images)
                    .unwrap_or_else(|p| p.into_inner());
            }
        };
        let thumb = fetch_image(&shared, &request.path);
        lock(&shared.images).done.push(ImageResult {
            id: request.id,
            thumb,
        });
        (shared.repaint)();
    }
}

#[cfg(test)]
#[path = "home_security_tests.rs"]
mod tests;
