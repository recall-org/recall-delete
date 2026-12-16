use std::fs;
use std::path::PathBuf;

use serde_json::json;

use crate::adapters::{
    antigravity_session_roots_under, cline_roo_roots_under, decode_deepseek_id,
    deepseek_session_roots_under, droid_session_roots_under, gemini_session_roots_under,
    kimi_session_roots_under, omp_session_roots_under, pi_session_roots_under,
};
use crate::delete::{DeleteMode, filter_forgotten_entries, plan_session};
use crate::recall_cli::{ForgottenNativeEntry, RecallCli, SessionInfo, parse_session_show};
use crate::trash::{
    BackupKind, TrashEntry, empty_trash_under, list_trash_under, move_roots_to_trash,
    purge_trash_under, restore_single_entry_with_roots, sort_restore_entries_top_down,
    trash_path_for_root, write_manifest,
};

#[test]
fn trusted_roots_and_layouts_for_kimi_deepseek_cline_roo_antigravity_gemini() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let kimi_sessions = tmp.path().join("kimi-sessions");
    let kimi_dir = kimi_sessions.join("proj").join("session_abc");
    fs::create_dir_all(kimi_dir.join("agents").join("main")).expect("mkdir kimi");
    fs::write(kimi_dir.join("agents").join("main").join("wire.jsonl"), "{}\n").expect("wire");
    fs::write(kimi_dir.join("state.json"), r#"{"id":"kimi-real-id"}"#).expect("state");
    let kimi_roots = kimi_session_roots_under("kimi-real-id", std::slice::from_ref(&kimi_sessions))
        .expect("kimi");
    assert_eq!(kimi_roots, vec![kimi_dir]);
    assert!(
        kimi_session_roots_under("outside-id", std::slice::from_ref(&kimi_sessions))
            .expect("kimi miss")
            .is_empty()
    );

    assert_eq!(decode_deepseek_id("session~002Ftest").as_deref(), Some("session/test"));
    let dsh_sessions = tmp.path().join("dsh-sessions");
    let dsh_dir = dsh_sessions.join("proj").join("session~002Ftest");
    fs::create_dir_all(&dsh_dir).expect("mkdir dsh");
    let dsh_file = dsh_dir.join("session.jsonl");
    fs::write(&dsh_file, "{\"type\":\"session\",\"version\":0,\"id\":\"session/test\"}\n")
        .expect("write dsh");
    let dsh_roots =
        deepseek_session_roots_under("session/test", std::slice::from_ref(&dsh_sessions))
            .expect("dsh");
    assert_eq!(dsh_roots, vec![dsh_file]);

    let vscode_tasks = tmp.path().join("Code").join("tasks");
    let cline_task = vscode_tasks.join("task-1");
    fs::create_dir_all(&cline_task).expect("mkdir cline");
    fs::write(cline_task.join("ui_messages.json"), "[]").expect("write ui_messages");
    let cline_roots =
        cline_roo_roots_under("cline", "task-1", std::slice::from_ref(&vscode_tasks), &[])
            .expect("cline");
    assert_eq!(cline_roots, vec![cline_task]);
    assert!(
        cline_roo_roots_under("cline", "../escape", std::slice::from_ref(&vscode_tasks), &[])
            .expect("cline reject")
            .is_empty()
    );
    let roo_tasks = tmp.path().join("Roo").join("tasks");
    let roo_task = roo_tasks.join("roo-1");
    fs::create_dir_all(&roo_task).expect("mkdir roo");
    fs::write(roo_task.join("api_conversation_history.json"), "[]").expect("write roo");
    let roo_roots =
        cline_roo_roots_under("roo", "roo-1", std::slice::from_ref(&roo_tasks), &[]).expect("roo");
    assert_eq!(roo_roots, vec![roo_task]);

    let agy_cli_dir = tmp.path().join("antigravity-cli");
    let agy_uuid = "77777777-7777-4777-8777-777777777777";
    fs::create_dir_all(agy_cli_dir.join("conversations")).expect("mkdir agy");
    let agy_db = agy_cli_dir.join("conversations").join(format!("{agy_uuid}.db"));
    let agy_meta = agy_cli_dir.join("conversations").join(format!("{agy_uuid}.meta"));
    fs::write(&agy_db, "db").expect("db");
    fs::write(&agy_meta, "meta").expect("meta");
    let agy_roots = antigravity_session_roots_under(
        "antigravity-cli",
        agy_uuid,
        std::slice::from_ref(&agy_cli_dir),
    )
    .expect("agy");
    assert_eq!(agy_roots.len(), 2);
    assert!(agy_roots.contains(&agy_db));
    assert!(agy_roots.contains(&agy_meta));

    let gemini_home = tmp.path().join("gemini-home");
    let chats_dir = gemini_home.join("proj").join("chats");
    fs::create_dir_all(&chats_dir).expect("mkdir chats");
    let gemini_jsonl = chats_dir.join("chat-log.jsonl");
    fs::write(
        &gemini_jsonl,
        "{\"sessionId\":\"old\"}\n{\"$set\":{\"sessionId\":\"gem-final-id\"}}\n",
    )
    .expect("write gemini");
    let gemini_roots =
        gemini_session_roots_under("gem-final-id", std::slice::from_ref(&gemini_home))
            .expect("gemini");
    assert_eq!(gemini_roots, vec![gemini_jsonl]);
    assert!(
        gemini_session_roots_under("chat", std::slice::from_ref(&gemini_home))
            .expect("no substring match")
            .is_empty()
    );
}

#[test]
fn forgotten_filter_opencode_no_children_and_three_level_batch_restore_order() {
    let entries = vec![
        ForgottenNativeEntry {
            source: "pi".to_string(),
            source_id: "sid-1".to_string(),
            ignored_at: 1,
        },
        ForgottenNativeEntry {
            source: "pi".to_string(),
            source_id: "sid-2".to_string(),
            ignored_at: 2,
        },
    ];
    assert!(filter_forgotten_entries(entries.clone(), None, Some("sid-1")).is_err());
    let filtered = filter_forgotten_entries(entries, Some("pi"), Some("sid-2")).expect("filtered");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].session.source_id, "sid-2");

    let opencode_parent = parse_session_show(&json!({
        "session": {
            "id": "oc-1",
            "source": "opencode",
            "source_id": "ses_123",
            "is_import": false,
            "native_bound": true,
            "source_file_path": null,
            "topology": { "children": [{ "id": "oc-child", "relation": "spawn" }] }
        }
    }))
    .expect("opencode");
    assert!(plan_session(&opencode_parent, DeleteMode::Trash, false).is_err());

    let mut batch_entries = vec![
        TrashEntry {
            name: "3-grandchild".to_string(),
            recall_session_id: "gc".to_string(),
            source: "claude-code".to_string(),
            source_id: "gc".to_string(),
            deleted_at_ms: 100,
            dir: PathBuf::from("gc"),
            parent_session_id: Some("c".to_string()),
            batch_id: Some("b1".to_string()),
            depth: 2,
            backup_kind: BackupKind::Normal,
        },
        TrashEntry {
            name: "2-child".to_string(),
            recall_session_id: "c".to_string(),
            source: "claude-code".to_string(),
            source_id: "c".to_string(),
            deleted_at_ms: 200,
            dir: PathBuf::from("c"),
            parent_session_id: Some("p".to_string()),
            batch_id: Some("b1".to_string()),
            depth: 1,
            backup_kind: BackupKind::Normal,
        },
        TrashEntry {
            name: "1-parent".to_string(),
            recall_session_id: "p".to_string(),
            source: "claude-code".to_string(),
            source_id: "p".to_string(),
            deleted_at_ms: 300,
            dir: PathBuf::from("p"),
            parent_session_id: None,
            batch_id: Some("b1".to_string()),
            depth: 0,
            backup_kind: BackupKind::Normal,
        },
    ];
    sort_restore_entries_top_down(&mut batch_entries);
    let order: Vec<&str> = batch_entries.iter().map(|e| e.recall_session_id.as_str()).collect();
    assert_eq!(order, vec!["p", "c", "gc"]);
}

#[test]
fn trash_empty_and_purge_safety_and_restore_confinement() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let trash_root = tmp.path().join("trash");
    fs::create_dir_all(&trash_root).expect("mkdir trash");

    let unknown_dir = trash_root.join("unrelated-user-folder");
    fs::create_dir_all(&unknown_dir).expect("mkdir unknown");
    fs::write(unknown_dir.join("keep.txt"), "important").expect("write keep");

    let valid_dir = trash_root.join("1000-pi-sid1");
    fs::create_dir_all(&valid_dir).expect("mkdir valid");
    let session = SessionInfo {
        id: "s1".to_string(),
        source: "pi".to_string(),
        source_id: "sid1".to_string(),
        title: String::new(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    write_manifest(
        &session,
        &[],
        &valid_dir,
        1000,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("manifest");

    assert!(purge_trash_under(&trash_root, "../escape").is_err());
    assert_eq!(list_trash_under(&trash_root).expect("list").len(), 1);
    let removed = empty_trash_under(&trash_root).expect("empty");
    assert_eq!(removed, 1);
    assert!(unknown_dir.is_dir());
    assert!(unknown_dir.join("keep.txt").is_file());

    let trusted = tmp.path().join("trusted-pi");
    fs::create_dir_all(&trusted).expect("mkdir trusted");
    let outside = tmp.path().join("outside.jsonl");
    let bad_trash = trash_root.join("2000-pi-sid2");
    fs::create_dir_all(&bad_trash).expect("mkdir bad trash");
    let backup_file = trash_path_for_root(&bad_trash, 0, &outside);
    fs::write(&backup_file, "{}\n").expect("write backup");
    write_manifest(
        &session,
        std::slice::from_ref(&outside),
        &bad_trash,
        2000,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("manifest");
    let entry = TrashEntry {
        name: "2000-pi-sid2".to_string(),
        recall_session_id: "s1".to_string(),
        source: "pi".to_string(),
        source_id: "sid1".to_string(),
        deleted_at_ms: 2000,
        dir: bad_trash.clone(),
        parent_session_id: None,
        batch_id: None,
        depth: 0,
        backup_kind: BackupKind::AlreadyForgotten,
    };
    let cli = RecallCli::from_env();
    assert!(restore_single_entry_with_roots(&cli, &entry, std::slice::from_ref(&trusted)).is_err());
    assert!(bad_trash.is_dir());

    let missing_src = tmp.path().join("does-not-exist.jsonl");
    let existing_src = tmp.path().join("exists.jsonl");
    fs::write(&existing_src, "{}\n").expect("write");
    let move_trash_dir = tmp.path().join("move-trash");
    fs::create_dir_all(&move_trash_dir).expect("mkdir move trash");
    let move_err = move_roots_to_trash(&[existing_src.clone(), missing_src], &move_trash_dir)
        .expect_err("should fail");
    assert!(!move_err.rollback_failed);
    assert!(existing_src.is_file());
}

#[test]
fn pi_omp_and_droid_roots_validate_headers() {
    let tmp = tempfile::tempdir().expect("tempdir");

    let pi_sessions = tmp.path().join("pi-sessions");
    fs::create_dir_all(&pi_sessions).expect("mkdir pi");
    let pi_id = "44444444-4444-4444-8444-444444444444";
    let pi_file = pi_sessions.join(format!("2026_{pi_id}.jsonl"));
    let pi_hdr = serde_json::to_string(&json!({"type": "session", "id": pi_id})).expect("json");
    fs::write(&pi_file, format!("{pi_hdr}\n")).expect("write pi");
    let pi_roots = pi_session_roots_under(None, pi_id, &[pi_sessions]).expect("pi roots");
    assert_eq!(pi_roots, vec![pi_file]);

    let omp_sessions = tmp.path().join("omp-sessions").join("proj");
    fs::create_dir_all(&omp_sessions).expect("mkdir omp");
    let omp_id = "55555555-5555-4555-8555-555555555555";
    let omp_file = omp_sessions.join(format!("2026_{omp_id}.jsonl"));
    let omp_art = omp_file.with_extension("");
    let omp_hdr = serde_json::to_string(&json!({"type": "session", "id": omp_id})).expect("json");
    fs::write(&omp_file, format!("{omp_hdr}\n")).expect("write omp");
    fs::create_dir_all(&omp_art).expect("mkdir omp art");
    let omp_roots = omp_session_roots_under(None, omp_id, &[tmp.path().join("omp-sessions")])
        .expect("omp roots");
    assert_eq!(omp_roots.len(), 2);

    let droid_root = tmp.path().join("droid-sessions");
    let droid_proj = droid_root.join("proj");
    fs::create_dir_all(&droid_proj).expect("mkdir droid");
    let droid_id = "66666666-6666-4666-8666-666666666666";
    let droid_file = droid_proj.join(format!("{droid_id}.jsonl"));
    let droid_settings = droid_proj.join(format!("{droid_id}.settings.json"));
    let droid_hdr =
        serde_json::to_string(&json!({"type": "session_start", "id": droid_id})).expect("json");
    fs::write(&droid_file, format!("{droid_hdr}\n")).expect("write droid");
    fs::write(&droid_settings, "{}\n").expect("write settings");
    let droid_roots = droid_session_roots_under(droid_id, &droid_root).expect("droid roots");
    assert_eq!(droid_roots.len(), 2);
}

#[cfg(unix)]
#[test]
fn internal_relative_symlink_round_trips_and_dangling_restore_target_fails() {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use crate::fs_ops::copy_path;

    let tmp = tempfile::tempdir().expect("tempdir");
    let src_dir = tmp.path().join("src-session");
    fs::create_dir_all(src_dir.join("sub")).expect("mkdir");
    fs::write(src_dir.join("sub").join("data.txt"), "hello").expect("write");
    symlink(Path::new("sub/data.txt"), src_dir.join("link.txt")).expect("symlink");

    let dst_dir = tmp.path().join("dst-session");
    copy_path(&src_dir, &dst_dir).expect("round-trip internal symlink");
    assert!(fs::symlink_metadata(dst_dir.join("link.txt")).expect("meta").file_type().is_symlink());
    assert_eq!(fs::read_to_string(dst_dir.join("link.txt")).expect("read"), "hello");

    let escaping_dir = tmp.path().join("esc-session");
    fs::create_dir_all(&escaping_dir).expect("mkdir");
    symlink(Path::new("../../outside"), escaping_dir.join("bad-link")).expect("symlink");
    assert!(copy_path(&escaping_dir, &tmp.path().join("esc-dst")).is_err());

    let trusted = tmp.path().join("trusted");
    fs::create_dir_all(&trusted).expect("mkdir trusted");
    let dangling = trusted.join("target.jsonl");
    symlink(Path::new("/nonexistent/target"), &dangling).expect("dangling");
    let trash_dir = tmp.path().join("trash-dangling");
    fs::create_dir_all(&trash_dir).expect("mkdir trash");
    fs::write(trash_path_for_root(&trash_dir, 0, &dangling), "{}\n").expect("backup");
    let session = SessionInfo {
        id: "s-dang".to_string(),
        source: "pi".to_string(),
        source_id: "sid-dang".to_string(),
        title: String::new(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    write_manifest(
        &session,
        std::slice::from_ref(&dangling),
        &trash_dir,
        3000,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("manifest");
    let entry = TrashEntry {
        name: "trash-dangling".to_string(),
        recall_session_id: "s-dang".to_string(),
        source: "pi".to_string(),
        source_id: "sid-dang".to_string(),
        deleted_at_ms: 3000,
        dir: trash_dir,
        parent_session_id: None,
        batch_id: None,
        depth: 0,
        backup_kind: BackupKind::AlreadyForgotten,
    };
    let cli = RecallCli::from_env();
    assert!(restore_single_entry_with_roots(&cli, &entry, &[trusted]).is_err());
}
