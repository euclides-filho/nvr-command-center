//! The home-security list drawn in the alert drawer. All on-screen text is pt-BR.

use crate::home_security::{ConnState, ImageResult, Item, Kind, Level, Seen, Snapshot};
use chrono::{Local, TimeZone};
use eframe::egui::{
    self, Color32, CursorIcon, Rect, RichText, Rounding, Sense, Stroke, TextureHandle, Vec2,
};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

const RED: Color32 = Color32::from_rgb(239, 68, 68);
const YELLOW: Color32 = Color32::from_rgb(245, 158, 11);
const BLUE: Color32 = Color32::from_rgb(56, 189, 248);
const GREY: Color32 = Color32::from_rgb(140, 140, 150);
const GREEN: Color32 = Color32::from_rgb(16, 185, 129);
const CARD: Color32 = Color32::from_rgb(28, 28, 33);
const TEXT: Color32 = Color32::from_rgb(244, 244, 245);
const TEXT_DIM: Color32 = Color32::from_rgb(161, 161, 170);

const THUMB_SIZE: Vec2 = Vec2::new(72.0, 44.0);
const MAX_TEXTURES: usize = 64;
const MAX_ROWS: usize = 200;
/// Title, up to three lines of text and two rows of buttons.
const PLAYBACK_BAR_HEIGHT: f32 = 120.0;
const IMAGE_RETRY: Duration = Duration::from_secs(15);
const IMAGE_TRIES: u32 = 3;
/// A request dropped from the bounded fetch queue is asked for again after this.
const IMAGE_PENDING_TIMEOUT: Duration = Duration::from_secs(20);

const FILTERS: [(Kind, &str); 5] = [
    (Kind::Person, "Pessoa"),
    (Kind::Animal, "Animal"),
    (Kind::Car, "Carro"),
    (Kind::Bus, "Ônibus"),
    (Kind::System, "Sistema"),
];

pub fn level_color(level: Level) -> Color32 {
    match level {
        Level::Red => RED,
        Level::Yellow => YELLOW,
        Level::Blue => BLUE,
        Level::System => GREY,
    }
}

pub fn kind_tag(kind: Kind) -> &'static str {
    match kind {
        Kind::Person => "PES",
        Kind::Animal => "ANI",
        Kind::Car => "CAR",
        Kind::Bus => "ÔNI",
        Kind::System => "SIS",
        Kind::Other => "OUT",
    }
}

pub fn clock(epoch: f64) -> String {
    Local
        .timestamp_millis_opt((epoch * 1000.0) as i64)
        .single()
        .map(|t| t.format("%H:%M:%S").to_string())
        .unwrap_or_default()
}

/// The second line of a row.
pub fn detail_line(item: &Item) -> String {
    let mut parts = Vec::new();
    if !item.camera.is_empty() {
        parts.push(item.camera.clone());
    }
    parts.push(clock(item.epoch));
    if item.repeats > 0 {
        // `repeats` counts the sends after the first one.
        parts.push(format!("x{}", item.repeats + 1));
    }
    if item.cleared {
        parts.push("encerrado".to_string());
    }
    if !item.pushed {
        parts.push("registro".to_string());
    }
    parts.join(" · ")
}

pub fn connection_text(snap: &Snapshot) -> (Color32, String) {
    let last = snap
        .last_ok
        .map(|t| format!(" · última atualização {}", t.format("%H:%M:%S")))
        .unwrap_or_default();
    match &snap.conn {
        ConnState::Connected => (GREEN, format!("Conectado{last}")),
        ConnState::Connecting => (YELLOW, "Conectando...".to_string()),
        ConnState::Reconnecting(why) => (YELLOW, format!("Reconectando: {why}{last}")),
        ConnState::WrongKey => (RED, format!("Chave de acesso recusada{last}")),
        ConnState::NotConfigured(why) => (RED, format!("Não configurado: {why}")),
    }
}

/// The rows in time order, newest first, and how many unseen red items the filter hides.
/// Being seen never moves a row, and an unseen red or already opened one is never cut off.
pub fn arrange<'a>(
    items: &'a [std::sync::Arc<Item>],
    seen: &Seen,
    filter: &HashSet<Kind>,
) -> (Vec<&'a Item>, usize) {
    let mut rows = Vec::new();
    let mut hidden = 0;
    for item in items {
        let item: &Item = item;
        let unseen = seen.is_unseen_red(item);
        if !filter.is_empty() && !filter.contains(&item.kind) {
            hidden += usize::from(unseen);
        } else if unseen || rows.len() < MAX_ROWS || seen.was_opened(item) {
            rows.push(item);
        }
    }
    (rows, hidden)
}

struct Entry<T> {
    texture: Option<T>,
    /// `updated` of the item the picture was asked for.
    stamp: f64,
    pending_since: Option<Instant>,
    failed_at: Option<Instant>,
    tries: u32,
    used: u64,
}

/// Bounded picture cache; the least recently shown entry goes first.
pub struct ThumbCache<T> {
    entries: HashMap<String, Entry<T>>,
    tick: u64,
    cap: usize,
}

impl<T> ThumbCache<T> {
    pub fn new(cap: usize) -> Self {
        Self { entries: HashMap::new(), tick: 0, cap }
    }

    /// Marks the picture as shown and says whether it should be fetched now.
    pub fn touch(&mut self, id: &str, stamp: f64, now: Instant) -> bool {
        self.tick += 1;
        if !self.entries.contains_key(id) && self.entries.len() >= self.cap {
            if let Some(old) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&old);
            }
        }
        let e = self.entries.entry(id.to_string()).or_insert(Entry {
            texture: None,
            stamp: f64::NEG_INFINITY,
            pending_since: None,
            failed_at: None,
            tries: 0,
            used: 0,
        });
        e.used = self.tick;
        let fetch = if let Some(since) = e.pending_since {
            now.duration_since(since) >= IMAGE_PENDING_TIMEOUT
        } else if stamp > e.stamp {
            e.tries = 0;
            true
        } else {
            e.failed_at
                .is_some_and(|at| e.tries < IMAGE_TRIES && now.duration_since(at) >= IMAGE_RETRY)
        };
        if fetch {
            e.stamp = stamp;
            e.pending_since = Some(now);
        }
        fetch
    }

    /// Stores a fetch result; a failure keeps the previous picture.
    pub fn finish(&mut self, id: &str, texture: Option<T>, now: Instant) {
        let Some(e) = self.entries.get_mut(id) else {
            return;
        };
        e.pending_since = None;
        match texture {
            Some(t) => {
                e.texture = Some(t);
                e.failed_at = None;
            }
            None => {
                e.tries += 1;
                e.failed_at = Some(now);
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&T> {
        self.entries.get(id).and_then(|e| e.texture.as_ref())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Close,
    OpenSettings,
    ToggleMute,
    StopSound,
    SetRecords(bool),
    /// An item was clicked: show its recording.
    Play(Box<Item>),
    /// Show this NVR channel live.
    Live(usize),
    RetryPlayback,
    /// Leave the recording and go back to the live wall.
    ClosePlayback,
    /// The seen watermark moved and should be saved.
    SaveSeen(f64),
    FetchImage { id: String, path: String },
    ShowNvr,
}

/// The notification whose recording is open.
pub struct PlaybackCard {
    pub item_id: String,
    pub title: String,
    pub text: String,
    pub warning: bool,
    pub can_retry: bool,
    pub channel: usize,
}

pub struct PanelFlags {
    pub muted: bool,
    pub sound_playing: bool,
    /// The NVR's own events are on too, so offer to show them.
    pub nvr_tab: bool,
    pub num_cameras: usize,
    pub playback: Option<PlaybackCard>,
}

pub struct HomeView {
    pub seen: Seen,
    pub filter: HashSet<Kind>,
    thumbs: ThumbCache<TextureHandle>,
    /// Scroll to this item in the next list drawn, to the centre if asked.
    scroll_to: Option<(String, Option<egui::Align>)>,
    /// The item whose recording was open in the last list drawn.
    selected: Option<String>,
}

impl HomeView {
    pub fn new(seen_up_to: f64) -> Self {
        Self {
            seen: Seen::with_watermark(seen_up_to),
            filter: HashSet::new(),
            thumbs: ThumbCache::new(MAX_TEXTURES),
            scroll_to: None,
            selected: None,
        }
    }

    pub fn accept_images(&mut self, ctx: &egui::Context, results: Vec<ImageResult>) {
        for r in results {
            let texture = r.thumb.ok().map(|t| {
                let image =
                    egui::ColorImage::from_rgba_unmultiplied([t.width, t.height], &t.rgba);
                ctx.load_texture(format!("hs_{}", r.id), image, egui::TextureOptions::LINEAR)
            });
            self.thumbs.finish(&r.id, texture, Instant::now());
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, snap: &Snapshot, flags: PanelFlags) -> Vec<Action> {
        let mut actions = Vec::new();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Avisos da casa").size(13.5).strong().color(TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("X").on_hover_text("Fechar o painel").clicked() {
                    actions.push(Action::Close);
                }
                if ui
                    .small_button("Ajustes")
                    .on_hover_text("Abrir os ajustes de alertas e áudio")
                    .clicked()
                {
                    actions.push(Action::OpenSettings);
                }
                if flags.nvr_tab
                    && ui.small_button("NVR").on_hover_text("Ver os eventos do NVR").clicked()
                {
                    actions.push(Action::ShowNvr);
                }
            });
        });

        let (color, text) = connection_text(snap);
        ui.horizontal(|ui| {
            let (dot, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 4.0, color);
            ui.add(egui::Label::new(RichText::new(text).size(11.0).color(TEXT_DIM)).wrap());
        });
        if !matches!(snap.conn, ConnState::Connected | ConnState::Connecting) {
            egui::Frame::none()
                .fill(Color32::from_rgb(69, 20, 20))
                .stroke(Stroke::new(1.0_f32, RED))
                .rounding(Rounding::same(6.0))
                .inner_margin(egui::Margin::symmetric(8.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new("Sem conexão: a lista pode estar desatualizada.")
                            .size(11.5)
                            .color(TEXT),
                    );
                });
        }
        if snap.invalid > 0 {
            ui.label(
                RichText::new(format!("Itens inválidos ignorados: {}", snap.invalid))
                    .size(11.0)
                    .color(YELLOW),
            );
        }

        ui.horizontal_wrapped(|ui| {
            let mute = if flags.muted { "Ativar som" } else { "Silenciar" };
            if ui.small_button(mute).clicked() {
                actions.push(Action::ToggleMute);
            }
            if flags.sound_playing && ui.small_button("Parar som").clicked() {
                actions.push(Action::StopSound);
            }
            // Always drawn, so the list does not shift under the pointer after a click.
            let unseen = snap.items.iter().filter(|i| self.seen.is_unseen_red(i)).count();
            let text = RichText::new(format!("Vermelhos não vistos: {unseen}"))
                .size(11.0)
                .color(if unseen > 0 { RED } else { TEXT_DIM });
            if ui
                .add_enabled(unseen > 0, egui::Button::new(text).small())
                .on_hover_text("Ir para o mais recente")
                .clicked()
            {
                self.scroll_to = arrange(&snap.items, &self.seen, &self.filter)
                    .0
                    .into_iter()
                    .find(|i| self.seen.is_unseen_red(i))
                    .map(|i| (i.id.clone(), Some(egui::Align::Center)));
            }
            if ui
                .add_enabled(unseen > 0, egui::Button::new("Marcar tudo como visto").small())
                .clicked()
            {
                self.seen.mark_all(&snap.items);
                actions.push(Action::SaveSeen(self.seen.up_to));
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (kind, label) in FILTERS {
                if ui
                    .selectable_label(self.filter.contains(&kind), RichText::new(label).size(11.0))
                    .clicked()
                    && !self.filter.remove(&kind)
                {
                    self.filter.insert(kind);
                }
            }
        });
        let mut records = snap.records;
        if ui
            .checkbox(
                &mut records,
                RichText::new("Mostrar também os registros").size(11.0),
            )
            .changed()
        {
            actions.push(Action::SetRecords(records));
        }
        ui.separator();

        playback_bar(ui, flags.playback.as_ref(), &mut actions);

        let (rows, hidden) = arrange(&snap.items, &self.seen, &self.filter);
        if hidden > 0 {
            ui.label(
                RichText::new(format!("Alertas vermelhos ocultos pelo filtro: {hidden}"))
                    .size(11.0)
                    .color(RED),
            );
        }
        if rows.is_empty() {
            let text = match (&snap.conn, snap.items.is_empty()) {
                (ConnState::Connected, true) => "Nenhum aviso ainda.",
                (ConnState::Connected, false) => "Nenhum aviso com este filtro.",
                _ => "Sem dados do servidor: não dá para saber se houve algum aviso.",
            };
            ui.add_space(18.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(text).size(12.0).color(TEXT_DIM));
            });
            return actions;
        }
        let now = Instant::now();
        let selected = flags.playback.as_ref().map(|p| p.item_id.as_str());
        if self.selected.as_deref() != selected {
            // The timeline takes room from the list; keep the clicked row in sight.
            self.selected = selected.map(str::to_string);
            self.scroll_to = self.selected.clone().map(|id| (id, None));
        }
        egui::ScrollArea::vertical()
            .id_salt("home_security_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for item in rows {
                    let live = item.channel.filter(|c| (1..=flags.num_cameras).contains(c));
                    self.row(ui, item, selected == Some(&item.id), live, now, &mut actions);
                    ui.add_space(4.0);
                }
            });
        actions
    }

    fn row(
        &mut self,
        ui: &mut egui::Ui,
        item: &Item,
        selected: bool,
        live: Option<usize>,
        now: Instant,
        actions: &mut Vec<Action>,
    ) {
        let seen = self.seen.is_seen(item);
        let unseen_red = self.seen.is_unseen_red(item);
        let dim = if selected {
            1.0
        } else if item.cleared {
            0.45
        } else if seen || !item.pushed {
            0.65
        } else {
            1.0
        };
        let accent = level_color(item.level).gamma_multiply(dim);
        let fill = if selected {
            Color32::from_rgb(20, 46, 62)
        } else if !item.pushed {
            Color32::TRANSPARENT
        } else if unseen_red {
            Color32::from_rgb(52, 24, 26)
        } else {
            CARD
        };
        let mut live_rect = None;
        let frame = egui::Frame::none()
            .fill(fill)
            .stroke(if selected {
                Stroke::new(1.5_f32, BLUE)
            } else {
                Stroke::new(1.0_f32, accent.gamma_multiply(0.4))
            })
            .rounding(Rounding::same(6.0))
            .inner_margin(egui::Margin { left: 10.0, right: 6.0, top: 5.0, bottom: 5.0 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    if !item.image.is_empty() {
                        let (rect, _) = ui.allocate_exact_size(THUMB_SIZE, Sense::hover());
                        ui.painter()
                            .rect_filled(rect, Rounding::same(3.0), Color32::from_black_alpha(90));
                        if ui.is_rect_visible(rect) {
                            if self.thumbs.touch(&item.id, item.updated, now) {
                                actions.push(Action::FetchImage {
                                    id: item.id.clone(),
                                    path: item.image.clone(),
                                });
                            }
                            if let Some(texture) = self.thumbs.get(&item.id) {
                                let size = texture.size_vec2();
                                let scale = (rect.width() / size.x).min(rect.height() / size.y);
                                let tint = Color32::WHITE.gamma_multiply(dim);
                                ui.painter().image(
                                    texture.id(),
                                    Rect::from_center_size(rect.center(), size * scale),
                                    Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    tint,
                                );
                            }
                        }
                    }
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(kind_tag(item.kind)).size(9.5).strong().color(accent),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&item.title)
                                        .size(11.5)
                                        .strong()
                                        .color(TEXT.gamma_multiply(dim)),
                                )
                                .wrap(),
                            );
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(detail_line(item))
                                    .size(10.5)
                                    .color(TEXT_DIM.gamma_multiply(dim)),
                            );
                            if live.is_some() {
                                let text = RichText::new("Ao vivo").size(10.5).color(BLUE);
                                let button = egui::Button::new(text).small();
                                live_rect = Some(ui.add(button).rect);
                            }
                        });
                    });
                });
            });
        let rect = frame.response.rect;
        ui.painter().rect_filled(
            Rect::from_min_size(rect.min, Vec2::new(4.0, rect.height())),
            Rounding { nw: 6.0, sw: 6.0, ne: 0.0, se: 0.0 },
            accent,
        );
        let mut response = ui.interact(rect, ui.id().with(&item.id), Sense::click());
        if response.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if !item.message.is_empty() {
            response = response.on_hover_text(&item.message);
        }
        if response.clicked() {
            self.seen.mark(item);
            actions.push(Action::Play(Box::new(item.clone())));
        }
        // After the row, so that it gets the click instead of the row.
        if let (Some(rect), Some(channel)) = (live_rect, live) {
            let button = ui
                .interact(rect, ui.id().with((&item.id, "live")), Sense::click())
                .on_hover_text("Ver esta câmera ao vivo");
            if button.clicked() {
                self.seen.mark(item);
                actions.push(Action::Live(channel));
            }
        }
        if let Some((_, align)) = self.scroll_to.take_if(|(id, _)| *id == item.id) {
            ui.scroll_to_rect(rect, align);
        }
    }
}

/// What is being played, at the bottom. Its height is fixed so that opening a recording
/// does not move the list.
fn playback_bar(ui: &mut egui::Ui, card: Option<&PlaybackCard>, actions: &mut Vec<Action>) {
    egui::TopBottomPanel::bottom("home_security_playback")
        .exact_height(PLAYBACK_BAR_HEIGHT)
        .show_inside(ui, |ui| {
            ui.add_space(4.0);
            let Some(card) = card else {
                ui.label(
                    RichText::new("Clique em um aviso para ver a gravação do momento.")
                        .size(11.0)
                        .color(TEXT_DIM),
                );
                return;
            };
            let title = RichText::new(&card.title).size(11.5).strong().color(TEXT);
            ui.add(egui::Label::new(title).truncate());
            let color = if card.warning { YELLOW } else { TEXT_DIM };
            ui.add(egui::Label::new(RichText::new(&card.text).size(11.0).color(color)).wrap());
            ui.horizontal_wrapped(|ui| {
                if ui.small_button("Ver ao vivo").clicked() {
                    actions.push(Action::Live(card.channel));
                }
                if ui.small_button("Voltar às câmeras").clicked() {
                    actions.push(Action::ClosePlayback);
                }
                // Last, so that no other button takes its place under the pointer.
                if card.can_retry && ui.small_button("Tentar de novo").clicked() {
                    actions.push(Action::RetryPlayback);
                }
            });
        });
}

#[cfg(test)]
#[path = "home_security_ui_tests.rs"]
mod tests;
