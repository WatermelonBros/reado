//! Reado desktop backend.
//!
//! The Rust side is intentionally thin: it exposes filesystem, git and search
//! primitives as Tauri commands and lets the React frontend own the experience.
//! Persistence of recent projects, settings and per-project session state lives
//! in the frontend (localStorage + `.reado/*.json`).

mod annotations;
mod anywhere;
mod bookmarks;
mod cli;
mod crash;
mod defaults;
mod editorconfig;
mod encoding;
mod error;
mod fileopen;
mod forge;
mod format;
mod fs;
mod git;
mod history;
mod index;
mod instance_args;
mod log;
mod lsp;
mod mascot;
mod menu;
mod ovsx;
mod pairing;
mod preview;
#[cfg(target_os = "macos")]
mod preview_mac;
mod proc;
mod progress;
mod pty;
mod reasoning;
mod search;
mod semantic;
mod sessions;
mod symbols;
mod testing;
mod vault;
mod watcher;

pub use instance_args::register_arg_handler;

/// Reado Anywhere's hooks for a build that carries it beyond the local network:
/// hand over a connection that came another way, serve a public hostname's
/// certificate, and revoke what paired remotely. See `anywhere/remote.rs`.
pub mod anywhere_remote {
    pub use crate::anywhere::remote::{is_running, remote_host, revoke_remote, serve, set_remote};
}

/// Build and run the Tauri application.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    run_with(|builder| builder)
}

/// Build and run the application, letting a build that embeds Reado extend it.
///
/// `extend` receives the builder with every core plugin, state and handler already
/// configured, and runs last, so single-instance stays the first plugin. Add
/// capabilities as *plugins* (each carries its own commands and setup): calling
/// `invoke_handler`, `setup` or `on_window_event` here would replace the core's.
/// To receive links the OS opens while Reado runs, call [`register_arg_handler`].
pub fn run_with(extend: impl FnOnce(tauri::Builder<tauri::Wry>) -> tauri::Builder<tauri::Wry>) {
    // Two things in this process speak TLS — the Anywhere server and the
    // extension marketplace's HTTP client — and rustls refuses to guess which
    // crypto provider to use when more than one is compiled in. Pin it once,
    // here, rather than letting whichever initialises first decide.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let builder = tauri::Builder::default()
        // Single-instance MUST be the first plugin: a second launch (e.g. the OS
        // opening a file with Reado while it's running) forwards its argv here
        // instead of spawning a rival process, and we open the file(s) in-place.
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            let (files, rest) = instance_args::split(argv.get(1..).unwrap_or_default());
            for p in &files {
                fileopen::open_path(app, p);
            }
            instance_args::forward(app, &rest);
        }))
        // No click script: the plugin injects it into *every* webview, the browser
        // pane included, where it cancelled each `target="_blank"` click and tried
        // to IPC a page that has no IPC, so the link did nothing. Reado's own links
        // are routed by `navGuard.ts` already.
        .plugin(
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        // Native clipboard read/write so the terminal's paste doesn't go through
        // the webview Clipboard API — on Windows that pops a WebView2 permission
        // prompt naming the origin ("tauri.localhost"), not the app.
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(setup)
        .manage(pty::PtyState::default())
        .manage(mascot::HitRect::default())
        .manage(mascot::Park::default())
        .manage(fileopen::OpenQueue::default())
        .manage(anywhere::AnywhereState::default())
        .manage(lsp::LspState::default())
        .manage(git::BlameCache::default())
        .manage(git::DiffToolApprovals::default())
        .manage(symbols::SymbolCache::default())
        .manage(menu::LastFocused::default())
        .manage(watcher::WatcherState::default())
        .on_window_event(on_window_event)
        .invoke_handler(tauri::generate_handler![
            crash::crash_reports_available,
            crash::set_crash_reports,
            crash::report_error,
            fs::list_dir,
            fs::list_files,
            fs::read_file,
            fs::write_file,
            fs::create_file,
            fs::create_dir,
            fs::move_path,
            fs::trash_path,
            fs::import_paths,
            fs::allow_project_assets,
            fs::write_settings_file,
            fs::read_settings_file,
            editorconfig::editor_config_for,
            encoding::list_encodings,
            fs::resolve_import,
            fs::resolve_path,
            fs::doc_links,
            fs::clipboard_image_to_temp,
            git::git_info,
            git::git_branches,
            git::git_checkout,
            git::git_status,
            git::git_refs,
            git::git_show_ref,
            git::git_diff_base,
            git::git_diff_lines,
            git::git_diff_tools,
            git::git_confirm_diff_tool,
            git::git_specialized_diff,
            git::git_working_diff_lines,
            git::git_file_hunks,
            git::git_apply_patch,
            git::git_conflict_regions,
            git::git_resolve_conflict,
            git::git_merge_abort,
            git::git_rebase_abort,
            git::git_file_history,
            history::history_list,
            menu::window_hide_title_text,
            history::history_read,
            git::git_head,
            git::git_stage,
            git::git_unstage,
            git::git_stage_all,
            git::git_unstage_all,
            git::git_discard,
            git::git_discard_all,
            git::git_commit,
            git::git_head_is_pushed,
            git::git_amend,
            git::git_revert,
            git::git_cherry_pick,
            git::git_tags,
            git::git_tag_create,
            git::git_tag_delete,
            git::git_remotes,
            git::git_remote_add,
            git::git_remote_remove,
            git::git_merge,
            git::git_rebase,
            git::git_rebase_commits,
            git::git_rebase_interactive,
            git::git_sequencer,
            git::git_sequencer_continue,
            git::git_worktrees,
            git::git_worktree_add,
            git::git_worktree_remove,
            git::git_submodules,
            git::git_submodule_update,
            git::git_signing,
            git::git_set_signing,
            git::git_signing_check,
            git::git_graph,
            testing::discover_tests,
            git::git_blame,
            git::git_create_branch,
            git::git_fetch,
            git::git_pull,
            git::git_push,
            git::git_sync,
            git::git_stash,
            git::git_stash_list,
            git::git_stash_pop,
            git::git_stash_apply,
            git::git_stash_drop,
            search::search_text,
            semantic::semantic_rebuild,
            semantic::semantic_reindex_file,
            semantic::semantic_query,
            search::replace_text,
            search::replace_in_file,
            search::restore_backups,
            search::write_lines,
            search::write_backed,
            symbols::find_definition,
            symbols::list_symbols,
            format::format_file,
            format::formatter_status,
            ovsx::ovsx_search,
            ovsx::ovsx_install,
            ovsx::ovsx_installed,
            ovsx::ovsx_latest,
            ovsx::ovsx_readme,
            ovsx::ovsx_uninstall,
            ovsx::ext_read,
            ovsx::ext_asset,
            cli::install_cli,
            cli::cli_installed,
            mascot::mascot_show,
            mascot::mascot_monitors,
            mascot::mascot_hit_rect,
            mascot::mascot_raise,
            annotations::create_comment,
            annotations::list_comments,
            annotations::list_archived,
            annotations::update_comment,
            annotations::add_reply,
            annotations::set_comment_state,
            annotations::block_comment,
            annotations::answer_blocked,
            annotations::comment_writer,
            annotations::delete_comment,
            annotations::add_reado_gitignore,
            annotations::read_project_config,
            annotations::read_reado_file,
            annotations::write_project_config,
            annotations::reanchor_file,
            annotations::set_anchor,
            reasoning::reasoning_read,
            reasoning::reasoning_clear,
            sessions::session_create,
            sessions::session_list,
            sessions::session_get,
            sessions::session_set_file_state,
            sessions::session_set_position,
            sessions::session_accept_proposal,
            sessions::session_set_proposal_state,
            sessions::session_add_decision,
            sessions::session_set_file_summary,
            sessions::session_set_summary,
            sessions::session_accept_route_change,
            sessions::session_discard_route_change,
            sessions::session_close,
            sessions::session_delete,
            git::git_changed_files,
            forge::detect_forge,
            forge::forge_cli_present,
            forge::forge_list_prs,
            forge::forge_checkout_pr,
            forge::forge_fetch_pr,
            forge::forge_submit_review,
            forge::forge_pull_threads,
            forge::forge_resolve_thread,
            index::rebuild_index,
            progress::list_read,
            progress::set_read,
            progress::get_read_snapshot,
            bookmarks::get_bookmarks,
            bookmarks::set_bookmarks,
            watcher::start_watching,
            pty::pty_spawn,
            pty::pty_default_shell,
            pty::pty_write,
            pty::pty_resize,
            pty::pty_foreground,
            pty::pty_kill,
            lsp::lsp_start,
            lsp::lsp_init_options,
            lsp::angular_root,
            lsp::lsp_send,
            lsp::lsp_stop,
            lsp::lsp_installed,
            lsp::lsp_installed_all,
            lsp::linux_package_manager,
            anywhere::anywhere_enable,
            anywhere::anywhere_disable,
            anywhere::anywhere_status,
            anywhere::anywhere_set_project,
            anywhere::anywhere_clear_project,
            anywhere::anywhere_set_recents,
            anywhere::anywhere_publish_loop,
            anywhere::anywhere_publish_agent,
            anywhere::anywhere_notify,
            anywhere::anywhere_devices,
            anywhere::anywhere_revoke,
            anywhere::anywhere_revoke_all,
            anywhere::anywhere_new_pairing,
            anywhere::anywhere_set_lifetimes,
            anywhere::anywhere_config,
            anywhere::anywhere_interfaces,
            anywhere::anywhere_set_bind,
            anywhere::anywhere_set_mdns,
            anywhere::anywhere_set_remote_terminal,
            anywhere::anywhere_pair_answer,
            log::log_record,
            log::log_path,
            log::log_set_config,
            proc::agent_installed,
            fileopen::drain_open_targets,
            fileopen::file_open_target,
            defaults::set_default_handler,
            preview::preview_open,
            preview::preview_set_bounds,
            preview::preview_navigate,
            preview::host_resolves,
            preview::preview_close,
            preview::preview_eval,
            preview::preview_detect_urls,
            preview::preview_persist_state,
            preview::preview_clear_state,
            preview::preview_take_cmd,
            preview::preview_put_result,
            preview::preview_capture_frame,
            preview::preview_set_zoom,
            preview::preview_set_visible,
            preview::preview_detach,
            vault::vault_status,
            vault::vault_unlock,
            vault::vault_lookup,
            vault::vault_secret,
            vault::vault_otp,
            vault::vault_create,
        ]);
    extend(builder)
        .build(tauri::generate_context!())
        .expect("error while building Reado")
        .run(on_run_event);
}

/// App setup: logging first, then the menu, the companion's cursor watch, the
/// dev Anywhere autostart and any files passed on the command line.
fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    // Bring up the logging engine before anything else so the rest of
    // setup is captured. Resolve a *per-user private* log dir: the OS
    // app-log dir, or a home-relative fallback. We deliberately avoid a
    // shared temp dir (multi-user exposure); if neither resolves we skip
    // logging rather than write somewhere world-readable. Logging never
    // blocks startup.
    use tauri::Manager;
    let home = app.path().home_dir().ok();
    let log_dir = app
        .path()
        .app_log_dir()
        .ok()
        .or_else(|| home.as_ref().map(|h| h.join(".reado").join("logs")));
    if let Some(log_dir) = log_dir {
        let log_path = log::init(log_dir, home);
        log::info(
            "app",
            "startup",
            serde_json::json!({
                "version": app.package_info().version.to_string(),
                "logPath": log_path.to_string_lossy(),
            }),
        );
    }
    // Crash reports next, so a failure in the rest of setup can still be reported
    // (only if the person turned them on; see crash.rs).
    crash::init(app.handle());
    menu::init(app)?;
    // Watches the cursor so the companion window can let clicks through
    // everywhere except the character. Harmless while it doesn't exist.
    mascot::watch_cursor(app.handle().clone());
    anywhere::dev_autostart(app.handle());
    // Files passed on the command line (Windows/Linux cold launch). macOS
    // delivers them via RunEvent::Opened instead.
    fileopen::open_from_args(app.handle());
    Ok(())
}

/// Per-window events: track focus for the shared menu, reap a closing window's
/// PTYs.
fn on_window_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    use tauri::Manager;
    // Remember the focused window so menu actions target it (the menu is
    // shared across windows).
    // The browser preview is a child window that takes focus when clicked; it is
    // never where a menu action belongs, and closing it natively would leave its
    // pane empty with nothing to re-create it (only the pane opens and closes it).
    let preview = window.label().starts_with("preview::");
    if let tauri::WindowEvent::CloseRequested { api, .. } = event {
        if preview {
            api.prevent_close();
            return;
        }
    }
    if let tauri::WindowEvent::Focused(true) = event {
        if preview || window.label().starts_with(preview::POPUP_PREFIX) {
            return;
        }
        log::debug(
            "app",
            "window focused",
            serde_json::json!({ "window": window.label() }),
        );
        if let Ok(mut last) = window.app_handle().state::<menu::LastFocused>().0.lock() {
            *last = Some(window.label().to_string());
        }
    }
    // Reap a closing window's PTYs so its shells/dev servers don't linger
    // as orphans while other windows keep the app alive.
    if let tauri::WindowEvent::CloseRequested { .. } = event {
        log::info(
            "app",
            "window close requested",
            serde_json::json!({ "window": window.label() }),
        );
        pty::kill_for_window(
            &window.app_handle().state::<pty::PtyState>(),
            window.label(),
        );
        // And its filesystem watcher, which would otherwise outlive it.
        watcher::stop_watching(
            &window.app_handle().state::<watcher::WatcherState>(),
            window.label(),
        );
    }
}

/// App-level run events: files opened through the OS (macOS), teardown on exit.
fn on_run_event(app: &tauri::AppHandle, event: tauri::RunEvent) {
    // macOS delivers "open these files with Reado" as an Apple event.
    #[cfg(target_os = "macos")]
    if let tauri::RunEvent::Opened { urls } = &event {
        for url in urls {
            if let Ok(path) = url.to_file_path() {
                fileopen::open_path(app, &path);
            }
        }
    }
    // On exit, terminate every PTY (and its dev servers) so nothing
    // outlives the app.
    if let tauri::RunEvent::Exit = event {
        use tauri::Manager;
        log::info(
            "app",
            "exit: tearing down subsystems",
            serde_json::Value::Null,
        );
        pty::kill_all(&app.state::<pty::PtyState>());
        lsp::kill_all(&app.state::<lsp::LspState>());
        anywhere::shutdown(&app.state::<anywhere::AnywhereState>());
    }
}
