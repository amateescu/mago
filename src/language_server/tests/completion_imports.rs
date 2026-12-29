use tower_lsp_server::gen_lsp_types::{Position, TextEdit};

use super::harness::Harness;

const LIBRARY: &str = r"<?php
namespace Lib\Http { class Request {} class Response {} }
namespace Lib\Mail { class Mailer {} class Request {} }
namespace App { class Local {} }
namespace { class Globe {} class Marble {} }
";

/// Completes at `|` with the given label and class, and returns the file with all the edits of the item.
async fn accept(marked: &str, label: &str, class: &str) -> String {
    let mut h = Harness::start(&[("lib.php", LIBRARY), ("a.php", "<?php\n")]).await;
    h.open("a.php", "<?php\n").await;
    let (source, items) = h.complete_marked(marked).await;
    let item = items
        .iter()
        .find(|item| item["label"] == label && item["documentation"]["value"] == class)
        .unwrap_or_else(|| panic!("{class} is missing: {items:#?}"));
    let mut edits: Vec<_> = item["additionalTextEdits"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([&item["textEdit"]])
        .map(|edit| serde_json::from_value::<TextEdit>(edit.clone()).unwrap())
        .collect();
    edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    let mut result = source.clone();
    for edit in edits.into_iter().rev() {
        let range = offset(&source, edit.range.start)..offset(&source, edit.range.end);
        result.replace_range(range, &edit.new_text);
    }
    result
}

fn offset(source: &str, position: Position) -> usize {
    source.split_inclusive('\n').take(position.line as usize).map(str::len).sum::<usize>() + position.character as usize
}

#[tokio::test]
async fn class_completion_adds_a_use_statement() {
    for (marked, expected) in [
        (
            "<?php\n\nnamespace App;\n\nnew Mail|;\n",
            "<?php\n\nnamespace App;\n\nuse Lib\\Mail\\Mailer;\n\nnew Mailer;\n",
        ),
        (
            "<?php\nnamespace App;\n\nuse Lib\\Http\\Request;\nuse Other\\Thing; // Kept.\n\nnew Mail|;\n",
            "<?php\nnamespace App;\n\nuse Lib\\Http\\Request;\nuse Lib\\Mail\\Mailer;\nuse Other\\Thing; // Kept.\n\nnew Mailer;\n",
        ),
        (
            "<?php\nnamespace App;\n\nuse Abc\\{One, Two}; // Kept.\n\nnew Mail|;\n",
            "<?php\nnamespace App;\n\nuse Abc\\{One, Two}; // Kept.\nuse Lib\\Mail\\Mailer;\n\nnew Mailer;\n",
        ),
        // The imports aren't sorted.
        (
            "<?php\nnamespace App;\nuse Zed\\One;\nuse Abc\\Two;\nnew Mail|;\n",
            "<?php\nnamespace App;\nuse Zed\\One;\nuse Abc\\Two;\nuse Lib\\Mail\\Mailer;\nnew Mailer;\n",
        ),
        (
            "<?php\n\n/**\n * @file\n */\n\n/**\n * Runs.\n */\nfunction run(Mail|) {}\n",
            "<?php\n\n/**\n * @file\n */\n\nuse Lib\\Mail\\Mailer;\n\n/**\n * Runs.\n */\nfunction run(Mailer) {}\n",
        ),
        (
            "<?php\n\ndeclare(strict_types=1);\n\nnew Mail|;\n",
            "<?php\n\ndeclare(strict_types=1);\n\nuse Lib\\Mail\\Mailer;\n\nnew Mailer;\n",
        ),
        (
            "<?php\nnamespace One {\n    use Lib\\Mail\\Mailer;\n}\nnamespace Two {\n    new Mail|;\n}\n",
            "<?php\nnamespace One {\n    use Lib\\Mail\\Mailer;\n}\nnamespace Two {\n    use Lib\\Mail\\Mailer;\n    new Mailer;\n}\n",
        ),
        // The other uses of the name don't have a class yet.
        (
            "<?php\nnamespace App;\n/** @param Mailer $a */\nfunction f(Mailer $a): void {}\nnew Mailer|;\n",
            "<?php\nnamespace App;\n\nuse Lib\\Mail\\Mailer;\n/** @param Mailer $a */\nfunction f(Mailer $a): void {}\nnew Mailer;\n",
        ),
    ] {
        assert_eq!(accept(marked, "Mailer", r"Lib\Mail\Mailer").await, expected, "{marked}");
    }
}

#[tokio::test]
async fn class_completion_keeps_the_full_name_when_the_short_name_is_taken() {
    for marked in [
        "<?php\nnamespace App;\nuse Lib\\Http\\Request;\nnew Reques|;\n",
        "<?php\nnamespace App;\nuse Lib\\Http\\Response as Request;\nnew Reques|;\n",
        "<?php\nnamespace App;\nuse Lib\\Mail\\Request as MailRequest;\nnew Reques|;\n",
        "<?php\nnamespace App;\nclass Request {}\nnew Reques|;\n",
        "<?php\nnamespace App;\nfunction f(Request\\Part $a): void {}\nnew Reques|;\n",
        "<?php\nnamespace App;\n/** @param Request\\Part $a */\nfunction f($a): void {}\nnew Reques|;\n",
    ] {
        let expected = marked.replacen("Reques|", r"\Lib\Mail\Request", 1);
        assert_eq!(accept(marked, "Request", r"Lib\Mail\Request").await, expected, "{marked}");
    }
}

#[tokio::test]
async fn global_classes_are_only_imported_next_to_other_global_classes() {
    let marked = "<?php\nnamespace App;\nuse Lib\\Mail\\Mailer;\nnew Glob|;\n";
    assert_eq!(accept(marked, "Globe", "Globe").await, marked.replacen("Glob|", r"\Globe", 1));
    assert_eq!(
        accept("<?php\nnamespace App;\nuse Marble;\nnew Glob|;\n", "Globe", "Globe").await,
        "<?php\nnamespace App;\nuse Globe;\nuse Marble;\nnew Globe;\n"
    );
}
