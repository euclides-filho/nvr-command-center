//! Opens the recording of a home-security notification in the normal playback view and
//! follows it until it plays or a clear reason can be given. No I/O here: `app.rs` feeds
//! it what the player reports and carries out the steps it asks for. On-screen text is pt-BR.

use crate::home_security::{Item, Kind};
use crate::nvr_api::epoch_ms_to_local_naive;
use crate::playback::PlaybackStatus;
use std::time::{Duration, Instant};

/// The freshest start ever asked for; the NVR was measured to serve footage 5 s old.
const LIVE_MARGIN_MS: i64 = 5_000;
/// An event this young may miss from the NVR index. The index was measured within 5 s of
/// the present; the app keeps today's index for 45 s, and this leaves room for both.
const RECENT_MS: i64 = 120_000;
const RETRY_EVERY: Duration = Duration::from_secs(3);
/// How long to wait for footage that is not ready: one recorder segment.
const WAIT_FOR_RECORDING: Duration = Duration::from_secs(60);
/// The RTSP path fails after two 7 s timeouts (main, then sub stream); this is above it.
const NO_ANSWER: Duration = Duration::from_secs(20);
/// Slack at the edges of a recorded span: the NVR clock was measured 2 s ahead, plus
/// whole-second rounding.
const EDGE_MS: i64 = 3_000;

/// Footage shown before the event's start: 2 s of NVR clock offset (measured), up to 1 s
/// lost to whole-second requests, and 2 s to see the object come in.
const LEAD_MS: i64 = 5_000;
/// The longest way back from a notification to its event's start. First notifications came
/// at most 190 s after it (n=47); the 455 s and 686 s ones were repeated about a car still
/// parked, where the arrival is old news.
const MAX_TRACKED_MS: i64 = 240_000;
/// An event may begin this much after its notification: the server allows the same.
const START_SKEW_MS: i64 = 5_000;

/// How far before a notification its recording starts when the event's start is unknown or
/// too far back: the measured push delay of that kind plus about 3 s of lead. People and
/// animals up to 5 s in 23 of 27 pushes, buses up to 10.6 s (n=11), and stopped cars 90 s
/// by rule (92.6 s or more, n=6).
pub fn preroll_ms(kind: Kind) -> i64 {
    match kind {
        Kind::Car => 105_000,
        Kind::Bus => 14_000,
        Kind::Person | Kind::Animal | Kind::System | Kind::Other => 8_000,
    }
}

/// What to play for one notification.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub item_id: String,
    pub title: String,
    pub channel: usize,
    pub event_ms: i64,
    pub start_ms: i64,
}

impl Target {
    /// Uses `epoch` (the first send), not `updated`: repeats come minutes after the event.
    pub fn new(item: &Item, num_cameras: usize, wall_ms: i64) -> Result<Self, String> {
        let Some(channel) = item.channel else {
            return Err("Este aviso não tem câmera, então não há gravação para mostrar.".into());
        };
        if !(1..=num_cameras).contains(&channel) {
            return Err(format!("A câmera deste aviso (canal {channel}) não está neste painel."));
        }
        let event_ms = (item.epoch * 1000.0) as i64;
        if event_ms <= 0 || event_ms > wall_ms.saturating_add(86_400_000) {
            return Err("Este aviso tem um horário inválido.".into());
        }
        let near = event_ms - MAX_TRACKED_MS..=event_ms + START_SKEW_MS;
        let began = item.started.map(|s| (s * 1000.0) as i64).filter(|ms| near.contains(ms));
        let start_ms = began.map_or(event_ms - preroll_ms(item.kind), |ms| ms - LEAD_MS);
        let start_ms = start_ms.min(wall_ms - LIVE_MARGIN_MS).max(0);
        Ok(Self { item_id: item.id.clone(), title: item.title.clone(), channel, event_ms, start_ms })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    NotReady,
    NoRecording,
    NoAnswer,
    Refused,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Loading,
    /// The footage is too fresh for the NVR; trying again.
    Waiting,
    Playing,
    /// Played up to the end of what is recorded.
    Ended,
    Failed(Failure),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Open the same target again from scratch.
    Reopen,
    Seek(i64),
}

/// What the player reports in one frame.
pub struct Report<'a> {
    pub status: PlaybackStatus,
    pub has_frame: bool,
    pub error: Option<&'a str>,
    /// Recorded spans of the days involved, once the NVR listed them.
    pub coverage: Option<&'a [(i64, i64)]>,
}

pub struct EventPlayback {
    pub target: Target,
    pub phase: Phase,
    /// The player's session this belongs to; any other seek means the user took over.
    pub serial: u64,
    opened_at: Instant,
    last_try: Instant,
    first_failure: Option<Instant>,
    coverage_checked: bool,
    note: Option<String>,
}

fn classify(error: &str) -> Failure {
    let e = error.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| e.contains(w));
    if has(&["401", "403", "unauthorized", "circuit breaker"]) {
        Failure::Refused
    } else if has(&["404", "not found", "no record"]) {
        Failure::NoRecording
    } else if has(&["503", "refused", "timed out", "timeout", "unreachable", "no route", "reset by"]) {
        Failure::NoAnswer
    } else {
        Failure::Other
    }
}

/// A local time of day, with the date when it is not today.
pub fn local_time(ms: i64, wall_ms: i64) -> String {
    let t = epoch_ms_to_local_naive(ms);
    let format = if t.date() == epoch_ms_to_local_naive(wall_ms).date() {
        "%H:%M:%S"
    } else {
        "%d/%m %H:%M:%S"
    };
    t.format(format).to_string()
}

impl EventPlayback {
    pub fn new(target: Target, serial: u64, now: Instant) -> Self {
        Self {
            target,
            phase: Phase::Loading,
            serial,
            opened_at: now,
            last_try: now,
            first_failure: None,
            coverage_checked: false,
            note: None,
        }
    }

    pub fn wants_coverage(&self) -> bool {
        !self.coverage_checked
    }

    /// Advances with what the player shows; returns what to do next, if anything.
    pub fn poll(&mut self, report: Report, now: Instant, wall_ms: i64) -> Option<Step> {
        if report.has_frame {
            self.phase = if report.status == PlaybackStatus::EndOfRecording {
                Phase::Ended
            } else {
                Phase::Playing
            };
            return self.check_coverage(report.coverage, wall_ms);
        }
        let recent = wall_ms - self.target.event_ms < RECENT_MS;
        let failure = match report.status {
            PlaybackStatus::AuthError => Some(Failure::Refused),
            PlaybackStatus::EndOfRecording => Some(Failure::NoRecording),
            PlaybackStatus::Error => Some(classify(report.error.unwrap_or_default())),
            _ => None,
        };
        match failure {
            Some(Failure::NoRecording | Failure::Other) if recent => {
                let since = *self.first_failure.get_or_insert(now);
                if now.duration_since(since) >= WAIT_FOR_RECORDING {
                    self.phase = Phase::Failed(Failure::NotReady);
                } else {
                    self.phase = Phase::Waiting;
                    if now.duration_since(self.last_try) >= RETRY_EVERY {
                        self.last_try = now;
                        return Some(Step::Reopen);
                    }
                }
            }
            Some(why) => self.phase = Phase::Failed(why),
            // The player tries again by itself after an error; keep the message meanwhile.
            None => {
                let waited = |since: Instant, limit| now.duration_since(since) >= limit;
                if self.phase == Phase::Loading && waited(self.opened_at, NO_ANSWER) {
                    self.phase = Phase::Failed(Failure::NoAnswer);
                } else if self.phase == Phase::Waiting
                    && self.first_failure.is_some_and(|at| waited(at, WAIT_FOR_RECORDING))
                {
                    self.phase = Phase::Failed(Failure::NotReady);
                }
            }
        }
        None
    }

    /// Asked for a moment without footage, the NVR silently plays the next recorded one and
    /// the playback clock is then wrong. Say so, and start at the span that really plays.
    fn check_coverage(&mut self, coverage: Option<&[(i64, i64)]>, wall_ms: i64) -> Option<Step> {
        let spans = coverage.filter(|_| !self.coverage_checked)?;
        self.coverage_checked = true;
        let covered = |t: i64| spans.iter().any(|(a, b)| a - EDGE_MS <= t && t <= b + EDGE_MS);
        let (start, event) = (self.target.start_ms, self.target.event_ms);
        let next = spans.iter().map(|s| s.0).filter(|a| *a > start).min();
        let after_event = spans.iter().any(|s| s.0 > event);
        // A fresh event past the last span is an index that lags, not a gap.
        if !covered(event) && (after_event || wall_ms - event >= RECENT_MS) {
            let mut note = format!("O NVR não tem gravação de {}.", local_time(event, wall_ms));
            if let Some(next) = next.filter(|_| !covered(start)) {
                note += &format!(" Mostrando a partir de {}.", local_time(next, wall_ms));
            }
            self.note = Some(note);
        }
        next.filter(|_| !covered(start)).map(Step::Seek)
    }

    pub fn text(&self) -> String {
        let text = match self.phase {
            Phase::Loading => "Carregando a gravação...",
            Phase::Waiting => "O NVR ainda não liberou esta gravação. Tentando de novo...",
            Phase::Playing => "Mostrando a gravação.",
            Phase::Ended => "A gravação termina aqui.",
            Phase::Failed(Failure::NotReady) => "A gravação ainda não está pronta no NVR.",
            Phase::Failed(Failure::NoRecording) => "O NVR não tem gravação deste momento.",
            Phase::Failed(Failure::NoAnswer) => "O NVR não respondeu.",
            Phase::Failed(Failure::Refused) => "O NVR recusou o acesso.",
            Phase::Failed(Failure::Other) => "Não foi possível abrir a gravação.",
        };
        match (&self.note, self.phase) {
            (Some(note), Phase::Playing | Phase::Ended) => note.clone(),
            _ => text.to_string(),
        }
    }

    pub fn is_warning(&self) -> bool {
        self.note.is_some() || matches!(self.phase, Phase::Waiting | Phase::Failed(_))
    }

    pub fn can_retry(&self) -> bool {
        matches!(self.phase, Phase::Failed(_))
    }
}

#[cfg(test)]
#[path = "event_playback_tests.rs"]
mod tests;
