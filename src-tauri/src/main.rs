// Guild Foundry AI — Tauri 2 native backend.
//
// Architecture rule (master spec section 0): the Rust layer owns ALL privileged
// operations — filesystem, processes, credentials, notifications, tray, window
// management, subprocesses, terminal, local database, OS detection, permissions.
// The web frontend owns presentation and application state. The frontend NEVER
// receives unrestricted filesystem/shell/credential/process capabilities.
//
// Phase modules land in build order (CHECKLIST.md). All landed modules are
// declared here; the phased build order is tracked in CHECKLIST.md.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agents;
mod arena;
mod build;
mod commandcode;
mod computer;
mod cost;
mod db;
mod diagnostics;
mod downloads;
mod git;
mod gguf;
mod harness;
mod inbox;
mod index;
mod integrations;
mod localvoice;
mod mcp;
mod media;
mod memory;
mod mobile;
mod os_info;
mod playbooks;
mod plugins;
mod providers;
mod rag;
mod research;
mod scheduler;
mod secrets;
mod skills;
mod avatar;
mod suggestions;
mod security;
mod settings;
mod terminal;
mod tools;
mod updater;
mod workspace;
mod ratelimit;

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

#[tauri::command]
fn window_set_compact(window: tauri::WebviewWindow, compact: bool) -> Result<(), String> {
    use tauri::LogicalSize;
    // Logical (not physical) pixels so the window is a consistent size on
    // HiDPI displays.
    let size = if compact {
        LogicalSize { width: 480.0, height: 800.0 }
    } else {
        LogicalSize { width: 1440.0, height: 900.0 }
    };
    window
        .set_size(tauri::Size::Logical(size))
        .map_err(|e| e.to_string())
}

fn build_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    // Tray icon is optional: if the bundled icon is missing (e.g. icons were
    // never generated with `tauri icon`), the app still runs without a tray.
    let icon_path = app
        .path()
        .resource_dir()
        .map(|d| d.join("icons").join("tray-32.png"))
        .unwrap_or_default();
    if !icon_path.exists() {
        eprintln!("tray icon not found at {:?}; running without tray", icon_path);
        return Ok(());
    }
    let icon = tauri::image::Image::from_path(&icon_path)?;

    let show = MenuItem::with_id(app, "show", "Show", true, None::<&str>)?;
    let quick_ask = MenuItem::with_id(app, "quick-ask", "Quick Ask", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &quick_ask, &quit])?;

    let _tray = TrayIconBuilder::new()
        .icon(icon)
        .tooltip("Guild Foundry AI")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "quit" => app.exit(0),
            "show" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "quick-ask" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
                let _ = app.emit("app://quick-ask", ());
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(w) = app.get_webview_window("main") {
                    let _ = if w.is_visible().unwrap_or(true) {
                        w.hide()
                    } else {
                        w.show().and_then(|_| w.set_focus())
                    };
                }
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_sql::Builder::default().build())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // Phase 1: initialize SQLite (runs migrations) before any command.
            // Fail fast: continuing without a database would make every DB-backed
            // command fail later with confusing errors.
            match db::init_db(app.handle()) {
                Ok(path) => println!("database ready at {:?}", path),
                Err(e) => {
                    return Err(Box::new(std::io::Error::other(format!(
                        "database init failed: {}",
                        e
                    ))));
                }
            }
            // Unified MCP config (plain JSON, 0600) + plugin registry bootstrap.
            if let Err(e) = mcp::sync_config_on_startup(app.handle()) {
                eprintln!("MCP config sync failed: {}", e);
            }
            if let Err(e) = plugins::bootstrap(app.handle()) {
                eprintln!("plugin bootstrap failed: {}", e);
            }
            // Phase 5: initialize the managed agent/builder SQLite connection
            // once at startup so commands don't reopen/migrate per invocation.
            if let Err(e) = agents::init_agent_db(app.handle()) {
                return Err(Box::new(std::io::Error::other(format!(
                    "agent database init failed: {}",
                    e
                ))));
            }
            if let Err(e) = build_tray(app.handle()) {
                eprintln!("tray setup failed: {}", e);
            }
            // Phase 8: initialize build engine at startup so agent tools work immediately.
            if let Err(e) = build::init_build_engine(app.handle()) {
                eprintln!("build engine init failed: {}", e);
            }
            // Phase 14: start the scheduled-task ticker.
            scheduler::start_ticker(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            window_set_compact,
            os_info::detect_environment,
            settings::settings_save_prompts,
            settings::settings_load_prompts,
            settings::settings_set,
            settings::settings_get,
            // Phase 2 — providers + secrets
            providers::providers_any_connected,
            providers::provider_list,
            providers::provider_upsert,
            providers::provider_delete,
            providers::provider_handshake,
            providers::provider_list_models,
            providers::provider_refresh_models,
            providers::provider_chat_complete,
            providers::provider_chat_stream,
            providers::provider_chat_cancel,
            providers::provider_router_suggest,
            ratelimit::ratelimit_status,
            ratelimit::ratelimit_quota_notice,
            secrets::secret_set,
            secrets::secret_delete,
            secrets::secret_list_keys,
            // Phase 4 — workspace, terminal, git
            workspace::ws_project_root,
            workspace::ws_list,
            workspace::ws_read,
            workspace::ws_write,
            workspace::ws_create,
            workspace::ws_delete,
            workspace::ws_rename,
            workspace::ws_move,
            workspace::ws_search,
            workspace::ws_diff,
            workspace::ws_patch,
            workspace::ws_snapshot,
            workspace::ws_checkpoints,
            workspace::ws_checkpoint_preview,
            workspace::ws_checkpoint_diff,
            workspace::ws_checkpoint_delete,
            workspace::ws_restore,
            terminal::term_exec,
            terminal::term_start,
            terminal::term_output,
            terminal::term_list,
            terminal::term_kill,
            terminal::term_clear_exited,
            terminal::term_classify,
            git::git_status,
            git::git_diff,
            git::git_log,
            git::git_branch,
            git::git_branch_create,
            git::git_stage,
            git::git_unstage,
            git::git_commit,
            git::git_stash,
            git::git_stash_list,
            git::git_stash_pop,
            git::git_checkout,
            git::git_merge,
            git::git_remote,
            git::git_pull,
            git::git_push,
            // Phase 5 — agents / builder state machine
            agents::agent_list,
            agents::run_start,
            agents::run_status,
            agents::run_cancel,
            agents::run_transition,
            agents::run_recover,
            agents::run_transitions,
            agents::run_history_list,
            agents::agent_task_create,
            agents::agent_task_update,
            agents::agent_task_get,
            agents::agent_task_list,
            agents::approval_gate_check,
            agents::approval_request,
            agents::approval_resolve,
            agents::approval_list,
            agents::requirements_get,
            agents::requirements_upsert,
            agents::requirements_signoff,
            agents::adr_create,
            agents::adr_list,
            // Phase 6 — tool execution loop
            tools::tool_list,
            tools::tool_handshake,
            tools::tool_execute,
            // Phase 15 — external API integrations
            integrations::integration_handshake,
            downloads::model_hardware,
            downloads::model_catalog,
            downloads::model_discover,
            downloads::model_discover_files,
            downloads::model_download_start,
            downloads::model_download_cancel,
            downloads::model_download_list,
            downloads::model_download_delete,
            integrations::document::document_extract_upload,
            integrations::document::upload_save_b64,
            integrations::email::email_test_connection,
            integrations::calendar::calendar_test_connection,
            integrations::twilio::twilio_test_connection,
            integrations::twilio::phone_call_transcribe,
            integrations::gcal::gcal_save_client,
            integrations::gcal::gcal_status,
            integrations::gcal::gcal_connect,
            integrations::gcal::gcal_cancel_connect,
            integrations::gcal::gcal_disconnect,
            integrations::gcal::gcal_clear_client,
            harness::harness_thread_load,
            harness::harness_thread_save,
            harness::harness_thread_clear,
            harness::harness_conversations_list,
            harness::harness_conversation_create,
            harness::harness_conversation_rename,
            harness::harness_conversation_delete,
            harness::harness_conversation_search,
            gguf::gguf_scan,
            gguf::gguf_set_folders,
            gguf::gguf_status,
            gguf::gguf_load,
            gguf::gguf_unload,
            gguf::gguf_set_ctx,
            localvoice::media_transcribe_pcm,
            localvoice::media_local_voice_status,
            localvoice::media_local_set_model,
            // Phase 7 — MCP gateway + permissions
            mcp::mcp_server_add,
            mcp::mcp_server_update,
            mcp::mcp_server_remove,
            mcp::mcp_server_list,
            mcp::mcp_server_enable,
            mcp::mcp_server_disable,
            mcp::mcp_server_test,
            mcp::mcp_connect,
            mcp::mcp_disconnect,
            mcp::mcp_registry_search,
            mcp::mcp_list_tools,
            mcp::mcp_list_resources,
            mcp::mcp_list_prompts,
            mcp::mcp_call_tool,
            mcp::mcp_tool_registry_list,
            mcp::mcp_tool_set_enabled,
            mcp::mcp_oauth_start,
            mcp::mcp_oauth_callback,
            mcp::mcp_oauth_wait,
            mcp::mcp_oauth_cancel,
            mcp::mcp_oauth_revoke,
            mcp::mcp_config_info,
            mcp::mcp_composio_setup,
            mcp::open_external_url,
            mcp::perm_get,
            mcp::perm_set,
            mcp::perm_list,
            mcp::perm_grant,
            mcp::perm_revoke,
            mcp::perm_list_grants,
            mcp::perm_get_effective,
            mcp::perm_cleanup_expired,
            // Phase 8 — build/test/fix engine
            build::build_start,
            build::build_status,
            build::build_cancel,
            build::test_run,
            build::template_list,
            build::template_instantiate,
            build::artifact_create,
            build::artifact_list,
            build::artifact_get,
            build::artifact_verify,
            build::artifact_export,
            build::release_create,
            // Phase 9 — security
            security::constitution_text,
            security::sec_wrap_content,
            security::sec_build_prompt,
            security::sec_audit,
            security::sec_audit_query,
            security::sec_classify_command,
            // Phase 10 — memory, indexing, research
            memory::memory_put,
            memory::memory_get,
            memory::memory_delete,
            memory::memory_search,
            memory::memory_consolidate,
            memory::memory_synthesize,
            memory::memory_semantic_status,
            memory::memory_embed_reindex,
            memory::memory_embed_set_model,
            // Usage & cost ledger
            cost::cost_summary,
            cost::cost_prices,
            cost::cost_price_set,
            cost::cost_price_remove,
            cost::cost_usage_clear,
            // Unified inbox triage
            inbox::inbox_fetch,
            // LAN mobile companion
            mobile::mobile_start,
            mobile::mobile_stop,
            mobile::mobile_status,
            index::index_rebuild,
            index::index_search,
            index::index_watch_start,
            index::index_watch_stop,
            index::index_watch_status,
            research::research_start,
            research::research_status,
            research::research_cancel,
            // Phase 11 — updater, diagnostics, crash recovery
            updater::updater_check,
            updater::updater_postpone,
            updater::updater_download_install,
            updater::updater_install_staged,
            updater::updater_dismiss_staged,
            updater::updater_clear_postpone,
            diagnostics::diag_snapshot,
            diagnostics::diag_network,
            diagnostics::diag_token_stats,
            diagnostics::diag_build_workers,
            diagnostics::crash_state_save,
            diagnostics::crash_state_load,
            diagnostics::crash_state_clear,
            // Phase 13 — media: voice (mic transcription, read-aloud)
            media::media_transcribe_mic,
            media::media_speak_text,
            // Phase 14 — scheduled agent runs
            scheduler::scheduler_list,
            scheduler::scheduler_create,
            scheduler::scheduler_update,
            scheduler::scheduler_delete,
            scheduler::scheduler_set_enabled,
            scheduler::scheduler_run_now,
            scheduler::scheduler_complete,
            scheduler::scheduler_notify,
            scheduler::scheduler_grant_session,
            // Avatar: custom uploads + model redesigns
            avatar::avatar_upload_image,
            avatar::avatar_set_image,
            avatar::avatar_clear_custom,
            // Suggested to-do
            suggestions::suggestions_list,
            suggestions::suggestions_recent_labels,
            suggestions::suggestions_add,
            suggestions::suggestions_accept,
            suggestions::suggestions_dismiss,
            suggestions::suggestions_clear,
            // Phase 21 — Local computer control, Agent's own computer, RAG vault, Blind Arena, Slash Skills
            computer::computer_status,
            computer::computer_reset,
            computer::screen_capture_now,
            computer::clipboard_read_now,
            computer::clipboard_write_now,
            rag::rag_add_folder,
            rag::rag_list_collections,
            rag::rag_remove_collection,
            rag::rag_search,
            rag::rag_reindex,
            arena::arena_record_match,
            arena::arena_leaderboard,
            arena::arena_clear,
            skills::skills_list,
            skills::skills_save,
            skills::skills_delete,
            // Plugins, SKILL.md skills & marketplaces
            plugins::plugin_registry_list,
            plugins::plugin_install,
            plugins::plugin_update,
            plugins::plugin_enable,
            plugins::plugin_disable,
            plugins::plugin_uninstall,
            plugins::plugin_marketplace_list,
            plugins::plugin_marketplace_add,
            plugins::plugin_marketplace_remove,
            plugins::plugin_marketplace_browse,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build Guild Foundry AI")
        .run(|_app_handle, event| {
            // Subprocesses, watchers, downloads, models, and LAN server must not outlive the app.
            if let tauri::RunEvent::Exit = event {
                mcp::stdio_shutdown();
                mobile::shutdown();
                terminal::shutdown_all();
                index::shutdown_all();
                downloads::shutdown_all();
                gguf::shutdown();
            }
        });
}
