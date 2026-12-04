// No console window next to the GUI on Windows (debug builds keep it for logs).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod cli;
mod client;
mod config;
mod media;
mod media_opts;
mod mpv;
mod net;
mod trust;
mod update;
mod view;

use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui;

fn main() -> eframe::Result {
    let cli = match cli::parse(std::env::args().skip(1)) {
        cli::Parsed::Run(c) => c,
        cli::Parsed::Exit(msg) => {
            attach_console();
            print!("{msg}");
            std::process::exit(if msg.starts_with("error:") { 2 } else { 0 });
        }
        cli::Parsed::Update => {
            attach_console();
            std::process::exit(update::run_cli());
        }
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    let cfg_path = std::env::var_os("SYNCPLAY_RS_CONFIG")
        .map(Into::into)
        .unwrap_or_else(config::default_config_path);
    let mut cfg = match config::Config::load_from(cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Couldn't read Syncplay config, using defaults: {e:#}");
            config::Config::default()
        }
    };

    let mut cli = cli;
    let mut warnings = std::mem::take(&mut cli.warnings);
    let mut initial_opts = media_opts::MediaOpts::default();
    if cli.file.is_some() {
        // Per-file options (subtitles, referrer, title) belong to that file and
        // get shared with the room, rather than applying to everything mpv plays.
        let (opts, rest, w) = media_opts::MediaOpts::extract_from_args(&cli.player_args);
        initial_opts = opts;
        cli.player_args = rest;
        warnings.extend(w);
    }
    cli.apply(&mut cfg);
    let startup = client::Startup {
        file: cli.file.clone(),
        media_opts: initial_opts,
        warnings,
    };

    let view = Arc::new(Mutex::new(view::View::default()));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("Syncplay-rs")
            .with_inner_size([1150.0, 780.0])
            .with_min_inner_size([700.0, 450.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    // On Ctrl-C / SIGTERM, close the window like the user would, so the
    // runtime shuts down normally and mpv gets killed with it.
    let ui_ctx: Arc<OnceLock<egui::Context>> = Arc::default();
    let signal_tx = cmd_tx.clone();
    let signal_ctx = ui_ctx.clone();
    runtime.spawn(async move {
        wait_for_termination().await;
        let _ = signal_tx.send(view::Cmd::Shutdown);
        if let Some(ctx) = signal_ctx.get() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            ctx.request_repaint();
        }
        // Fallback if the UI is wedged.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        std::process::exit(130);
    });

    let handle = runtime.handle().clone();
    let result = eframe::run_native(
        "Syncplay-rs",
        options,
        Box::new(move |cc| {
            let _ = ui_ctx.set(cc.egui_ctx.clone());
            handle.spawn(client::run(
                cfg.clone(),
                startup,
                view.clone(),
                cc.egui_ctx.clone(),
                cmd_rx,
            ));
            Ok(Box::new(app::App::new(&cfg, view, cmd_tx)))
        }),
    );
    runtime.shutdown_timeout(std::time::Duration::from_millis(500));
    result
}

/// Release builds on Windows are GUI apps with no console of their own, so
/// output for `--version`, `--help` and `--update` would go nowhere. Attach
/// to the terminal they were started from, if any.
fn attach_console() {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn AttachConsole(process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        // SAFETY: plain Win32 call; failing (no parent console) is harmless.
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

async fn wait_for_termination() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut hup = signal(SignalKind::hangup()).expect("SIGHUP handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
