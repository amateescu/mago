use serde_json::Value;

use super::harness::Harness;

async fn keywords(marked: &str) -> Vec<String> {
    let mut h = Harness::start(&[("a.php", "<?php\n")]).await;
    h.open("a.php", "<?php\n").await;
    let (_, items) = h.complete_marked(marked).await;
    let keyword = |item: &&Value| item["kind"] == 14;
    items.iter().filter(keyword).map(|item| item["textEdit"]["newText"].as_str().unwrap().to_owned()).collect()
}

#[tokio::test]
async fn keywords_complete_where_php_accepts_them() {
    for (marked, expected) in [
        ("<?php function f() { retu| }", &["return"][..]),
        ("<?php function f() { $a = 1; RETU| }", &["return"]),
        ("<?php if ($a) { thr| }", &["throw"]),
        ("<?php $a = isse|;", &["isset"]),
        ("<?php $a = mat|;", &["match"]),
        ("<?php $a = $b insta|;", &["instanceof"]),
        ("<?php $a = retu|;", &[]),
        ("<?php r|", &[]),
        ("<?php class A { retu| }", &[]),
        ("<?php $a->isse|;", &[]),
        ("<?php new Clon|;", &[]),
    ] {
        assert_eq!(keywords(marked).await, expected, "{marked}");
    }
}
