pub mod tray;
pub mod window;

pub fn setup(app: &mut tauri::App<tauri::Wry>) -> Result<(), Box<dyn std::error::Error>> {
    crate::app_events::init_app_handle(app.handle().clone());

    // Every build logs to a file (stdout + app log dir, one rotated file):
    // this host runs third-party plugins that crash, and a release user
    // needs something to attach to a bug report.
    app.handle().plugin(
        tauri_plugin_log::Builder::default()
            .clear_format()
            .format(|out, message, record| {
                let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
                let thread = std::thread::current();
                out.finish(format_args!(
                    "[{}][{}][{}][thread={:?} name={}] {}",
                    timestamp,
                    record.level(),
                    record.target(),
                    thread.id(),
                    thread.name().unwrap_or("unnamed"),
                    message
                ));
            })
            .level(if cfg!(debug_assertions) { log::LevelFilter::Debug } else { log::LevelFilter::Info })
            // libDF warns "Possible clipping detected" on every 10 ms hop of
            // a hot input, from the inference thread: keep its errors only
            // (its load-time info lines go too; ours cover the load).
            .level_for("df::tract", log::LevelFilter::Error)
            .max_file_size(2 * 1024 * 1024)
            .rotation_strategy(tauri_plugin_log::RotationStrategy::KeepOne)
            .build(),
    )?;
    // Marks each process start in the shared log file: without it a restart
    // after a native plugin crash reads like a second restore_session call
    // in the same run.
    log::info!("ReLightHost {} started (pid {})", app.package_info().version, std::process::id());
    // Capture which VST3 plugin(s), if any, were still active when the
    // previous run ended uncleanly (see crash_marker docs), before any
    // plugin loads. Here, not in `run()`: a second launch exits in the
    // single-instance plugin before setup, so it can't wipe the running
    // instance's marker.
    crate::core::crash_marker::take_unclean_exit_plugins();
    // Device-loss / reconnect handling must run even while the window is
    // hidden in the tray, so it can't wait for the UI's first audio command.
    {
        use tauri::Manager;
        crate::commands::audio::ensure_housekeeping(app.state::<crate::AppState>().inner());
    }

    tray::setup_tray(app)?;
    window::setup_main_window(app)?;
    Ok(())
}
