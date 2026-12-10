use std::time::Instant;

use super::*;
use crate::extensions::registry::PackageRegistry;
use crate::extensions::testkit::{
    codec_manifest_for, install_package, load_registry, sh_fixture, try_load_registry,
};

const FAST: Duration = Duration::from_secs(10);

fn codec_manifest(name: &str, format: &str) -> String {
    codec_manifest_for(name, format, "codec.sh")
}

fn load(tmp: &tempfile::TempDir) -> PackageRegistry {
    load_registry(tmp.path())
}

/// A codec child: answers `initialize` as `name` `version`, then runs
/// `body` with the second request line in `$line`.
fn codec_child_as(name: &str, version: &str, body: &str) -> String {
    format!(
        r#"read -r line
echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocol":"relate-codec/1","codec":{{"name":"{name}","version":"{version}","fileExtensions":["names"]}}}}}}'
read -r line || exit 0
{body}
"#
    )
}

/// [`codec_child_as`] answering the manifest's own version.
fn codec_child(name: &str, body: &str) -> String {
    codec_child_as(name, "0.3.0", body)
}

/// The `names` codec installed with `script` as its child.
fn codec_with_script(script: &str) -> (tempfile::TempDir, CodecEntry) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = install_package(&tmp, "names-codec", &codec_manifest("names-codec", "names"));
    sh_fixture(&dir, "codec.sh", script);
    let entry = load(&tmp).codec("names").unwrap();
    (tmp, entry)
}

fn installed_codec(body: &str) -> (tempfile::TempDir, CodecEntry) {
    codec_with_script(&codec_child("names-codec", body))
}

fn files() -> Vec<FolderFile> {
    vec![FolderFile {
        path: "people.names".to_string(),
        bytes: b"a Ada\n".to_vec(),
    }]
}

#[test]
fn a_codec_package_loads_beside_commands_and_run_never_sees_it() {
    let tmp = tempfile::tempdir().unwrap();
    install_package(&tmp, "names-codec", &codec_manifest("names-codec", "names"));
    install_package(
        &tmp,
        "greet",
        &crate::extensions::testkit::manifest_for("greet", "", ""),
    );
    let registry = load(&tmp);
    assert!(registry.find("names-codec").is_none());
    assert_eq!(registry.extension_actions().count(), 1);
    assert_eq!(
        registry.codec("names").map(|entry| entry.manifest.name),
        Some("names-codec".to_string())
    );
    assert!(registry.package("names-codec").is_some());
    assert_eq!(registry.packages().len(), 2);
}

#[test]
fn a_format_spelling_a_builtin_codec_refuses_the_load() {
    for (format, builtin) in [
        ("json", "json"),
        ("Markdown", "markdown"),
        ("folder", "folder"),
        ("Folder", "folder"),
        (" folder", "folder"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        install_package(&tmp, "shadow", &codec_manifest("shadow", format));
        let err = try_load_registry(tmp.path())
            .err()
            .expect("a refusal")
            .to_string();
        assert_eq!(
            err,
            format!(
                "codec format '{format}' collides with the built-in snapshot codec '{builtin}'"
            )
        );
    }
}

#[test]
fn two_codecs_declaring_one_format_refuse_the_load() {
    let tmp = tempfile::tempdir().unwrap();
    install_package(&tmp, "alpha", &codec_manifest("alpha", "names"));
    install_package(&tmp, "beta", &codec_manifest("beta", "names"));
    let err = try_load_registry(tmp.path())
        .err()
        .expect("a refusal")
        .to_string();
    assert_eq!(
        err,
        "codec format 'names' collides with the already-installed extension (package 'alpha')"
    );
}

#[test]
fn a_codec_name_shares_the_command_namespace() {
    let tmp = tempfile::tempdir().unwrap();
    install_package(
        &tmp,
        "alpha",
        &crate::extensions::testkit::manifest_for("dup", "", ""),
    );
    install_package(&tmp, "beta", &codec_manifest("dup", "names"));
    let err = try_load_registry(tmp.path())
        .err()
        .expect("a refusal")
        .to_string();
    assert_eq!(
        err,
        "extension name 'dup' collides with the already-installed extension (package 'alpha')"
    );
}

#[test]
fn connect_learns_the_file_extensions_and_names_the_store_by_format() {
    let (_tmp, entry) = installed_codec("exit 0");
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    assert_eq!(bridge.name(), "names");
    assert_eq!(bridge.version(), "0.3.0");
    assert_eq!(bridge.file_extensions(), ["names"]);
}

#[test]
fn select_offers_the_paths_and_returns_the_codecs_choice() {
    let (_tmp, entry) = installed_codec(
        r#"case "$line" in *'"method":"select","params":{"paths":[".env","CODEOWNERS","a.names"]}'*) ;; *) exit 7 ;; esac
echo '{"jsonrpc":"2.0","id":2,"result":{"paths":[".env","a.names"]}}'"#,
    );
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let offered = [".env", "CODEOWNERS", "a.names"].map(String::from);
    assert_eq!(bridge.select(&offered, None).unwrap(), [".env", "a.names"]);
}

#[test]
fn decode_returns_the_codec_graph() {
    let (_tmp, entry) = installed_codec(
        r#"case "$line" in *'"method":"decode"'*'"path":"people.names"'*) ;; *) exit 7 ;; esac
echo '{"jsonrpc":"2.0","id":2,"result":{"nodes":[{"key":"a","labels":["Person"],"props":{}}],"rels":[]}}'"#,
    );
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let graph = bridge.decode(&files(), None).unwrap();
    assert_eq!(graph.nodes.len(), 1);
    assert_eq!(graph.nodes[0].key, "a");
}

#[test]
fn a_codec_refusal_fails_the_call_typed_with_its_kind() {
    let (_tmp, entry) = installed_codec(
        r#"echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"cannot express that"}}'"#,
    );
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let err = bridge
        .encode(&files(), &EncodeGraph::default(), None)
        .unwrap_err();
    assert_eq!(
        err,
        FolderCodecError::Codec(CodecError::unsupported("cannot express that"))
    );
}

#[test]
fn a_transport_failure_is_not_a_codec_refusal() {
    let (_tmp, entry) = installed_codec(
        r#"echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"internal"}}'"#,
    );
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let err = bridge.decode(&files(), None).unwrap_err();
    assert!(
        matches!(&err, FolderCodecError::Transport(message) if message.contains("internal")),
        "{err:?}"
    );
}

/// A codec child serving calls until its input closes: `initialize`
/// once, then every `decode` answered with a node keyed by the call's
/// ordinal in this process and whether the request carried an ontology.
fn serving_child(wants_ontology: bool) -> String {
    let wants = if wants_ontology {
        r#","wantsOntology":true"#
    } else {
        ""
    };
    format!(
        r#"read -r line
echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocol":"relate-codec/1","codec":{{"name":"names-codec","version":"0.3.0","fileExtensions":["names"]{wants}}}}}}}'
n=0
while read -r line; do
  n=$((n + 1))
  id=$((n + 1))
  case "$line" in *'"ontology"'*) o=yes ;; *) o=no ;; esac
  printf '{{"jsonrpc":"2.0","id":%s,"result":{{"nodes":[{{"key":"%s-%s","labels":[],"props":{{}}}}],"rels":[]}}}}\n' "$id" "$n" "$o"
done
"#
    )
}

fn serving_codec(wants_ontology: bool) -> (tempfile::TempDir, CodecEntry) {
    codec_with_script(&serving_child(wants_ontology))
}

fn decoded_key(bridge: &CodecBridge, ontology: Option<&CodecOntology>) -> String {
    bridge.decode(&files(), ontology).unwrap().nodes[0]
        .key
        .clone()
}

#[test]
fn one_child_serves_every_call_of_the_store() {
    let (_tmp, entry) = serving_codec(false);
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    assert!(!bridge.wants_ontology());
    assert_eq!(decoded_key(&bridge, None), "1-no");
    assert_eq!(decoded_key(&bridge, None), "2-no");
    assert_eq!(decoded_key(&bridge, None), "3-no");
}

#[test]
fn an_opted_in_codec_receives_the_ontology_on_the_wire() {
    let (_tmp, entry) = serving_codec(true);
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    assert!(bridge.wants_ontology());
    let ontology = CodecOntology(serde_json::json!({"nodes": {}}));
    assert_eq!(decoded_key(&bridge, Some(&ontology)), "1-yes");
    assert_eq!(decoded_key(&bridge, None), "2-no");
}

/// Wait for the store's session child to exit after its one call.
fn wait_until_child_exits(bridge: &CodecBridge) {
    let started = Instant::now();
    while bridge.session_usable() {
        assert!(started.elapsed() < FAST, "the child exits after one call");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_child_that_exits_between_calls_is_respawned() {
    let (_tmp, entry) =
        installed_codec(r#"echo '{"jsonrpc":"2.0","id":2,"result":{"nodes":[],"rels":[]}}'"#);
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    bridge.decode(&files(), None).unwrap();
    wait_until_child_exits(&bridge);
    bridge.decode(&files(), None).unwrap();
}

#[test]
fn a_respawned_child_declaring_other_facts_is_refused() {
    let (_tmp, entry) = codec_with_script(
        r#"read -r line
here=$(dirname "$0")
if [ -e "$here/spawned" ]; then ext=txt; else ext=names; touch "$here/spawned"; fi
echo '{"jsonrpc":"2.0","id":1,"result":{"protocol":"relate-codec/1","codec":{"name":"names-codec","version":"0.3.0","fileExtensions":["'"$ext"'"]}}}'
read -r line || exit 0
echo '{"jsonrpc":"2.0","id":2,"result":{"nodes":[],"rels":[]}}'
"#,
    );
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    bridge.decode(&files(), None).unwrap();
    wait_until_child_exits(&bridge);
    let err = bridge.decode(&files(), None).unwrap_err().to_string();
    assert!(
        err.contains(
            "the restarted codec declared file extensions ['txt'] and no ontology, but the \
             store opened with file extensions ['names'] and no ontology"
        ),
        "{err}"
    );
    assert_eq!(
        bridge.file_extensions(),
        ["names"],
        "the store keeps its facts"
    );
}

#[test]
fn a_request_the_wire_cannot_carry_keeps_the_session() {
    let (_tmp, entry) = serving_codec(false);
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let graph = EncodeGraph {
        nodes: vec![relate::folder_codec::EncodeNode {
            id: 0,
            key: None,
            labels: Vec::new(),
            props: [("x".to_string(), relate_model::CypherValue::Float(f64::NAN))]
                .into_iter()
                .collect(),
        }],
        rels: Vec::new(),
    };
    let err = bridge.encode(&files(), &graph, None).unwrap_err();
    assert!(
        matches!(&err, FolderCodecError::Transport(message) if message.contains("'encode' request")),
        "{err}"
    );
    assert_eq!(decoded_key(&bridge, None), "1-no", "the same child answers");
}

#[test]
fn a_child_that_dies_mid_call_fails_with_its_stderr() {
    let (_tmp, entry) = installed_codec("echo 'out of cheese' >&2\nexit 3");
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let err = bridge.decode(&files(), None).unwrap_err().to_string();
    assert!(err.contains("ended before answering 'decode'"), "{err}");
    assert!(err.contains("out of cheese"), "{err}");
}

#[test]
fn a_silent_child_fails_at_the_deadline_and_is_reaped() {
    let (_tmp, entry) = installed_codec("sleep 30");
    let bridge = CodecBridge::connect(&entry, Duration::from_millis(500)).unwrap();
    let started = Instant::now();
    let err = bridge.decode(&files(), None).unwrap_err().to_string();
    assert!(
        err.contains("did not answer 'decode' within 500ms"),
        "{err}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_child_answering_another_name_or_version_is_refused() {
    for (name, version, answered) in [
        ("impostor", "0.3.0", "impostor 0.3.0"),
        ("names-codec", "9.9.9", "names-codec 9.9.9"),
    ] {
        let (_tmp, entry) = codec_with_script(&codec_child_as(name, version, "exit 0"));
        let err = CodecBridge::connect(&entry, FAST).unwrap_err();
        assert_eq!(
            err,
            format!(
                "the codec answered initialize as '{answered}', but its manifest names \
                 'names-codec 0.3.0'"
            )
        );
    }
}

#[test]
fn a_dying_childs_stderr_is_sanitized() {
    let (_tmp, entry) = installed_codec("printf 'bad\\033[31m exit' >&2\nexit 4");
    let bridge = CodecBridge::connect(&entry, FAST).unwrap();
    let err = bridge.decode(&files(), None).unwrap_err().to_string();
    assert!(err.contains("ended before answering 'decode'"), "{err}");
    assert!(err.contains("bad"), "{err}");
    assert!(
        !err.contains('\u{1b}'),
        "the child's stderr is sanitized: {err:?}"
    );
}

#[test]
fn a_missing_executable_fails_the_connect() {
    let tmp = tempfile::tempdir().unwrap();
    install_package(&tmp, "names-codec", &codec_manifest("names-codec", "names"));
    let entry = load(&tmp).codec("names").unwrap();
    let err = CodecBridge::connect(&entry, FAST).unwrap_err();
    assert!(err.contains("was not found or is not executable"), "{err}");
}
