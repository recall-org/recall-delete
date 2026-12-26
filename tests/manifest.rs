use std::process::Command;

use serde_json::{Value, json};

#[test]
fn binary_prints_extension_manifest_with_session_trash_capability() {
    let output = Command::new(env!("CARGO_BIN_EXE_recall-delete"))
        .arg("--recall-extension-manifest")
        .output()
        .expect("run recall-delete --recall-extension-manifest");
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));

    let manifest: Value =
        serde_json::from_slice(&output.stdout).expect("valid extension manifest json");
    assert_eq!(manifest["name"], "delete");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["protocol"], 2);
    assert_eq!(manifest["min_recall"], "1.2.0");
    assert_eq!(manifest["capabilities"], json!({ "session_trash": 1 }));
}
