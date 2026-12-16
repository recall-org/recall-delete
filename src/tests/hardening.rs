use std::fs;

use crate::adapters::{
    antigravity_trusted_roots_under, claude_trusted_roots_under, codex_session_index_has_id_under,
    prune_codex_session_index_under, restore_codex_session_index_under,
};
use crate::delete::{filter_forgotten_entries, forgotten_target_has_local_native_data};
use crate::fs_ops::{move_path, nonexistent_target_is_within_any};
use crate::recall_cli::{ForgottenNativeEntry, RecallCli, SessionInfo};
use crate::trash::{
    BackupKind, TrashEntry, list_trash_under, restore_single_entry_with_roots, trash_path_for_root,
    write_manifest,
};

#[cfg(unix)]
#[test]
fn sec_f6_multi_hop_and_sibling_symlinks_nested_manifests_and_partial_restore_cleanup() {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    use crate::fs_ops::copy_path;

    let tmp = tempfile::tempdir().expect("tempdir");

    let multi_hop = tmp.path().join("multi-hop");
    fs::create_dir_all(multi_hop.join("d1").join("d2")).expect("mkdir d1/d2");
    symlink(Path::new("../.."), multi_hop.join("d1").join("d2").join("up")).expect("up");
    symlink(Path::new("d1/d2/up/../../outside"), multi_hop.join("escape")).expect("escape");
    assert!(copy_path(&multi_hop, &tmp.path().join("multi-dst")).is_err());
    assert!(move_path(&multi_hop, &tmp.path().join("multi-moved")).is_err());
    assert!(multi_hop.is_dir());

    let sibling_dir = tmp.path().join("0-box");
    fs::create_dir_all(&sibling_dir).expect("mkdir 0-box");
    fs::write(sibling_dir.join("note.txt"), "hi").expect("write");
    symlink(Path::new("../0-box/note.txt"), sibling_dir.join("sneaky")).expect("sneaky");
    assert!(copy_path(&sibling_dir, &tmp.path().join("sibling-dst")).is_err());
    assert!(move_path(&sibling_dir, &tmp.path().join("sibling-moved")).is_err());

    let ext_dir = tmp.path().join("ext-session");
    fs::create_dir_all(&ext_dir).expect("mkdir ext");
    symlink(Path::new("/etc/hosts"), ext_dir.join("ext-ref")).expect("ext link");
    let trash_dest = tmp.path().join("ext-trash");
    assert!(move_path(&ext_dir, &trash_dest).is_err());
    assert!(ext_dir.is_dir());
    assert!(!trash_dest.exists());

    let trusted = tmp.path().join("trusted");
    fs::create_dir_all(&trusted).expect("mkdir trusted");
    let box_dest = trusted.join("box");
    let nested_dest = box_dest.join("child.txt");
    let nested_trash = tmp.path().join("nested-trash");
    fs::create_dir_all(trash_path_for_root(&nested_trash, 0, &box_dest)).expect("mkdir 0");
    fs::write(trash_path_for_root(&nested_trash, 1, &nested_dest), "x").expect("write 1");
    let session = SessionInfo {
        id: "s-nest".to_string(),
        source: "pi".to_string(),
        source_id: "sid-nest".to_string(),
        title: String::new(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    write_manifest(
        &session,
        &[box_dest.clone(), nested_dest],
        &nested_trash,
        4000,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("manifest");
    let nested_entry = TrashEntry {
        name: "nested-trash".to_string(),
        recall_session_id: "s-nest".to_string(),
        source: "pi".to_string(),
        source_id: "sid-nest".to_string(),
        deleted_at_ms: 4000,
        dir: nested_trash,
        parent_session_id: None,
        batch_id: None,
        depth: 0,
        backup_kind: BackupKind::AlreadyForgotten,
    };
    let cli = RecallCli::from_env();
    assert!(
        restore_single_entry_with_roots(&cli, &nested_entry, std::slice::from_ref(&trusted))
            .is_err()
    );
    assert!(!box_dest.exists());

    let partial_dest = trusted.join("partial-box");
    let partial_trash = tmp.path().join("partial-trash");
    let partial_backup = trash_path_for_root(&partial_trash, 0, &partial_dest);
    fs::create_dir_all(&partial_backup).expect("mkdir partial backup");
    fs::write(partial_backup.join("a_ok.txt"), "ok").expect("write ok");
    symlink(Path::new("/etc/hosts"), partial_backup.join("z_bad_link")).expect("bad link");
    write_manifest(
        &session,
        std::slice::from_ref(&partial_dest),
        &partial_trash,
        4001,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("manifest");
    let partial_entry = TrashEntry {
        name: "partial-trash".to_string(),
        recall_session_id: "s-nest".to_string(),
        source: "pi".to_string(),
        source_id: "sid-nest".to_string(),
        deleted_at_ms: 4001,
        dir: partial_trash,
        parent_session_id: None,
        batch_id: None,
        depth: 0,
        backup_kind: BackupKind::AlreadyForgotten,
    };
    assert!(restore_single_entry_with_roots(&cli, &partial_entry, &[trusted]).is_err());
    assert!(fs::symlink_metadata(&partial_dest).is_err());
}

#[cfg(unix)]
#[test]
fn sec_f7_narrowed_claude_antigravity_roots_and_non_symlink_control_files() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");

    let claude_dir = tmp.path().join(".claude");
    fs::create_dir_all(&claude_dir).expect("mkdir claude");
    let claude_roots = claude_trusted_roots_under(std::slice::from_ref(&claude_dir));
    assert!(!nonexistent_target_is_within_any(&claude_dir.join("settings.json"), &claude_roots));
    assert!(!nonexistent_target_is_within_any(&claude_dir.join("projects"), &claude_roots));
    assert!(nonexistent_target_is_within_any(
        &claude_dir.join("sessions").join("abc.json"),
        &claude_roots
    ));

    let agy_dir = tmp.path().join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&agy_dir).expect("mkdir agy");
    let agy_roots = antigravity_trusted_roots_under(std::slice::from_ref(&agy_dir));
    assert!(!nonexistent_target_is_within_any(&agy_dir.join("mcp_config.json"), &agy_roots));
    assert!(nonexistent_target_is_within_any(
        &agy_dir.join("conversations").join("11111111-1111-4111-8111-111111111111.db"),
        &agy_roots
    ));

    let codex_dir = tmp.path().join(".codex");
    fs::create_dir_all(&codex_dir).expect("mkdir codex");
    let secret = tmp.path().join("secret.txt");
    fs::write(&secret, "TOP_SECRET_LINE\n").expect("write secret");
    let trash_sym = tmp.path().join("trash-sym");
    fs::create_dir_all(&trash_sym).expect("mkdir trash-sym");
    symlink(&secret, trash_sym.join("codex-session-index.jsonl")).expect("symlink index");
    let sid = "33333333-3333-4333-8333-333333333333";
    assert!(restore_codex_session_index_under(&codex_dir, &trash_sym, sid).is_err());

    let trash_mismatch = tmp.path().join("trash-mismatch");
    fs::create_dir_all(&trash_mismatch).expect("mkdir trash-mismatch");
    fs::write(
        trash_mismatch.join("codex-session-index.jsonl"),
        "{\"id\":\"44444444-4444-4444-8444-444444444444\"}\n",
    )
    .expect("write mismatch");
    assert!(restore_codex_session_index_under(&codex_dir, &trash_mismatch, sid).is_err());

    let trash_root = tmp.path().join("trash-root");
    let sym_entry = trash_root.join("5000-pi-sym");
    fs::create_dir_all(&sym_entry).expect("mkdir sym entry");
    let external_manifest = tmp.path().join("ext-manifest.json");
    let session = SessionInfo {
        id: "s-sym".to_string(),
        source: "pi".to_string(),
        source_id: "sid-sym".to_string(),
        title: String::new(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    write_manifest(
        &session,
        &[],
        tmp.path(),
        5000,
        None,
        None,
        None,
        0,
        BackupKind::AlreadyForgotten,
    )
    .expect("write temp manifest");
    fs::rename(tmp.path().join("manifest.json"), &external_manifest).expect("rename manifest");
    symlink(&external_manifest, sym_entry.join("manifest.json")).expect("symlink manifest");
    assert!(list_trash_under(&trash_root).expect("list").is_empty());
}

#[test]
fn f11_and_f12_forgotten_label_passthrough_and_cli_tombstone_idempotency() {
    let entries = vec![
        ForgottenNativeEntry {
            source: "antigravity-cli".to_string(),
            source_id: "11111111-1111-4111-8111-111111111111".to_string(),
            ignored_at: 1,
        },
        ForgottenNativeEntry {
            source: "antigravity-cli".to_string(),
            source_id: "22222222-2222-4222-8222-222222222222".to_string(),
            ignored_at: 2,
        },
    ];
    let by_label =
        filter_forgotten_entries(entries.clone(), Some("AGY"), None).expect("label passthrough");
    assert_eq!(by_label.len(), 2);
    let by_label_and_id = filter_forgotten_entries(
        entries,
        Some("AGY"),
        Some("22222222-2222-4222-8222-222222222222"),
    )
    .expect("label and source_id");
    assert_eq!(by_label_and_id.len(), 1);
    assert_eq!(by_label_and_id[0].session.source_id, "22222222-2222-4222-8222-222222222222");

    let tmp = tempfile::tempdir().expect("tempdir");
    let codex_dir = tmp.path().join(".codex");
    fs::create_dir_all(&codex_dir).expect("mkdir codex");
    let sid = "33333333-3333-4333-8333-333333333333";
    assert!(!codex_session_index_has_id_under(&codex_dir, sid).expect("missing index"));
    fs::write(
        codex_dir.join("session_index.jsonl"),
        format!("{{\"id\":\"{sid}\",\"thread_name\":\"demo\"}}\n"),
    )
    .expect("write index");
    assert!(codex_session_index_has_id_under(&codex_dir, sid).expect("present in index"));
    prune_codex_session_index_under(&codex_dir, sid).expect("prune index");
    assert!(!codex_session_index_has_id_under(&codex_dir, sid).expect("pruned"));

    let missing_codex = SessionInfo {
        id: format!("forgotten:codex:{sid}"),
        source: "codex".to_string(),
        source_id: "00000000-0000-4000-8000-000000000000".to_string(),
        title: String::new(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    assert!(!forgotten_target_has_local_native_data(&missing_codex).expect("absent codex"));
}
