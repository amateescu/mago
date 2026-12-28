use serde_json::Value;
use serde_json::json;

use crate::language_server::ServerConfig;

use super::harness::Harness;
use super::harness::client_capabilities;
use super::references::apply;

async fn quick_fixes(h: &mut Harness, diagnostic: &Value) -> Vec<Value> {
    let params = json!({
        "textDocument": { "uri": h.url("a.php") },
        "range": diagnostic["range"],
        "context": { "diagnostics": [diagnostic], "only": ["quickfix"] },
    });
    let mut actions = h.request("textDocument/codeAction", params).await.as_array().cloned().unwrap_or_default();
    actions.retain(|action| action["diagnostics"][0]["code"] == diagnostic["code"]);
    actions
}

#[tokio::test]
async fn unsafe_fixes_are_marked_and_not_preferred() {
    let source = "<?php\n\nwhile (true) {}\n$a = (integer) '1';\n";
    let mut config = ServerConfig::default();
    config.configuration.linter.rules.no_empty_loop.enabled = true;
    let mut h = Harness::start_with(&[("a.php", source)], config, client_capabilities()).await;
    let diagnostics = h.all_diagnostics().await;
    for (code, safe) in [("no-empty-loop", false), ("deprecated-cast", true)] {
        let diagnostic = diagnostics.iter().find(|diagnostic| diagnostic["code"] == code).unwrap();
        let fixes = quick_fixes(&mut h, diagnostic).await;
        let fix = fixes.first().unwrap();
        assert_eq!(fix["title"].as_str().unwrap().ends_with(" (unsafe)"), !safe, "{fix}");
        assert_eq!(fix["isPreferred"].as_bool().unwrap_or(false), safe);
    }
}

#[tokio::test]
async fn fix_all_applies_the_safe_fixes_of_the_linter() {
    let source = "<?php\n\nwhile (true) {}\n$a = (integer) '1';\n$b = (boolean) (integer) '2';\nmissing_one();\n";
    let mut config = ServerConfig::default();
    config.configuration.linter.rules.no_empty_loop.enabled = true;
    let mut h = Harness::start_with(&[("a.php", source)], config, client_capabilities()).await;
    for only in [json!(["source.fixAll"]), json!(["source.fixAll.mago"]), json!(["source"])] {
        let actions = h.actions(source, 0..0, only, "").await;
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0]["kind"], "source.fixAll.mago");
        let fixed = apply(source, &actions[0]["edit"]["changes"][h.url("a.php")]);
        assert!(fixed.contains("while (true) {}\n$a = (int) '1';\n$b = (bool) (int) '2';\n"), "{fixed}");
    }

    // Without a kind, the request is for the actions at the cursor.
    let all = h.actions(source, 0..source.len(), Value::Null, "").await;
    assert!(all.iter().all(|action| action["kind"] != "source.fixAll.mago"));

    let broken = "<?php\n\n$a = (integer) ;\n$b = (integer) '1';\n";
    h.open("a.php", broken).await;
    assert!(h.actions(broken, 0..0, json!(["source.fixAll"]), "").await.is_empty());
}
