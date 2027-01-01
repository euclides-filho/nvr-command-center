use super::*;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;

type Handler = dyn Fn(&str, &str) -> Vec<u8> + Send + Sync;

/// A fake HTTP server: `handler(request_target, cookie_header)` returns the raw response.
struct Server {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

fn serve(handler: impl Fn(&str, &str) -> Vec<u8> + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let handler: Arc<Handler> = Arc::new(handler);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let handler = handler.clone();
            let seen = seen.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut target, mut cookie) = (String::new(), String::new());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 2 {
                    if let Some(rest) = line.strip_prefix("GET ") {
                        target = rest.split(' ').next().unwrap_or("").to_string();
                    }
                    if let Some(rest) = line.strip_prefix("Cookie: ") {
                        cookie = rest.trim().to_string();
                    }
                    line.clear();
                }
                lock(&seen).push(target.clone());
                let _ = stream.write_all(&handler(&target, &cookie));
            });
        }
    });
    Server { url, requests }
}

fn ok(body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn item(id: &str, epoch: f64) -> serde_json::Value {
    serde_json::json!({"id": id, "epoch": epoch, "updated": epoch, "level": "red", "ring": 1,
        "type": "person", "camera": "quintal", "channel": 3, "title": "Pessoa no quintal",
        "message": "", "pushed": true, "repeats": 0, "cleared": false, "image": ""})
}

fn feed(cursor: &str, reset: bool, items: Vec<serde_json::Value>) -> Vec<u8> {
    serde_json::json!({"ok": true, "cursor": cursor, "reset": reset, "items": items})
        .to_string()
        .into_bytes()
}

fn parsed(cursor: &str, reset: bool, items: Vec<serde_json::Value>) -> Feed {
    parse_feed(&feed(cursor, reset, items)).unwrap()
}

fn now() -> f64 {
    chrono::Local::now().timestamp_millis() as f64 / 1000.0
}

fn key_file(name: &str, value: &str) -> String {
    let path = std::env::temp_dir().join(format!("nvr_hs_{}_{name}", std::process::id()));
    std::fs::write(&path, value).unwrap();
    path.to_string_lossy().into_owned()
}

fn fast() -> Timing {
    Timing {
        poll: Duration::from_millis(20),
        max_backoff: Duration::from_millis(60),
        connect_timeout: Duration::from_millis(500),
        request_timeout: Duration::from_millis(500),
    }
}

fn client(url: &str, key: String) -> (Client, mpsc::Receiver<(String, bool)>) {
    let (tx, rx) = mpsc::channel();
    let client = Client::start(
        Settings { url: url.to_string(), key_file: key },
        fast(),
        Box::new(move |a| {
            let _ = tx.send((a.item.id.clone(), a.repeat_only));
        }),
        Box::new(|| {}),
    );
    (client, rx)
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn get(server: &Server, max: usize) -> Result<(u16, Vec<u8>), String> {
    http_get(&Url::parse(&server.url).unwrap(), "k", max, &fast())
}

#[test]
fn parses_items_and_keeps_the_count_of_bad_ones() {
    let mut odd = item("b", 2.0);
    odd["level"] = "purple".into();
    odd["type"] = "dragon".into();
    odd["channel"] = serde_json::Value::Null;
    odd["ring"] = serde_json::Value::Null;
    let mut zero = item("c", 3.0);
    zero["channel"] = 0.into();
    let f = parsed("c1", true, vec![item("a", 1.0), odd, zero,
        serde_json::json!({"id": "", "epoch": 1}),
        serde_json::json!({"id": "x"}),
        serde_json::json!("nonsense")]);
    assert_eq!((f.items.len(), f.invalid), (3, 3));
    assert_eq!(f.items[0].channel, Some(3));
    assert_eq!((f.items[1].level, f.items[1].kind, f.items[1].channel, f.items[1].ring),
        (Level::Blue, Kind::Other, None, None));
    assert_eq!(f.items[2].channel, None);
}

#[test]
fn picture_paths_outside_the_feed_are_dropped() {
    for bad in ["http://evil/x", "//evil/x", "/api/v1/other", "/api/v1/notifications/image/../x",
        "/api/v1/notifications/image/a b", "/api/v1/notifications/image/a\r\nX: y"] {
        let mut v = item("a", 1.0);
        v["image"] = bad.into();
        assert_eq!(parsed("c", true, vec![v]).items[0].image, "", "{bad}");
    }
    let mut v = item("a", 1.0);
    v["image"] = "/api/v1/notifications/image/a".into();
    assert!(!parsed("c", true, vec![v]).items[0].image.is_empty());
}

#[test]
fn invalid_feeds_are_errors() {
    for body in ["", "<html>", "{\"ok\":true", "[]", "{\"ok\":false,\"cursor\":\"\",\"reset\":true,\"items\":[]}"] {
        assert!(parse_feed(body.as_bytes()).is_err(), "{body}");
    }
}

#[test]
fn first_load_records_and_old_items_are_silent() {
    let t = now();
    let mut store = Store::default();
    // First answer of the session is backlog even if the server says reset=false.
    assert!(store.apply(parsed("c1", false, vec![item("a", t)]), t).is_empty());
    let mut record = item("r", t);
    record["pushed"] = false.into();
    let mut cleared = item("cl", t);
    cleared["cleared"] = true.into();
    let old = item("old", t - FRESH_SECS - 1.0);
    assert!(store.apply(parsed("c3", false, vec![record, cleared, old]), t).is_empty());
    let alerts = store.apply(parsed("c4", false, vec![item("new", t)]), t);
    assert_eq!(alerts.len(), 1);
    assert!(!alerts[0].repeat_only);
    // A record that later reaches the phone is new to the phone.
    let alerts = store.apply(parsed("c5", false, vec![item("r", t)]), t);
    assert_eq!(alerts.len(), 1);
}

fn ids(alerts: &[Alert]) -> Vec<(&str, bool)> {
    alerts.iter().map(|a| (a.item.id.as_str(), a.repeat_only)).collect()
}

#[test]
fn a_reset_alerts_for_fresh_unknown_items_once() {
    let t = now();
    let mut store = Store::default();
    let at = |id: &str, epoch: f64| {
        let mut v = item(id, epoch);
        v["title"] = format!("Pessoa {epoch}").into();
        v
    };
    let known = at("known", t - 2.0);
    assert!(store.apply(parsed("c1", true, vec![known.clone()]), t).is_empty());
    // Console restart: one push happened meanwhile, one old item was never listed.
    let reset = vec![at("old", t - FRESH_SECS - 5.0), known.clone(), at("missed", t - 3.0)];
    let alerts = store.apply(parsed("c2", true, reset.clone()), t);
    assert_eq!(ids(&alerts), vec![("missed", false)]);
    // Neither the same reset again nor an update repeats it.
    assert!(store.apply(parsed("c3", true, reset), t).is_empty());
    assert!(store.apply(parsed("c4", false, vec![at("missed", t - 3.0)]), t).is_empty());
    // The same notification under another id is not new.
    assert!(store.apply(parsed("c5", true, vec![at("renamed", t - 3.0)]), t).is_empty());
    // Toggling records drops the cursor; the refetch still reports what is new.
    store.drop_cursor();
    let mut record = at("record", t - 1.0);
    record["pushed"] = false.into();
    let alerts = store.apply(parsed("c6", true, vec![known.clone(), record, at("during", t)]), t);
    assert_eq!(ids(&alerts), vec![("during", false)]);
    // A ring 1 repeat that happened during a restart sounds; it does not sound twice.
    let mut repeated = known;
    repeated["repeats"] = 1.into();
    repeated["updated"] = t.into();
    let alerts = store.apply(parsed("c7", true, vec![repeated.clone()]), t);
    assert_eq!(ids(&alerts), vec![("known", true)]);
    assert!(store.apply(parsed("c8", true, vec![repeated]), t).is_empty());
}

#[test]
fn seen_survives_a_reset_and_a_new_id() {
    let t = now();
    let mut store = Store::default();
    store.apply(parsed("c1", true, vec![item("a", t)]), t);
    let mut seen = Seen::default();
    seen.mark(&store.items[0]);
    store.apply(parsed("c2", true, vec![item("a", t)]), t);
    assert!(!seen.is_unseen_red(&store.items[0]));
    store.apply(parsed("c3", true, vec![item("other-id", t)]), t);
    assert!(!seen.is_unseen_red(&store.items[0]));
}

#[test]
fn memory_of_alerted_items_is_bounded() {
    let mut known = Known::default();
    let items = parsed(
        "c",
        true,
        (0..MAX_KNOWN + 50).map(|i| item(&format!("i{i}"), i as f64)).collect(),
    )
    .items;
    for i in &items {
        known.remember(i, false);
    }
    assert_eq!(known.repeats.len(), MAX_KNOWN);
    assert_eq!(known.prints.len(), MAX_KNOWN);
    assert_eq!(known.remember(&items[MAX_KNOWN], false), Some(0));
    assert_eq!(known.remember(&items[0], false), None);
}

#[test]
fn freshness_follows_the_server_clock() {
    // The server is an hour behind this machine, then an hour ahead of it.
    for skew in [-3600.0, 3600.0] {
        let local = now();
        let server = local + skew;
        let with_now = |cursor: &str, items: Vec<serde_json::Value>| {
            let mut f = parsed(cursor, false, items);
            f.now = Some(server);
            f
        };
        let mut store = Store::default();
        store.apply(with_now("c1", vec![]), local);
        let alerts = store.apply(with_now("c2", vec![item("new", server - 2.0)]), local);
        assert_eq!(ids(&alerts), vec![("new", false)], "skew {skew}");
        let old = item("old", server - FRESH_SECS - 1.0);
        assert!(store.apply(with_now("c3", vec![old]), local).is_empty());
        let mut repeat = item("new", server - 2.0);
        repeat["repeats"] = 1.into();
        repeat["updated"] = (server - 1.0).into();
        let alerts = store.apply(with_now("c4", vec![repeat]), local);
        assert_eq!(ids(&alerts), vec![("new", true)]);
    }
    // No "now", or junk in it: the local clock, and the answer is still accepted.
    let t = now();
    for extra in [serde_json::Value::Null, "soon".into()] {
        let body = serde_json::json!({"ok": true, "cursor": "c", "reset": false,
            "items": [item("x", t)], "now": extra});
        let feed = parse_feed(body.to_string().as_bytes()).unwrap();
        assert_eq!(feed.now, None);
        let mut store = Store::default();
        store.apply(parsed("c0", false, vec![]), t);
        assert_eq!(store.apply(feed, t).len(), 1);
    }
}

#[test]
fn upsert_repeat_and_clear_change_one_row() {
    let t = now();
    let mut store = Store::default();
    store.apply(parsed("c1", true, vec![item("a", t - 5.0), item("b", t - 1.0)]), t);
    assert_eq!(store.items[0].id, "b", "newest first");
    let mut repeat = item("a", t - 5.0);
    repeat["repeats"] = 1.into();
    repeat["updated"] = t.into();
    let alerts = store.apply(parsed("c2", false, vec![repeat.clone()]), t);
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0].repeat_only);
    assert_eq!(store.items.len(), 2);
    // The same repeat count again is a plain update.
    assert!(store.apply(parsed("c3", false, vec![repeat.clone()]), t).is_empty());
    let mut yellow = item("y", t);
    yellow["ring"] = 2.into();
    store.apply(parsed("c4", false, vec![yellow.clone()]), t);
    yellow["repeats"] = 1.into();
    assert!(store.apply(parsed("c5", false, vec![yellow]), t).is_empty(), "only ring 1 repeats");
    repeat["cleared"] = true.into();
    assert!(store.apply(parsed("c6", false, vec![repeat]), t).is_empty());
    assert!(store.items.iter().find(|i| i.id == "a").unwrap().cleared);
    assert_eq!(store.items.len(), 3);
    store.apply(parsed("c7", true, vec![item("z", t)]), t);
    assert_eq!(store.items.len(), 1, "reset replaces the list");
    assert_eq!(store.cursor(), Some("c7"));
}

#[test]
fn list_is_bounded() {
    let mut store = Store::default();
    let items = (0..MAX_ITEMS + 20).map(|i| item(&format!("i{i}"), i as f64)).collect();
    store.apply(parsed("c", true, items), now());
    assert_eq!(store.items.len(), MAX_ITEMS);
    assert_eq!(store.items[0].epoch, (MAX_ITEMS + 19) as f64);
}

#[test]
fn seen_marks() {
    let mut store = Store::default();
    store.apply(parsed("c", true, vec![item("a", 10.0), item("b", 20.0)]), now());
    let mut seen = Seen::default();
    seen.mark(&store.items[1]);
    assert!(!seen.is_unseen_red(&store.items[1]) && seen.is_unseen_red(&store.items[0]));
    seen.mark_all(&store.items);
    assert_eq!(seen.up_to, 20.0);
    assert!(!seen.is_unseen_red(&store.items[0]));
    let later = parsed("c", false, vec![item("n", 30.0)]).items.remove(0);
    assert!(seen.is_unseen_red(&later));
}

#[test]
fn base_url_rules() {
    assert!(parse_base_url("http://127.0.0.1:8099").is_ok());
    assert!(parse_base_url("https://host").unwrap_err().contains("https não é suportado"));
    for bad in ["", "host:80", "ftp://h", "http://user:pw@h", "not a url"] {
        assert!(parse_base_url(bad).is_err(), "{bad}");
    }
    let joined = join_url(&Url::parse("http://h:1/base/").unwrap(), "/api/v1/notifications");
    assert_eq!(joined.as_str(), "http://h:1/base/api/v1/notifications");
}

#[test]
fn key_file_is_checked_and_never_echoed() {
    assert_eq!(read_key(&key_file("good", "  abc123\n")).unwrap().as_str(), "abc123");
    for (name, value) in [("empty", "\n"), ("inject", "abc\r\nHost: x"), ("semi", "a;b")] {
        let err = read_key(&key_file(name, value)).unwrap_err();
        assert!(!err.contains("abc"), "{err}");
    }
    assert!(read_key(&key_file("huge", &"a".repeat(5000))).is_err());
    assert!(read_key("/nonexistent/key").is_err());
}

#[test]
fn http_reads_length_chunked_and_close_delimited_bodies() {
    let s = serve(|_, _| ok(b"hello"));
    assert_eq!(get(&s, 100).unwrap(), (200, b"hello".to_vec()));
    let s = serve(|_, _| {
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhel\r\n2\r\nlo\r\n0\r\n\r\n".to_vec()
    });
    assert_eq!(get(&s, 100).unwrap().1, b"hello");
    let s = serve(|_, _| b"HTTP/1.0 200 OK\r\n\r\nhello".to_vec());
    assert_eq!(get(&s, 100).unwrap().1, b"hello");
}

#[test]
fn http_refuses_truncated_oversized_and_garbage() {
    let cases: [&[u8]; 7] = [
        b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort",
        b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffff\r\n",
        b"HTTP/1.0 200 OK\r\n\r\nmore than ten bytes of body",
        b"nonsense\r\n\r\n",
        b"",
    ];
    for raw in cases {
        let s = serve(move |_, _| raw.to_vec());
        assert!(get(&s, 10).is_err(), "{}", String::from_utf8_lossy(raw));
    }
    let s = serve(|_, _| vec![b'x'; MAX_HEADER_BYTES * 3]);
    assert!(get(&s, 10).is_err());
}

#[test]
fn a_silent_server_times_out() {
    let s = serve(|_, _| {
        std::thread::sleep(Duration::from_secs(3));
        Vec::new()
    });
    let started = Instant::now();
    assert!(get(&s, 10).unwrap_err().contains("tempo esgotado"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn client_follows_the_cursor_and_alerts_only_for_new_items() {
    let t = now();
    let calls = AtomicUsize::new(0);
    let s = serve(move |target, cookie| {
        if cookie != "rv=sekret" {
            return b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec();
        }
        if !target.contains("cursor=") {
            return ok(&feed("c 1", true, vec![item("backlog", t)]));
        }
        match calls.fetch_add(1, Ordering::SeqCst) {
            0 => ok(&feed("c2", false, vec![item("fresh", t)])),
            _ => ok(&feed("c2", false, vec![])),
        }
    });
    let (c, rx) = client(&s.url, key_file("ok", "sekret\n"));
    let alert = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(alert, ("fresh".to_string(), false));
    wait_for("a few more polls", || lock(&s.requests).len() >= 5);
    assert!(rx.try_recv().is_err());
    let snap = c.snapshot();
    assert_eq!(snap.conn, ConnState::Connected);
    assert_eq!(snap.items.len(), 2);
    assert_eq!(c.drain_alerts().len(), 1);
    let requests = lock(&s.requests).clone();
    assert_eq!(requests[0], "/api/v1/notifications?records=0&limit=200");
    assert_eq!(requests[1], "/api/v1/notifications?cursor=c+1&records=0&limit=200");

    // Records on: the cursor is dropped and the refetch brings nothing new to the phone.
    c.set_records(true);
    wait_for("records request", || {
        lock(&s.requests).iter().any(|r| r == "/api/v1/notifications?records=1&limit=200")
    });
    wait_for("list replaced", || c.snapshot().items.len() == 1);
    assert!(rx.try_recv().is_err());
    c.stop_and_join();
    let after = lock(&s.requests).len();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(lock(&s.requests).len(), after, "stopped client keeps polling");
}

#[test]
fn client_reports_wrong_key_errors_and_recovers() {
    let mode = Arc::new(AtomicUsize::new(0));
    let m = mode.clone();
    let s = serve(move |_, _| match m.load(Ordering::SeqCst) {
        0 => b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n".to_vec(),
        1 => b"HTTP/1.1 500 Boom\r\nContent-Length: 0\r\n\r\n".to_vec(),
        2 => ok(b"{broken"),
        _ => ok(&feed("c", true, vec![])),
    });
    let (c, _rx) = client(&s.url, key_file("wk", "nope"));
    wait_for("wrong key", || c.snapshot().conn == ConnState::WrongKey);
    mode.store(1, Ordering::SeqCst);
    wait_for("HTTP 500", || {
        matches!(&c.snapshot().conn, ConnState::Reconnecting(w) if w.contains("500"))
    });
    mode.store(2, Ordering::SeqCst);
    wait_for("invalid", || {
        matches!(&c.snapshot().conn, ConnState::Reconnecting(w) if w.contains("inválida"))
    });
    mode.store(3, Ordering::SeqCst);
    wait_for("recovery", || c.snapshot().conn == ConnState::Connected);
}

#[test]
fn client_states_when_it_cannot_even_try() {
    for (url, key, needle) in [
        ("https://127.0.0.1:1", key_file("h", "k"), "https"),
        ("http://127.0.0.1:1", String::new(), "arquivo da chave"),
        ("http://127.0.0.1:1", "/nonexistent-dir/key".to_string(), "não encontrado"),
    ] {
        let (c, _rx) = client(url, key);
        wait_for(needle, || {
            matches!(&c.snapshot().conn, ConnState::NotConfigured(w) if w.contains(needle))
        });
    }
    let (c, _rx) = client("http://127.0.0.1:1", key_file("d", "k"));
    wait_for("refused", || matches!(c.snapshot().conn, ConnState::Reconnecting(_)));
}

#[test]
fn dropping_a_client_does_not_wait_for_a_hung_request() {
    let s = serve(|_, _| {
        std::thread::sleep(Duration::from_secs(2));
        Vec::new()
    });
    let (c, _rx) = client(&s.url, key_file("hang", "k"));
    wait_for("request", || !lock(&s.requests).is_empty());
    let started = Instant::now();
    drop(c);
    assert!(started.elapsed() < Duration::from_millis(100));
}

fn encoded(format: image::ImageFormat, w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(w, h).write_to(&mut out, format).unwrap();
    out.into_inner()
}

#[test]
fn pictures_are_fetched_decoded_and_bounded() {
    let jpeg = encoded(image::ImageFormat::Jpeg, 1280, 720);
    let thumb = decode_thumb(&jpeg).unwrap();
    assert_eq!((thumb.width, thumb.height), (192, 108));
    assert_eq!(thumb.rgba.len(), 192 * 108 * 4);
    assert!(decode_thumb(b"not an image").is_err());
    assert!(decode_thumb(&jpeg[..40]).is_err());
    assert!(decode_thumb(&encoded(image::ImageFormat::Png, 9000, 2)).is_err());

    let s = serve(move |target, _| match target {
        "/api/v1/notifications/image/good" => ok(&jpeg),
        t if t.contains("image/") => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
        _ => ok(&feed("c", true, vec![])),
    });
    let (c, _rx) = client(&s.url, key_file("img", "k"));
    c.request_image("good", "/api/v1/notifications/image/good");
    c.request_image("gone", "/api/v1/notifications/image/gone");
    let mut results = Vec::new();
    wait_for("two results", || {
        results.extend(c.drain_images());
        results.len() == 2
    });
    for r in results {
        assert_eq!(r.thumb.is_ok(), r.id == "good", "{}", r.id);
    }
}
