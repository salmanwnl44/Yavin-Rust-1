// Every command the window may call, in one list (SEC-04).
//
// `build.rs` includes this file to declare a permission for each name, and `lib.rs` registers
// the same names with Tauri; `capabilities/default.json` grants them to the `main` window and
// to no other. A command that is registered but not listed here has no permission and cannot
// be called at all, and a name listed here with nothing registered fails the build -- so the
// two cannot drift apart. A test checks this list against the registered one.
//
// Nothing is added here without meaning it: a name in this list is a name the window, and
// anything running in it, may invoke.

/// The names, as the window invokes them.
pub const COMMANDS: &[&str] = &[
    "localgit_open",
    "localgit_close",
    "localgit_info",
    "localgit_verify",
    "localgit_refs",
    "localgit_reflog",
    "localgit_read_commit",
    "localgit_read_tree",
    "localgit_blob_info",
    "localgit_read_blob",
    "localgit_put_overlays",
    "localgit_snapshot",
    "localgit_status",
    "localgit_cancel",
    "localgit_checkpoint",
    "localgit_commit",
    "localgit_head",
    "localgit_history",
    "localgit_checkpoints",
    "localgit_tree",
    "localgit_diff_commits",
    "localgit_diff_workspace",
    "localgit_restore",
    "localgit_index",
    "localgit_stage",
    "localgit_unstage",
    "localgit_stage_hunks",
    "localgit_branches",
    "localgit_create_branch",
    "localgit_delete_branch",
    "localgit_tags",
    "localgit_get_tag",
    "localgit_create_tag",
    "localgit_delete_tag",
    "localgit_switch",
    "localgit_reset",
    "localgit_revert",
    "localgit_stash_push",
    "localgit_stash_list",
    "localgit_stash_apply",
    "localgit_stash_drop",
    "localgit_merge",
    "localgit_cherry_pick",
    "localgit_operation",
    "localgit_resolve",
    "localgit_continue",
    "localgit_abort",
    "localgit_compare_git",
    "localgit_promote",
    "localgit_gc_plan",
    "localgit_gc_run",
    "localgit_gc_roll_back",
    "localgit_gc_purge",
    "localgit_storage",
    "localgit_integrity",
    "localgit_ai_checkpoint",
    "localgit_ai_run",
    "localgit_ai_runs",
    "localgit_ai_report",
    "localgit_ai_associate",
    "localgit_ai_record_changes",
    "localgit_ai_commit",
    "localgit_ai_undo",
    "recovery_report",
    "recovery_health",
    "recovery_dismiss",
    "get_default_workspace",
    "list_workspace_files",
    "read_file_content",
    "is_read_only",
    "read_image_file",
    "create_file",
    "create_file_with_content",
    "create_directory",
    "rename_path",
    "delete_path",
    "duplicate_path",
    "copy_path",
    "reveal_in_explorer",
    "open_folder_dialog",
    "open_workspace",
    "pick_folder_dialog",
    "open_file_dialog",
    "restore_external_files",
    "save_file_dialog",
    "search_project",
    "search_captures",
    "cancel_search",
    "read_notices",
    "write_file_guarded",
    "git_open_repo",
    "git_init_repo",
    "git_clone_repo",
    "git_close_repo",
    "git_exec",
    "git_cancel_repo",
    "git_stale_lock",
    "git_remove_stale_lock",
    "git_probe_worktree",
    "open_external_url",
    "open_terminal_link",
    "available_checkers",
    "workspace_trust",
    "set_workspace_trust",
    "window_focused",
    "trusted_folders",
    "forget_trusted_folder",
    "read_session",
    "backup_write",
    "backup_list",
    "backup_clear",
    "discard_copy_save",
    "discard_copy_restore",
    "discard_copy_clear",
    "save_workspace_session",
    "forget_workspace",
    "run_checker",
    "cancel_checker",
    "run_test",
    "cancel_test",
    "list_listening_ports",
    "stop_listening_process",
    "stop_listening_process_tree",
    "git_repo_state",
    "git_watch_repo",
    "git_unwatch_repo",
    "terminal_shells",
    "terminal_open",
    "terminal_write",
    "terminal_resize",
    "terminal_close",
    "terminal_kill",
    "terminal_close_all",
    "terminal_subscribe",
    "terminal_unsubscribe",
    "terminal_ack",
    "lsp_servers",
    "lsp_start",
    "lsp_choose_program",
    "lsp_send",
    "lsp_stop",
    "lsp_stop_all",
    "dap_start",
    "dap_send",
    "dap_stop",
    "dap_stop_all",
    "dap_available_adapters",
    "extensions_list",
    "extensions_restore_set_aside",
    "extensions_dismiss_set_aside",
    "extensions_start_over",
    "extensions_set_enabled",
    "extension_state_read",
    "extension_state_update",
    "extension_state_remove_all",
    "extensions_profiles",
    "extensions_diagnostics",
    "extensions_diagnostics_report",
    "extensions_diagnostics_clear",
    "extensions_diagnostics_note",
    "extensions_safe_mode",
    "extensions_profile_create",
    "extensions_profile_rename",
    "extensions_profile_delete",
    "extensions_profile_select",
    "extensions_profile_setting",
    "extensions_profile_settings",
    "extensions_set_grants",
    "extensions_read_resource",
    "extensions_webview_open",
    "extensions_webview_update",
    "extensions_webview_close",
    "ext_host_start",
    "ext_host_send",
    "ext_host_stop",
    "ext_host_stop_all",
    "marketplace_default_registry",
    "marketplace_get_text",
    "marketplace_index",
    "marketplace_reset_registry_state",
    "marketplace_get_icon",
    "extensions_stage",
    "extensions_commit",
    "extensions_finish",
    "extensions_discard",
    "extensions_uninstall",
    "marketplace_openvsx",
    "marketplace_openvsx_icon",
];

#[cfg(test)]
mod tests {
    use super::COMMANDS;
    use std::collections::BTreeSet;

    /// What `lib.rs` registers with Tauri, read from its own source: the list inside
    /// `generate_handler!`, each name without the module it comes from.
    fn registered() -> BTreeSet<String> {
        let source = include_str!("lib.rs");
        let at = source
            .find("tauri::generate_handler![")
            .expect("lib.rs registers commands");
        let block = &source[at..];
        let end = block.find("])").expect("the list ends");
        block[..end]
            .lines()
            .skip(1)
            .flat_map(|line| line.split(','))
            .map(|name| name.trim())
            .filter(|name| !name.is_empty() && !name.starts_with("//"))
            .map(|name| name.rsplit("::").next().unwrap_or(name).to_string())
            .collect()
    }

    /// The list and the registered commands are the same set. A command registered without
    /// being listed here would have no permission and could not be called; a name listed with
    /// nothing registered fails the build. Either way the two must not drift, so this says so
    /// before the build does.
    #[test]
    fn every_registered_command_is_listed_and_no_other() {
        let listed: BTreeSet<String> = COMMANDS.iter().map(|name| name.to_string()).collect();
        assert_eq!(listed.len(), COMMANDS.len(), "a name is listed twice");
        let registered = registered();
        let missing: Vec<&String> = registered.difference(&listed).collect();
        let extra: Vec<&String> = listed.difference(&registered).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "registered but not listed: {missing:?}; listed but not registered: {extra:?}"
        );
    }

    /// Every command that opens a native dialog is `#[tauri::command(async)]` (WS-11.1).
    ///
    /// A plain `#[tauri::command]` runs on the UI thread. These four each show a dialog and --
    /// for the folder ones -- then enter a workspace, which stops debug adapters, tells the
    /// extension hosts, revokes Local Git handles and starts a watcher. Synchronous, that froze
    /// the window for as long as the dialog was up and for seconds afterwards.
    ///
    /// Read from the source because this is exactly the kind of change that is easy to undo by
    /// accident: dropping `(async)` compiles, passes every other test, and silently puts the
    /// freeze back. Nothing else would notice.
    #[test]
    fn every_command_that_opens_a_dialog_is_asynchronous() {
        let source = include_str!("lib.rs");
        for command in [
            "open_folder_dialog",
            "pick_folder_dialog",
            "open_file_dialog",
            "save_file_dialog",
            // Not a dialog, but the other way into `enter_workspace`: the recent list and the
            // restored session. It froze the window for the same seconds, for the same reason.
            "open_workspace",
        ] {
            let at = source
                .find(&format!("async fn {command}("))
                .unwrap_or_else(|| panic!("{command} is declared, and is an `async fn`"));
            // The attribute sits immediately above the declaration, after any doc comment.
            let before = &source[..at];
            let attribute = before
                .rfind("#[tauri::command")
                .expect("the command carries a `#[tauri::command...]` attribute");
            assert!(
                before[attribute..].starts_with("#[tauri::command(async)]"),
                "{command} must be `#[tauri::command(async)]`, or it runs on the UI thread: \
                 found {:?}",
                before[attribute..].lines().next().unwrap_or_default()
            );
        }
    }

    /// `enter_workspace` takes no `State<'_, _>`, so it can run on a blocking worker (WS-11.1).
    ///
    /// Those are borrows tied to a command's own frame. Adding one back would not fail to
    /// compile -- it would force `enter_workspace` to be called inline on the command's thread
    /// again, which is the freeze.
    #[test]
    fn entering_a_workspace_borrows_no_command_state() {
        let source = include_str!("lib.rs");
        let at = source
            .find("fn enter_workspace(")
            .expect("enter_workspace is declared");
        let signature = &source[at..];
        let end = signature.find(')').expect("the parameter list ends");
        assert!(
            !signature[..end].contains("State<"),
            "enter_workspace must resolve state from the AppHandle: {:?}",
            &signature[..end]
        );
    }

    /// The main window is granted exactly these commands, and the capability that grants them
    /// names no other window. A new window of any kind -- an extension's panel among them --
    /// starts with none of Yavin's commands.
    #[test]
    fn the_main_window_is_granted_these_and_nothing_else_is() {
        let capability: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json"))
                .expect("the capability file is JSON");
        let windows: Vec<&str> = capability["windows"]
            .as_array()
            .expect("it names its windows")
            .iter()
            .map(|window| window.as_str().unwrap_or_default())
            .collect();
        assert_eq!(windows, ["main"], "only the main window");
        let granted: BTreeSet<String> = capability["permissions"]
            .as_array()
            .expect("it lists permissions")
            .iter()
            .filter_map(|permission| permission.as_str())
            .filter(|permission| !permission.starts_with("core:"))
            .map(|permission| permission.to_string())
            .collect();
        let wanted: BTreeSet<String> = COMMANDS
            .iter()
            .map(|name| format!("allow-{}", name.replace('_', "-")))
            .collect();
        let missing: Vec<&String> = wanted.difference(&granted).collect();
        let extra: Vec<&String> = granted.difference(&wanted).collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "listed but not granted: {missing:?}; granted but not a command: {extra:?}"
        );
    }

    /// Every capability file, not only the default one, names the window it is for: a file with
    /// no windows applies to all of them, which would hand a panel the window's commands.
    #[test]
    fn no_capability_applies_to_every_window() {
        for entry in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/capabilities"))
            .expect("the capabilities folder is there")
            .flatten()
        {
            let path = entry.path();
            if path.extension().is_none_or(|kind| kind != "json") {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("a capability file is readable");
            let capability: serde_json::Value =
                serde_json::from_str(&text).expect("a capability file is JSON");
            let windows = capability["windows"].as_array();
            assert!(
                windows.is_some_and(|windows| !windows.is_empty()),
                "{} names no window",
                path.display()
            );
            assert!(
                capability["webviews"]
                    .as_array()
                    .is_none_or(|all| all.iter().all(|one| one.as_str() != Some("*"))),
                "{} names every webview",
                path.display()
            );
        }
    }
}
