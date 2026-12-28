use serde_json::Value;
use serde_json::json;

use crate::language_server::ServerConfig;

use super::harness::Harness;
use super::harness::client_capabilities;
use super::references::apply;

const SUPPRESS: &str = "Suppress with ";

/// A session on one file, with the issues in it.
async fn start(source: &str) -> (Harness, Vec<Value>) {
    let mut h = Harness::start(&[("a.php", source)]).await;
    let diagnostics = h.all_diagnostics().await;
    (h, diagnostics)
}

/// The code and the line of each issue.
fn keys(diagnostics: &[Value]) -> Vec<(String, u64)> {
    let mut keys: Vec<_> = diagnostics.iter().map(key).collect();
    keys.sort_unstable();
    keys
}

fn key(diagnostic: &Value) -> (String, u64) {
    (diagnostic["code"].as_str().unwrap().to_owned(), diagnostic["range"]["start"]["line"].as_u64().unwrap())
}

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

async fn suppression(h: &mut Harness, source: &str, diagnostic: &Value) -> Option<String> {
    let actions = quick_fixes(h, diagnostic).await;
    let action = actions.iter().find(|action| action["title"].as_str().unwrap().starts_with(SUPPRESS))?;
    assert!(action["isPreferred"].is_null());
    Some(apply(source, &action["edit"]["changes"][h.url("a.php")]))
}

#[tokio::test]
async fn a_suppression_removes_the_issues_of_its_code_and_line_only() {
    for source in [
        "<?php\n\nmissing_one();\nmissing_two();\n",
        "<?php\n\nif (true) {\n    missing_one(missing_two());\n    missing_three();\n}\n",
        "<?php\r\n\r\nif (true) {\r\n\t$x = missing_one();\r\n}\r\n",
        "<?php\n\n$x = 'first\nsecond' . missing_one();\n",
        "<?php\n\n$x = <<<EOT\n    {$missing}\n    text\n    EOT;\n",
        "<?php\n\nmissing_one(/* first\nsecond */ missing_two());\n",
        "<?php\n\nfinal class A\n{\n    /**\n     * Text.\n     */\n    public function run(): int\n    {\n        return missing_one();\n    }\n}\n",
        "<?php\n\nfinal class A extends Missing\n{\n    public function run(Unknown $a): void {}\n}\n",
        "<?php\n\n// @mago-expect analysis:non-existent-function\nmissing_one(missing_two());\n",
        "<?php\n\nmissing_one(\n    missing_two(),\n    [missing_three()],\n);\n",
        "<p>\n<?php\nmissing_one();\n?>\n</p>\n",
    ] {
        let (mut h, diagnostics) = start(source).await;
        let mut checked = 0;
        for diagnostic in &diagnostics {
            let Some(suppressed) = suppression(&mut h, source, diagnostic).await else { continue };
            assert_eq!(suppressed.lines().count(), source.lines().count() + 1, "{suppressed}");

            let first = suppressed.lines().zip(source.lines()).position(|(new, old)| new != old).unwrap() as u64;
            let mut expected = keys(&diagnostics);
            let (code, line) = key(diagnostic);
            expected.retain(|issue| issue.0 != code || !(first..=line).contains(&issue.1));
            expected.iter_mut().filter(|(_, line)| *line >= first).for_each(|(_, line)| *line += 1);
            expected.sort_unstable();
            assert_eq!(keys(&start(&suppressed).await.1), expected, "{suppressed}");
            checked += 1;
        }
        assert!(checked > 0, "{source}: {diagnostics:?}");
    }
}

#[tokio::test]
async fn a_suppression_counts_the_issues_on_its_line_and_keeps_the_indentation() {
    for (source, expected) in [
        ("<?php\n\tmissing_one();\n", "<?php\n\t// @mago-expect analysis:non-existent-function\n\tmissing_one();\n"),
        (
            "<?php\nmissing_one(missing_two());\n",
            "<?php\n// @mago-expect analysis:non-existent-function(2)\nmissing_one(missing_two());\n",
        ),
    ] {
        let mut h = Harness::start_analysis(&[("a.php", source)]).await;
        let diagnostics = h.all_diagnostics().await;
        let diagnostic = diagnostics.iter().find(|diagnostic| diagnostic["code"] == "non-existent-function").unwrap();
        assert_eq!(suppression(&mut h, source, diagnostic).await.as_deref(), Some(expected));
    }
}

#[tokio::test]
async fn lines_without_room_for_a_comment_have_no_suppression() {
    for source in [
        "<?php missing_one();\n",
        "<p>\n<?= missing_one() ?>\n",
        "<?php\n\n// @mago-expect analysis:non-existent-function\n$x = 1;\n",
        "<?php\n\n$x = ;\nmissing_one();\n",
    ] {
        let mut h = Harness::start_analysis(&[("a.php", source)]).await;
        let diagnostics = h.all_diagnostics().await;
        assert!(!diagnostics.is_empty(), "{source}");
        for diagnostic in &diagnostics {
            assert_eq!(suppression(&mut h, source, diagnostic).await, None, "{source}");
        }
    }
}

#[tokio::test]
async fn issues_found_in_another_file_have_no_suppression() {
    let source =
        "<?php\n\ntrait Runs\n{\n    public function run(): string\n    {\n        return missing();\n    }\n}\n";
    let user = "<?php interface Runner { public function run(): int; } final class A implements Runner { use Runs; }";
    let mut h = Harness::start(&[("a.php", source), ("b.php", user)]).await;
    let diagnostics = h.all_diagnostics().await;
    let find = |code: &str| diagnostics.iter().find(|diagnostic| diagnostic["code"] == code).unwrap();
    assert_eq!(suppression(&mut h, source, find("incompatible-return-type")).await, None);
    assert!(suppression(&mut h, source, find("non-existent-function")).await.is_some());
}

#[tokio::test]
async fn guard_issues_can_be_suppressed() {
    let config =
        "[guard]\n[[guard.perimeter.rules]]\nnamespace = \"App\\\\Domain\\\\\"\npermit = [\"@self\", \"@native\"]\n";
    let source = "<?php\n\nnamespace App\\Domain;\n\nuse App\\Infra\\Entity;\n\n$entity = Entity::class;\n";
    let files =
        [("mago.toml", config), ("Entity.php", "<?php namespace App\\Infra; class Entity {}"), ("a.php", source)];
    let settings = ServerConfig { analyzer: false, linter: false, ..ServerConfig::default() };
    let mut h = Harness::start_with(&files, settings, client_capabilities()).await;
    let diagnostics = h.all_diagnostics().await;
    let diagnostic = diagnostics.iter().find(|diagnostic| diagnostic["code"] == "disallowed-use").unwrap();
    let suppressed = suppression(&mut h, source, diagnostic).await.unwrap();
    assert!(suppressed.contains("// @mago-expect guard:disallowed-use\nuse App"), "{suppressed}");
    h.open("a.php", &suppressed).await;
    let remaining = h.all_diagnostics().await;
    assert!(remaining.iter().all(|diagnostic| diagnostic["code"] != "disallowed-use"), "{remaining:?}");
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
        let fix = fixes.iter().find(|fix| !fix["title"].as_str().unwrap().starts_with(SUPPRESS)).unwrap();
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

#[tokio::test]
async fn a_suppression_above_a_declaration_keeps_the_existing_pragma_working() {
    let existing = "analysis:non-existent-function";
    let new = "@mago-expect analysis:non-existent-class-like(1)";
    let cases = [
        (
            format!("    // @mago-expect {existing}\n"),
            format!("    // @mago-expect {existing},non-existent-class-like(1)\n"),
        ),
        (
            format!("    // @mago-expect {existing} Known.\n"),
            format!("    // @mago-expect {existing},non-existent-class-like(1) Known.\n"),
        ),
        (
            format!("    /**\n     * Text.\n     *\n     * @mago-expect {existing}\n     */\n"),
            format!("    /**\n     * Text.\n     *\n     * {new}\n     * @mago-expect {existing}\n     */\n"),
        ),
        (format!("    // @mago-ignore {existing}\n"), format!("    // {new}\n    // @mago-ignore {existing}\n")),
        ("    /** Text. */\n".to_owned(), format!("    /** Text. */\n    // {new}\n")),
    ];
    for (before, after) in cases {
        let source = format!(
            "<?php\n\nfinal class A\n{{\n{before}    public function run(Unknown $a): void {{\n        missing_one();\n        missing_two();\n    }}\n}}\n"
        );
        let mut h = Harness::start_analysis(&[("a.php", &source)]).await;
        let diagnostics = h.all_diagnostics().await;
        let diagnostic = diagnostics.iter().find(|found| found["code"] == "non-existent-class-like").unwrap();
        let suppressed = suppression(&mut h, &source, diagnostic).await.unwrap();
        assert_eq!(suppressed, source.replacen(&before, &after, 1));

        let codes = |found: &[Value]| -> Vec<_> { keys(found).into_iter().map(|(code, _)| code).collect() };
        let mut expected = codes(&diagnostics);
        expected.retain(|code| code != "non-existent-class-like");
        let mut h = Harness::start_analysis(&[("a.php", &suppressed)]).await;
        assert_eq!(codes(&h.all_diagnostics().await), expected, "{suppressed}");
    }
}

#[tokio::test]
async fn a_suppression_counts_the_issues_in_the_baseline() {
    let config = "[analyzer]\nbaseline = \"analysis.toml\"\n";
    let baseline = "variant = \"loose\"\n\n[[issues]]\nfile = \"a.php\"\ncode = \"non-existent-function\"\nmessage = \"Function `missing_one` could not be found.\"\ncount = 1\n";
    let source = "<?php\n\nfunction f(): void {\n    missing_one(); missing_two();\n}\n";
    let functions = |diagnostics: Vec<Value>| -> Vec<Value> {
        diagnostics.into_iter().filter(|found| found["code"] == "non-existent-function").collect()
    };
    let mut h = Harness::start(&[("mago.toml", config), ("analysis.toml", baseline), ("a.php", source)]).await;
    let visible = functions(h.all_diagnostics().await);
    assert_eq!(visible.len(), 1);
    let suppressed = suppression(&mut h, source, &visible[0]).await.unwrap();
    assert!(suppressed.contains("non-existent-function(2)\n"), "{suppressed}");
    let mut h = Harness::start(&[("mago.toml", config), ("analysis.toml", baseline), ("a.php", &suppressed)]).await;
    assert_eq!(functions(h.all_diagnostics().await), Vec::<Value>::new(), "{suppressed}");
}
