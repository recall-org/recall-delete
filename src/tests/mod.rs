mod adapters_and_trash;
mod hardening;

use std::collections::HashMap;
use std::fs;

use clap::Parser;
use serde_json::json;

use super::{Cli, Command, TrashArgs, TrashCommand, manifest_json};
use crate::adapters::{
    claude_session_roots_under, codex_session_roots_under, delete_command_for,
    prune_codex_session_index_under, restore_codex_session_index_under,
};
use crate::delete::expand_targets_with_loader;
use crate::recall_cli::parse_session_show;

#[test]
fn manifest_matches_package_and_protocol_contract() {
    let manifest = manifest_json();
    assert_eq!(manifest["name"], "delete");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["protocol"], 2);
    assert_eq!(manifest["min_recall"], "1.2.0");
    assert_eq!(manifest["capabilities"], json!({ "session_trash": 1 }));
}

#[test]
fn cli_parses_manifest_delete_and_trash_commands() {
    let manifest_cli = Cli::try_parse_from(["recall-delete", "--recall-extension-manifest"])
        .expect("manifest flag");
    assert!(manifest_cli.print_manifest);

    let delete_cli = Cli::try_parse_from([
        "recall-delete",
        "delete",
        "--id",
        "sess-1",
        "--id",
        "sess-2",
        "--dry-run",
        "--format",
        "json",
    ])
    .expect("delete subcommand");
    assert!(matches!(delete_cli.command, Some(Command::Delete(_))));

    assert!(
        Cli::try_parse_from(["recall-delete", "delete", "--forgotten", "--id", "sess-1"]).is_err()
    );
    assert!(
        Cli::try_parse_from(["recall-delete", "delete", "--forgotten", "--ids-file", "ids.txt"])
            .is_err()
    );

    let trash_cli = Cli::try_parse_from(["recall-delete", "trash", "list", "--format", "json"])
        .expect("trash list subcommand");
    assert!(matches!(
        trash_cli.command,
        Some(Command::Trash(TrashArgs { command: Some(TrashCommand::List { .. }) }))
    ));

    let purge_cli = Cli::try_parse_from([
        "recall-delete",
        "trash",
        "purge",
        "entry-1",
        "--yes",
        "--format",
        "json",
    ])
    .expect("trash purge subcommand");
    assert!(matches!(
        purge_cli.command,
        Some(Command::Trash(TrashArgs { command: Some(TrashCommand::Purge { .. }) }))
    ));
}

#[test]
fn parse_session_show_requires_binding_fields_ignores_locations_and_related() {
    let missing_native = json!({
        "session": {
            "id": "p1",
            "source": "claude-code",
            "source_id": "11111111-1111-4111-8111-111111111111",
            "is_import": false
        }
    });
    assert!(parse_session_show(&missing_native).is_err());

    let missing_import = json!({
        "session": {
            "id": "p1",
            "source": "claude-code",
            "source_id": "11111111-1111-4111-8111-111111111111",
            "native_bound": true
        }
    });
    assert!(parse_session_show(&missing_import).is_err());

    let payload = json!({
        "session": {
            "id": "parent-1",
            "source": "claude-code",
            "source_id": "11111111-1111-4111-8111-111111111111",
            "title": "Parent",
            "is_import": false,
            "native_bound": true,
            "source_file_path": null,
            "locations": [
                { "source_file_path": "/other-host/parent.jsonl" }
            ],
            "topology": {
                "children": [
                    {
                        "id": "child-1",
                        "source": "claude-code",
                        "source_id": "agent-1",
                        "relation": "spawn"
                    },
                    {
                        "id": "child-2",
                        "source": "claude-code",
                        "source_id": "agent-2",
                        "relation": "fork"
                    }
                ]
            }
        },
        "related": [
            {
                "id": "peer-1",
                "source": "claude-code",
                "source_id": "peer-sid",
                "parent_id": "parent-1",
                "depth": 1,
                "relation": "peer"
            },
            {
                "id": "sibling-1",
                "source": "claude-code",
                "source_id": "sib-sid",
                "parent_id": "root-0",
                "depth": 1,
                "relation": "spawn"
            }
        ]
    });
    let info = parse_session_show(&payload).expect("parsed show");
    assert_eq!(info.source_file_path, None);
    assert_eq!(info.children.len(), 2);
    let child_ids: Vec<&str> = info.children.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(child_ids, vec!["child-1", "child-2"]);
    assert!(!child_ids.contains(&"peer-1"));
    assert!(!child_ids.contains(&"sibling-1"));
}

#[test]
fn expand_targets_walks_topology_children_recursively_deepest_first() {
    let parent = parse_session_show(&json!({
        "session": {
            "id": "parent",
            "source": "claude-code",
            "source_id": "11111111-1111-4111-8111-111111111111",
            "is_import": false,
            "native_bound": true,
            "source_file_path": null,
            "topology": { "children": [{ "id": "child", "relation": "spawn" }] }
        }
    }))
    .expect("parent");
    let child = parse_session_show(&json!({
        "session": {
            "id": "child",
            "source": "claude-code",
            "source_id": "agent-child",
            "is_import": false,
            "native_bound": true,
            "source_file_path": null,
            "topology": { "children": [{ "id": "grandchild", "relation": "fork" }] }
        }
    }))
    .expect("child");
    let grandchild = parse_session_show(&json!({
        "session": {
            "id": "grandchild",
            "source": "claude-code",
            "source_id": "agent-grandchild",
            "is_import": false,
            "native_bound": true,
            "source_file_path": null,
            "topology": { "children": [{ "id": "parent", "relation": "spawn" }] }
        }
    }))
    .expect("grandchild");

    let mut store = HashMap::new();
    store.insert("child".to_string(), child);
    store.insert("grandchild".to_string(), grandchild);

    let mut failures = Vec::new();
    let targets = expand_targets_with_loader(vec![parent], true, false, &mut failures, |id| {
        store.get(id).cloned().ok_or_else(|| anyhow::anyhow!("not found: {id}"))
    })
    .expect("expanded");
    let ids: Vec<&str> = targets.iter().map(|t| t.session.id.as_str()).collect();
    assert_eq!(ids, vec!["grandchild", "child", "parent"]);
    assert_eq!(targets[0].depth, 2);
    assert_eq!(targets[1].depth, 1);
    assert_eq!(targets[2].depth, 0);
}

#[test]
fn delete_command_validation_rejects_bad_ids() {
    assert!(delete_command_for("codex", "not-a-uuid").is_err());
    assert!(delete_command_for("codex", "-flag").is_err());
    let cmd = delete_command_for("codex", "11111111-1111-4111-8111-111111111111")
        .expect("valid codex")
        .expect("some cmd");
    assert_ne!(cmd.program.to_ascii_lowercase(), "cmd.exe");
    assert!(delete_command_for("opencode", "-inject").is_err());
    assert!(delete_command_for("opencode", "bad&echo").is_err());
    assert!(delete_command_for("opencode", "ses_abc-123").expect("valid opencode").is_some());
}

#[test]
fn claude_roots_preserve_subagents_dir_and_collect_other_artifacts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let claude_dir = tmp.path().join(".claude");
    let proj = claude_dir.join("projects").join("demo");
    fs::create_dir_all(&proj).expect("mkdir");
    let sid = "22222222-2222-4222-8222-222222222222";
    let transcript = proj.join(format!("{sid}.jsonl"));
    let artifact = proj.join(sid);
    let subagents_dir = artifact.join("subagents");
    let tool_results_dir = artifact.join("tool-results");
    fs::create_dir_all(&subagents_dir).expect("mkdir subagents");
    fs::create_dir_all(&tool_results_dir).expect("mkdir tool-results");
    fs::write(&transcript, "{}\n").expect("write");
    fs::write(subagents_dir.join("agent-1.jsonl"), "{}\n").expect("write subagent");
    fs::write(tool_results_dir.join("out.txt"), "ok").expect("write tool");

    let roots = claude_session_roots_under(sid, Some(&transcript), &[claude_dir]).expect("roots");
    assert!(roots.contains(&transcript));
    assert!(roots.contains(&tool_results_dir));
    assert!(!roots.contains(&artifact));
    assert!(!roots.contains(&subagents_dir));
}

#[test]
fn codex_segmented_rollouts_and_index_restore_with_newline_guard() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let codex_dir = tmp.path().join(".codex");
    let sessions = codex_dir.join("sessions").join("2026").join("12").join("16");
    fs::create_dir_all(&sessions).expect("mkdir");
    let sid = "33333333-3333-4333-8333-333333333333";
    let seg = "99999999-9999-4999-8999-999999999999";
    let primary = sessions.join(format!("rollout-2026-12-16-{sid}.jsonl"));
    let segment = sessions.join(format!("rollout-2026-12-16-{sid}_{seg}.jsonl.zst"));
    fs::write(&primary, "{}\n").expect("write primary");
    fs::write(&segment, "zst").expect("write segment");

    let roots = codex_session_roots_under(Some(&primary), sid, &[codex_dir.join("sessions")])
        .expect("codex roots");
    assert_eq!(roots.len(), 2);
    assert!(roots.contains(&primary));
    assert!(roots.contains(&segment));

    let index_path = codex_dir.join("session_index.jsonl");
    let line1 = serde_json::to_string(&json!({"id": sid})).expect("json");
    let line2 = serde_json::to_string(&json!({"id": "keep-me"})).expect("json");
    fs::write(&index_path, format!("{line1}\n{line2}")).expect("write index without newline");

    prune_codex_session_index_under(&codex_dir, sid).expect("prune");
    fs::write(&index_path, &line2).expect("strip trailing newline");
    let trash_dir = tmp.path().join("trash");
    fs::create_dir_all(&trash_dir).expect("mkdir trash");
    fs::write(trash_dir.join("codex-session-index.jsonl"), format!("{line1}\n"))
        .expect("write backup");
    restore_codex_session_index_under(&codex_dir, &trash_dir, sid).expect("restore index");
    let after = fs::read_to_string(&index_path).expect("read index");
    let lines: Vec<&str> = after.lines().collect();
    assert_eq!(lines, vec![line2.as_str(), line1.as_str()]);
}

#[test]
fn execute_batch_continue_on_error_records_plan_failures_and_keeps_valid_targets() {
    let unsupported = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-unsupported".to_string(),
            source: "unknown-agent".to_string(),
            source_id: "u1".to_string(),
            title: "Unsupported".to_string(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: Vec::new(),
        },
        parent_session_id: None,
        depth: 0,
        already_forgotten: false,
    };
    let remote_copy = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-remote".to_string(),
            source: "codex".to_string(),
            source_id: "r1".to_string(),
            title: "Remote copy".to_string(),
            is_import: true,
            native_bound: false,
            source_file_path: None,
            children: Vec::new(),
        },
        parent_session_id: None,
        depth: 0,
        already_forgotten: false,
    };
    let cli = crate::recall_cli::RecallCli::from_env();
    let targets = vec![unsupported, remote_copy];

    assert!(
        crate::delete::execute_batch(
            &cli,
            &targets,
            &[],
            crate::delete::DeleteMode::Trash,
            true,
            true,
            false
        )
        .is_err()
    );

    let report = crate::delete::execute_batch(
        &cli,
        &targets,
        &[],
        crate::delete::DeleteMode::Trash,
        true,
        true,
        true,
    )
    .expect("continue_on_error report");
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].session_id, "sess-remote");
    assert_eq!(report.results[0].mode, "index-only");
    assert_eq!(report.failures.len(), 1);
    assert_eq!(report.failures[0].session_id, "sess-unsupported");
    assert_eq!(report.failures[0].stage, "plan");
}

#[test]
fn execute_batch_continue_on_error_skips_ancestors_when_descendant_fails() {
    let child = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-child".to_string(),
            source: "unknown-agent".to_string(),
            source_id: "c1".to_string(),
            title: "Child".to_string(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: Vec::new(),
        },
        parent_session_id: Some("sess-parent".to_string()),
        depth: 2,
        already_forgotten: false,
    };
    let parent = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-parent".to_string(),
            source: "opencode".to_string(),
            source_id: "ses_parent".to_string(),
            title: "Parent".to_string(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: vec![crate::recall_cli::ChildSessionRef {
                id: "sess-child".to_string(),
                source: "unknown-agent".to_string(),
                source_id: "c1".to_string(),
                parent_id: Some("sess-parent".to_string()),
                depth: 1,
                relation: "spawn".to_string(),
            }],
        },
        parent_session_id: Some("sess-root".to_string()),
        depth: 1,
        already_forgotten: false,
    };
    let root = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-root".to_string(),
            source: "opencode".to_string(),
            source_id: "ses_root".to_string(),
            title: "Root".to_string(),
            is_import: false,
            native_bound: true,
            source_file_path: None,
            children: vec![crate::recall_cli::ChildSessionRef {
                id: "sess-parent".to_string(),
                source: "opencode".to_string(),
                source_id: "ses_parent".to_string(),
                parent_id: Some("sess-root".to_string()),
                depth: 1,
                relation: "spawn".to_string(),
            }],
        },
        parent_session_id: None,
        depth: 0,
        already_forgotten: false,
    };
    let unrelated = crate::delete::TargetEntry {
        session: crate::recall_cli::SessionInfo {
            id: "sess-unrelated".to_string(),
            source: "codex".to_string(),
            source_id: "u1".to_string(),
            title: "Unrelated".to_string(),
            is_import: true,
            native_bound: false,
            source_file_path: None,
            children: Vec::new(),
        },
        parent_session_id: None,
        depth: 0,
        already_forgotten: false,
    };

    let cli = crate::recall_cli::RecallCli::from_env();
    let report = crate::delete::execute_batch(
        &cli,
        &[child, parent, root, unrelated],
        &[],
        crate::delete::DeleteMode::Trash,
        true,
        true,
        true,
    )
    .expect("ancestor skip report");

    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].session_id, "sess-unrelated");
    let failed_ids: Vec<&str> = report.failures.iter().map(|f| f.session_id.as_str()).collect();
    assert_eq!(failed_ids, vec!["sess-child", "sess-parent", "sess-root"]);
    assert!(report.failures[1].error.contains("sess-child"));
    assert!(report.failures[2].error.contains("sess-parent"));
}

#[test]
fn parse_and_filter_listed_sessions_supports_count_title_and_age() {
    let now_ms = 1_800_000_000_000i64;
    let day_ms = 86_400_000i64;
    let payload = json!({
        "sessions": [
            {
                "id": "s-short-old",
                "source": "codex",
                "title": "Reply to greeting",
                "custom_title": null,
                "message_count": 2,
                "started_at": now_ms - 10 * day_ms,
                "updated_at": now_ms - 10 * day_ms
            },
            {
                "id": "s-custom-title",
                "source": "pi",
                "title": "Untitled",
                "custom_title": "Smoke PONG check",
                "message_count": 4,
                "started_at": now_ms - 2 * day_ms,
                "updated_at": now_ms - 2 * day_ms
            },
            {
                "id": "s-long-work",
                "source": "claude-code",
                "title": "Refactor auth pipeline",
                "custom_title": null,
                "message_count": 42,
                "started_at": now_ms - 20 * day_ms,
                "updated_at": now_ms - 20 * day_ms
            }
        ]
    });
    let listed = crate::recall_cli::parse_session_list(&payload).expect("parse session list");
    assert_eq!(listed.len(), 3);

    let short = crate::delete::filter_listed_sessions(
        &listed,
        &crate::delete::SessionFilter { max_messages: Some(4), ..Default::default() },
        now_ms,
    )
    .expect("short filter");
    assert_eq!(short, vec!["s-short-old", "s-custom-title"]);

    let titled = crate::delete::filter_listed_sessions(
        &listed,
        &crate::delete::SessionFilter {
            title_contains: vec!["greeting".to_string(), "pong".to_string()],
            ..Default::default()
        },
        now_ms,
    )
    .expect("title filter");
    assert_eq!(titled, vec!["s-short-old", "s-custom-title"]);

    let old_and_short = crate::delete::filter_listed_sessions(
        &listed,
        &crate::delete::SessionFilter {
            max_messages: Some(5),
            older_than_days: Some(7),
            ..Default::default()
        },
        now_ms,
    )
    .expect("combined filter");
    assert_eq!(old_and_short, vec!["s-short-old"]);

    assert!(
        crate::delete::filter_listed_sessions(
            &listed,
            &crate::delete::SessionFilter {
                title_contains: vec!["   ".to_string()],
                ..Default::default()
            },
            now_ms,
        )
        .is_err()
    );
}

#[test]
fn expand_targets_preserves_parent_child_depth_when_both_are_seeds() {
    let parent = crate::recall_cli::SessionInfo {
        id: "parent-1".to_string(),
        source: "opencode".to_string(),
        source_id: "ses_p1".to_string(),
        title: "Parent".to_string(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: vec![crate::recall_cli::ChildSessionRef {
            id: "child-1".to_string(),
            source: "opencode".to_string(),
            source_id: "ses_c1".to_string(),
            parent_id: Some("parent-1".to_string()),
            depth: 1,
            relation: "spawn".to_string(),
        }],
    };
    let child = crate::recall_cli::SessionInfo {
        id: "child-1".to_string(),
        source: "opencode".to_string(),
        source_id: "ses_c1".to_string(),
        title: "Child".to_string(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: Vec::new(),
    };
    let mut failures = Vec::new();
    let targets = crate::delete::expand_targets_with_loader(
        vec![parent, child],
        true,
        false,
        &mut failures,
        |_| anyhow::bail!("should not need to reload existing seeds"),
    )
    .expect("expand");
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].session.id, "child-1");
    assert_eq!(targets[0].depth, 1);
    assert_eq!(targets[0].parent_session_id.as_deref(), Some("parent-1"));
    assert_eq!(targets[1].session.id, "parent-1");
    assert_eq!(targets[1].depth, 0);
    assert_eq!(targets[1].parent_session_id, None);
}

#[test]
fn resolve_targets_rejects_empty_project_and_filter_with_ids() {
    let cli = crate::recall_cli::RecallCli::from_env();
    let empty_proj = crate::delete::SessionFilter {
        project: Some("   ".to_string()),
        max_messages: Some(2),
        ..Default::default()
    };
    assert!(
        crate::delete::resolve_targets(
            &cli,
            &crate::delete::ResolveRequest {
                ids: &[],
                source: None,
                source_id: None,
                forgotten: false,
                filter: &empty_proj,
                include_children: true,
                continue_on_error: false,
            },
        )
        .is_err()
    );
    let with_id = crate::delete::SessionFilter { max_messages: Some(2), ..Default::default() };
    let ids = vec!["id-1".to_string()];
    assert!(
        crate::delete::resolve_targets(
            &cli,
            &crate::delete::ResolveRequest {
                ids: &ids,
                source: None,
                source_id: None,
                forgotten: false,
                filter: &with_id,
                include_children: true,
                continue_on_error: false,
            },
        )
        .is_err()
    );
}

#[test]
fn expand_targets_records_unreadable_child_and_blocks_ancestors_from_prior_failures() {
    let grandchild_ref = crate::recall_cli::ChildSessionRef {
        id: "sess-grandchild".to_string(),
        source: "opencode".to_string(),
        source_id: "ses_gc".to_string(),
        parent_id: Some("sess-parent".to_string()),
        depth: 1,
        relation: "spawn".to_string(),
    };
    let parent = crate::recall_cli::SessionInfo {
        id: "sess-parent".to_string(),
        source: "opencode".to_string(),
        source_id: "ses_p".to_string(),
        title: "Parent".to_string(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: vec![grandchild_ref.clone()],
    };
    let root = crate::recall_cli::SessionInfo {
        id: "sess-root".to_string(),
        source: "opencode".to_string(),
        source_id: "ses_r".to_string(),
        title: "Root".to_string(),
        is_import: false,
        native_bound: true,
        source_file_path: None,
        children: vec![crate::recall_cli::ChildSessionRef {
            id: "sess-parent".to_string(),
            source: "opencode".to_string(),
            source_id: "ses_p".to_string(),
            parent_id: Some("sess-root".to_string()),
            depth: 1,
            relation: "spawn".to_string(),
        }],
    };
    let unrelated = crate::recall_cli::SessionInfo {
        id: "sess-unrelated".to_string(),
        source: "codex".to_string(),
        source_id: "u1".to_string(),
        title: "Unrelated".to_string(),
        is_import: true,
        native_bound: false,
        source_file_path: None,
        children: Vec::new(),
    };

    let mut strict_failures = Vec::new();
    assert!(
        crate::delete::expand_targets_with_loader(
            vec![root.clone(), parent.clone()],
            true,
            false,
            &mut strict_failures,
            |id| anyhow::bail!("missing child: {id}"),
        )
        .is_err()
    );

    let mut expand_failures = Vec::new();
    let targets = crate::delete::expand_targets_with_loader(
        vec![root.clone(), parent.clone(), unrelated.clone()],
        true,
        true,
        &mut expand_failures,
        |id| anyhow::bail!("missing child: {id}"),
    )
    .expect("continue on unreadable child");
    assert_eq!(expand_failures.len(), 1);
    assert_eq!(expand_failures[0].session_id, "sess-grandchild");
    assert_eq!(expand_failures[0].stage, "resolve");

    let cli = crate::recall_cli::RecallCli::from_env();
    let report = crate::delete::execute_batch(
        &cli,
        &targets,
        &expand_failures,
        crate::delete::DeleteMode::Trash,
        true,
        true,
        true,
    )
    .expect("execute with expansion failures");
    let deleted_ids: Vec<&str> = report.results.iter().map(|r| r.session_id.as_str()).collect();
    assert_eq!(deleted_ids, vec!["sess-unrelated"]);
    let skipped_ids: Vec<&str> = report.failures.iter().map(|f| f.session_id.as_str()).collect();
    assert_eq!(skipped_ids, vec!["sess-parent", "sess-root"]);

    let mut prior_failures = vec![crate::delete::BatchFailure {
        session_id: "opencode:ses_gc".to_string(),
        source: Some("opencode".to_string()),
        source_id: Some("ses_gc".to_string()),
        stage: "resolve",
        error: "show by source failed".to_string(),
    }];
    let mut loader_calls = 0usize;
    let source_targets = crate::delete::expand_targets_with_loader(
        vec![root, parent, unrelated],
        true,
        true,
        &mut prior_failures,
        |_| {
            loader_calls += 1;
            anyhow::bail!("should not retry already-failed source key")
        },
    )
    .expect("expand skips already-failed source key");
    assert_eq!(loader_calls, 0);
    assert_eq!(prior_failures.len(), 1);

    let source_report = crate::delete::execute_batch(
        &cli,
        &source_targets,
        &prior_failures,
        crate::delete::DeleteMode::Trash,
        true,
        true,
        true,
    )
    .expect("execute skips ancestors matching failed source key");
    let source_deleted: Vec<&str> =
        source_report.results.iter().map(|r| r.session_id.as_str()).collect();
    assert_eq!(source_deleted, vec!["sess-unrelated"]);
    let source_skipped: Vec<&str> =
        source_report.failures.iter().map(|f| f.session_id.as_str()).collect();
    assert_eq!(source_skipped, vec!["sess-parent", "sess-root"]);
}
