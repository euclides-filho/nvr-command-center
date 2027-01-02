mod alerts;
mod app;
mod auth_gateway;
mod config;
mod event_playback;
mod home_security;
mod home_security_ui;
mod nvr_api;
mod p2p;
mod playback;
mod stream;
mod timeline_ui;
mod wayland_pinch;

use app::CameraViewerApp;
use auth_gateway::{AuthCircuitBreaker, AuthGateway};
use config::{harden_process_security, load_env_config, locate_env_file};
use eframe::egui;
use p2p::{is_lan_reachable, P2PTunnelManager};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use stream::scan_active_nvr_channels;

fn load_app_icon() -> Option<Arc<egui::IconData>> {
    let png_bytes = include_bytes!("../assets/icon.png");
    let img = image::load_from_memory(png_bytes).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(Arc::new(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }))
}

fn main() -> eframe::Result<()> {
    harden_process_security();

    let args: Vec<String> = std::env::args().collect();
    let env_path = locate_env_file();
    let mut env_cfg = load_env_config(&env_path);

    if args.iter().any(|a| a == "--version" || a == "-v") {
        println!("nvr-command-center v{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "NVR Command Center v{} (Native Rust + GPU + AI Playback + Cloud P2P)\n\
             Usage: rtsp-camera-viewer [OPTIONS]\n\n\
             Options:\n\
               --scan       Probe NVR channels 1..16 in parallel and exit\n\
               --version    Print version information\n\
               --help       Print this help message",
            env!("CARGO_PKG_VERSION")
        );
        return Ok(());
    }

    if args.iter().any(|a| a == "--scan") {
        let mut p2p_mgr = P2PTunnelManager::new();
        if !env_cfg.password.trim().is_empty()
            && !env_cfg.p2p_serial.trim().is_empty()
            && !env_cfg.use_tailscale
        {
            env_cfg.use_cloud_p2p = !is_lan_reachable(&env_cfg.host, env_cfg.port, 500);
        }
        if env_cfg.is_cloud_p2p_active() {
            let (rtsp_port, http_port) = p2p_mgr.ensure_started(
                &env_cfg.p2p_serial,
                &env_cfg.username,
                &env_cfg.password,
                env_cfg.port,
                env_cfg.http_port,
            );
            env_cfg.p2p_local_port = rtsp_port;
            env_cfg.p2p_local_http_port = http_port;
            let connected = p2p_mgr.is_connected_handle();
            let deadline = Instant::now() + Duration::from_secs(6);
            while !connected.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(60));
            }
        }

        println!(
            "Scanning channels 1..16 on {} ({})...",
            if env_cfg.is_cloud_p2p_active() {
                "Cloud P2P"
            } else {
                env_cfg.active_host()
            },
            env_cfg.brand
        );
        let auth_gw = AuthGateway::start(AuthCircuitBreaker::new())
            .expect("Failed to start local AuthGateway");
        let active = scan_active_nvr_channels(&env_cfg, &auth_gw, 16);
        println!("Active channels ({}): {:?}", active.len(), active);
        return Ok(());
    }

    let app_id = if std::env::var_os("SNAP").is_some() {
        "nvr-command-center_nvr-command-center"
    } else {
        "rtsp-camera-viewer"
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(app_id)
        .with_title(format!(
            "NVR Command Center v{} - {} Cameras ({})",
            env!("CARGO_PKG_VERSION"),
            env_cfg.num_cameras,
            if env_cfg.is_cloud_p2p_active() {
                "Cloud P2P"
            } else {
                env_cfg.active_host()
            }
        ))
        .with_inner_size([1600.0, 920.0])
        .with_min_inner_size([800.0, 500.0]);

    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "NVR Command Center",
        native_options,
        Box::new(move |cc| Ok(Box::new(CameraViewerApp::new(cc, env_path, env_cfg)))),
    )
}

#[cfg(test)]
mod asset_png_tests {
    use super::load_app_icon;

    /// FNV-1a 64-bit over decoded RGBA bytes: a deterministic fingerprint of decoder output.
    fn fnv1a64(bytes: &[u8]) -> u64 {
        bytes
            .iter()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
    }

    /// Every PNG in assets/ must decode with the pinned image crate to the recorded
    /// dimensions and pixel fingerprint. A PNG with no recorded entry fails the test.
    #[test]
    fn asset_pngs_decode_to_recorded_dimensions() {
        // (file, width, height, fnv1a64 of RGBA8 bytes) recorded from image 0.25.5.
        const EXPECTED: &[(&str, u32, u32, u64)] = &[("icon.png", 256, 256, 9318062744770938987)];
        let mut checked = 0;
        for entry in std::fs::read_dir("assets").expect("assets/ is readable") {
            let path = entry.expect("readable dir entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("png") {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).expect("utf-8 name").to_string();
            let bytes = std::fs::read(&path).expect("readable png");
            let rgba = image::load_from_memory(&bytes)
                .unwrap_or_else(|e| panic!("{name} failed to decode: {e}"))
                .into_rgba8();
            let (w, h) = rgba.dimensions();
            let &(_, ew, eh, efp) = EXPECTED
                .iter()
                .find(|(n, ..)| *n == name)
                .unwrap_or_else(|| panic!("no recorded dimensions for assets/{name}"));
            assert_eq!((w, h), (ew, eh), "assets/{name} dimensions");
            assert_eq!(fnv1a64(rgba.as_raw()), efp, "assets/{name} pixel fingerprint");
            checked += 1;
        }
        assert_eq!(checked, EXPECTED.len(), "every recorded asset PNG must exist in assets/");

        let icon = load_app_icon().expect("embedded app icon decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
    }
}
