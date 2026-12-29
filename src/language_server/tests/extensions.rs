use std::path::Path;
use std::process::Command;

use crate::language_server::ServerConfig;

use super::harness::Harness;
use super::harness::client_capabilities;
use super::restarts::changed;
use super::restarts::restarted;
use super::tool_excludes::codes;

/// A rule that reports every class, and a plugin that adds a class and reports `Marker`.
/// Both throw on a class named `Explode`. The first class named `Leave` ends the worker.
const WORKER: &str = r"
use Mago\Sdk\Analyzer\{AfterAnalysisContext, AfterAnalysisHook, InitializationContext, InitializationHook};
use Mago\Sdk\Analyzer\{Plugin, PluginDefinition, PluginRegistry};
use Mago\Sdk\Extension;
use Mago\Sdk\Linter\{LintContext, Rule, RuleDefinition};
use Mago\Sdk\Reporting\{Issue, Level};
use Mago\Sdk\Syntax\NodeKind;
use Mago\Sdk\Worker;

final class ClassRule implements Rule
{
    public function getDefinition(): RuleDefinition
    {
        return new RuleDefinition('proof/class', 'Class', 'Reports classes.', Level::Error, true, [NodeKind::Class_]);
    }

    public function lint(LintContext $context): void
    {
        str_contains($context->getText(), 'Explode') && throw new RuntimeException('rule exploded');
        $context->report(Issue::new('A class.', $context->node->span));
    }
}

final class MarkerPlugin implements Plugin, InitializationHook, AfterAnalysisHook
{
    public function getDefinition(): PluginDefinition
    {
        return new PluginDefinition('proof', 'Proof', 'Reports the marker.');
    }

    public function register(PluginRegistry $registry): void
    {
        $registry->registerInitializationHook($this);
        $registry->registerAfterAnalysisHook($this);
    }

    public function initialize(InitializationContext $context): void
    {
        $context->addStub('provided.php', '<?php final class Provided { public function answer(): int { return 42; } }');
    }

    public function afterAnalysis(AfterAnalysisContext $context): void
    {
        $context->codebase->getClass('Explode') === null || throw new RuntimeException('plugin exploded');
        if ($context->codebase->getClass('Leave') !== null && !file_exists(__DIR__ . '/left')) {
            touch(__DIR__ . '/left');
            exit(1);
        }

        $marker = $context->codebase->getClass('Marker');
        $context->report(Level::Error, 'marker', Issue::at('The marker.', $marker->location));
    }
}

(new Worker(new Extension('proof', 'Proof', '1.0.0', [new ClassRule()], [new MarkerPlugin()])))->run();
";

const CONFIG: &str = r#"
[source]
excludes = ["worker.php"]

[extension-hosts.proof]
command = ["php", "worker.php"]
workers = 1
environment = { MAGO_EXTENSION_CACHE_DIR = "" }

[linter.rules]
"proof/class" = { level = "warning" }

[language-server]
restart-on = ["worker.php"]
"#;

const SOURCE: &str = "<?php\n\nfinal class Marker {}\n\necho (new Provided())->answer() . strlen();\n";

/// The worker, or `None` where the SDK cannot run.
fn worker() -> Option<String> {
    let autoload = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/autoload.php");
    let available =
        autoload.is_file() && Command::new("php").arg("--version").output().is_ok_and(|output| output.status.success());
    assert!(available || std::env::var_os("MAGO_REQUIRE_PHP_SDK_TESTS").is_none(), "PHP and vendor are required");
    available.then(|| format!("<?php\nrequire '{}';\n{WORKER}", autoload.display()))
}

/// Whether the rule, the plugin and the native analyzer have issues in the last report on `a.php`.
async fn reported(h: &mut Harness) -> [bool; 3] {
    let codes = codes(h).await.remove(&h.url("a.php")).unwrap();
    assert!(!codes.contains(&"non-existent-class".to_owned()), "{codes:?}");
    ["proof/class", "proof/marker", "too-few-arguments"].map(|code| codes.iter().any(|reported| reported == code))
}

/// Wait until the hooks that need the whole project ran.
async fn pause() {
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
}

async fn message(h: &mut Harness) -> String {
    h.client.await_notification("window/showMessage").await["params"]["message"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn extensions_report_and_the_server_survives_their_failures() {
    let Some(worker) = worker() else { return };
    let mut h = Harness::start(&[("mago.toml", CONFIG), ("worker.php", &worker), ("a.php", SOURCE)]).await;
    assert_eq!(reported(&mut h).await, [true; 3]);
    assert!(h.hover_text(SOURCE, "answer").await.contains("function answer(): int"));

    // A worker that dies starts again, and nobody notices.
    h.open("a.php", &format!("{SOURCE}final class Leave {{}}\n")).await;
    assert_eq!(reported(&mut h).await, [true; 3]);
    pause().await;
    assert!(h.workspace.join("left").exists());

    h.edit("a.php", &format!("{SOURCE}final class Explode {{}}\n")).await;
    let messages = [message(&mut h).await, message(&mut h).await];
    assert!(messages[0].contains("analyzer plugins") && messages[0].contains("plugin exploded"), "{messages:?}");
    assert!(messages[1].contains("linter rules") && messages[1].contains("rule exploded"), "{messages:?}");
    assert_eq!(reported(&mut h).await, [false, false, true]);
    assert!(h.hover_text(SOURCE, "answer").await.contains("function answer(): int"));

    // The fixed extension comes back, and a broken one leaves it in place.
    changed(&mut h, "worker.php", &worker.replace("'Explode'", "'Never'"), 2).await;
    restarted(&mut h).await;
    assert_eq!(reported(&mut h).await, [true; 3]);
    changed(&mut h, "worker.php", "<?php exit(1);", 2).await;
    let message = message(&mut h).await;
    assert!(message.contains("keeping its previous state: start extension hosts"), "{message}");
    h.edit("a.php", SOURCE).await;
    assert_eq!(reported(&mut h).await, [true; 3]);
}

#[tokio::test]
async fn each_tool_runs_its_own_extensions_and_hosts_that_do_not_start_leave_the_rest() {
    let Some(worker) = worker() else { return };
    let files = [("mago.toml", CONFIG), ("worker.php", worker.as_str()), ("a.php", SOURCE)];
    for (analyzer, linter) in [(true, false), (false, true)] {
        let config = ServerConfig { analyzer, linter, ..ServerConfig::default() };
        let mut h = Harness::start_with(&files, config, client_capabilities()).await;
        let codes = codes(&mut h).await.remove(&h.url("a.php")).unwrap();
        assert_eq!(codes.contains(&"proof/class".to_owned()), linter, "{codes:?}");
        assert_eq!(codes.contains(&"proof/marker".to_owned()), analyzer, "{codes:?}");
    }

    let source = SOURCE.replace("(new Provided())->answer() . ", "");
    let mut h = Harness::start(&[("mago.toml", CONFIG), ("worker.php", "<?php exit(1);"), ("a.php", &source)]).await;
    assert!(message(&mut h).await.contains("extension hosts are off, because they did not start"));
    assert_eq!(reported(&mut h).await, [false, false, true]);
}

/// Where the marker was reported in the last report on `name`, if there was one.
async fn marker_line(h: &mut Harness, name: &str) -> Option<Option<u64>> {
    let url = h.url(name);
    let report = h.diagnostics().await.into_iter().rfind(|report| report["uri"] == url)?;
    let diagnostics = report["diagnostics"].as_array().unwrap();
    let marker = diagnostics.iter().find(|diagnostic| diagnostic["code"] == "proof/marker");
    Some(marker.map(|marker| marker["range"]["start"]["line"].as_u64().unwrap()))
}

#[tokio::test]
async fn project_hooks_wait_for_a_pause_and_keep_their_issues_until_then() {
    let Some(worker) = worker() else { return };
    // Each run of the hook is counted, because its issues alone do not show how often it ran.
    let worker = worker.replace(
        "$marker = $context",
        "file_put_contents(__DIR__ . '/runs', '.', FILE_APPEND);\n        $marker = $context",
    );
    let marker = "<?php\n\nfinal class Marker {}\n";
    let other = "<?php\n\nfinal class Other {}\n";
    let files = [("mago.toml", CONFIG), ("worker.php", worker.as_str()), ("a.php", marker), ("b.php", other)];
    let mut h = Harness::start(&files).await;
    let runs = |h: &Harness| std::fs::read_to_string(h.workspace.join("runs")).unwrap().len();
    assert_eq!(marker_line(&mut h, "a.php").await, Some(Some(2)));
    assert_eq!(runs(&h), 1);

    // Edits in a row share one run of the hook, and the issue in the other file stays.
    h.open("b.php", other).await;
    for version in 2..6 {
        h.change("b.php", &format!("{other}// {version}\n"), version).await;
    }
    h.diagnostics().await;
    assert_eq!(runs(&h), 1);
    pause().await;
    assert_eq!(runs(&h), 2);
    assert_eq!(marker_line(&mut h, "a.php").await, None, "the unchanged issue is not reported again");

    // An edit above the issue moves it at once, without a run of the hook.
    h.open("a.php", marker).await;
    h.change("a.php", &marker.replace("final", "// Moved.\nfinal"), 2).await;
    assert_eq!(marker_line(&mut h, "a.php").await, Some(Some(3)));
    assert_eq!(runs(&h), 2);
    pause().await;
    assert_eq!(runs(&h), 3);
    assert_eq!(marker_line(&mut h, "a.php").await, None, "the hook reports the issue in the same place");

    // The issue goes away with the class.
    h.change("a.php", "<?php\n", 3).await;
    pause().await;
    assert_eq!(marker_line(&mut h, "a.php").await, Some(None));
}

/// A provider for the type of `$this->owned` in the trait `Reads`.
const PROVIDER: &str = r"
use Mago\Sdk\Analyzer\{Plugin, PluginDefinition, PluginRegistry};
use Mago\Sdk\Analyzer\{PropertyTarget, PropertyType, PropertyTypeProvider, PropertyTypeProviderContext, Type};
use Mago\Sdk\Extension;
use Mago\Sdk\Worker;

final class OwnedPlugin implements Plugin, PropertyTypeProvider
{
    public function getDefinition(): PluginDefinition
    {
        return new PluginDefinition('owned', 'Owned', 'Types a property.');
    }

    public function register(PluginRegistry $registry): void
    {
        $registry->registerPropertyTypeProvider($this);
    }

    public function getTargets(): array
    {
        return [PropertyTarget::exact('Reads', 'owned')];
    }

    public function getPropertyType(PropertyTypeProviderContext $context): ?PropertyType
    {
        return new PropertyType(Type::namedObject('Item'), Type::namedObject('Item'));
    }
}

(new Worker(new Extension('owned', 'Owned', '1.0.0', [], [new OwnedPlugin()])))->run();
";

#[tokio::test]
async fn properties_typed_by_an_extension_keep_their_declaration() {
    let Some(worker) = worker() else { return };
    let worker = worker.replace(WORKER, PROVIDER);
    let source = "<?php\nclass Item { public function run(): void {} }\n/** @phpstan-require-extends Base */\ntrait Reads { function read(): void { $this->owned->run(); } }\nabstract class Base { protected Item $owned; }\n";
    let mut h = Harness::start(&[("mago.toml", CONFIG), ("worker.php", &worker), ("a.php", source)]).await;
    for (needle, line) in [("owned->run", 4), ("run();", 1)] {
        let offset = source.find(needle).unwrap();
        let definition = h.at_offset("textDocument/definition", "a.php", source, offset).await;
        assert_eq!(definition["range"]["start"]["line"], line, "{needle}: {definition}");
    }
}

#[tokio::test]
async fn hover_shows_the_type_of_an_undeclared_property_from_an_extension() {
    let Some(worker) = worker() else { return };
    let worker = worker.replace(WORKER, PROVIDER);
    let source = "<?php\nnamespace App;\nclass Reads { public function __get(string $name): mixed { return null; } }\nfunction a(Reads $reads): void { echo $reads->owned::class; echo $reads->other; }\n";
    let worker = worker.replace("exact('Reads'", "exact('App\\\\Reads'").replace("'Item'", "'App\\\\Reads'");
    let mut h = Harness::start(&[("mago.toml", CONFIG), ("worker.php", &worker), ("a.php", source)]).await;
    for (name, expected) in [("owned", "App\\Reads\n\nReads $owned"), ("other", "App\\Reads\n\nmixed $other")] {
        let offset = source.find(name).unwrap();
        let hover = h.at_offset("textDocument/hover", "a.php", source, offset).await;
        assert_eq!(hover["contents"]["value"], expected, "{name}: {hover}");
        assert_eq!(hover["range"]["end"]["character"], hover["range"]["start"]["character"].as_u64().unwrap() + 5);
    }
}

/// A provider that keeps the type of the argument that `alter()` takes by reference.
const ASSERTIONS: &str = r"
use Mago\Sdk\Analyzer\Assertion\{TypeAssertion, TypeAssertionKind};
use Mago\Sdk\Analyzer\{AssertionProviderContext, FunctionAssertionProvider, FunctionTarget, InvocationAssertions};
use Mago\Sdk\Analyzer\{Plugin, PluginDefinition, PluginRegistry};
use Mago\Sdk\Extension;
use Mago\Sdk\Worker;

final class AlterPlugin implements Plugin, FunctionAssertionProvider
{
    public function getDefinition(): PluginDefinition
    {
        return new PluginDefinition('alter', 'Alter', 'Keeps a type.');
    }

    public function register(PluginRegistry $registry): void
    {
        $registry->registerFunctionAssertionProvider($this);
    }

    public function getTargets(): array
    {
        return [FunctionTarget::exact('alter')];
    }

    public function getAssertions(AssertionProviderContext $context): ?InvocationAssertions
    {
        $type = $context->invocation->getArgument(0, 'value')?->type;

        return $type === null
            ? null
            : new InvocationAssertions(['$value' => [new TypeAssertion(TypeAssertionKind::IsType, $type)]]);
    }
}

(new Worker(new Extension('alter', 'Alter', '1.0.0', [], [new AlterPlugin()])))->run();
";

#[tokio::test]
async fn assertions_of_an_extension_get_the_type_passed_by_reference() {
    let Some(worker) = worker() else { return };
    let worker = worker.replace(WORKER, ASSERTIONS);
    let source = "<?php\nclass Item { public function run(): void {} }\nfunction alter(mixed &$value): void {}\nfunction a(Item $item): void { alter($item); $item->run(); }\n";
    let mut h = Harness::start(&[("mago.toml", CONFIG), ("worker.php", &worker), ("a.php", source)]).await;
    let offset = source.rfind("run").unwrap();
    let definition = h.at_offset("textDocument/definition", "a.php", source, offset).await;
    assert_eq!(definition["range"]["start"]["line"], 1, "{definition}");
}
