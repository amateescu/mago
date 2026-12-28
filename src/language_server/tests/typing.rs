use serde_json::Value;
use serde_json::json;

use super::harness::Harness;
use super::harness::position;

const SOURCE: &str = "<?php
class Item { public int $size = 0; public function other(): Other { return new Other(); } }
class Other { public int $weight = 0; public function item(): Item { return new Item(); } }
class Holder {
    private Item $item;
    public function run(Other $other): void {
        // BODY
    }
    public function later(Item $later): void { $later->size; }
}
";

fn labels(response: &Value) -> Vec<&str> {
    response["result"]["items"].as_array().unwrap().iter().map(|item| item["label"].as_str().unwrap()).collect()
}

/// Sends every message at once, so edits and requests arrive while earlier texts are analyzed.
#[tokio::test]
async fn answers_during_fast_typing_belong_to_the_text_before_them() {
    let mut h = Harness::start(&[("a.php", SOURCE)]).await;
    h.open("a.php", SOURCE).await;
    let uri = h.url("a.php");
    let mut version = 1;
    for round in 0..5 {
        let mut completions = Vec::new();
        let mut hovers = Vec::new();
        for (typed, has, lacks) in [
            ("$this->", "run", "weight"),
            ("$this->r", "run", "weight"),
            ("$made = new Item(); $made->", "other", "weight"),
            ("$made = new Other(); $made->", "weight", "other"),
            ("$made = $this->item->other(); $made->", "weight", "other"),
            ("\n\n\n$other->item()->", "size", "weight"),
            ("$other->item()->other()->", "weight", "size"),
            ("$other = $this->item; $other->", "size", "weight"),
        ] {
            let mut text = SOURCE.to_owned();
            let start = text.find("// BODY").unwrap();
            // The last characters arrive one by one.
            for end in typed.len() - 3..=typed.len() {
                version += 1;
                text = SOURCE.replace("// BODY", &typed[..end]);
                h.change("a.php", &text, version).await;
            }
            let at = |offset: usize| json!({ "textDocument": { "uri": uri }, "position": position(&text, offset) });
            let later = text.rfind("$later->").unwrap();
            hovers.push(h.client.send_request("textDocument/hover", at(later + 1)).await);
            let id = h.client.send_request("textDocument/completion", at(start + typed.len())).await;
            completions.push((id, typed, has, lacks));
        }
        version += 1;
        h.change("a.php", SOURCE, version).await;
        let position = position(SOURCE, SOURCE.find("later(").unwrap());
        let params = json!({ "textDocument": { "uri": uri }, "position": position, "newName": "after" });
        let rename = h.client.send_request("textDocument/rename", params).await;

        let ids: Vec<_> =
            completions.iter().map(|(id, ..)| *id).chain(hovers.iter().copied()).chain([rename]).collect();
        let mut responses = h.client.await_responses(&ids, 10).await;
        for (id, typed, has, lacks) in completions {
            let response = &responses[&id];
            let labels = labels(response);
            assert!(labels.contains(&has) && !labels.contains(&lacks), "round {round}, {typed}: {labels:?}");
        }
        for id in hovers {
            let response = &responses[&id];
            assert!(response["result"]["contents"]["value"].as_str().unwrap().contains("Item"), "{response}");
        }
        let edits = responses.get_mut(&rename).unwrap()["result"]["changes"][&uri].take();
        assert_eq!(edits.as_array().unwrap().len(), 1, "{edits}");
        assert_eq!(edits[0]["range"]["start"], json!(position), "{edits}");
    }

    let published = h.diagnostics().await;
    let last = published.iter().rfind(|published| published["uri"] == json!(uri)).unwrap();
    assert_eq!(last["version"], version);
    version += 1;
    h.change("a.php", &SOURCE.replace("// BODY", "missing();"), version).await;
    let published = h.next_diagnostics().await;
    assert_eq!(published["version"], version);
    assert!(published["diagnostics"].to_string().contains("missing"), "{published}");
}
