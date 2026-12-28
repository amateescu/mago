use serde_json::Value;
use serde_json::json;

use super::harness::Harness;
use super::harness::position;

const DECLARATIONS: &str = r"<?php
function work(mixed $first, mixed $second, mixed $third = null): void {}
function inner(int $left, int $right): int { return $left + $right; }
function collect(int $head, int ...$values): void {}
class Worker {
    public function __construct(string $name) {}
    public function run(string $name, int $count): void {}
    public static function build(string $name): self { return new self($name); }
}
class Child extends Worker {}
class Other { public function run(string $name, int $amount): void {} }
class Missing {}
";

async fn hints(h: &mut Harness, source: &str, start: usize, end: usize) -> Value {
    h.request(
        "textDocument/inlayHint",
        json!({"textDocument":{"uri":h.url("a.php")},"range":{
            "start":position(source, start),"end":position(source, end)
        }}),
    )
    .await
}

/// Checks the parameter name hints.
fn check(source: &str, result: &Value, expected: &[(&str, &str)]) {
    let result: Vec<_> = result.as_array().unwrap().iter().filter(|hint| hint["kind"] == 2).cloned().collect();
    let mut expected: Vec<_> = expected
        .iter()
        .map(|(needle, label)| {
            let offset = source.find(needle).unwrap() as u32;
            (offset, json!({"position":position(source, offset as usize),"label":label,"kind":2,"paddingRight":true}))
        })
        .collect();
    expected.sort_unstable_by_key(|(offset, _)| *offset);
    assert_eq!(result, expected.into_iter().map(|(_, hint)| hint).collect::<Vec<_>>(), "{source}");
}

#[tokio::test]
async fn inlay_hints_resolve_function_fallback_imports_and_shadowing() {
    let library = "<?php namespace Lib; function work(int $local): void {}";
    let source = r"<?php namespace App; use function Lib\work as local;
work(10, 20); local(30); \work(40, 50); Missing\work(60); namespace\work(70); work(...);
use function Missing\work as absent; absent(80);
";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("namespaced.php", library), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[("10", "first:"), ("20", "second:"), ("30", "local:"), ("40", "first:"), ("50", "second:")],
    );
    let shadow = "<?php namespace App; function work(int $local): void {} work(90);";
    h.open("a.php", shadow).await;
    check(shadow, &hints(&mut h, shadow, 0, shadow.len()).await, &[("90", "local:")]);
}

#[tokio::test]
async fn inlay_hints_cover_inherited_methods_static_calls_and_constructors() {
    let source = "<?php $w = new Child('ctor'); $w->run('method', 11); $w?->run('safe', 12); Child::build('static')->run('chain', 13);";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("'ctor'", "name:"),
            ("'method'", "name:"),
            ("11", "count:"),
            ("'safe'", "name:"),
            ("12", "count:"),
            ("'static'", "name:"),
            ("'chain'", "name:"),
            ("13", "count:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_require_union_agreement_and_known_targets() {
    let source = "<?php function known(Worker|Other $w): void { $w->run('same', 10); } function unknown(Worker|Missing $w): void { $w->run('unknown', 20); }";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(source, &hints(&mut h, source, 0, source.len()).await, &[("'same'", "name:")]);
}

#[tokio::test]
async fn inlay_hints_skip_nested_commas_named_arguments_and_unpacking() {
    let source = "<?php work([1, 2], function ($a, $b) { return [$a, $b]; }, (3)); work(inner(4, 5), match (6) { 6, 7 => 8 }, third /* gap */ : 9); collect(10, 11, 12); collect(head: 13, extra: 14); collect(15, ...[16, 17]); work(fn($a, $b) => [$a, $b], null);";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("[1, 2]", "first:"),
            ("function ($a", "second:"),
            ("(3)", "third:"),
            ("inner(4", "first:"),
            ("4, 5", "left:"),
            ("5)", "right:"),
            ("match (6)", "second:"),
            ("10", "head:"),
            ("11", "...values:"),
            ("15", "head:"),
            ("fn($a", "first:"),
            ("null", "second:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_label_only_the_first_variadic_argument() {
    let source = r"<?php
function tagged(string $name, int $count, string ...$tags): void {}
final class Command {}
final class Bus { public function dispatch(object ...$commands): void {} }
function send(Bus $bus, array $list, array $more): void {
    $bus->dispatch(new Command());
    $bus->dispatch(new Command(), new Command(), new Command());
    $bus->dispatch(...$list);
    $bus->dispatch(...$list, ...$more);
    tagged('one', 401);
    tagged('two', 402, 'tag-a');
    tagged('three', 403, 'tag-b', 'tag-c', 'tag-d');
    tagged('four', 404, ...$list);
    tagged('five', ...$list);
}
";
    let mut h = Harness::start(&[("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("new Command());", "...commands:"),
            ("new Command(), new", "...commands:"),
            ("'one'", "name:"),
            ("401", "count:"),
            ("'two'", "name:"),
            ("402", "count:"),
            ("'tag-a'", "...tags:"),
            ("'three'", "name:"),
            ("403", "count:"),
            ("'tag-b'", "...tags:"),
            ("'four'", "name:"),
            ("404", "count:"),
            ("'five'", "name:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_require_union_agreement_on_variadic_parameters() {
    let source = r"<?php
class Stack { public function push(int ...$items): void {} public function tag(string $name, string ...$tags): void {} }
class Queue { public function push(int ...$items): void {} public function tag(string $name, string ...$tags): void {} }
class Fixed { public function push(int $items, int $more = 0): void {} public function tag(string $name, string $tags = ''): void {} }
function fill(Stack|Queue $agreeing, Stack|Fixed $mixed): void {
    $agreeing->push(501, 502, 503);
    $agreeing->tag('agree', 'tag-a', 'tag-b');
    $mixed->push(504, 505);
    $mixed->tag('mixed', 'tag-c');
}
";
    let mut h = Harness::start(&[("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("501", "...items:"),
            ("'agree'", "name:"),
            ("'tag-a'", "...tags:"),
            ("504", "items:"),
            ("'mixed'", "name:"),
            ("'tag-c'", "tags:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_use_utf16_positions_and_half_open_ranges() {
    let source = "<?php /*😀*/ work('é', '名');";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    let first = source.find("'é'").unwrap();
    let second = source.find("'名'").unwrap();
    check(source, &hints(&mut h, source, first, second).await, &[("'é'", "first:")]);
    check(source, &hints(&mut h, source, second, source.len()).await, &[("'名'", "second:")]);
    check(source, &hints(&mut h, source, first, first).await, &[]);
    h.open("a.php", source).await;
    let incomplete = "<?php /*😀*/ work('é', ";
    h.change("a.php", incomplete, 2).await;
    check(incomplete, &hints(&mut h, incomplete, 0, incomplete.len()).await, &[]);
}

#[tokio::test]
async fn inlay_hints_resolve_callable_values() {
    let source = r"<?php
inner(101, 102);
$full = inner(...); $full(103, 104);
$closure = static fn(int $left, int $right): int => $left + $right; $closure(105, 106);
($full)(107, 108);
$callbacks = [$full]; $callbacks[0](109, 110);
$string = 'inner'; $string(111, 112);
";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("101", "left:"),
            ("102", "right:"),
            ("103", "left:"),
            ("104", "right:"),
            ("105", "left:"),
            ("106", "right:"),
            ("107", "left:"),
            ("108", "right:"),
            ("109", "left:"),
            ("110", "right:"),
            ("111", "left:"),
            ("112", "right:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_use_remaining_partial_parameters_and_variadic_flags() {
    let source = r"<?php
$partial = inner(left: 1, right: ?); $partial(201); $partial(right: 202);
$reordered = inner(right: ?, left: ?); $reordered(203, 204);
$again = $reordered(right: 2, left: ?); ($again)(205);
$partials = [$partial]; $partials[0](206);
$tail = collect(1, ...); $tail(207, 208);
$full = collect(...); $full(209, 210, 211);
$partial(...[212]);
";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[
            ("201", "right:"),
            ("203", "right:"),
            ("204", "left:"),
            ("205", "left:"),
            ("206", "right:"),
            ("207", "...values:"),
            ("209", "head:"),
            ("210", "...values:"),
        ],
    );
}

#[tokio::test]
async fn inlay_hints_require_agreeing_callable_parameter_names() {
    let source = r"<?php
function same(int $left, int $right): int { return $left + $right; }
function different(int $left, int $amount): int { return $left + $amount; }
/** @param Closure(int, int): int $unknown */
function calls(bool $pick, Closure $unknown): void {
    $same = $pick ? inner(...) : same(...); $same(301, 302);
    $different = $pick ? inner(...) : different(...); $different(303, 304);
    $partial = $pick ? inner(left: ?, right: 1) : inner(left: 1, right: ?); $partial(305);
    $unknownTarget = $pick ? inner(...) : $unknown; $unknownTarget(306, 307);
    $reordered = $pick ? inner(...) : inner(right: ?, left: ?); $reordered(308, 309);
}
";
    let mut h = Harness::start(&[("lib.php", DECLARATIONS), ("a.php", source)]).await;
    check(
        source,
        &hints(&mut h, source, 0, source.len()).await,
        &[("301", "left:"), ("302", "right:"), ("303", "left:")],
    );
}

/// The label of each type hint, by the source text before it.
fn type_hints(source: &str, result: &Value) -> Vec<(String, String, Option<String>)> {
    let hints = result.as_array().unwrap().iter().filter(|hint| hint["kind"] == 1);
    hints
        .map(|hint| {
            assert!(hint.get("paddingRight").is_none(), "{hint}");
            let line = source.lines().nth(hint["position"]["line"].as_u64().unwrap() as usize).unwrap();
            let before: String = line.chars().take(hint["position"]["character"].as_u64().unwrap() as usize).collect();
            let text = |key: &str| hint[key].as_str().map(str::to_owned);
            (before.trim_start().to_owned(), text("label").unwrap(), text("tooltip"))
        })
        .collect()
}

async fn check_types(source: &str, expected: &[(&str, &str)]) {
    let mut h = Harness::start(&[("a.php", source)]).await;
    let found = type_hints(source, &hints(&mut h, source, 0, source.len()).await);
    let found: Vec<_> = found.iter().map(|(before, label, _)| (before.as_str(), label.as_str())).collect();
    assert_eq!(found, expected);
}

#[tokio::test]
async fn return_type_hints_show_the_type_of_the_returned_values() {
    check_types(
        "<?php
namespace App;
class Kernel { public function __construct(string $mode) {} public function __destruct() {} }
function nothing() {}
function declared(): int { return 1; }
function fails() { throw new \\Exception(); }
function maybe(bool $a) { if ($a) { return 'x'; } }
function either(bool $a) { return $a ? 1 : 'x'; }
function flag(bool $a) { return $a ? ['x' => 1] : true; }
function numbers() { yield 1; }
function unknown($value) { return $value; }
$add = fn($left = [1, (2)]) => 1;
$used = function () use ($add) { return $add; };
#[\\Attr(1, 'function (')]
function &attributed(int $a, int $b) { static $c = 1; return $c; }
return static function () {
    return new Kernel('prod');
};
",
        &[
            ("function nothing()", ": void"),
            ("function fails()", ": never"),
            ("function maybe(bool $a)", ": ?string"),
            ("function either(bool $a)", ": int|string"),
            ("function flag(bool $a)", ": bool|array"),
            ("function numbers()", ": Generator"),
            ("$add = fn($left = [1, (2)])", ": int"),
            ("$used = function () use ($add)", ": Closure"),
            ("function &attributed(int $a, int $b)", ": int"),
            ("return static function ()", ": Kernel"),
        ],
    )
    .await;
}

#[tokio::test]
async fn return_type_hints_show_docblock_types_and_types_from_parents() {
    let source = "<?php
interface Item {
    /** @return string|null */
    public function label();
    /** @return list<Item> */
    public function children();
    public function bare();
}
class Node implements Item {
    public function label() { return 'x'; }
    public function children() { return []; }
    public function bare() { return $this; }
    /** @return $this */
    public function same() { return $this; }
    /** @return int The number. */
    public static function count(array $items) { return \\count($items); }
    /** @return ($full is true ? Item : bool|null) */
    public function access(bool $full = false) { return $full ? $this : null; }
    /** @return false|string */
    public function table() { return false; }
}
$item = new class { public function inner() { return 1.5; } };
";
    let mut h = Harness::start(&[("a.php", source)]).await;
    let found = type_hints(source, &hints(&mut h, source, 0, source.len()).await);
    let found: Vec<_> =
        found.iter().map(|(before, label, full)| (before.as_str(), label.as_str(), full.as_deref())).collect();
    assert_eq!(
        found,
        [
            ("public function label()", ": ?string", None),
            ("public function children()", ": array", Some("list<Item>")),
            ("public function label()", ": ?string", None),
            ("public function children()", ": array", Some("list<Item>")),
            ("public function bare()", ": static", None),
            ("public function same()", ": static", None),
            ("public static function count(array $items)", ": int", None),
            (
                "public function access(bool $full = false)",
                ": Item|bool|null",
                Some("($full is true ? Item : bool|null)")
            ),
            ("public function table()", ": false|string", None),
            ("$item = new class { public function inner()", ": float", Some("float(1.5)")),
        ]
    );
}

#[tokio::test]
async fn return_type_hints_follow_edits_and_the_requested_range() {
    let source = "<?php\nfunction one() { return 1; }\nfunction two() { return 'x'; }\n";
    let mut h = Harness::start(&[("a.php", source)]).await;
    let second = source.find("function two").unwrap();
    let found = type_hints(source, &hints(&mut h, source, second, source.len()).await);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, ": string");
    h.open("a.php", source).await;
    let edited = source.replace("return 1;", "return 1.5;").replace("two()", "two(): string");
    h.change("a.php", &edited, 2).await;
    let found = type_hints(&edited, &hints(&mut h, &edited, 0, edited.len()).await);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].1, ": float");
}

#[tokio::test]
async fn return_type_hints_do_not_show_internal_type_names() {
    let source = "<?php\nenum Suit { case Hearts; }\nfunction one() { return new class {}; }\n/** @return Suit::Hearts */\nfunction two() { return Suit::Hearts; }\n";
    let mut h = Harness::start(&[("a.php", source)]).await;
    let found = type_hints(source, &hints(&mut h, source, 0, source.len()).await);
    let found: Vec<_> = found.iter().map(|(_, label, full)| (label.as_str(), full.as_deref())).collect();
    assert_eq!(found, [(": object", None), (": Suit::Hearts", None)]);
}
