use crate::config::{expand_tilde, AlertConfig, NvrEnvConfig};
use crate::nvr_api::{classify_event_token, NvrEventKind, NvrHttpClient};
use chrono::Local;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt};
use tokio::time;

const MAX_PENDING_ALERTS: usize = 256;
const MAX_MULTIPART_LINE_BYTES: usize = 64 * 1024;
const MAX_MULTIPART_PART_BYTES: usize = 256 * 1024;
const HEARTBEAT_INTERVAL_SECS: u64 = 5;
const STREAM_IDLE_TIMEOUT_SECS: u64 = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlertStreamStatus {
    Disabled,
    Unconfigured,
    Connecting,
    Connected,
    Reconnecting(String),
    AuthError,
    Unsupported(String),
}

impl AlertStreamStatus {
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Disabled => "Off",
            Self::Unconfigured => "Idle",
            Self::Connecting => "Connecting",
            Self::Connected => "Live",
            Self::Reconnecting(_) => "Reconnecting",
            Self::AuthError => "Auth 401",
            Self::Unsupported(_) => "Unsupported",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AlertSoundCategory {
    LineCrossing,
    Intrusion,
    Human,
    Vehicle,
    Alarm,
    Motion,
}

impl AlertSoundCategory {
    pub const ALL: [Self; 6] = [
        Self::LineCrossing,
        Self::Intrusion,
        Self::Human,
        Self::Vehicle,
        Self::Alarm,
        Self::Motion,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LineCrossing => "Line Crossing",
            Self::Intrusion => "Intrusion / Region",
            Self::Human => "Person / Face",
            Self::Vehicle => "Vehicle",
            Self::Alarm => "Local Alarm",
            Self::Motion => "Motion",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::LineCrossing => "line_crossing",
            Self::Intrusion => "intrusion",
            Self::Human => "human",
            Self::Vehicle => "vehicle",
            Self::Alarm => "alarm",
            Self::Motion => "motion",
        }
    }

    pub fn config_path(self, cfg: &AlertConfig) -> &str {
        match self {
            Self::LineCrossing => &cfg.sound_line_crossing,
            Self::Intrusion => &cfg.sound_intrusion,
            Self::Human => &cfg.sound_human,
            Self::Vehicle => &cfg.sound_vehicle,
            Self::Alarm => &cfg.sound_alarm,
            Self::Motion => &cfg.sound_motion,
        }
    }

    pub fn config_path_mut(self, cfg: &mut AlertConfig) -> &mut String {
        match self {
            Self::LineCrossing => &mut cfg.sound_line_crossing,
            Self::Intrusion => &mut cfg.sound_intrusion,
            Self::Human => &mut cfg.sound_human,
            Self::Vehicle => &mut cfg.sound_vehicle,
            Self::Alarm => &mut cfg.sound_alarm,
            Self::Motion => &mut cfg.sound_motion,
        }
    }

    /// Resolves the custom audio file path for this category:
    /// 1) Category-specific custom path if non-empty
    /// 2) Global default `sound_file_path` if non-empty
    /// 3) `None` (caller plays this category's distinct built-in WAV chime)
    pub fn resolve_custom_path<'a>(self, cfg: &'a AlertConfig) -> Option<&'a str> {
        let specific = self.config_path(cfg).trim();
        if !specific.is_empty() {
            return Some(specific);
        }
        let fallback = cfg.sound_file_path.trim();
        if !fallback.is_empty() {
            return Some(fallback);
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPickerTarget {
    DefaultFallback,
    Category(AlertSoundCategory),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAlertEvent {
    pub id: u64,
    pub timestamp_ms: i64,
    pub channel: usize,
    pub code: String,
    pub kind: NvrEventKind,
    pub rule_name: Option<String>,
    pub object_type: Option<String>,
    pub action: String,
}

fn is_vehicle_object_token(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.contains("vehicle")
        || lower.contains("car")
        || lower.contains("truck")
        || lower.contains("bus")
        || lower.contains("van")
        || lower.contains("motor")
        || lower.contains("bicycle")
        || lower.contains("nonmotor")
}

fn is_human_object_token(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.contains("human")
        || lower.contains("person")
        || lower.contains("pedestrian")
        || lower.contains("people")
        || lower.contains("face")
}

impl LiveAlertEvent {
    pub fn friendly_type(&self) -> String {
        let lower = self.code.to_ascii_lowercase();
        let obj = self.object_type.as_deref().unwrap_or("");
        if lower.contains("crosslinedetection") || lower.contains("linedetection") || lower.contains("tripwire") {
            "Line Crossing".to_string()
        } else if lower.contains("crossregiondetection") || lower.contains("fielddetection") || lower.contains("intrusion") {
            if is_vehicle_object_token(obj) {
                "Vehicle Intrusion".to_string()
            } else if is_human_object_token(obj) {
                "Person Intrusion".to_string()
            } else {
                "Intrusion".to_string()
            }
        } else if lower.contains("facecompare") || lower.contains("facerecognition") || lower.contains("facedetection") {
            "Face Detection".to_string()
        } else if lower.contains("smartmotionhuman") {
            "Human Detected".to_string()
        } else if lower.contains("smartmotionvehicle") {
            "Vehicle Detected".to_string()
        } else if lower.contains("videomotion") || lower == "vmd" {
            "Motion".to_string()
        } else if lower.contains("alarmlocal") || lower == "io" {
            "Local Alarm".to_string()
        } else if lower.contains("videoloss") {
            "Video Loss".to_string()
        } else if lower.contains("audioanomaly") {
            "Audio Anomaly".to_string()
        } else if !self.code.is_empty() {
            self.code.clone()
        } else {
            match self.kind {
                NvrEventKind::Intrusion => "Perimeter / IVS".to_string(),
                NvrEventKind::Human => "Human".to_string(),
                NvrEventKind::Vehicle => "Vehicle".to_string(),
                NvrEventKind::Alarm => "Alarm".to_string(),
                NvrEventKind::Motion => "Motion".to_string(),
                NvrEventKind::Continuous => "Event".to_string(),
            }
        }
    }

    pub fn summary_badge(&self) -> String {
        let mut parts = vec![self.friendly_type()];
        if let Some(ref rule) = self.rule_name {
            if !rule.trim().is_empty() {
                parts.push(rule.trim().to_string());
            }
        }
        if let Some(ref obj) = self.object_type {
            let obj_clean = obj.trim();
            if !obj_clean.is_empty() && !obj_clean.eq_ignore_ascii_case("unknown") {
                parts.push(obj_clean.to_string());
            }
        }
        parts.join(" · ")
    }

    /// Classifies this live alert into its audio category so each event type
    /// can play a distinct custom sound or distinct built-in chime.
    /// When an area intrusion (`CrossRegionDetection`) identifies a Vehicle or Person/Human,
    /// it routes to `Vehicle` or `Human` instead of generic `Intrusion`.
    pub fn sound_category(&self) -> AlertSoundCategory {
        let lower = self.code.to_ascii_lowercase();
        if lower.contains("crossline") || lower.contains("linedetection") || lower.contains("tripwire") {
            return AlertSoundCategory::LineCrossing;
        }
        let obj = self.object_type.as_deref().unwrap_or("");
        if matches!(self.kind, NvrEventKind::Vehicle)
            || lower.contains("vehicle")
            || lower.contains("trafficjunction")
            || lower.contains("plate")
            || is_vehicle_object_token(obj)
        {
            return AlertSoundCategory::Vehicle;
        }
        if matches!(self.kind, NvrEventKind::Human)
            || lower.contains("human")
            || lower.contains("face")
            || is_human_object_token(obj)
        {
            return AlertSoundCategory::Human;
        }
        if lower.contains("crossregion")
            || lower.contains("fielddetection")
            || lower.contains("intrusion")
            || lower.contains("wander")
        {
            return AlertSoundCategory::Intrusion;
        }
        if matches!(self.kind, NvrEventKind::Alarm)
            || lower.contains("alarm")
            || lower.contains("videoloss")
            || lower.contains("videoblind")
            || lower.contains("audioanomaly")
        {
            return AlertSoundCategory::Alarm;
        }
        AlertSoundCategory::Motion
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRawAlert {
    pub channel: usize,
    pub code: String,
    pub kind: NvrEventKind,
    pub rule_name: Option<String>,
    pub object_type: Option<String>,
    pub action: String,
}

/// Decides whether an incoming alert event matches the user's `AlertConfig` filters.
pub fn should_trigger_alert(cfg: &AlertConfig, kind: NvrEventKind, code: &str) -> bool {
    if !cfg.enabled {
        return false;
    }
    let lower = code.to_ascii_lowercase();
    let is_ivs = matches!(kind, NvrEventKind::Intrusion)
        || lower.contains("crossline")
        || lower.contains("crossregion")
        || lower.contains("linedetection")
        || lower.contains("fielddetection")
        || lower.contains("tripwire")
        || lower.contains("intrusion")
        || lower.contains("wander");
    if is_ivs {
        return cfg.filter_ivs;
    }

    let is_human_or_vehicle = matches!(kind, NvrEventKind::Human | NvrEventKind::Vehicle)
        || lower.contains("face")
        || lower.contains("human")
        || lower.contains("vehicle")
        || lower.contains("plate");
    if is_human_or_vehicle {
        return cfg.filter_human_vehicle;
    }

    let is_alarm = matches!(kind, NvrEventKind::Alarm)
        || lower.contains("alarm")
        || lower.contains("videoloss")
        || lower.contains("videoblind")
        || lower.contains("audioanomaly");
    if is_alarm {
        return cfg.filter_alarm;
    }

    cfg.filter_motion
}

/// Parses a single Dahua `eventManager.cgi` multipart body chunk.
/// Returns `None` for heartbeats, `action=Stop` events, or unparseable fragments.
pub fn parse_dahua_event_chunk(payload: &str) -> Option<ParsedRawAlert> {
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("heartbeat") {
        return None;
    }

    // Format: Code=CrossLineDetection;action=Start;index=0;data={...}
    let mut code = String::new();
    let mut action = String::new();
    let mut index: Option<usize> = None;
    let mut data_json: Option<&str> = None;

    if let Some(pos) = trimmed.find(";data=") {
        let header_part = &trimmed[..pos];
        data_json = Some(trimmed[pos + 6..].trim());
        for pair in header_part.split(';') {
            if let Some((k, v)) = pair.split_once('=') {
                match k.trim() {
                    "Code" => code = v.trim().to_string(),
                    "action" => action = v.trim().to_string(),
                    "index" => index = v.trim().parse::<usize>().ok(),
                    _ => {}
                }
            }
        }
    } else {
        for pair in trimmed.split(';') {
            if let Some((k, v)) = pair.split_once('=') {
                match k.trim() {
                    "Code" => code = v.trim().to_string(),
                    "action" => action = v.trim().to_string(),
                    "index" => index = v.trim().parse::<usize>().ok(),
                    _ => {}
                }
            }
        }
    }

    if code.is_empty() {
        return None;
    }
    // Only trigger on Start / Pulse (skip Stop so we don't fire twice per crossing)
    if !action.is_empty()
        && !action.eq_ignore_ascii_case("start")
        && !action.eq_ignore_ascii_case("pulse")
    {
        return None;
    }

    let mut rule_name: Option<String> = None;
    let mut object_type: Option<String> = None;

    if let Some(raw_json) = data_json {
        if let Ok(val) = serde_json::from_str::<Value>(raw_json) {
            rule_name = val
                .get("Name")
                .or_else(|| val.get("RuleName"))
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            object_type = val
                .get("Object")
                .and_then(|o| o.get("ObjectType").or_else(|| o.get("Type")))
                .and_then(|v| v.as_str())
                .or_else(|| {
                    val.get("Objects")
                        .and_then(|arr| arr.as_array())
                        .and_then(|arr| arr.first())
                        .and_then(|o| o.get("ObjectType").or_else(|| o.get("Type")))
                        .and_then(|v| v.as_str())
                })
                .or_else(|| val.get("ObjectType").and_then(|v| v.as_str()))
                .or_else(|| {
                    val.get("SmartMotion")
                        .and_then(|s| s.get("ObjectType"))
                        .and_then(|v| v.as_str())
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
        }
    }

    let kind = classify_event_token(&code).unwrap_or(NvrEventKind::Motion);
    // Dahua eventManager index is 0-based; camera channels in UI are 1-based.
    let channel = index.map(|i| i.saturating_add(1)).unwrap_or(1);

    Some(ParsedRawAlert {
        channel,
        code,
        kind,
        rule_name,
        object_type,
        action: if action.is_empty() {
            "Start".to_string()
        } else {
            action
        },
    })
}

/// Parses a single Hikvision ISAPI `/ISAPI/Event/notification/alertStream` XML chunk.
pub fn parse_hikvision_alert_xml(xml: &str) -> Option<ParsedRawAlert> {
    if !xml.contains("EventNotificationAlert") {
        return None;
    }
    let event_type = extract_xml_tag(xml, "eventType")?;
    let event_state = extract_xml_tag(xml, "eventState").unwrap_or_default();
    if !event_state.is_empty() && !event_state.eq_ignore_ascii_case("active") {
        return None;
    }
    if event_type.eq_ignore_ascii_case("videoloss") && event_state.eq_ignore_ascii_case("inactive") {
        return None;
    }
    let channel = extract_xml_tag(xml, "dynChannelID")
        .or_else(|| extract_xml_tag(xml, "channelID"))
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&c| c > 0)
        .unwrap_or(1);
    let rule_name = extract_xml_tag(xml, "eventDescription").filter(|s| !s.is_empty());
    let kind = classify_event_token(&event_type).unwrap_or(NvrEventKind::Motion);

    Some(ParsedRawAlert {
        channel,
        code: event_type,
        kind,
        rule_name,
        object_type: None,
        action: "Start".to_string(),
    })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)?;
    Some(xml[start..start + end].trim().to_string())
}

#[derive(Clone)]
struct ListenerTarget {
    env_cfg: NvrEnvConfig,
    enabled: bool,
    generation: u64,
}

/// Shared background alert dispatcher so audio playback and Linux desktop notifications
/// fire immediately from the background NVR event thread — even when the GUI window is
/// minimized or occluded by another app (e.g. under Wayland frame-throttling).
struct AlertDispatcher {
    alert_cfg: Mutex<AlertConfig>,
    camera_names: Mutex<BTreeMap<usize, String>>,
    muted: AtomicBool,
    audio: Mutex<AlertAudioPlayer>,
    sound_gate: Mutex<SoundGate>,
    pending: Mutex<VecDeque<LiveAlertEvent>>,
    next_event_id: AtomicU64,
    egui_ctx: Option<eframe::egui::Context>,
    /// Disabled in unit tests so tests never spawn audio or notify-send.
    side_effects_enabled: bool,
}

impl AlertDispatcher {
    fn new(
        alert_cfg: AlertConfig,
        camera_names: BTreeMap<usize, String>,
        egui_ctx: Option<eframe::egui::Context>,
        side_effects_enabled: bool,
    ) -> Self {
        Self {
            alert_cfg: Mutex::new(alert_cfg),
            camera_names: Mutex::new(camera_names),
            muted: AtomicBool::new(false),
            audio: Mutex::new(AlertAudioPlayer::new()),
            sound_gate: Mutex::new(SoundGate::default()),
            pending: Mutex::new(VecDeque::with_capacity(64)),
            next_event_id: AtomicU64::new(1),
            egui_ctx,
            side_effects_enabled,
        }
    }

    fn camera_display_name(&self, ch: usize) -> String {
        if let Ok(map) = self.camera_names.lock() {
            if let Some(name) = map.get(&ch) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_string();
                }
            }
        }
        format!("Cam {}", ch)
    }

    /// Processes an incoming parsed NVR event on the background thread:
    /// 1) Applies `AlertConfig` filters
    /// 2) Fires desktop notification & per-event audio immediately (even when minimized/occluded)
    /// 3) Enqueues `LiveAlertEvent` for the UI (Alert History, tile highlight, toast) and wakes egui
    fn handle_parsed_alert(&self, raw: ParsedRawAlert) {
        let cfg = match self.alert_cfg.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        if !should_trigger_alert(&cfg, raw.kind, &raw.code) {
            return;
        }

        let ev = LiveAlertEvent {
            id: self.next_event_id.fetch_add(1, Ordering::Relaxed),
            timestamp_ms: Local::now().timestamp_millis(),
            channel: raw.channel,
            code: raw.code,
            kind: raw.kind,
            rule_name: raw.rule_name,
            object_type: raw.object_type,
            action: raw.action,
        };

        if self.side_effects_enabled {
            self.fire_background_side_effects(&cfg, &ev, false);
        }

        if let Ok(mut q) = self.pending.lock() {
            while q.len() >= MAX_PENDING_ALERTS {
                q.pop_front();
            }
            q.push_back(ev);
        }

        if let Some(ref ctx) = self.egui_ctx {
            ctx.request_repaint();
        }
    }

    fn fire_background_side_effects(
        &self,
        cfg: &AlertConfig,
        ev: &LiveAlertEvent,
        force_sound: bool,
    ) {
        let cam_name = self.camera_display_name(ev.channel);
        let badge = ev.summary_badge();

        if cfg.desktop_notifications {
            send_desktop_notification(&format!("NVR Alert - {}", cam_name), &badge);
        }

        self.play_alert_sound(cfg, ev.sound_category(), None, force_sound);
    }

    fn play_alert_sound(
        &self,
        cfg: &AlertConfig,
        category: AlertSoundCategory,
        urgency: Option<Urgency>,
        force_sound: bool,
    ) {
        if !cfg.sound_enabled || self.muted.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let cooldown = Duration::from_secs(cfg.sound_cooldown_secs);
        // Held across the decision and the start so two threads cannot both pass.
        let mut gate = self.sound_gate.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(mut player) = self.audio.lock() else {
            return;
        };
        if (force_sound || gate.allows(urgency, now, cooldown, player.is_playing()))
            && player.play_for_category(cfg, category).is_ok()
        {
            gate.played(urgency, now);
        }
    }
}

/// How urgent a home-security sound is. Red is `High`, yellow is `Medium`, the rest `Low`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Urgency {
    Low,
    Medium,
    High,
}

/// Decides whether a sound may play now. NVR events (no urgency) share one global cooldown;
/// home-security sounds have a cooldown per urgency.
#[derive(Default)]
struct SoundGate {
    last_any: Option<Instant>,
    last_medium: Option<Instant>,
    last_high: Option<Instant>,
    /// The sound started last was a red one.
    high_started_last: bool,
}

impl SoundGate {
    /// `playing` says whether a sound is audible right now. Nothing less urgent than a red
    /// alert may cut a red sound off; a red one always plays.
    fn allows(&self, urgency: Option<Urgency>, now: Instant, cooldown: Duration, playing: bool) -> bool {
        let recent = |at: Option<Instant>| at.is_some_and(|t| now.duration_since(t) < cooldown);
        if urgency == Some(Urgency::High) {
            return true;
        }
        if playing && self.high_started_last {
            return false;
        }
        match urgency {
            Some(Urgency::Medium) => !recent(self.last_medium) && !recent(self.last_high),
            _ => !recent(self.last_any),
        }
    }

    fn played(&mut self, urgency: Option<Urgency>, now: Instant) {
        self.last_any = Some(now);
        match urgency {
            Some(Urgency::High) => self.last_high = Some(now),
            Some(Urgency::Medium) => self.last_medium = Some(now),
            _ => {}
        }
        self.high_started_last = urgency == Some(Urgency::High);
    }
}

/// True when the NVR's own event stream should be connected.
pub fn nvr_events_enabled(env_cfg: &NvrEnvConfig, alert_cfg: &AlertConfig) -> bool {
    alert_cfg.enabled
        && (!env_cfg.home_security_enabled() || alert_cfg.nvr_events_with_home_security)
}

/// Desktop notification and sound for alerts that do not come from the NVR, sharing the
/// user's toggles, mute, cooldown and player.
pub struct ExternalNotifier(Arc<AlertDispatcher>);

impl ExternalNotifier {
    pub fn notify(
        &self,
        title: &str,
        body: &str,
        category: AlertSoundCategory,
        urgency: Urgency,
        desktop: bool,
    ) {
        let cfg = match self.0.alert_cfg.lock() {
            Ok(g) => g.clone(),
            Err(_) => return,
        };
        if self.0.side_effects_enabled {
            if desktop && cfg.desktop_notifications {
                send_desktop_notification(title, body);
            }
            self.0
                .play_alert_sound(&cfg, category, Some(urgency), false);
        }
    }
}

/// Background NVR real-time event listener that maintains a single push stream,
/// fires audio & desktop notifications immediately in the background, and delivers
/// `LiveAlertEvent` items to the UI thread without blocking rendering.
pub struct AlertManager {
    target: Arc<Mutex<ListenerTarget>>,
    status: Arc<Mutex<AlertStreamStatus>>,
    dispatcher: Arc<AlertDispatcher>,
    stop_flag: Arc<AtomicBool>,
    reconnect_flag: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl AlertManager {
    pub fn start(
        nvr_http: Arc<NvrHttpClient>,
        env_cfg: NvrEnvConfig,
        alert_cfg: AlertConfig,
        camera_names: BTreeMap<usize, String>,
        egui_ctx: eframe::egui::Context,
    ) -> Self {
        let enabled = nvr_events_enabled(&env_cfg, &alert_cfg);
        let initial_status = if !enabled {
            AlertStreamStatus::Disabled
        } else if env_cfg.password.trim().is_empty() {
            AlertStreamStatus::Unconfigured
        } else {
            AlertStreamStatus::Connecting
        };
        let target = Arc::new(Mutex::new(ListenerTarget {
            env_cfg,
            enabled,
            generation: 1,
        }));
        let status = Arc::new(Mutex::new(initial_status));
        let dispatcher = Arc::new(AlertDispatcher::new(
            alert_cfg,
            camera_names,
            Some(egui_ctx),
            true,
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let reconnect_flag = Arc::new(AtomicBool::new(false));

        let t_target = Arc::clone(&target);
        let t_status = Arc::clone(&status);
        let t_dispatcher = Arc::clone(&dispatcher);
        let t_stop = Arc::clone(&stop_flag);
        let t_reconnect = Arc::clone(&reconnect_flag);

        let worker = std::thread::Builder::new()
            .name("nvr-alert-listener".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(_) => return,
                };
                rt.block_on(run_alert_loop(
                    nvr_http,
                    t_target,
                    t_status,
                    t_dispatcher,
                    t_stop,
                    t_reconnect,
                ));
            })
            .ok();

        Self {
            target,
            status,
            dispatcher,
            stop_flag,
            reconnect_flag,
            worker,
        }
    }

    pub fn update_config(
        &self,
        env_cfg: &NvrEnvConfig,
        alert_cfg: &AlertConfig,
        camera_names: &BTreeMap<usize, String>,
    ) {
        if let Ok(mut g) = self.dispatcher.alert_cfg.lock() {
            *g = alert_cfg.clone();
        }
        if let Ok(mut g) = self.dispatcher.camera_names.lock() {
            *g = camera_names.clone();
        }
        let enabled = nvr_events_enabled(env_cfg, alert_cfg);
        if let Ok(mut guard) = self.target.lock() {
            if guard.env_cfg != *env_cfg || guard.enabled != enabled {
                guard.env_cfg = env_cfg.clone();
                guard.enabled = enabled;
                guard.generation = guard.generation.wrapping_add(1);
                self.reconnect_flag.store(true, Ordering::Release);
            }
        }
    }

    pub fn notifier(&self) -> ExternalNotifier {
        ExternalNotifier(Arc::clone(&self.dispatcher))
    }

    pub fn set_muted(&self, muted: bool) {
        self.dispatcher.muted.store(muted, Ordering::Release);
        if muted {
            self.stop_sound();
        }
    }

    pub fn is_sound_playing(&self) -> bool {
        self.dispatcher
            .audio
            .lock()
            .map(|mut p| p.is_playing())
            .unwrap_or(false)
    }

    pub fn stop_sound(&self) {
        if let Ok(mut p) = self.dispatcher.audio.lock() {
            p.stop();
        }
    }

    pub fn play_for_category(
        &self,
        cfg: &AlertConfig,
        category: AlertSoundCategory,
    ) -> Result<(), String> {
        let mut p = self
            .dispatcher
            .audio
            .lock()
            .map_err(|_| "Audio player lock poisoned".to_string())?;
        p.play_for_category(cfg, category)
    }

    pub fn play_with_category(
        &self,
        custom_path: &str,
        category: Option<AlertSoundCategory>,
        speed_pct: u16,
    ) -> Result<(), String> {
        let mut p = self
            .dispatcher
            .audio
            .lock()
            .map_err(|_| "Audio player lock poisoned".to_string())?;
        p.play_with_category(custom_path, category, speed_pct)
    }

    pub fn trigger_simulated_side_effects(&self, cfg: &AlertConfig, ev: &LiveAlertEvent) {
        self.dispatcher.fire_background_side_effects(cfg, ev, true);
    }

    pub fn status(&self) -> AlertStreamStatus {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or(AlertStreamStatus::Disabled)
    }

    pub fn drain_events(&self) -> Vec<LiveAlertEvent> {
        let mut out = Vec::new();
        if let Ok(mut guard) = self.dispatcher.pending.lock() {
            while let Some(ev) = guard.pop_front() {
                out.push(ev);
            }
        }
        out
    }

    pub fn next_synthetic_id(&self) -> u64 {
        self.dispatcher.next_event_id.fetch_add(1, Ordering::Relaxed)
    }
}

impl Drop for AlertManager {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.reconnect_flag.store(true, Ordering::Release);
        self.stop_sound();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn set_status(slot: &Arc<Mutex<AlertStreamStatus>>, new_status: AlertStreamStatus) {
    if let Ok(mut g) = slot.lock() {
        *g = new_status;
    }
}

async fn run_alert_loop(
    nvr_http: Arc<NvrHttpClient>,
    target: Arc<Mutex<ListenerTarget>>,
    status: Arc<Mutex<AlertStreamStatus>>,
    dispatcher: Arc<AlertDispatcher>,
    stop_flag: Arc<AtomicBool>,
    reconnect_flag: Arc<AtomicBool>,
) {
    let mut backoff_secs: u64 = 2;

    while !stop_flag.load(Ordering::Acquire) {
        reconnect_flag.store(false, Ordering::Release);

        let snap = match target.lock() {
            Ok(g) => g.clone(),
            Err(_) => break,
        };

        if !snap.enabled {
            set_status(&status, AlertStreamStatus::Disabled);
            sleep_interruptible(Duration::from_millis(500), &stop_flag, &reconnect_flag).await;
            backoff_secs = 2;
            continue;
        }

        if snap.env_cfg.password.trim().is_empty() {
            set_status(&status, AlertStreamStatus::Unconfigured);
            sleep_interruptible(Duration::from_millis(800), &stop_flag, &reconnect_flag).await;
            backoff_secs = 2;
            continue;
        }

        let brand = snap.env_cfg.brand.trim().to_ascii_lowercase();
        let (path, is_hikvision) = if brand == "hikvision" {
            ("/ISAPI/Event/notification/alertStream".to_string(), true)
        } else if brand == "custom" {
            set_status(
                &status,
                AlertStreamStatus::Unsupported("Custom RTSP brand has no NVR event API".to_string()),
            );
            sleep_interruptible(Duration::from_secs(3), &stop_flag, &reconnect_flag).await;
            continue;
        } else {
            (
                format!(
                    "/cgi-bin/eventManager.cgi?action=attach&codes=[All]&heartbeat={}",
                    HEARTBEAT_INTERVAL_SECS
                ),
                false,
            )
        };

        set_status(&status, AlertStreamStatus::Connecting);

        let open_res = nvr_http
            .open_event_stream(&snap.env_cfg, &path, Some(&reconnect_flag))
            .await;

        match open_res {
            Ok((mut reader, is_chunked)) => {
                backoff_secs = 2;
                set_status(&status, AlertStreamStatus::Connected);

                let stream_err = read_multipart_event_stream(
                    &mut reader,
                    is_chunked,
                    is_hikvision,
                    &dispatcher,
                    &stop_flag,
                    &reconnect_flag,
                )
                .await;

                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                if reconnect_flag.load(Ordering::Acquire) {
                    continue;
                }
                let reason = stream_err.unwrap_or_else(|| "Stream closed by NVR".to_string());
                set_status(&status, AlertStreamStatus::Reconnecting(reason));
            }
            Err(err) => {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                if reconnect_flag.load(Ordering::Acquire) {
                    continue;
                }
                if err.contains("401") || err.contains("Authentication locked") {
                    set_status(&status, AlertStreamStatus::AuthError);
                    sleep_interruptible(Duration::from_secs(10), &stop_flag, &reconnect_flag).await;
                    continue;
                }
                if err.contains("404") || err.contains("403") {
                    set_status(&status, AlertStreamStatus::Unsupported(err));
                    sleep_interruptible(Duration::from_secs(30), &stop_flag, &reconnect_flag).await;
                    continue;
                }
                set_status(&status, AlertStreamStatus::Reconnecting(err));
            }
        }

        sleep_interruptible(
            Duration::from_secs(backoff_secs),
            &stop_flag,
            &reconnect_flag,
        )
        .await;
        backoff_secs = (backoff_secs * 2).min(15);
    }
}

async fn sleep_interruptible(
    total: Duration,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) {
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stop_flag.load(Ordering::Acquire) || reconnect_flag.load(Ordering::Acquire) {
            return;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        time::sleep(rem.min(Duration::from_millis(150))).await;
    }
}

async fn read_multipart_event_stream<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    is_chunked: bool,
    is_hikvision: bool,
    dispatcher: &AlertDispatcher,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) -> Option<String> {
    if is_chunked {
        read_chunked_multipart_stream(
            reader,
            is_hikvision,
            dispatcher,
            stop_flag,
            reconnect_flag,
        )
        .await
    } else {
        read_raw_multipart_stream(
            reader,
            is_hikvision,
            dispatcher,
            stop_flag,
            reconnect_flag,
        )
        .await
    }
}

async fn read_line_interruptible<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    buf: &mut Vec<u8>,
    idle_timeout: Duration,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) -> Result<usize, String> {
    buf.clear();
    let deadline = Instant::now() + idle_timeout;
    loop {
        if stop_flag.load(Ordering::Acquire) || reconnect_flag.load(Ordering::Acquire) {
            return Err("Interrupted".to_string());
        }
        if Instant::now() >= deadline {
            return Err("Heartbeat timeout".to_string());
        }
        match time::timeout(Duration::from_millis(250), reader.read_until(b'\n', buf)).await {
            Ok(Ok(n)) => {
                if buf.len() > MAX_MULTIPART_LINE_BYTES {
                    return Err("Multipart line exceeded safety bound".to_string());
                }
                return Ok(n);
            }
            Ok(Err(e)) => return Err(format!("Socket read error: {}", e)),
            Err(_) => continue,
        }
    }
}

async fn read_exact_interruptible<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    out: &mut [u8],
    idle_timeout: Duration,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) -> Result<(), String> {
    let mut filled = 0usize;
    let deadline = Instant::now() + idle_timeout;
    while filled < out.len() {
        if stop_flag.load(Ordering::Acquire) || reconnect_flag.load(Ordering::Acquire) {
            return Err("Interrupted".to_string());
        }
        if Instant::now() >= deadline {
            return Err("Read timeout".to_string());
        }
        match time::timeout(Duration::from_millis(250), reader.read(&mut out[filled..])).await {
            Ok(Ok(0)) => return Err("Unexpected EOF".to_string()),
            Ok(Ok(n)) => filled += n,
            Ok(Err(e)) => return Err(format!("Socket read error: {}", e)),
            Err(_) => continue,
        }
    }
    Ok(())
}

async fn read_raw_multipart_stream<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    is_hikvision: bool,
    dispatcher: &AlertDispatcher,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) -> Option<String> {
    let idle_timeout = Duration::from_secs(STREAM_IDLE_TIMEOUT_SECS);
    let mut line_buf = Vec::with_capacity(512);
    let mut current_part_headers = false;
    let mut content_len: Option<usize> = None;
    let mut body_accum = String::new();

    loop {
        let n = match read_line_interruptible(
            reader,
            &mut line_buf,
            idle_timeout,
            stop_flag,
            reconnect_flag,
        )
        .await
        {
            Ok(0) => return Some("Connection closed by NVR".to_string()),
            Ok(n) => n,
            Err(e) => return Some(e),
        };
        if n == 0 {
            return Some("Connection closed by NVR".to_string());
        }

        let line = String::from_utf8_lossy(&line_buf);
        let trimmed = line.trim();

        if trimmed.starts_with("--") && trimmed.len() >= 4 {
            if !body_accum.trim().is_empty() {
                dispatch_parsed_chunk(&body_accum, is_hikvision, dispatcher);
                body_accum.clear();
            }
            current_part_headers = true;
            content_len = None;
            continue;
        }

        if current_part_headers {
            if trimmed.is_empty() {
                current_part_headers = false;
                if let Some(len) = content_len.take() {
                    if len > MAX_MULTIPART_PART_BYTES {
                        return Some("Multipart chunk exceeded safety limit".to_string());
                    }
                    let mut exact = vec![0u8; len];
                    if let Err(e) = read_exact_interruptible(
                        reader,
                        &mut exact,
                        idle_timeout,
                        stop_flag,
                        reconnect_flag,
                    )
                    .await
                    {
                        return Some(e);
                    }
                    let text = String::from_utf8_lossy(&exact);
                    dispatch_parsed_chunk(&text, is_hikvision, dispatcher);
                }
            } else if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
            continue;
        }

        if body_accum.len() + line.len() <= MAX_MULTIPART_PART_BYTES {
            body_accum.push_str(&line);
        }
    }
}

async fn read_chunked_multipart_stream<R: AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    is_hikvision: bool,
    dispatcher: &AlertDispatcher,
    stop_flag: &AtomicBool,
    reconnect_flag: &AtomicBool,
) -> Option<String> {
    let idle_timeout = Duration::from_secs(STREAM_IDLE_TIMEOUT_SECS);
    let mut line_buf = Vec::with_capacity(256);
    let mut stream_text = String::new();

    loop {
        let n = match read_line_interruptible(
            reader,
            &mut line_buf,
            idle_timeout,
            stop_flag,
            reconnect_flag,
        )
        .await
        {
            Ok(0) => return Some("Chunked stream ended".to_string()),
            Ok(n) => n,
            Err(e) => return Some(e),
        };
        if n == 0 {
            return Some("Chunked stream ended".to_string());
        }
        let size_str = String::from_utf8_lossy(&line_buf);
        let hex_part = size_str.trim().split(';').next().unwrap_or("").trim();
        if hex_part.is_empty() {
            continue;
        }
        let Ok(chunk_len) = usize::from_str_radix(hex_part, 16) else {
            return Some("Malformed HTTP chunk size".to_string());
        };
        if chunk_len == 0 {
            return Some("Chunked stream finished".to_string());
        }
        if chunk_len > MAX_MULTIPART_PART_BYTES {
            return Some("HTTP chunk exceeded safety limit".to_string());
        }
        let mut data = vec![0u8; chunk_len];
        if let Err(e) =
            read_exact_interruptible(reader, &mut data, idle_timeout, stop_flag, reconnect_flag)
                .await
        {
            return Some(e);
        }
        // Consume trailing CRLF after chunk data
        let mut crlf = [0u8; 2];
        let _ =
            read_exact_interruptible(reader, &mut crlf, idle_timeout, stop_flag, reconnect_flag)
                .await;

        stream_text.push_str(&String::from_utf8_lossy(&data));
        drain_buffered_multipart_chunks(&mut stream_text, is_hikvision, dispatcher);
        if stream_text.len() > MAX_MULTIPART_PART_BYTES {
            stream_text.clear();
        }
    }
}

fn drain_buffered_multipart_chunks(
    buf: &mut String,
    is_hikvision: bool,
    dispatcher: &AlertDispatcher,
) {
    // Split complete parts whenever a subsequent `--boundary` marker appears,
    // or directly parse if the buffer already contains a complete Dahua/XML payload.
    loop {
        let Some(first_hdr_end) = buf.find("\r\n\r\n").or_else(|| buf.find("\n\n")) else {
            break;
        };
        let sep_len = if buf[first_hdr_end..].starts_with("\r\n\r\n") {
            4
        } else {
            2
        };
        let headers_slice = &buf[..first_hdr_end];
        let body_start = first_hdr_end + sep_len;

        let mut content_len: Option<usize> = None;
        for ln in headers_slice.lines() {
            if let Some((k, v)) = ln.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().ok();
                }
            }
        }

        if let Some(len) = content_len {
            if buf.len() < body_start + len {
                break;
            }
            let payload = buf[body_start..body_start + len].to_string();
            buf.drain(..body_start + len);
            dispatch_parsed_chunk(&payload, is_hikvision, dispatcher);
        } else if let Some(next_b) = buf[body_start..].find("\n--") {
            let payload = buf[body_start..body_start + next_b].to_string();
            buf.drain(..body_start + next_b + 1);
            dispatch_parsed_chunk(&payload, is_hikvision, dispatcher);
        } else {
            break;
        }
    }
}

fn dispatch_parsed_chunk(
    payload: &str,
    is_hikvision: bool,
    dispatcher: &AlertDispatcher,
) {
    let parsed = if is_hikvision {
        parse_hikvision_alert_xml(payload)
    } else {
        parse_dahua_event_chunk(payload)
    };
    if let Some(raw) = parsed {
        dispatcher.handle_parsed_alert(raw);
    }
}

/// Manages local alert audio playback (per-event custom `.mp3`/`.wav`/`.ogg`/`.flac` or distinct built-in chimes).
pub struct AlertAudioPlayer {
    active_child: Option<Child>,
    chime_paths: HashMap<Option<AlertSoundCategory>, PathBuf>,
}

impl AlertAudioPlayer {
    pub fn new() -> Self {
        Self {
            active_child: None,
            chime_paths: HashMap::new(),
        }
    }

    pub fn is_playing(&mut self) -> bool {
        if let Some(ref mut child) = self.active_child {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    self.active_child = None;
                    false
                }
                Ok(None) => true,
            }
        } else {
            false
        }
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.active_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Plays the resolved sound for an alert category:
    /// per-category custom file -> global fallback custom file -> distinct built-in WAV chime.
    pub fn play_for_category(
        &mut self,
        cfg: &AlertConfig,
        category: AlertSoundCategory,
    ) -> Result<(), String> {
        let custom = category.resolve_custom_path(cfg).unwrap_or("");
        self.play_with_category(custom, Some(category), cfg.sound_speed_pct)
    }

    /// Plays `custom_path` if non-empty, otherwise generates and plays a built-in WAV chime
    /// (distinct per `category` when `Some`, or the default dual-tone chime when `None`).
    /// `speed_pct` controls playback speed in percent (`50..=200`, where `100` = 1.0x normal).
    pub fn play_with_category(
        &mut self,
        custom_path: &str,
        category: Option<AlertSoundCategory>,
        speed_pct: u16,
    ) -> Result<(), String> {
        self.stop();

        let target_path = if !custom_path.trim().is_empty() {
            let p = expand_tilde(custom_path.trim());
            if !p.exists() {
                return Err(format!("Audio file not found: {}", p.display()));
            }
            p
        } else {
            self.ensure_chime(category)?
        };

        let clamped_pct = speed_pct.clamp(50, 200);
        let speed_f = clamped_pct as f32 / 100.0;
        let path_str = target_path.to_string_lossy().into_owned();

        let mut ffplay_args = vec![
            "-nodisp".to_string(),
            "-autoexit".to_string(),
            "-loglevel".to_string(),
            "quiet".to_string(),
        ];
        if clamped_pct != 100 {
            ffplay_args.push("-af".to_string());
            ffplay_args.push(format!("atempo={:.2}", speed_f));
        }
        ffplay_args.push(path_str.clone());

        let mut mpv_args = vec!["--no-video".to_string(), "--really-quiet".to_string()];
        if clamped_pct != 100 {
            mpv_args.push(format!("--speed={:.2}", speed_f));
        }
        mpv_args.push(path_str.clone());

        let ext = target_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        // When custom playback speed is requested, prefer ffplay/mpv (which support pitch-preserving tempo).
        // At 1.0x for WAV/OGG/FLAC, paplay/pw-play remain ultra-fast with zero startup latency.
        let candidates: Vec<(&str, Vec<String>)> = if clamped_pct != 100 {
            vec![
                ("ffplay", ffplay_args),
                ("mpv", mpv_args),
                ("paplay", vec![path_str]),
            ]
        } else if matches!(ext.as_str(), "wav" | "ogg" | "flac") {
            vec![
                ("paplay", vec![path_str.clone()]),
                ("pw-play", vec![path_str.clone()]),
                ("ffplay", ffplay_args),
                ("aplay", vec!["-q".to_string(), path_str]),
            ]
        } else {
            vec![
                ("ffplay", ffplay_args),
                ("mpv", mpv_args),
                ("paplay", vec![path_str]),
            ]
        };

        for (bin, args) in candidates {
            if let Ok(child) = Command::new(bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                self.active_child = Some(child);
                return Ok(());
            }
        }

        Err("No supported audio player found (install ffplay, paplay, or pw-play)".to_string())
    }

    fn ensure_chime(&mut self, category: Option<AlertSoundCategory>) -> Result<PathBuf, String> {
        if let Some(existing) = self.chime_paths.get(&category) {
            if existing.exists() {
                return Ok(existing.clone());
            }
        }

        let filename = match category {
            Some(cat) => format!("alert_chime_{}.wav", cat.slug()),
            None => "default_alert_chime.wav".to_string(),
        };
        let dir = expand_tilde("~/.rtsp_viewer");
        let path = if fs::create_dir_all(&dir).is_ok() {
            dir.join(&filename)
        } else {
            std::env::temp_dir().join(format!("nvr_{}", filename))
        };

        if !path.exists() {
            let wav_bytes = generate_category_chime_wav_bytes(category);
            let mut file =
                fs::File::create(&path).map_err(|e| format!("Failed to create chime WAV: {}", e))?;
            file.write_all(&wav_bytes)
                .map_err(|e| format!("Failed to write chime WAV: {}", e))?;
        }
        self.chime_paths.insert(category, path.clone());
        Ok(path)
    }
}

impl Drop for AlertAudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Generates a clean 16-bit mono 44.1 kHz synthesized WAV chime with a distinct tone pattern
/// per `AlertSoundCategory` so Line Crossing, Intrusion, Person, Vehicle, Alarm, and Motion
/// are immediately distinguishable even without custom audio files.
pub fn generate_category_chime_wav_bytes(category: Option<AlertSoundCategory>) -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    // (frequency_hz, duration_secs) segments for each event category
    let notes: &[(f32, f32)] = match category {
        // High urgent ascending pair (C6 -> F6)
        Some(AlertSoundCategory::LineCrossing) => &[(1046.50, 0.16), (1396.91, 0.24)],
        // Three-pulse perimeter warning (G5 -> B5 -> G5)
        Some(AlertSoundCategory::Intrusion) => &[(783.99, 0.14), (987.77, 0.14), (783.99, 0.20)],
        // Warm mid-tone doorbell (E5 -> A5)
        Some(AlertSoundCategory::Human) => &[(659.25, 0.20), (880.00, 0.28)],
        // Low distinct double-horn (A4 -> C#5)
        Some(AlertSoundCategory::Vehicle) => &[(440.00, 0.22), (554.37, 0.26)],
        // Rapid siren-like triple chirp (A#5 -> D#6 -> A#5)
        Some(AlertSoundCategory::Alarm) => {
            &[(932.33, 0.12), (1244.51, 0.12), (932.33, 0.12), (1244.51, 0.18)]
        }
        // Soft single ping (D5)
        Some(AlertSoundCategory::Motion) => &[(587.33, 0.28)],
        // Default fallback dual-tone chime (A5 -> D6)
        None => &[(880.00, 0.24), (1174.66, 0.24)],
    };

    let total_samples: usize = notes
        .iter()
        .map(|(_, dur)| (sample_rate as f32 * dur) as usize)
        .sum();
    let mut pcm: Vec<i16> = Vec::with_capacity(total_samples);

    for &(freq, dur) in notes {
        let seg_len = ((sample_rate as f32 * dur) as usize).max(1);
        for local_i in 0..seg_len {
            let t = local_i as f32 / sample_rate as f32;
            let seg_progress = local_i as f32 / seg_len as f32;
            let attack = (seg_progress / 0.04).min(1.0);
            let decay = (-4.5 * seg_progress).exp();
            let env = attack * decay;
            let sample = (2.0 * std::f32::consts::PI * freq * t).sin() * env * 0.45;
            pcm.push((sample * i16::MAX as f32) as i16);
        }
    }

    let data_bytes = (pcm.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Sends a non-blocking Linux desktop notification via `notify-send` if installed.
pub fn send_desktop_notification(title: &str, body: &str) {
    let title = title.to_string();
    let body = body.to_string();
    let _ = std::thread::Builder::new()
        .name("nvr-notify-send".to_string())
        .spawn(move || {
            if let Ok(mut child) = Command::new("notify-send")
                .args([
                    "--app-name=NVR Command Center",
                    "--urgency=normal",
                    "--",
                    &title,
                    &body,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let _ = child.wait();
            }
        });
}

/// Opens a native Linux file picker (`zenity` or `kdialog`) on a background thread
/// and writes `(target, picked_path)` into `result_slot`.
pub fn spawn_audio_file_picker(
    target: AudioPickerTarget,
    initial_path: String,
    result_slot: Arc<Mutex<Option<(AudioPickerTarget, Option<String>)>>>,
) {
    let _ = std::thread::Builder::new()
        .name("nvr-audio-picker".to_string())
        .spawn(move || {
            let start_dir = if !initial_path.trim().is_empty() {
                let p = expand_tilde(initial_path.trim());
                p.parent()
                    .filter(|d| d.exists())
                    .map(|d| d.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            };

            let picked = run_zenity_picker(&start_dir).or_else(|| run_kdialog_picker(&start_dir));
            if let Ok(mut g) = result_slot.lock() {
                *g = Some((target, picked));
            }
        });
}

fn run_zenity_picker(start_dir: &str) -> Option<String> {
    let mut cmd = Command::new("zenity");
    cmd.args([
        "--file-selection",
        "--title=Select Alert Sound (.mp3, .wav, .ogg, .flac)",
        "--file-filter=Audio files | *.mp3 *.wav *.ogg *.flac *.m4a *.opus",
        "--file-filter=All files | *",
    ]);
    if !start_dir.is_empty() && Path::new(start_dir).exists() {
        cmd.arg(format!("--filename={}/", start_dir.trim_end_matches('/')));
    }
    let out = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn run_kdialog_picker(start_dir: &str) -> Option<String> {
    let dir = if !start_dir.is_empty() && Path::new(start_dir).exists() {
        start_dir
    } else {
        "."
    };
    let out = Command::new("kdialog")
        .args([
            "--getopenfilename",
            dir,
            "*.mp3 *.wav *.ogg *.flac *.m4a|Audio Files",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nvr_events_are_off_while_home_security_is_configured() {
        let mut env = NvrEnvConfig::default();
        let mut cfg = AlertConfig::default();
        assert!(nvr_events_enabled(&env, &cfg), "unconfigured: as before");
        env.home_security_url = "http://h".to_string();
        assert!(!nvr_events_enabled(&env, &cfg));
        cfg.nvr_events_with_home_security = true;
        assert!(nvr_events_enabled(&env, &cfg));
        cfg.enabled = false;
        assert!(!nvr_events_enabled(&env, &cfg));
    }

    const COOLDOWN: Duration = Duration::from_secs(10);

    fn gate_after(urgency: Option<Urgency>, at: Instant) -> SoundGate {
        let mut gate = SoundGate::default();
        gate.played(urgency, at);
        gate
    }

    #[test]
    fn test_red_sounds_whatever_played_before() {
        let t = Instant::now();
        for before in [None, Some(Urgency::Low), Some(Urgency::Medium), Some(Urgency::High)] {
            for playing in [false, true] {
                let gate = gate_after(before, t);
                assert!(gate.allows(Some(Urgency::High), t, COOLDOWN, playing), "{before:?}");
            }
        }
    }

    #[test]
    fn test_yellow_is_held_only_by_recent_yellow_or_red() {
        let t = Instant::now();
        let yellow = Some(Urgency::Medium);
        for (before, allowed) in [
            (None, true),
            (Some(Urgency::Low), true),
            (Some(Urgency::Medium), false),
            (Some(Urgency::High), false),
        ] {
            let gate = gate_after(before, t);
            assert_eq!(gate.allows(yellow, t, COOLDOWN, false), allowed, "{before:?}");
            assert!(gate.allows(yellow, t + COOLDOWN, COOLDOWN, false), "{before:?} expired");
        }
        // A later quiet sound does not hide the recent red.
        let mut gate = gate_after(Some(Urgency::High), t);
        gate.played(Some(Urgency::Low), t);
        assert!(!gate.allows(yellow, t, COOLDOWN, false));
    }

    #[test]
    fn test_low_and_nvr_sounds_are_held_by_any_recent_sound() {
        let t = Instant::now();
        for urgency in [None, Some(Urgency::Low)] {
            assert!(SoundGate::default().allows(urgency, t, COOLDOWN, false));
            for before in [None, Some(Urgency::Low), Some(Urgency::Medium), Some(Urgency::High)] {
                let gate = gate_after(before, t);
                assert!(!gate.allows(urgency, t, COOLDOWN, false), "{before:?}");
                assert!(gate.allows(urgency, t + COOLDOWN, COOLDOWN, false));
            }
        }
        // NVR only: a sound still playing is replaced once the cooldown is over, as before.
        let gate = gate_after(None, t);
        assert!(gate.allows(None, t + COOLDOWN, COOLDOWN, true));
        assert!(gate.allows(None, t, Duration::ZERO, true));
    }

    #[test]
    fn test_nothing_less_urgent_cuts_a_playing_red_sound() {
        let t = Instant::now();
        let gate = gate_after(Some(Urgency::High), t);
        for urgency in [None, Some(Urgency::Low), Some(Urgency::Medium)] {
            for cooldown in [Duration::ZERO, COOLDOWN] {
                assert!(!gate.allows(urgency, t + COOLDOWN, cooldown, true), "{urgency:?}");
            }
            assert!(gate.allows(urgency, t + COOLDOWN, COOLDOWN, false), "{urgency:?}");
        }
    }

    #[test]
    fn test_parse_dahua_cross_line_detection_with_json_data() {
        let chunk = r#"Code=CrossLineDetection;action=Start;index=0;data={
   "Action" : "Cross",
   "Direction" : "LeftToRight",
   "Name" : "Regra1",
   "Object" : {
      "ObjectType" : "Human"
   }
}"#;
        let parsed = parse_dahua_event_chunk(chunk).expect("should parse CrossLineDetection");
        assert_eq!(parsed.channel, 1);
        assert_eq!(parsed.code, "CrossLineDetection");
        assert_eq!(parsed.kind, NvrEventKind::Intrusion);
        assert_eq!(parsed.rule_name.as_deref(), Some("Regra1"));
        assert_eq!(parsed.object_type.as_deref(), Some("Human"));
        assert_eq!(parsed.action, "Start");
    }

    #[test]
    fn test_parse_dahua_ignores_heartbeat_and_stop() {
        assert!(parse_dahua_event_chunk("Heartbeat\r\n").is_none());
        assert!(parse_dahua_event_chunk("Code=CrossLineDetection;action=Stop;index=0").is_none());
        assert!(parse_dahua_event_chunk("   ").is_none());
    }

    #[test]
    fn test_parse_hikvision_alert_xml() {
        let xml = r#"<EventNotificationAlert>
            <channelID>3</channelID>
            <eventType>linedetection</eventType>
            <eventState>active</eventState>
            <eventDescription>Line Crossing</eventDescription>
        </EventNotificationAlert>"#;
        let parsed = parse_hikvision_alert_xml(xml).expect("should parse Hikvision XML");
        assert_eq!(parsed.channel, 3);
        assert_eq!(parsed.code, "linedetection");
        assert_eq!(parsed.rule_name.as_deref(), Some("Line Crossing"));

        let inactive = xml.replace("active", "inactive");
        assert!(parse_hikvision_alert_xml(&inactive).is_none());
    }

    #[test]
    fn test_should_trigger_alert_filters() {
        let cfg = AlertConfig::default();
        assert!(should_trigger_alert(&cfg, NvrEventKind::Intrusion, "CrossLineDetection"));
        assert!(should_trigger_alert(&cfg, NvrEventKind::Human, "SmartMotionHuman"));
        assert!(should_trigger_alert(&cfg, NvrEventKind::Alarm, "AlarmLocal"));
        // Generic VideoMotion is off by default
        assert!(!should_trigger_alert(&cfg, NvrEventKind::Motion, "VideoMotion"));

        let mut motion_cfg = cfg.clone();
        motion_cfg.filter_motion = true;
        assert!(should_trigger_alert(&motion_cfg, NvrEventKind::Motion, "VideoMotion"));

        let mut disabled_cfg = cfg;
        disabled_cfg.enabled = false;
        assert!(!should_trigger_alert(&disabled_cfg, NvrEventKind::Intrusion, "CrossLineDetection"));
    }

    #[test]
    fn test_generate_chime_wav_bytes_valid_and_distinct_per_category() {
        let default_wav = generate_category_chime_wav_bytes(None);
        assert!(default_wav.len() > 44);
        assert_eq!(&default_wav[0..4], b"RIFF");
        assert_eq!(&default_wav[8..12], b"WAVE");
        assert_eq!(&default_wav[36..40], b"data");

        let lc = generate_category_chime_wav_bytes(Some(AlertSoundCategory::LineCrossing));
        let veh = generate_category_chime_wav_bytes(Some(AlertSoundCategory::Vehicle));
        let hum = generate_category_chime_wav_bytes(Some(AlertSoundCategory::Human));
        assert_ne!(lc, veh);
        assert_ne!(lc, hum);
        assert_ne!(veh, hum);
    }

    #[test]
    fn test_sound_category_classification_and_fallback_resolution() {
        let make = |code: &str, kind: NvrEventKind, obj: Option<&str>| LiveAlertEvent {
            id: 1,
            timestamp_ms: 0,
            channel: 1,
            code: code.to_string(),
            kind,
            rule_name: None,
            object_type: obj.map(|s| s.to_string()),
            action: "Start".to_string(),
        };

        assert_eq!(
            make("CrossLineDetection", NvrEventKind::Intrusion, Some("Human")).sound_category(),
            AlertSoundCategory::LineCrossing
        );
        // Area intrusion with identified Vehicle or Human routes to Vehicle / Human sound
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("Vehicle")).sound_category(),
            AlertSoundCategory::Vehicle
        );
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("MotorVehicle")).sound_category(),
            AlertSoundCategory::Vehicle
        );
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("Human")).sound_category(),
            AlertSoundCategory::Human
        );
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("Vehicle")).friendly_type(),
            "Vehicle Intrusion"
        );
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("Human")).friendly_type(),
            "Person Intrusion"
        );
        // Generic intrusion without a specific object type stays Intrusion
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, None).sound_category(),
            AlertSoundCategory::Intrusion
        );
        assert_eq!(
            make("CrossRegionDetection", NvrEventKind::Intrusion, Some("Unknown")).sound_category(),
            AlertSoundCategory::Intrusion
        );
        assert_eq!(
            make("SmartMotionVehicle", NvrEventKind::Vehicle, Some("Vehicle")).sound_category(),
            AlertSoundCategory::Vehicle
        );
        assert_eq!(
            make("SmartMotionHuman", NvrEventKind::Human, Some("Human")).sound_category(),
            AlertSoundCategory::Human
        );
        assert_eq!(
            make("FaceCompare", NvrEventKind::Human, None).sound_category(),
            AlertSoundCategory::Human
        );
        assert_eq!(
            make("AlarmLocal", NvrEventKind::Alarm, None).sound_category(),
            AlertSoundCategory::Alarm
        );
        assert_eq!(
            make("VideoMotion", NvrEventKind::Motion, None).sound_category(),
            AlertSoundCategory::Motion
        );

        let mut cfg = AlertConfig::default();
        assert_eq!(AlertSoundCategory::Vehicle.resolve_custom_path(&cfg), None);
        cfg.sound_file_path = "/tmp/default.mp3".to_string();
        assert_eq!(
            AlertSoundCategory::Vehicle.resolve_custom_path(&cfg),
            Some("/tmp/default.mp3")
        );
        cfg.sound_vehicle = "/tmp/car_horn.wav".to_string();
        assert_eq!(
            AlertSoundCategory::Vehicle.resolve_custom_path(&cfg),
            Some("/tmp/car_horn.wav")
        );
        // Other categories still fall back to default
        assert_eq!(
            AlertSoundCategory::LineCrossing.resolve_custom_path(&cfg),
            Some("/tmp/default.mp3")
        );
    }

    #[tokio::test]
    async fn test_read_raw_multipart_stream_extracts_events_and_skips_heartbeats() {
        let ev_body = "Code=CrossLineDetection;action=Start;index=1;data={\"Name\":\"Regra1\",\"Object\":{\"ObjectType\":\"Human\"}}";
        let stop_body = "Code=CrossLineDetection;action=Stop;index=1";
        let wire = format!(
            "--myboundary\r\nContent-Type: text/plain\r\nContent-Length: 9\r\n\r\nHeartbeat\r\n\
             --myboundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}\r\n\
             --myboundary\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{}\r\n",
            ev_body.len(),
            ev_body,
            stop_body.len(),
            stop_body
        );
        let mut reader = tokio::io::BufReader::new(wire.as_bytes());
        let dispatcher = AlertDispatcher::new(AlertConfig::default(), BTreeMap::new(), None, false);
        let stop = AtomicBool::new(false);
        let reconnect = AtomicBool::new(false);

        let _ = read_raw_multipart_stream(
            &mut reader,
            false,
            &dispatcher,
            &stop,
            &reconnect,
        )
        .await;

        let q = dispatcher.pending.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].channel, 2);
        assert_eq!(q[0].code, "CrossLineDetection");
        assert_eq!(q[0].rule_name.as_deref(), Some("Regra1"));
        assert_eq!(q[0].object_type.as_deref(), Some("Human"));
    }
}
