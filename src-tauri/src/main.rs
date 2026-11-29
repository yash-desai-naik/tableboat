// No console window in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ai;
mod cmd_backup;
mod cmd_export;
mod cmd_schema;
mod cmd_sync;
mod commands;
mod settings;
mod state;
mod update;

// The window-free core (connections, databases, paths), shared with the `tb` command line.
use tableboat_core::{conn, db, paths};
use tauri::{Manager, WindowEvent};

/// Reopen the extra windows that were open when Tableboat last closed, each with its
/// connection (when "reconnect at start-up" is on). Like the main window, connections that ask
/// for their password every time are skipped, so there is no surprise prompt.
fn reopen_windows(app: &tauri::AppHandle) {
    if !app.state::<settings::SettingsStore>().current().reopen_last_connection {
        return;
    }
    let store = app.state::<conn::store::ConnectionStore>();
    for id in state::saved_windows() {
        let Some(c) = store.get(&id) else { continue };
        if !c.save_password && c.engine != conn::model::Engine::Sqlite {
            continue;
        }
        let _ = commands::open_window(app, Some(id));
    }
}

/// `--connect <id>` (or `--connect=<id>`): open that saved connection (`tb open <connection>`).
fn connect_arg(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--connect" {
            return it.next().cloned();
        }
        if let Some(id) = a.strip_prefix("--connect=") {
            return Some(id.to_string());
        }
    }
    None
}

/// The connection asked for on the command line at start-up, for the main window (taken once).
#[derive(Default)]
struct LaunchConnect(std::sync::Mutex<Option<String>>);

#[tauri::command]
fn take_launch_connection(launch: tauri::State<'_, LaunchConnect>) -> Option<String> {
    launch.0.lock().unwrap().take()
}

fn main() {
    let launch = connect_arg(&std::env::args().collect::<Vec<_>>());
    tauri::Builder::default()
        // One process for every window: a second launch focuses the running app instead
        // of starting another WebView2 browser process. With --connect (tb open), the running
        // app opens that connection in a new window.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if let Some(id) = connect_arg(&args) {
                let app = app.clone();
                // Not on this (main) thread: building a window here would deadlock.
                tauri::async_runtime::spawn(async move {
                    let _ = commands::open_window(&app, Some(id));
                });
                return;
            }
            if let Some(window) = app.webview_windows().values().next() {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .manage(LaunchConnect(std::sync::Mutex::new(launch)))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(update::UpdateState::default())
        .setup(|app| {
            // Fit the screen, centered; the UI then maximizes and shows the window once it has
            // painted (no white flash), so "Restore Down" returns to this size and place.
            if let Some(main) = app.get_webview_window("main") {
                commands::place_centered(&main, None);
            }
            conn::secrets::init()?;
            let dir = paths::data_dir()?;
            app.manage(settings::SettingsStore::load()?);
            app.manage(conn::store::ConnectionStore::load(&dir)?);
            app.manage(db::Sessions::default());
            app.manage(db::query::Runs::default());
            app.manage(db::results::ResultStore::default());
            app.manage(ai::ClaudeHub::default());
            app.manage(state::WindowList::default());
            reopen_windows(app.handle());
            update::start_background_checks(app.handle().clone());
            Ok(())
        })
        .on_window_event(|window, event| {
            // A window's database sessions (and SSH tunnels) close with it.
            if let WindowEvent::Destroyed = event {
                let app = window.app_handle().clone();
                let label = window.label().to_string();
                app.state::<db::results::ResultStore>().free_window(&label);
                tauri::async_runtime::spawn(async move {
                    ai::stop_window(&app.state::<ai::ClaudeHub>(), &label).await;
                    app.state::<db::Sessions>().close_window(&label).await;
                    // Forget a window closed on its own; when the whole app is closing (all
                    // windows within a moment), the process ends first and the list is kept.
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    if !app.webview_windows().is_empty() {
                        app.state::<state::WindowList>().set(&label, None);
                    }
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            settings::get_settings,
            update::update_check,
            update::update_status,
            update::update_install,
            state::open_releases_page,
            settings::update_settings,
            commands::connections_list,
            commands::connection_save,
            commands::connection_delete,
            commands::connection_duplicate,
            commands::connection_parse_url,
            commands::connection_url,
            commands::connections_export,
            commands::connections_import,
            commands::connection_test,
            commands::sqlite_create_file,
            commands::session_open,
            commands::session_close,
            commands::window_new,
            commands::window_fit_restore,
            take_launch_connection,
            commands::meta_databases,
            commands::meta_objects,
            commands::meta_search,
            commands::meta_ddl,
            commands::meta_refresh,
            commands::meta_columns,
            commands::query_run,
            commands::query_cancel,
            commands::result_rows,
            commands::result_sort,
            commands::result_filter,
            commands::result_copy,
            commands::result_export,
            commands::result_free,
            commands::result_documents,
            commands::result_document_text,
            commands::document_replace,
            commands::document_delete,
            commands::document_insert,
            commands::table_columns,
            commands::table_preview,
            commands::table_save,
            ai::claude_status,
            ai::claude_send,
            ai::claude_stop,
            ai::claude_new,
            ai::claude_permission_reply,
            ai::ui_reply,
            ai::claude_sessions,
            ai::claude_session_messages,
            ai::claude_set_context,
            ai::read_attachment,
            ai::voice_typing,
            state::state_read,
            state::state_write,
            state::open_settings_file,
            state::app_paths,
            state::open_app_folder,
            // Schema: ER diagram and designer (cmd_schema.rs).
            cmd_schema::schema_load,
            cmd_schema::schema_plan,
            cmd_schema::schema_apply,
            cmd_schema::schema_save_file,
            // Export of tables and databases (cmd_export.rs).
            cmd_export::export_targets,
            cmd_export::export_run,
            cmd_export::export_cancel,
            cmd_export::export_reveal,
            // Sync between connections (cmd_sync.rs).
            cmd_sync::sync_open,
            cmd_sync::sync_close,
            cmd_sync::sync_plan,
            cmd_sync::sync_apply,
            cmd_sync::sync_cancel,
            cmd_sync::sync_open_backups,
            // Scheduled backups (cmd_backup.rs).
            cmd_backup::backup_list,
            cmd_backup::backup_save,
            cmd_backup::backup_delete,
            cmd_backup::backup_run,
            cmd_backup::backup_open_folder,
            cmd_backup::backup_log,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Tableboat");
}
