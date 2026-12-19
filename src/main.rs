// No console window for release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;
use zawsql::app::Server;
use zawsql::options::{AppOptions, HELP_TEXT};
use zawsql::{browser, updater};

// The native window must live on the main thread; the server runs on the runtime's threads.
fn main() -> ExitCode {
    #[cfg(windows)]
    attach_console();
    // Started from a downloaded update to put itself in place of the executable (see updater::apply_update).
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() >= 4 && args[0] == "--apply-update" {
        return ExitCode::from(updater::apply_update(&args));
    }

    let opts = match AppOptions::from_env() {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    if opts.show_help {
        println!("{HELP_TEXT}");
        return ExitCode::SUCCESS;
    }
    updater::cleanup_leftovers();

    let runtime = tokio::runtime::Runtime::new().expect("the async runtime starts");
    let server = match runtime.block_on(Server::start(opts.clone())) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let app = server.app.clone();
    let url = app.launch_url(false);
    println!("ZawSQL is running at {url}");
    println!("Configuration directory: {}", opts.config_dir.display());

    let a = app.clone();
    runtime.spawn(async move {
        shutdown_signal().await;
        a.stopping.cancel();
    });
    // In every mode: windows that stop pinging lose their manual-commit transactions.
    let a = app.clone();
    runtime.spawn(async move { a.heartbeat.monitor(a.stopping.clone()).await });

    let native = !opts.no_browser && !opts.use_browser;
    if native {
        if app.window.run(&url, app.stopping.clone(), app.saved_zoom()) {
            // The window was closed (or File > Exit, or installing an update, closed it).
            runtime.block_on(server.stop());
            return ExitCode::SUCCESS;
        }
        app.updater.window_unavailable(); // an update restarts into the same kind of window
    }
    if !opts.no_browser {
        // After an update a browser window reloads by itself; a native window closed with the previous process.
        // The browser's command line is readable by other users of the machine: it gets a one-time code, not the token.
        if !opts.attach || native {
            browser::launch(&app.launch_url(true), &opts);
        }
        app.heartbeat.exit_when_closed(!opts.keep_alive);
    }
    runtime.block_on(server.run());
    ExitCode::SUCCESS
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM can be handled");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
    }
    #[cfg(not(unix))]
    if tokio::signal::ctrl_c().await.is_err() {
        zawsql::util::warn("Ctrl+C can't be handled.");
        std::future::pending::<()>().await;
    }
}

/// Started from a terminal, --help and the URL are printed there (a windowed program has no console of its own).
#[cfg(windows)]
fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: no pointers involved; failing (no parent console) is fine.
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}
