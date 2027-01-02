// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;
mod logging;

use tauri::Manager;
use tauri::menu::{Menu, MenuItem, Submenu};

#[tauri::command]
fn app_version() -> String {
    format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"))
}

/// The DMA-BUF workaround applies only when the NVIDIA proprietary driver
/// is present and the user has not set the variable themselves — a
/// user-exported value always wins.
fn needs_dmabuf_workaround(nvidia_driver: bool, user_set: bool) -> bool {
    nvidia_driver && !user_set
}

/// WebKitGTK's DMA-BUF renderer cannot allocate GBM buffers against the
/// NVIDIA proprietary driver: the webview paints nothing — a blank window
/// with "Failed to create GBM buffer ... Invalid argument" in the log.
/// Neither WebKit nor Tauri auto-disables it (webkit#262607, tauri#13493),
/// so affected apps set the escape hatch themselves before GTK starts.
/// `WEBKIT_DMABUF_RENDERER_FORCE_SHM=1` is the milder knob — GPU
/// acceleration kept — when the blank-window fix is not what matters.
fn apply_dmabuf_workaround() {
    let nvidia = std::path::Path::new("/proc/driver/nvidia/version").exists()
        || std::path::Path::new("/sys/module/nvidia").exists();
    let user_set = std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_some();
    if needs_dmabuf_workaround(nvidia, user_set) {
        // SAFETY: main() has spawned no threads and GTK is not initialized.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
}

fn main() {
    apply_dmabuf_workaround();
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_deep_link::init())
        .on_menu_event(|app, event| {
            if event.id() == "quit" {
                app.exit(0);
            }
        })
        .invoke_handler(tauri::generate_handler![
            app_version,
            commands::probe_homeserver,
            commands::login_password,
            commands::login_sso,
            commands::resume_session,
            commands::list_devices,
            commands::security_status,
            commands::delete_devices,
            commands::bootstrap_cross_signing,
            commands::enable_encryption,
            commands::create_room,
            commands::join_room,
            commands::search_public_rooms,
            commands::invite_details,
            commands::accept_invite,
            commands::decline_invite,
            commands::leave_room,
            commands::forget_room,
            commands::set_marked_unread,
            commands::clear_room_unread,
            commands::list_members,
            commands::kick_member,
            commands::ban_member,
            commands::invite_member,
            commands::start_dm,
            commands::room_settings,
            commands::set_room_name,
            commands::set_room_topic,
            commands::upload_room_avatar,
            commands::remove_room_avatar,
            commands::set_history_visibility,
            commands::set_guest_access,
            commands::room_aliases,
            commands::set_canonical_alias,
            commands::add_room_alias,
            commands::remove_room_alias,
            commands::backup_status,
            commands::enable_backup,
            commands::restore_backup,
            commands::list_verifications,
            commands::start_verification,
            commands::accept_verification,
            commands::decline_verification,
            commands::start_sas,
            commands::confirm_sas,
            commands::mismatch_sas,
            commands::cancel_sas,
            commands::logout,
            commands::get_room_list,
            commands::get_space_tree,
            commands::get_space_rooms,
            commands::create_space,
            commands::add_room_to_space,
            commands::remove_room_from_space,
            commands::list_space_children,
            commands::get_sync_status,
            commands::select_room,
            commands::load_older_messages,
            commands::jump_to_event,
            commands::jump_to_latest,
            commands::open_thread,
            commands::load_thread_older,
            commands::close_thread,
            commands::open_thread_list,
            commands::load_more_thread_list,
            commands::send_message,
            commands::upload_media,
            commands::upload_files,
            commands::list_stickers,
            commands::send_sticker,
            commands::create_poll,
            commands::vote_poll,
            commands::retry_message,
            commands::react_to_message,
            commands::edit_message,
            commands::set_typing,
            commands::render_markdown,
            commands::mark_room_read,
            commands::request_media,
            commands::request_preview_media,
            commands::download_media,
        ])
        .setup(|app| {
            let paths = taqueti_core::paths::Paths::from_env()?;
            let config = taqueti_core::config::Config::ensure_file(&paths.config_file())?;
            app.manage(
                logging::init(&paths.logs_dir(&config.profile), &config.logging.level)
                    .map_err(|err| err.to_string())?,
            );
            let storage = taqueti_core::storage::Storage::init(config, &paths)?;
            app.manage(commands::ShellState::new(
                &paths,
                &storage.config().profile,
                storage.media_cache(),
            ));
            app.state::<commands::ShellState>()
                .start_media_forwarder(app.handle());
            app.state::<commands::ShellState>()
                .start_verification_forwarder(app.handle());

            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let file_menu = Submenu::with_items(app, "File", true, &[&quit])?;
            let menu = Menu::with_items(app, &[&file_menu])?;
            menu.set_as_app_menu()?;

            tracing::info!(
                identifier = taqueti_core::APP_IDENTIFIER,
                version = taqueti_core::VERSION,
                profile = %storage.config().profile,
                "taqueti shell ready"
            );

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmabuf_workaround_applies_only_on_nvidia_without_user_override() {
        assert!(needs_dmabuf_workaround(true, false));
        assert!(!needs_dmabuf_workaround(true, true));
        assert!(!needs_dmabuf_workaround(false, false));
        assert!(!needs_dmabuf_workaround(false, true));
    }
}
