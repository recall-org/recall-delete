use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct RecallCli {
    bin: OsString,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildSessionRef {
    pub id: String,
    pub source: String,
    pub source_id: String,
    pub parent_id: Option<String>,
    pub depth: usize,
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub source: String,
    pub source_id: String,
    pub title: String,
    pub is_import: bool,
    pub native_bound: bool,
    pub source_file_path: Option<String>,
    pub children: Vec<ChildSessionRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForgottenNativeEntry {
    pub source: String,
    pub source_id: String,
    pub ignored_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnforgetOutcome {
    pub restored_mode: Option<String>,
    pub session_id: Option<String>,
}

impl RecallCli {
    pub fn from_env() -> Self {
        let bin = std::env::var_os("RECALL_BIN")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| OsString::from("recall"));
        Self { bin }
    }

    fn run_json(&self, args: &[&str]) -> Result<Value> {
        let output = Command::new(&self.bin)
            .args(args)
            .output()
            .with_context(|| format!("failed to run recall CLI: {}", self.bin.to_string_lossy()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!(
                "recall {} failed ({}){}",
                args.join(" "),
                output.status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("invalid JSON from recall {}", args.join(" ")))
    }

    fn run_status(&self, args: &[&str]) -> Result<()> {
        let output = Command::new(&self.bin)
            .args(args)
            .output()
            .with_context(|| format!("failed to run recall CLI: {}", self.bin.to_string_lossy()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!(
                "recall {} failed ({}){}",
                args.join(" "),
                output.status,
                if detail.is_empty() { String::new() } else { format!(": {detail}") }
            );
        }
        Ok(())
    }

    pub fn show_by_id(&self, id: &str) -> Result<SessionInfo> {
        let value = self.run_json(&["session", "show", "--id", id, "--format", "json"])?;
        parse_session_show(&value)
    }

    pub fn show_by_source(&self, source: &str, source_id: &str) -> Result<SessionInfo> {
        let value = self.run_json(&[
            "session",
            "show",
            "--source",
            source,
            "--source-id",
            source_id,
            "--format",
            "json",
        ])?;
        parse_session_show(&value)
    }

    pub fn export_jsonl(&self, id: &str, output_path: &Path) -> Result<()> {
        let out_str = output_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 export path: {}", output_path.display()))?;
        self.run_status(&[
            "session", "export", "--id", id, "--format", "jsonl", "--output", out_str,
        ])
    }

    pub fn forget_ids(&self, ids: &[String]) -> Result<Value> {
        let mut args: Vec<&str> = vec!["session", "forget"];
        for id in ids {
            args.push("--id");
            args.push(id.as_str());
        }
        args.push("--format");
        args.push("json");
        self.run_json(&args)
    }

    pub fn list_forgotten(&self, source: Option<&str>) -> Result<Vec<ForgottenNativeEntry>> {
        let mut args = vec!["session", "forget", "--list", "--format", "json"];
        if let Some(src) = source {
            args.push("--source");
            args.push(src);
        }
        let value = self.run_json(&args)?;
        let Some(items) = value.get("native").and_then(Value::as_array) else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let Some(source) = item.get("source").and_then(Value::as_str) else {
                continue;
            };
            let Some(source_id) = item.get("source_id").and_then(Value::as_str) else {
                continue;
            };
            let ignored_at = item.get("ignored_at").and_then(Value::as_i64).unwrap_or(0);
            entries.push(ForgottenNativeEntry {
                source: source.to_string(),
                source_id: source_id.to_string(),
                ignored_at,
            });
        }
        Ok(entries)
    }

    pub fn unforget_restore(&self, restore_from: &Path) -> Result<UnforgetOutcome> {
        let path_str = restore_from
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF-8 restore path: {}", restore_from.display()))?;
        let value = self.run_json(&[
            "session",
            "unforget",
            "--restore-from",
            path_str,
            "--format",
            "json",
        ])?;
        Ok(UnforgetOutcome {
            restored_mode: value.get("restored_mode").and_then(Value::as_str).map(str::to_string),
            session_id: value.get("session_id").and_then(Value::as_str).map(str::to_string),
        })
    }
}

pub fn parse_session_show(value: &Value) -> Result<SessionInfo> {
    let session = value
        .get("session")
        .ok_or_else(|| anyhow::anyhow!("missing session object in recall show output"))?;
    let id = session
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing session.id"))?
        .to_string();
    let source = session
        .get("source")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing session.source"))?
        .to_string();
    let source_id = session
        .get("source_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("missing session.source_id"))?
        .to_string();
    let title = session.get("title").and_then(Value::as_str).unwrap_or_default().to_string();
    let is_import = session.get("is_import").and_then(Value::as_bool).unwrap_or(false);
    let native_bound = session.get("native_bound").and_then(Value::as_bool).unwrap_or(!is_import);

    let source_file_path =
        session.get("source_file_path").and_then(Value::as_str).map(str::to_string).or_else(|| {
            session.get("locations").and_then(Value::as_array).and_then(|locs| {
                locs.iter().find_map(|loc| {
                    loc.get("source_file_path")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
            })
        });

    let mut children = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(id.clone());

    if let Some(related) = value.get("related").and_then(Value::as_array) {
        for item in related {
            let depth = item.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
            if depth == 0 {
                continue;
            }
            let Some(cid) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !seen.insert(cid.to_string()) {
                continue;
            }
            let csource =
                item.get("source").and_then(Value::as_str).unwrap_or(source.as_str()).to_string();
            let csource_id =
                item.get("source_id").and_then(Value::as_str).unwrap_or_default().to_string();
            let parent_id = item.get("parent_id").and_then(Value::as_str).map(str::to_string);
            let relation =
                item.get("relation").and_then(Value::as_str).unwrap_or("subagent").to_string();
            children.push(ChildSessionRef {
                id: cid.to_string(),
                source: csource,
                source_id: csource_id,
                parent_id,
                depth,
                relation,
            });
        }
    }

    if let Some(topo_children) =
        session.get("topology").and_then(|t| t.get("children")).and_then(Value::as_array)
    {
        for item in topo_children {
            let Some(cid) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !seen.insert(cid.to_string()) {
                continue;
            }
            let csource =
                item.get("source").and_then(Value::as_str).unwrap_or(source.as_str()).to_string();
            let csource_id =
                item.get("source_id").and_then(Value::as_str).unwrap_or_default().to_string();
            let relation =
                item.get("relation").and_then(Value::as_str).unwrap_or("subagent").to_string();
            children.push(ChildSessionRef {
                id: cid.to_string(),
                source: csource,
                source_id: csource_id,
                parent_id: Some(id.clone()),
                depth: 1,
                relation,
            });
        }
    }

    children.sort_by(|a, b| b.depth.cmp(&a.depth).then_with(|| a.id.cmp(&b.id)));

    Ok(SessionInfo {
        id,
        source,
        source_id,
        title,
        is_import,
        native_bound,
        source_file_path,
        children,
    })
}
