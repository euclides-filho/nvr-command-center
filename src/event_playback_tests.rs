use super::*;
use crate::config::NvrEnvConfig;
use crate::home_security::parse_feed;
use crate::nvr_api::local_naive_to_epoch_ms;
use crate::playback::PlaybackManager;
use chrono::NaiveDate;
use std::sync::{atomic::AtomicBool, Arc};

const WALL: i64 = 1_798_840_000_000;

fn item(json: serde_json::Value) -> Item {
    let mut value = serde_json::json!({"id": "a", "title": "Pessoa em hall", "channel": 4,
        "type": "person", "epoch": WALL / 1000 - 3600, "pushed": true});
    value.as_object_mut().unwrap().extend(json.as_object().unwrap().clone());
    let body = serde_json::json!({"ok": true, "cursor": "c", "reset": true, "items": [value]});
    parse_feed(body.to_string().as_bytes()).unwrap().items.remove(0)
}

fn local_ms(d: (i32, u32, u32), t: (u32, u32, u32)) -> i64 {
    let date = NaiveDate::from_ymd_opt(d.0, d.1, d.2).unwrap();
    local_naive_to_epoch_ms(date.and_hms_opt(t.0, t.1, t.2).unwrap())
}

fn player() -> PlaybackManager {
    let breaker = crate::auth_gateway::AuthCircuitBreaker::new();
    breaker.trip(); // The workers park without touching the network.
    let gateway = crate::auth_gateway::AuthGateway::start(Arc::clone(&breaker)).unwrap();
    let http = crate::nvr_api::NvrHttpClient::new(breaker);
    let mut cfg = NvrEnvConfig::default();
    cfg.use_cloud_p2p = false;
    PlaybackManager::new(cfg, Arc::new(AtomicBool::new(false)), gateway, http)
}

/// An event `age_s` old at `WALL`, just opened.
fn opened(age_s: i64, t0: Instant) -> EventPlayback {
    let item = item(serde_json::json!({"epoch": WALL / 1000 - age_s}));
    EventPlayback::new(Target::new(&item, 12, WALL).unwrap(), 1, t0)
}

fn report(status: PlaybackStatus, has_frame: bool, error: Option<&str>) -> Report<'_> {
    Report { status, has_frame, error, coverage: None }
}

#[test]
fn a_click_asks_for_the_event_channel_shortly_before_the_first_send() {
    let event = WALL / 1000 - 3600;
    let t = Target::new(&item(serde_json::json!({"updated": event + 1700})), 12, WALL).unwrap();
    assert_eq!((t.channel, t.event_ms, t.start_ms), (4, event * 1000, event * 1000 - 8_000));
    for (kind, lead) in [("bus", 14_000), ("car", 105_000), ("animal", 8_000)] {
        let t = Target::new(&item(serde_json::json!({"type": kind})), 12, WALL).unwrap();
        assert_eq!(t.event_ms - t.start_ms, lead, "{kind}");
    }
}

#[test]
fn playback_starts_just_before_the_event_when_the_server_knows_its_start() {
    let sent = WALL / 1000 - 3600;
    let before = |started: serde_json::Value, kind: &str| {
        let item = item(serde_json::json!({"started": started, "type": kind}));
        let t = Target::new(&item, 12, WALL).unwrap();
        assert_eq!(t.event_ms, sent * 1000, "the notification stays the reference");
        t.event_ms - t.start_ms
    };
    let ago = |s: f64| serde_json::json!(sent as f64 - s);
    assert_eq!(before(ago(31.75), "person"), 36_750, "a late alarm");
    assert_eq!(before(ago(1.5), "person"), 6_500);
    assert_eq!(before(ago(92.5), "car"), 97_500);
    assert_eq!(before(ago(190.0), "person"), 195_000, "someone who stayed");
    assert_eq!(before(ago(240.0), "person"), 245_000);
    assert_eq!(before(ago(-3.0), "person"), 2_000, "clocks a little apart");
    // Tracked too long, or not believable: the usual lead of its kind.
    assert_eq!(before(ago(241.0), "person"), 8_000);
    assert_eq!(before(ago(686.0), "car"), 105_000);
    assert_eq!(before(ago(-60.0), "bus"), 14_000);
    for odd in [serde_json::Value::Null, "x".into(), 0.into(), (-1e300).into(), 1e300.into()] {
        assert_eq!(before(odd, "person"), 8_000);
    }
}

#[test]
fn an_event_that_began_before_midnight_starts_on_the_day_before() {
    let sent = local_ms((2027, 1, 1), (0, 0, 20));
    let item = item(serde_json::json!({
        "epoch": sent / 1000, "started": sent / 1000 - 30}));
    let t = Target::new(&item, 12, sent + 60_000).unwrap();
    assert_eq!(t.start_ms, local_ms((2026, 12, 31), (23, 59, 45)));
    assert_eq!(t.event_ms, sent);
}

#[test]
fn a_gap_over_the_event_start_seeks_to_the_footage_before_the_alert() {
    let sent = WALL / 1000 - 3600;
    let item = item(serde_json::json!({"started": sent - 60}));
    let t0 = Instant::now();
    let mut e = EventPlayback::new(Target::new(&item, 12, WALL).unwrap(), 1, t0);
    let next = sent * 1000 - 20_000;
    let spans = [(next - 7_200_000, next - 100_000), (next, WALL)];
    let seen = Report { coverage: Some(&spans), ..report(PlaybackStatus::Playing, true, None) };
    assert_eq!(e.poll(seen, t0, WALL), Some(Step::Seek(next)));
    assert!(!e.is_warning(), "the alert itself is recorded");
}

#[test]
fn just_after_midnight_the_nvr_is_asked_for_the_day_before_in_local_time() {
    let event = local_ms((2027, 1, 1), (0, 0, 3));
    let item = item(serde_json::json!({"epoch": event as f64 / 1000.0}));
    let t = Target::new(&item, 12, event + 60_000).unwrap();
    assert_eq!(t.start_ms, local_ms((2026, 12, 31), (23, 59, 55)));
    let mut cfg = NvrEnvConfig::default();
    cfg.brand = "dahua".into();
    let start = epoch_ms_to_local_naive(t.start_ms);
    let path = cfg.build_playback_rtsp_path(t.channel, 0, start, start);
    assert!(path.contains("channel=4&"), "{path}");
    assert!(path.contains("starttime=2026_12_31_23_59_55"), "{path}");
    assert_eq!(local_time(t.start_ms, event), "31/12 23:59:55");
    assert_eq!(local_time(event, event), "00:00:03");
}

#[test]
fn an_item_without_a_usable_camera_or_time_only_explains() {
    let refuse = |json| Target::new(&item(json), 12, WALL).unwrap_err();
    assert!(refuse(serde_json::json!({"channel": null})).contains("não tem câmera"));
    assert!(refuse(serde_json::json!({"channel": 13})).contains("canal 13"));
    assert!(refuse(serde_json::json!({"epoch": 0})).contains("horário inválido"));
    assert!(refuse(serde_json::json!({"epoch": 1e300})).contains("horário inválido"));
}

#[test]
fn a_start_is_never_in_the_future_when_the_server_clock_is_ahead() {
    let item = item(serde_json::json!({"epoch": WALL / 1000 + 30}));
    assert_eq!(Target::new(&item, 12, WALL).unwrap().start_ms, WALL - 5_000);
}

#[test]
fn the_latest_click_wins_and_a_manual_seek_is_told_apart() {
    let mut player = player();
    let first = Target::new(&item(serde_json::json!({})), 12, WALL).unwrap();
    let second = Target::new(&item(serde_json::json!({"id": "b", "channel": 2})), 12, WALL).unwrap();
    player.open_single(first.channel, first.start_ms);
    let old = player.session_serial();
    player.open_single(second.channel, second.start_ms + 500);
    assert_eq!(player.primary_channel(), Some(2));
    assert_eq!(player.playhead_epoch_ms(), second.start_ms + 500);
    assert!(player.slot(4).is_none(), "the first one is gone");
    let current = player.session_serial();
    assert_ne!(current, old);
    player.seek(second.start_ms + 60_000, false);
    assert_ne!(player.session_serial(), current);
}

#[test]
fn footage_that_is_not_ready_is_retried_and_then_explained() {
    for (status, error) in [
        (PlaybackStatus::EndOfRecording, None),
        (PlaybackStatus::Error, Some("method DESCRIBE failed: 404 Not Found")),
    ] {
        let t0 = Instant::now();
        let at = |s: f32| t0 + Duration::from_secs_f32(s);
        let mut e = opened(5, t0);
        assert_eq!(e.poll(report(PlaybackStatus::Buffering, false, None), at(0.5), WALL), None);
        assert_eq!(e.phase, Phase::Loading);
        assert_eq!(e.poll(report(status, false, error), at(1.0), WALL), None);
        assert_eq!(e.phase, Phase::Waiting);
        assert_eq!(e.poll(report(status, false, error), at(3.5), WALL), Some(Step::Reopen));
        assert_eq!(e.poll(report(status, false, error), at(4.0), WALL), None, "not every frame");
        e.poll(report(PlaybackStatus::Buffering, false, None), at(5.0), WALL);
        assert_eq!(e.phase, Phase::Waiting, "the message does not flicker");

        let mut ready = opened(5, t0);
        ready.poll(report(status, false, error), at(1.0), WALL);
        ready.poll(report(PlaybackStatus::Playing, true, None), at(5.0), WALL);
        assert_eq!(ready.phase, Phase::Playing);

        assert_eq!(e.poll(report(status, false, error), at(61.5), WALL), None);
        assert_eq!(e.phase, Phase::Failed(Failure::NotReady));
        assert!(e.can_retry() && e.is_warning());
        let mut stuck = opened(5, t0);
        stuck.poll(report(status, false, error), at(1.0), WALL);
        stuck.poll(report(PlaybackStatus::Buffering, false, None), at(61.5), WALL);
        assert_eq!(stuck.phase, Phase::Failed(Failure::NotReady));
    }
}

#[test]
fn every_failure_ends_in_a_reason() {
    use PlaybackStatus::*;
    for (status, error, why) in [
        (EndOfRecording, None, Failure::NoRecording),
        (Error, Some("DESCRIBE failed: 404Not Found"), Failure::NoRecording),
        (Error, Some("Server returned 503 Service Unavailable"), Failure::NoAnswer),
        (Error, Some("Connection timed out"), Failure::NoAnswer),
        (Error, Some("weird"), Failure::Other),
        (Error, None, Failure::Other),
        (AuthError, None, Failure::Refused),
    ] {
        let t0 = Instant::now();
        let mut e = opened(3600, t0);
        assert_eq!(e.poll(report(status, false, error), t0, WALL), None);
        assert_eq!(e.phase, Phase::Failed(why), "{error:?}");
    }
    let t0 = Instant::now();
    let mut e = opened(3600, t0);
    e.poll(report(Buffering, false, None), t0 + Duration::from_secs(19), WALL);
    assert_eq!(e.phase, Phase::Loading);
    e.poll(report(Buffering, false, None), t0 + Duration::from_secs(20), WALL);
    assert_eq!(e.phase, Phase::Failed(Failure::NoAnswer));
    e.poll(report(Playing, true, None), t0 + Duration::from_secs(25), WALL);
    assert_eq!(e.phase, Phase::Playing, "a late answer is still shown");
    e.poll(report(EndOfRecording, true, None), t0 + Duration::from_secs(99), WALL);
    assert_eq!(e.phase, Phase::Ended);
}

#[test]
fn a_gap_in_the_recording_is_said_and_the_clock_follows_the_footage() {
    let t0 = Instant::now();
    let run = |age_s: i64, spans: &[(i64, i64)]| {
        let mut e = opened(age_s, t0);
        let seen = Report { coverage: Some(spans), ..report(PlaybackStatus::Playing, true, None) };
        let step = e.poll(seen, t0, WALL);
        assert!(!e.wants_coverage());
        let warned = e.is_warning();
        (step, warned, e.text())
    };
    let event = WALL - 3_600_000;
    let (day_start, later) = (event - 7_200_000, event + 20_000);

    let (step, warned, text) = run(3600, &[(day_start, event - 30_000), (later, WALL)]);
    assert_eq!(step, Some(Step::Seek(later)));
    assert!(warned && text.contains("não tem gravação") && text.contains(&local_time(later, WALL)));

    let (step, warned, _) = run(3600, &[(day_start, event - 60_000), (event - 2_000, WALL)]);
    assert_eq!((step, warned), (Some(Step::Seek(event - 2_000)), false), "only the lead is missing");

    let (step, warned, _) = run(3600, &[(day_start, event - 5_000), (later, WALL)]);
    assert_eq!((step, warned), (None, true), "starts fine, the event itself is missing");

    let (step, warned, _) = run(3600, &[(day_start, WALL)]);
    assert_eq!((step, warned), (None, false));
    let (step, warned, _) = run(3600, &[(day_start, event - 1_000), (event - 1_000, WALL)]);
    assert_eq!((step, warned), (None, false), "two days that touch at midnight");

    let (step, warned, _) = run(20, &[(day_start, WALL - 60_000)]);
    assert_eq!((step, warned), (None, false), "an index that lags is not a gap");
}
