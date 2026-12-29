Disclosure: AI-generated; not reviewed by a person yet.

# Migrate nvr-command-center from egui/eframe 0.29 to 0.38.1

**Verdict: the migration is feasible in one jump.** A throwaway trial of the mechanical fixes below, plus clipboard/links, compiled, passed 112 of 112 tests and passed `cargo build --release --locked` (measured, 2026-12-26). The trial code was not kept. The compiler is not enough: a build with no errors still quits on Ctrl+Q and draws borders and fills much darker, and it loses copy/paste if two features are missing. Do the "Behaviour changes" section, not only the compile errors.

Not verified: live cameras, playback, a real Wayland or X11 desktop session, and the snap package.

## 1. Before you start

- Branch `chore/deps-2026-12-26` holds the other dependency bumps (`Cargo.toml` and `Cargo.lock`). Start from a commit that contains them.
- Baseline on egui 0.29: 112 tests pass.
- eframe 0.38.1 needs Rust 1.95 or newer. The trial used 1.100.1. Check the toolchain of the snap build (`snap/snapcraft.yaml`) and CI (`.github/workflows/snap.yml`).

In `Cargo.toml`:

```toml
eframe = { version = "0.38", default-features = false, features = ["clipboard", "links", "default_fonts", "glow", "x11", "wayland"] }
egui = "0.38"
```

`clipboard` and `links` are required. eframe 0.29 always turned them on in `egui-winit`; in 0.38 they are optional. Without them the build succeeds, but copy/paste in the settings fields and the About-tab links stop working (measured in `cargo tree -e features`; the effect is derived). Leave `system_fonts` off to keep the 0.29 font set.

## 2. One jump, not version steps

Do one jump from 0.29 to 0.38.1.

- The trial jumped directly. It touched `src/app.rs` and `src/timeline_ui.rs` only, mostly by search and replace (measured).
- Steps would repeat manual UI checks at each version. The 112 tests cover little of the UI, so a step adds little proof (reasoned).
- Steps would give deprecation warnings as hints for some APIs. The tables below give the same mapping.

Commit by cause (features, API renames, popups, `App` split, colours) so that `git bisect` can find a regression.

## 3. Compile errors

First pass: **219 errors** with `cargo check --all-targets` (211 in the binary, 8 more in test code; measured). Short paths: `a` = `src/app.rs`, `t` = `src/timeline_ui.rs`. Line numbers are those before any edit.

| Id | Cause | Count | Old -> new | Changed in |
|---|---|---|---|---|
| E1 | `rect_stroke` needs a 4th argument | 49 | `p.rect_stroke(r, c, s)` -> `p.rect_stroke(r, c, s, egui::StrokeKind::Middle)`. `Middle` keeps the 0.29 geometry. | 0.31 |
| E2 | Old menu close | 33 | `ui.close_menu()` -> `ui.close()`. Delete the `close_popup()` line that follows it. | 0.32 (deprecated), 0.35 (removed) |
| E3 | Popup memory API is private | 22 | `ui.memory_mut(\|m\| m.close_popup())` -> `egui::Popup::close_all(ui.ctx())`. `m.toggle_popup(id)` -> `egui::Popup::toggle_id(ui.ctx(), id)`. `m.is_popup_open(id)` -> `egui::Popup::is_id_open(ui.ctx(), id)`. `m.any_popup_open()` -> `egui::Popup::is_any_open(ctx)` (see section 4, row 1). | 0.32, removed 0.35 |
| E4 | `is_context_menu_open` removed | 8 | Delete it. `Popup::is_any_open(ctx)` includes context menus. In the Esc handler (a:2910) delete the whole `if ctx.is_context_menu_open() { return; }` block. | not named; follows the 0.32 popup rewrite |
| E5 | Old popup functions | 11 | See the popup snippet below. | 0.32, removed 0.35 |
| E6 | `Frame::none`, `rounding`, `Rounding` | 32 | `Frame::NONE`; `.corner_radius(..)`; type `CornerRadius` with `u8` fields; `visuals.*.corner_radius`, `window_corner_radius`, `menu_corner_radius`. | 0.31 |
| E7 | `Margin` is `i8` | 24 | `Margin::symmetric(10, 5)`, `Margin::same(10)`, `Margin { left: 10, .. }`, `Margin::same(wall_margin as i8)`. a:9547 `symmetric(5.5, 1.5)` -> `symmetric(6, 2)` (0.5 px wider). | 0.31 |
| E8 | `allocate_new_ui` removed | 7 | `ui.scope_builder(builder, f)`, same arguments. | 0.32, removed 0.35 |
| E9 | `MouseWheel` has new fields (tests only) | 7 | Add `phase: egui::TouchPhase::Move, source: egui::MouseWheelSource::Unknown`. | `source`: 0.37; `phase`: not named |
| E10 | `Context` / `InputState` renames | 18 | `ctx.screen_rect()`, `i.screen_rect()` -> `content_rect()`; `ctx.style()` -> `ctx.global_style()`; `ctx.set_style` -> `ctx.set_global_style`; `ctx.wants_keyboard_input()` -> `ctx.egui_wants_keyboard_input()`; `ctx.available_rect()` -> `ui.available_rect_before_wrap()` on the root `ui`. | `screen_rect` 0.33, `style` 0.34, `available_rect` 0.34; `wants_keyboard_input` not named |
| E11 | `raw_scroll_delta` removed | 1 | a:2776 only needs a yes/no: `i.events.iter().any(\|e\| matches!(e, egui::Event::MouseWheel { delta, .. } if *delta != Vec2::ZERO))`, then `\|\| raw_scroll`. | not named in the changelog |
| E12 | Panels and `App` | 6 | See the App snippet below. `TopBottomPanel::top/bottom` -> `Panel::top/bottom`; `SidePanel::right` -> `Panel::right`; `exact_height` -> `exact_size`; `default_width` -> `default_size`; `width_range` -> `size_range`; `.show(ctx, ..)` -> `.show(ui, ..)` (also `CentralPanel`). | 0.34, 0.35 |
| E13 | `Context::run` removed (test) | 1 | `ctx.run_ui(input, \|ui\| { let ctx = ui.ctx(); .. }).drop_without_applying_deltas();` Without the last call the test panics. | 0.34 |

Sites:

- **E1**: a:5620,5745,5790,5876,5900,5944,6186,6222,6253,6267,6432,7040,7094,8519,8577,8654,9072,9097,9118,9145,9245,9291,9309,9354,9443,9507 t:770,861,917,984,2582,2714,2744,2782,2991,3066,3108,3127,3380,3757,3986,3996,4013,4525,4578,4603,4841,4894,4923
- **E2**: a:3730,3757,3802,3812,3835,3864,3894,3912,6465,6478,6501,6521,6570,6588,6595,6604,6611,6617,6634,6655,6667,6671,6681,6691,6696,6708,6713,6744,6777,6804 t:4644,4655,4664
- **E3**: a:2780,2833,2859,2913,2914,3025,3731,3758,3803,3813,3836,3865,3895,3913,4623,6441,8819,8992 t:1313,2185,2244,2733
- **E4**: a:2781,2834,2860,2910,3026,8820,8993 t:2245
- **E5**: t:1289,1293,1521,1525,1893,1897,2187,2191 a:4100,4376,4626
- **E6**: a:31,6852,6880,6907,6921,7171,7315,7342,7363,7624,7998,8096,8267,8928,8948,9004,9220,9524,9540,9572,9574,9582,9588,9595,9601,9607 t:13,795,940,3514,3842,4170
- **E7**: a:6859,6884,7172,7316,7346,7370,7628,7999,8097,8268,8930,8950,9006,9224,9528,9547 t:799,944,945,946,947,3521,3849,4173
- **E8**: a:3965,4212,4539,6851 t:996,1054,1562
- **E9**: a:10115,10126,10140,10154 t:5173,5212,5220
- **E10**: a:2777,3027,3177,4875,6835,6939,7155,7165,7293,7309,7992,8090,8261,8921,9565,9613 t:965,966
- **E11**: a:2776
- **E12**: a:8765,8766,8945,9008 t:951,4165
- **E13**: a:10040

Versions come from the [egui](https://github.com/emilk/egui/blob/0.38.1/CHANGELOG.md) and [eframe](https://github.com/emilk/egui/blob/0.38.1/crates/eframe/CHANGELOG.md) changelogs. Where the changelog does not name the exact method, the version is approximate. Each new API compiled against the 0.38.1 crates.

### Errors that appear only after the first pass

Fixing the first pass revealed more (measured). Expect these:

- Three more `rect_stroke` calls: a:4076, t:1124, t:1197.
- Float values in `CornerRadius`: a:6205 and a:6224 (pass `radar_rounding` directly, not inside `CornerRadius::same`); the `CornerRadius { nw, .. }` literals near t:2575 and t:4960 (use integers).
- `.show(ctx, ..)` on each panel: needs `&mut Ui`.
- Warnings: `Id::new` -> `Id::unique` (7 sites); `TextureHandle::size()` -> `resolution()` (t:4772, t:4777).

Half-pixel radii (1.5, 2.5, 3.5, 4.5, 5.5) must be rounded to integers. The trial rounded up.

### Popup snippet

```rust
// was: ui.memory_mut(|m| m.toggle_popup(id));
egui::Popup::toggle_id(ui.ctx(), id);
// was: egui::popup_below_widget(ui, id, &resp, close_behavior, |ui| { .. });
egui::Popup::from_response(&resp)
    .id(id)
    .open_memory(None) // keeps it open; the toggle above opens and closes it
    // only for the former AboveOrBelow::Above:
    .align(egui::RectAlign::TOP_START)
    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
    .width(resp.rect.width())
    .layout(egui::Layout::top_down_justified(egui::Align::LEFT))
    .show(|ui| { /* old body */ });
```

Do not use `Popup::from_toggle_button_response` and also keep `toggle_id`: the popup toggles twice and never opens (derived from `containers/popup.rs`).

### App snippet

eframe 0.38 replaces `App::update(ctx)` with `logic(ctx)` and `ui(ui)`. `ui` does not run while the window is minimized or occluded.

```rust
fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
    // old update() from its start (a:8767) to the end of the minimized/restore block
}
fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
    let ctx = &ui.ctx().clone();
    if self.was_minimized { return; }
    // rest of old update()
}
```

`render_timeline_dock` (t:930) and `render_event_drawer` (t:4131) take `ui: &mut egui::Ui` instead of `ctx`. Put `let ctx = &ui.ctx().clone();` inside the dock function for its `Area`. The floating dock and floating top bar use `ui.available_rect_before_wrap()`, so keep the order: event drawer, top bar, dock, central panel.

## 4. Behaviour changes that compile

The trial compared old and new binaries on a virtual X11 display (Xvfb, software OpenGL, empty config). "Seen" means observed there.

| # | Change | Evidence | Action |
|---|---|---|---|
| 1 | `ctx.any_popup_open()` exists but reads only popups already drawn in the current frame. The app asks at the start of the frame. | `context.rs`, `pass_state` (derived) | Use `egui::Popup::is_any_open(ctx)`. Used by Esc, top-bar peek, dock visibility, gesture block. |
| 2 | Translucent colours are darker. `from_rgba_unmultiplied` now multiplies in gamma space. | Seen: hairline pixel 173 -> 57; button fill (32,92,122) -> (22,42,54) | Add the helper below; 0.29 pixel values came back (seen). |
| 3 | Ctrl+Q now closes the app. | Seen: 0.29 stays open, 0.38 exits 0 | In `configure_dark_theme`: `ctx.options_mut(\|o\| o.quit_shortcuts.clear());` (seen to work). |
| 4 | Hidden window: `ui` stops. Playback tick, export toasts, patrol and GPU texture updates live there. `logic` runs again only if something asks for a repaint. Occluded is not the same as minimized, and the app only handles minimized. | `epi.rs`, `glow_integration.rs` (derived; not tested) | Move the playback tick and finished-export block into `logic`. At the end of `logic`: `if ctx.input(\|i\| i.viewport().visible()) == Some(false) { ctx.request_repaint_after(Duration::from_millis(250)); }`. Failover must keep running. |
| 5 | A `Frame` stroke now adds to its size (2 px wider and taller for a 1 px stroke). | `frame.rs` `total_margin` (measured); 1 px card growth seen | Check the 25 `.stroke(..)` calls in `app.rs` and `timeline_ui.rs` (some are buttons). Docked timeline: the docked frame now insets by 11/5 px, the floating one by 10/4 px (the code requires zero layout jump, see the comment at a:8998). Subtract 1 from the docked inner margin. |
| 6 | Text: new rasterizer with hinting; default body/button text 12.5 -> 13, monospace 12 -> 13. | `style/text_style.rs` (measured) | Check top-bar capsules at 800 px width: `select_top_bar_center_capsules` uses fixed widths. |
| 7 | Widgets: taller text fields, square checkboxes, rectangular slider handle. Dialogs have slightly different size. | Seen in Settings and Shortcuts | Accept or restyle. Check Settings and Shortcuts at the 800x500 minimum window size. |
| 8 | Menus close on any click inside by default. | Changelog 0.32 | Check each context menu and submenu. To keep one open, use `MenuButton` with `CloseOnClickOutside`. |
| 9 | Animation time 0.083 s -> 0.2 s. Scroll areas fade their edges. Drag-to-scroll only on touch screens. `Window` moves only by its title bar. | `style/mod.rs` (measured); changelog 0.34, 0.35 | Check feel. Set `style.animation_time = 1.0 / 12.0` to keep the old speed. |
| 10 | Scroll and trackpad input changed (phase, source, kinetic scroll). Wheel line speed is still 40. | `input_state` (measured) | Test wheel zoom on tiles and timeline, and touchpad pinch plus scroll. |
| 11 | IME and single-line `TextEdit` layout changed. | Changelog 0.34, 0.35, 0.38 | Test rename, save-view and time-jump fields: Enter, Esc, focus. |

Colour helper (put it in `timeline_ui.rs` and use it for every `Color32::from_rgba_unmultiplied` call: 57 lines in `app.rs`, 53 in `timeline_ui.rs`):

```rust
pub fn rgba_029(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    if a == 255 {
        return Color32::from_rgb(r, g, b);
    }
    let f = |v: u8| {
        egui::ecolor::gamma_u8_from_linear_f32(
            egui::ecolor::linear_f32_from_gamma_u8(v) * (f32::from(a) / 255.0),
        )
    };
    Color32::from_rgba_premultiplied(f(r), f(g), f(b), a)
}
```

Keeping the new darker look is a design choice for the owner. This guide recommends the 0.29 look, because a version upgrade should not change the design.

Platform layers: winit stays 0.30.13; raw-window-handle stays 0.6; `src/wayland_pinch.rs` compiled with no change; EGL, GLX, Wayland and X11 features of glutin stay on; glow goes 0.14 -> 0.17 (measured). The pinch thread uses eframe's Wayland display, so test pinch and clean exit on Wayland.

## 5. Security advisories

| Advisory | On 0.29 | On 0.38.1 |
|---|---|---|
| `ttf-parser`, RUSTSEC-2026-0192 | via `ab_glyph` <- `epaint` <- `egui` | gone |
| `paste`, RUSTSEC-2024-0436 | in `Cargo.lock` via `metal`; not in the Linux build tree | gone |
| `chrono`, RUSTSEC-2026-0543 | direct | stays |

Measured with `cargo tree` and `cargo audit`: 3 warnings on 0.29, 1 on 0.38.1.

### chrono

[RUSTSEC-2026-0543](https://rustsec.org/advisories/RUSTSEC-2026-0543) says unmaintained, all versions, no patched release. It is not a vulnerability report. It names `jiff` and `time` as alternatives.

Use in `src/`: `nvr_api.rs`, `playback.rs`, `app.rs`, `timeline_ui.rs`, `config.rs`, `p2p.rs`. It does: current local and UTC time; local-to-UTC conversion with daylight-saving handling (`config.rs:1050`, `nvr_api.rs:85`); parsing NVR date strings and RFC 3339; formatting for NVR requests and file names; date and duration arithmetic.

| Option | For | Against |
|---|---|---|
| Keep chrono, record the warning (recommended now) | No risk of time bugs | Warning stays |
| `jiff` (1.1.1) | Time zones and daylight-saving rules built in; closest fit | Rewrites date types in 6 files |
| `time` (0.3.55) | Mature | Weak named-time-zone support; local offset handling needs care (assumed, from general knowledge) |

Do a chrono replacement as a separate change. First add tests that pin today's results for the daylight-saving gap and overlap, and for every parsed NVR format.

## 6. Verification

```sh
cargo test                       # expect 112 passed
cargo build --release --locked
cargo audit                      # expect only RUSTSEC-2026-0543
```

Clippy was not installed on the trial machine.

Manual checks, on **both X11 and Wayland**, with real cameras, next to the 0.29 build:

1. Live grid, single view, 2x2 playback, live PiP, timeline scrub and zoom, event drawer resize.
2. Every popup: network, overflow (narrow window), grid layout, camera, speed, event filter, zoom preset, calendar, time jump. Each opens, closes on second click, outside click and Esc.
3. Context menus and submenus on tiles and event cards.
4. Zen mode and F11: top bar and dock appear at the edges and stay while a popup is open.
5. Keyboard shortcuts, including Esc order and no quit on Ctrl+Q.
6. Copy and paste in password and host fields; About-tab links.
7. Minimize, cover the window, switch workspace during playback and export; unplug the LAN to test failover while hidden.
8. Trackpad pinch and two-finger scroll (Wayland); mouse wheel (both).
9. CPU and memory over a long run; no constant repaint when idle.
10. Close the app: clean exit, no crash, no ffmpeg processes left.
11. Snap build and start.

## 7. Rollback and definition of done

Rollback: revert the migration commits, with `Cargo.toml` and `Cargo.lock` together. eframe persistence is off, so no saved UI state changes format.

Done when:

- the three commands in section 6 give the expected results with no new warnings;
- section 4 rows 1-5 are fixed (row 2 per the owner's choice) and rows 6-11 are checked;
- the manual checks pass on X11 and Wayland;
- the snap builds and starts.
