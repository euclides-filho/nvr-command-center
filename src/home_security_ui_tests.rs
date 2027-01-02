use super::*;
use crate::home_security::{parse_feed, Store};
use eframe::egui::{Event, PointerButton, Pos2, RawInput, Shape};

fn snapshot(conn: ConnState, items: serde_json::Value) -> Snapshot {
    let body = serde_json::json!({"ok": true, "cursor": "c", "reset": true, "items": items});
    let mut store = Store::default();
    store.apply(parse_feed(body.to_string().as_bytes()).unwrap(), 0.0);
    Snapshot { conn, items: store.items, records: false, last_ok: None, invalid: 0 }
}

fn sample() -> serde_json::Value {
    serde_json::json!([
        {"id": "red", "epoch": 100, "level": "red", "type": "person", "camera": "quintal",
         "channel": 2, "title": "Pessoa no quintal", "pushed": true, "repeats": 2,
         "image": "/api/v1/notifications/image/red"},
        {"id": "car", "epoch": 200, "level": "blue", "type": "car", "camera": "rua",
         "title": "Carro na rua", "pushed": true, "cleared": true},
        {"id": "rec", "epoch": 150, "level": "yellow", "type": "animal",
         "title": "Gato na sala", "pushed": false},
    ])
}

fn flags() -> PanelFlags {
    PanelFlags { muted: false, sound_playing: true, nvr_tab: true, num_cameras: 12, playback: None }
}

/// Runs one headless frame and returns every painted text with its position.
fn frame(
    ctx: &egui::Context,
    view: &mut HomeView,
    snap: &Snapshot,
    events: Vec<Event>,
) -> (Vec<(String, Pos2)>, Vec<Action>) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 700.0))),
        events,
        ..Default::default()
    };
    let mut actions = Vec::new();
    let out = ctx.run(input, |ctx| {
        egui::SidePanel::right("t").exact_width(320.0).show(ctx, |ui| {
            actions = view.show(ui, snap, flags());
        });
    });
    let mut texts = Vec::new();
    for clipped in out.shapes {
        if let Shape::Text(t) = clipped.shape {
            texts.push((t.galley.text().to_string(), t.pos + t.galley.rect.size() / 2.0));
        }
    }
    (texts, actions)
}

fn index(texts: &[(String, Pos2)], needle: &str) -> usize {
    texts
        .iter()
        .position(|(t, _)| t.contains(needle))
        .unwrap_or_else(|| panic!("{needle} not painted: {texts:?}"))
}

fn click(ctx: &egui::Context, view: &mut HomeView, snap: &Snapshot, pos: Pos2) -> Vec<Action> {
    let button = |pressed| Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    frame(ctx, view, snap, vec![Event::PointerMoved(pos), button(true)]);
    frame(ctx, view, snap, vec![button(false)]).1
}

#[test]
fn a_clicked_item_stays_where_it_was_and_only_it_is_seen() {
    let ctx = egui::Context::default();
    let mut view = HomeView::new(0.0);
    let mut items = sample();
    items.as_array_mut().unwrap().push(serde_json::json!({"id": "red2", "epoch": 90,
        "level": "red", "type": "person", "channel": 4, "title": "Pessoa no hall", "pushed": true}));
    let snap = snapshot(ConnState::Connected, items);
    frame(&ctx, &mut view, &snap, vec![]);
    let (texts, actions) = frame(&ctx, &mut view, &snap, vec![]);
    for needle in ["x3", "encerrado", "registro", "Marcar tudo como visto", "não vistos: 2"] {
        index(&texts, needle);
    }
    assert!(actions.is_empty(), "the picture is asked for once, on the first frame: {actions:?}");
    let titles = ["Carro na rua", "Gato na sala", "Pessoa no quintal", "Pessoa no hall"];
    let places = |texts: &[(String, Pos2)]| titles.map(|t| texts[index(texts, t)].1);
    let before = places(&texts);
    assert!(before.windows(2).all(|w| w[0].y < w[1].y), "newest first: {before:?}");

    let actions = click(&ctx, &mut view, &snap, before[2]);
    let [Action::Play(item)] = actions.as_slice() else { panic!("{actions:?}") };
    assert_eq!((item.id.as_str(), item.channel, item.epoch), ("red", Some(2), 100.0));
    let (texts, _) = frame(&ctx, &mut view, &snap, vec![]);
    assert_eq!(places(&texts), before, "nothing moved");
    index(&texts, "não vistos: 1");
    for item in &snap.items {
        assert_eq!(view.seen.is_seen(item), item.id == "red", "{}", item.id);
    }
}

#[test]
fn the_live_button_does_not_open_the_recording() {
    let ctx = egui::Context::default();
    let mut view = HomeView::new(0.0);
    let snap = snapshot(ConnState::Connected, sample());
    frame(&ctx, &mut view, &snap, vec![]);
    let (texts, _) = frame(&ctx, &mut view, &snap, vec![]);
    assert_eq!(texts.iter().filter(|(t, _)| t == "Ao vivo").count(), 1, "only with a channel");
    let pos = texts[index(&texts, "Ao vivo")].1;
    assert_eq!(click(&ctx, &mut view, &snap, pos), vec![Action::Live(2)]);
}

#[test]
fn an_arriving_item_leaves_the_open_recording_alone() {
    let ctx = egui::Context::default();
    let mut view = HomeView::new(0.0);
    let mut items = sample();
    for round in 0..2 {
        let snap = snapshot(ConnState::Connected, items.clone());
        let mut texts = Vec::new();
        for _ in 0..3 {
            let out = ctx.run(RawInput::default(), |ctx| {
                egui::SidePanel::right("t").exact_width(240.0).show(ctx, |ui| {
                    let playback = Some(PlaybackCard {
                        item_id: "red".into(),
                        title: "Tocando".into(),
                        text: "O NVR não respondeu.".into(),
                        warning: true,
                        can_retry: true,
                        channel: 2,
                    });
                    let actions = view.show(ui, &snap, PanelFlags { playback, ..flags() });
                    assert!(actions.iter().all(|a| matches!(a, Action::FetchImage { .. })));
                });
            });
            let (mut left, mut right) = (f32::MAX, f32::MIN);
            for shape in &out.shapes {
                if let Shape::Text(t) = &shape.shape {
                    left = left.min(t.pos.x);
                    right = right.max(t.pos.x + t.galley.size().x);
                }
            }
            let width = right - left;
            assert!(width < 240.0, "the three buttons must not widen the panel: {width}");
            texts = out.shapes.into_iter().filter_map(|c| match c.shape {
                Shape::Text(t) => Some((t.galley.text().to_string(), t.pos)),
                _ => None,
            }).collect::<Vec<_>>();
        }
        for needle in ["Tocando", "O NVR não respondeu.", "Tentar de novo", "Ver ao vivo", "Voltar às câmeras"] {
            index(&texts, needle);
        }
        assert_eq!(texts.iter().any(|(t, _)| t == "Novo"), round == 1);
        items.as_array_mut().unwrap().push(serde_json::json!({"id": "new", "epoch": 300,
            "level": "red", "type": "person", "channel": 5, "title": "Novo", "pushed": true}));
    }
}

#[test]
fn a_long_list_never_cuts_an_unseen_red_or_an_opened_item() {
    let mut items: Vec<_> = (0..MAX_ROWS + 50)
        .map(|i| serde_json::json!({"id": format!("b{i}"), "epoch": 1000 + i, "pushed": true}))
        .collect();
    items.push(serde_json::json!({"id": "red", "epoch": 5, "level": "red", "pushed": true}));
    let snap = snapshot(ConnState::Connected, items.into());
    let mut seen = Seen::default();
    let last = |seen: &Seen| {
        let (rows, _) = arrange(&snap.items, seen, &HashSet::new());
        (rows.len(), rows.last().unwrap().id.clone())
    };
    assert_eq!(last(&seen), (MAX_ROWS + 1, "red".to_string()));
    seen.mark(snap.items.last().unwrap());
    assert_eq!(last(&seen), (MAX_ROWS + 1, "red".to_string()), "still there after the click");
}

#[test]
fn first_frame_asks_for_the_picture() {
    let ctx = egui::Context::default();
    let mut view = HomeView::new(0.0);
    let snap = snapshot(ConnState::Connected, sample());
    let mut all = Vec::new();
    for _ in 0..3 {
        all.extend(frame(&ctx, &mut view, &snap, vec![]).1);
    }
    assert_eq!(all, vec![Action::FetchImage {
        id: "red".into(),
        path: "/api/v1/notifications/image/red".into(),
    }]);
}

#[test]
fn a_dead_link_never_looks_quiet() {
    let ctx = egui::Context::default();
    let mut view = HomeView::new(0.0);
    for (conn, needle) in [
        (ConnState::Reconnecting("x".into()), "Reconectando"),
        (ConnState::WrongKey, "Chave de acesso recusada"),
        (ConnState::NotConfigured("y".into()), "Não configurado"),
    ] {
        let snap = snapshot(conn, serde_json::json!([]));
        frame(&ctx, &mut view, &snap, vec![]);
        let (texts, _) = frame(&ctx, &mut view, &snap, vec![]);
        index(&texts, needle);
        index(&texts, "Sem conexão");
        index(&texts, "não dá para saber");
        assert!(!texts.iter().any(|(t, _)| t.contains("Nenhum aviso ainda")));
    }
    let snap = snapshot(ConnState::Connected, serde_json::json!([]));
    frame(&ctx, &mut view, &snap, vec![]);
    index(&frame(&ctx, &mut view, &snap, vec![]).0, "Nenhum aviso ainda.");
}

#[test]
fn filter_keeps_hidden_red_alerts_visible_as_a_count() {
    let snap = snapshot(ConnState::Connected, sample());
    let seen = Seen::default();
    let filter = HashSet::from([Kind::Car]);
    let (rows, hidden) = arrange(&snap.items, &seen, &filter);
    assert_eq!((rows.len(), hidden), (1, 1));
    let (rows, hidden) = arrange(&snap.items, &seen, &HashSet::new());
    assert_eq!((rows.len(), hidden), (3, 0));
}

#[test]
fn bundled_font_has_every_panel_glyph() {
    let ctx = egui::Context::default();
    let _ = ctx.run(Default::default(), |_| {});
    let mut text = "Avisos da casa Pessoa Animal Carro Ônibus Sistema PES ANI CAR ÔNI SIS OUT \
        Sem conexão: a lista pode estar desatualizada. Marcar tudo como visto Silenciar \
        Mostrar também os registros última atualização Não configurado não dá para saber \
        · x3 ... ALERTA Ao vivo Vermelhos não vistos Voltar às câmeras Carregando a gravação áçãéíóúâêôÀÉ"
        .to_string();
    text.push_str("0123456789:");
    ctx.fonts(|f| {
        let font = egui::FontId::proportional(11.0);
        for c in text.chars().filter(|c| !c.is_whitespace()) {
            assert!(f.has_glyph(&font, c), "no glyph for {c:?}");
        }
    });
}

#[test]
fn picture_cache_is_bounded_and_retries_a_few_times() {
    let mut cache: ThumbCache<u8> = ThumbCache::new(3);
    let t0 = Instant::now();
    assert!(cache.touch("a", 1.0, t0));
    assert!(!cache.touch("a", 1.0, t0), "already pending");
    cache.finish("a", None, t0);
    assert!(!cache.touch("a", 1.0, t0), "retry waits");
    let mut now = t0;
    for _ in 1..IMAGE_TRIES {
        now += IMAGE_RETRY;
        assert!(cache.touch("a", 1.0, now));
        cache.finish("a", None, now);
    }
    assert!(!cache.touch("a", 1.0, now + IMAGE_RETRY), "gave up");
    assert!(cache.touch("a", 2.0, now), "an updated item is tried again");
    cache.finish("a", Some(7), now);
    assert!(cache.touch("a", 3.0, now));
    cache.finish("a", None, now);
    assert_eq!(cache.get("a"), Some(&7), "a failed refresh keeps the old picture");
    assert!(cache.touch("b", 1.0, now));
    assert!(!cache.touch("b", 1.0, now));
    assert!(cache.touch("b", 1.0, now + IMAGE_PENDING_TIMEOUT), "a lost request is repeated");
    for id in ["c", "d", "e"] {
        cache.touch(id, 1.0, now);
    }
    assert_eq!(cache.len(), 3);
    assert_eq!(cache.get("a"), None, "least recently shown goes first");
}
