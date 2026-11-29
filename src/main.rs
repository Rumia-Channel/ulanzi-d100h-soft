//! ulanzi-d100h-soft: background tray app that bridges the Ulanzi D100H dial
//! to a local web UI and drives per-app key mappings. Design follows narou.rs:
//! tokio hosts axum + BLE worker + rule engine; tray runs its own Win32 loop.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ble;
mod config;
mod engine;
mod platform;
mod state;
#[cfg(windows)]
mod tray;
#[cfg(windows)]
mod usbip_ctl;
mod web;

use std::collections::VecDeque;
use std::io;
use std::process::ExitCode;
use std::sync::Arc;

use tokio::sync::{RwLock, broadcast, mpsc, watch};

use state::{AppState, BleRequest, UiStatus, generate_token};

const DEFAULT_PORT: u16 = 17771;

#[tokio::main]
async fn main() -> ExitCode {
    let port = std::env::var("ULANZI_D100H_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_PORT);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(listener) => listener,
        Err(error) => {
            report_bind_error(port, &error);
            return ExitCode::FAILURE;
        }
    };

    let token = generate_token();
    let url = format!("http://127.0.0.1:{port}/?token={token}");

    let (status_tx, _status_rx) = watch::channel(UiStatus::Scanning);
    let (feed_tx, _feed_rx) = broadcast::channel(256);
    let (ble_tx, ble_rx) = mpsc::unbounded_channel::<BleRequest>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (reload_tx, reload_rx) = watch::channel(());
    let config = Arc::new(RwLock::new(config::load()));

    let app = AppState {
        status: status_tx,
        device: Arc::new(RwLock::new(state::DeviceInfo::default())),
        feed_tx,
        feed: Arc::new(RwLock::new(VecDeque::new())),
        active_rule: Arc::new(RwLock::new(None)),
        ble_tx,
        token: token.clone(),
        shutdown: shutdown_tx,
        config: config.clone(),
        foreground: Arc::new(RwLock::new(String::new())),
        config_reload: reload_tx,
    };

    // Windows tray icon on its own thread (Win32 message loop).
    #[cfg(windows)]
    tray::spawn(url.clone(), token.clone(), port);

    // Open the injection backend now so permission problems show at startup.
    #[cfg(target_os = "linux")]
    match dial_linux::init_input() {
        Ok(backend) => println!("input injection: {backend}"),
        Err(error) => eprintln!("{error}"),
    }

    let server = axum::serve(listener, web::router(app.clone()));

    // BLE worker + rule engine + foreground watcher.
    let ble_task = tokio::spawn(ble::run(app.clone(), ble_rx));
    let focus_rx = platform::focus_events();
    // Emulated Speed Editor for Resolve jog/wheel commands (usbip-win2,
    // Windows only for now - usbip_ctl is win32-specific).
    #[cfg(windows)]
    let speed_editor = Some(usbip_ctl::run(shutdown_rx.clone()));
    #[cfg(not(windows))]
    let speed_editor = None::<dial_usbip::SpeedEditor>;
    let engine = engine::Engine::new(
        app.clone(),
        reload_rx,
        app.feed_tx.subscribe(),
        focus_rx,
        config,
        speed_editor,
    );
    let engine_task = tokio::spawn(engine.run());

    println!("ulanzi-d100h-soft listening on {url}");

    let mut shutdown = shutdown_rx;
    tokio::select! {
        result = server => {
            if let Err(error) = result {
                eprintln!("server error: {error}");
            }
        }
        _ = async { while !*shutdown.borrow() { if shutdown.changed().await.is_err() { break } } } => {}
    }
    ble_task.abort();
    engine_task.abort();
    ExitCode::SUCCESS
}

fn report_bind_error(port: u16, error: &io::Error) {
    let message = if error.kind() == io::ErrorKind::AddrInUse {
        format!(
            "ポート 127.0.0.1:{port} は使用中です。\n\
             すでに起動している場合は、タスクトレイから「終了」を選んでから再起動してください。"
        )
    } else {
        format!("127.0.0.1:{port} で Web UI を起動できませんでした。\n{error}")
    };
    eprintln!("ulanzi-d100h-soft: {message}");

    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

        let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
        let title: Vec<u16> = "ulanzi-d100h-soft — 起動エラー".encode_utf16().chain([0]).collect();
        // Both strings are null-terminated and live until the dialog closes.
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
    }
}
