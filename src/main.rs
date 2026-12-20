#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod account;
mod diagnostics;
mod news;
mod refresh;
mod storage;
mod tray;

mod google_antigravity;
mod provider;
mod registry;
include!("desktop.rs");

#[tauri::command]
fn open_post(link: String) -> Result<(), String> {
    if !news::official_article(&link) {
        return Err("공식 게시물 주소를 확인할 수 없습니다.".into());
    }
    open::that_detached(link).map_err(|_| "원문 열기 실패".into())
}

fn main() -> std::io::Result<()> {
    #[cfg(windows)]
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(google_antigravity::PROBE_EVENT_ARG))
    {
        return google_antigravity::forward_probe_event();
    }
    if provider::helper_entry() {
        return Ok(());
    }
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(news::FETCH_ARG)) {
        return news::write_feed();
    }
    diagnostics::start();
    std::panic::set_hook(Box::new(|_| diagnostics::event("runtime", "panic")));
    // Account reads mostly wait on child processes and network I/O.
    let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(2));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .expect("desktop async runtime");
    tauri::async_runtime::set(runtime.handle().clone());
    let built = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            state,
            refresh,
            login,
            google_connect,
            confirm_google_bind,
            confirm_google_login,
            copy_google_login_command,
            google_cli_status,
            open_google_cli_install,
            cancel_login,
            set_refresh_mode,
            open_post,
            manage_account,
            connect_profile,
            open_usage,
            tray::diagnostic_status,
            tray::open_logs,
            tray::retry_tray,
            tray::quit_app
        ])
        .setup(|app| {
            tray::setup(app.handle());
            #[cfg(target_os = "macos")]
            {
                extern "C" {
                    fn quota_observe_displays(callback: extern "C" fn());
                }
                unsafe {
                    quota_observe_displays(diagnostics::displays);
                }
                diagnostics::displays();
            }
            let Ok(dir) = app.path().app_local_data_dir() else {
                diagnostics::event("account_store", "path_unavailable");
                return Ok(());
            };
            app.manage(Desktop::new(dir));
            tauri::async_runtime::spawn(schedule_account(app.handle().clone()));
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let desktop = handle.state::<Desktop>();
                loop {
                    let delay = desktop.news.tick().await;
                    panel_changed(&handle);
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => (),
                        _ = desktop.rss_wake.notified() => (),
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!());
    let Ok(app) = built else {
        diagnostics::event("runtime", "build_failed");
        std::process::exit(1);
    };
    #[cfg(target_os = "macos")]
    let app = {
        let mut app = app;
        app.set_activation_policy(tauri::ActivationPolicy::Accessory);
        app.set_dock_visibility(false);
        app
    };
    app.run(|app, event| match event {
        #[cfg(target_os = "macos")]
        tauri::RunEvent::Reopen { .. } => {
            diagnostics::event("reopen", "requested");
            diagnostics::displays();
            tray::open(app);
        }
        tauri::RunEvent::Exit => {
            if let Some(desktop) = app.try_state::<Desktop>() {
                google_antigravity::cleanup_temp_artifacts(&desktop.dir);
            }
            diagnostics::event("exit", "ok");
        }
        tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::Destroyed,
            ..
        } => diagnostics::event("panel_close", "ok"),
        // The last panel was destroyed; the tray's explicit Quit uses Some(0).
        #[cfg(not(target_os = "linux"))]
        tauri::RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        tauri::RunEvent::Resumed
        | tauri::RunEvent::WindowEvent {
            event: tauri::WindowEvent::Focused(true),
            ..
        } => {
            if let Some(desktop) = app.try_state::<Desktop>() {
                desktop.schedule_changed.notify_one();
                desktop.rss_wake.notify_one();
            }
        }
        _ => (),
    });
    Ok(())
}
