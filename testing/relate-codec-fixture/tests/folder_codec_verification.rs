#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::sync::Arc;

use relate_codec_fixture::LinesCodec;
use relate_codec_markdown::MarkdownCodec;
use relate_core::temporal::parse_iso;
use relate_core::{PropertyMap, Value};
use relate_engine_api::RedoOp;
use relate_executor::Graph;
use relate_model::folder_codec::{CodecSettings, FolderCodec, FolderCodecError};
use relate_storage_codec_structured::StructuredCodec;
use relate_test_support::folder_verify::{
    assert_folder_crash_recovery, assert_folder_round_trip, FolderWorkload, WorkloadKind,
};
use relate_wire::codec::Loopback;

#[derive(Clone, Copy)]
enum Transport {
    Direct,
    Loopback,
}

fn verify(workload: &dyn FolderWorkload) {
    assert_folder_round_trip(workload);
    assert_folder_crash_recovery(workload);
}

fn find_node(graph: &Graph, label: &str, prop: &str, expected: &Value) -> i64 {
    let ts = graph.commit_ts();
    graph
        .all_node_ids_at(ts)
        .into_iter()
        .find(|id| {
            graph.node_at(*id, ts).is_some_and(|n| {
                n.labels().iter().any(|l| l == label) && n.properties().get(prop) == Some(expected)
            })
        })
        .unwrap_or_else(|| panic!("missing :{label} with {prop}={expected:?}"))
}

fn find_rel(graph: &Graph, rel_type: &str, start: i64, end: i64) -> i64 {
    let ts = graph.commit_ts();
    graph
        .all_rel_ids_at(ts)
        .into_iter()
        .find(|id| {
            graph
                .rel_at(*id, ts)
                .is_some_and(|r| r.rel_type() == rel_type && r.start == start && r.end == end)
        })
        .unwrap_or_else(|| panic!("missing :{rel_type} from {start} to {end}"))
}

fn incident_rels(graph: &Graph, node_id: i64) -> Vec<i64> {
    let ts = graph.commit_ts();
    graph
        .all_rel_ids_at(ts)
        .into_iter()
        .filter(|id| {
            graph
                .rel_at(*id, ts)
                .is_some_and(|r| r.start == node_id || r.end == node_id)
        })
        .collect()
}

fn props(entries: &[(&str, Value)]) -> Arc<PropertyMap> {
    let map: BTreeMap<String, Value> = entries
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    PropertyMap::share(map)
}

fn s(value: &str) -> Value {
    Value::String(value.into())
}

fn unmapped_node(graph: &Graph, key: &str, val: Value) -> Option<Vec<RedoOp>> {
    Some(vec![RedoOp::CreateNode {
        id: graph.next_node_id(),
        labels: vec!["Unmapped".to_string()].into(),
        properties: props(&[(key, val)]),
    }])
}

fn transport_codec<C: FolderCodec + 'static>(
    transport: Transport,
    open: fn(&CodecSettings) -> Result<C, FolderCodecError>,
) -> Arc<dyn FolderCodec> {
    let settings = CodecSettings::default();
    match transport {
        Transport::Direct => Arc::new(open(&settings).expect("direct codec")),
        Transport::Loopback => Arc::new(Loopback::new(&settings, open).expect("loopback codec")),
    }
}

struct LinesWorkload(Transport);

impl FolderWorkload for LinesWorkload {
    fn codec(&self) -> Arc<dyn FolderCodec> {
        transport_codec(self.0, LinesCodec::open)
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            ("alpha.txt".to_string(), b"first\n\nthird\n".to_vec()),
            ("sub/beta.txt".to_string(), b"hello\n".to_vec()),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let alpha = find_node(graph, "File", "path", &s("alpha.txt"));
                let first_line = find_node(graph, "Line", "text", &s("first"));
                let (mid_line, gamma_file, gamma_line) = (
                    graph.next_node_id(),
                    graph.next_node_id() + 1,
                    graph.next_node_id() + 2,
                );
                let (rel_mid, rel_gamma) = (graph.next_rel_id(), graph.next_rel_id() + 1);
                vec![
                    RedoOp::SetNodeProp {
                        id: first_line,
                        key: "text".to_string(),
                        value: s("first edited"),
                    },
                    RedoOp::CreateNode {
                        id: mid_line,
                        labels: vec!["Line".to_string()].into(),
                        properties: props(&[("text", s("second"))]),
                    },
                    RedoOp::CreateRel {
                        id: rel_mid,
                        start: alpha,
                        end: mid_line,
                        rel_type: "HAS_LINE".to_string(),
                        properties: props(&[("order", Value::Int(2))]),
                    },
                    RedoOp::CreateNode {
                        id: gamma_file,
                        labels: vec!["File".to_string()].into(),
                        properties: props(&[("path", s("sub/gamma.txt"))]),
                    },
                    RedoOp::CreateNode {
                        id: gamma_line,
                        labels: vec!["Line".to_string()].into(),
                        properties: props(&[("text", s("fresh"))]),
                    },
                    RedoOp::CreateRel {
                        id: rel_gamma,
                        start: gamma_file,
                        end: gamma_line,
                        rel_type: "HAS_LINE".to_string(),
                        properties: props(&[("order", Value::Int(1))]),
                    },
                ]
            }
            1 => {
                let third_line = find_node(graph, "Line", "text", &s("third"));
                let gamma_file = find_node(graph, "File", "path", &s("sub/gamma.txt"));
                let gamma_line = find_node(graph, "Line", "text", &s("fresh"));
                let beta_line = find_node(graph, "Line", "text", &s("hello"));
                let mut ops: Vec<RedoOp> = incident_rels(graph, third_line)
                    .into_iter()
                    .chain(incident_rels(graph, gamma_line))
                    .map(|id| RedoOp::DeleteRel { id })
                    .collect();
                ops.extend([
                    RedoOp::DeleteNode { id: third_line },
                    RedoOp::DeleteNode { id: gamma_line },
                    RedoOp::DeleteNode { id: gamma_file },
                    RedoOp::SetNodeProp {
                        id: beta_line,
                        key: "text".to_string(),
                        value: s("hello updated"),
                    },
                ]);
                ops
            }
            other => panic!("unexpected lines step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        unmapped_node(graph, "path", s("bad.txt"))
    }
}

struct MarkdownWorkload;

const MARKDOWN_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/1.1.0/schema.json
id: verify-vault
version: \"1\"
nodes:
  person: { label: Person, properties: { name: { type: STRING, key: true } } }
relationships:
  knows: { type: KNOWS, from: { node: person }, to: { node: person } }
";

impl FolderWorkload for MarkdownWorkload {
    fn kind(&self) -> WorkloadKind {
        WorkloadKind::Markdown
    }

    fn codec(&self) -> Arc<dyn FolderCodec> {
        Arc::new(MarkdownCodec::new(None))
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            ("ontology.yaml".to_string(), MARKDOWN_ONTOLOGY.as_bytes().to_vec()),
            (
                "Person/Ada.md".to_string(),
                b"---\ntype: Person\nage: 36\nname: Ada\nKNOWS:\n  - since: 1833\n    target: \"[[Person/Grace]]\"\n---\n\nAnalytical pioneer.\n".to_vec(),
            ),
            (
                "Person/Grace.md".to_string(),
                b"---\ntype: Person\nname: Grace\n---\n\nCompiler pioneer.\n".to_vec(),
            ),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let ada = find_node(graph, "Person", "name", &s("Ada"));
                let alan = graph.next_node_id();
                vec![
                    RedoOp::SetNodeProp {
                        id: ada,
                        key: "age".to_string(),
                        value: Value::Int(37),
                    },
                    RedoOp::CreateNode {
                        id: alan,
                        labels: vec!["Person".to_string()].into(),
                        properties: props(&[
                            ("name", s("team/Alan:1")),
                            ("body", s("Computability notes.")),
                        ]),
                    },
                    RedoOp::CreateRel {
                        id: graph.next_rel_id(),
                        start: ada,
                        end: alan,
                        rel_type: "KNOWS".to_string(),
                        properties: props(&[("since", Value::Int(1936))]),
                    },
                ]
            }
            1 => {
                let alan = find_node(graph, "Person", "name", &s("team/Alan:1"));
                let grace = find_node(graph, "Person", "name", &s("Grace"));
                let mut ops: Vec<RedoOp> = incident_rels(graph, alan)
                    .into_iter()
                    .map(|id| RedoOp::DeleteRel { id })
                    .collect();
                ops.extend([
                    RedoOp::DeleteNode { id: alan },
                    RedoOp::SetNodeProp {
                        id: grace,
                        key: "body".to_string(),
                        value: s("Updated compiler notes."),
                    },
                ]);
                ops
            }
            other => panic!("unexpected markdown step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        Some(vec![RedoOp::CreateNode {
            id: graph.next_node_id(),
            labels: Vec::new().into(),
            properties: props(&[("name", s("orphan"))]),
        }])
    }
}

struct StructuredCsvWorkload(Transport);

const CSV_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json
version: \"1\"
id: verify-csv
nodes:
  person: { labels: { identifier: Person }, properties: { id: { type: INTEGER }, name: { type: STRING }, email: { type: STRING } } }
  company: { labels: { identifier: Company }, properties: { id: { type: STRING }, name: { type: STRING }, city: { type: STRING } } }
relationships:
  works_at: { type: WORKS_AT, from: { node: person }, to: { node: company } }
  knows: { type: KNOWS, from: { node: person }, to: { node: person }, properties: { since: { type: DATE } } }
extensions:
  data_source_tables:
    people.csv: { source: local, columns: [{ name: person_id }, { name: name }, { name: email }, { name: company_id }] }
    companies.csv: { source: local, columns: [{ name: company_id }, { name: name }, { name: city }] }
    knows.csv: { source: local, columns: [{ name: person_id }, { name: friend_id }, { name: since }] }
  data_source_mappings:
    people:
      - { type: NODE, node: person, table: people.csv, identifying_columns: [person_id], properties: { id: { column: person_id }, name: { column: name }, email: { column: email } } }
      - { type: NODE, node: company, table: companies.csv, identifying_columns: [company_id], properties: { id: { column: company_id }, name: { column: name }, city: { column: city } } }
      - { type: RELATIONSHIP, relationship: works_at, table: people.csv, from_node_identifier: [{ node_column: person_id, relationship_column: person_id }], to_node_identifier: [{ node_column: company_id, relationship_column: company_id }] }
      - { type: RELATIONSHIP, relationship: knows, table: knows.csv, from_node_identifier: [{ node_column: person_id, relationship_column: person_id }], to_node_identifier: [{ node_column: person_id, relationship_column: friend_id }], properties: { since: { column: since } } }
";

impl FolderWorkload for StructuredCsvWorkload {
    fn codec(&self) -> Arc<dyn FolderCodec> {
        transport_codec(self.0, StructuredCodec::open)
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            ("ontology.yaml".to_string(), CSV_ONTOLOGY.as_bytes().to_vec()),
            (
                "people.csv".to_string(),
                b"person_id,name,email,company_id\n1,Ada,ada@acme.test,acme\n2,Grace,grace@globex.test,globex\n".to_vec(),
            ),
            (
                "companies.csv".to_string(),
                b"company_id,name,city\nacme,Acme,Berlin\nglobex,Globex,Stockholm\n".to_vec(),
            ),
            (
                "knows.csv".to_string(),
                b"person_id,friend_id,since\n1,2,2020-01-15\n".to_vec(),
            ),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let ada = find_node(graph, "Person", "id", &Value::Int(1));
                let grace = find_node(graph, "Person", "id", &Value::Int(2));
                let acme = find_node(graph, "Company", "id", &s("acme"));
                let globex = find_node(graph, "Company", "id", &s("globex"));
                let old_work = find_rel(graph, "WORKS_AT", ada, acme);
                let alan = graph.next_node_id();
                let r = graph.next_rel_id();
                let since = Value::temporal(parse_iso("date", "2026-05-01").expect("date"));
                vec![
                    RedoOp::SetNodeProp {
                        id: ada,
                        key: "email".to_string(),
                        value: s("ada@globex.test"),
                    },
                    RedoOp::DeleteRel { id: old_work },
                    RedoOp::CreateRel {
                        id: r,
                        start: ada,
                        end: globex,
                        rel_type: "WORKS_AT".to_string(),
                        properties: props(&[]),
                    },
                    RedoOp::CreateNode {
                        id: alan,
                        labels: vec!["Person".to_string()].into(),
                        properties: props(&[
                            ("id", Value::Int(3)),
                            ("name", s("Alan")),
                            ("email", s("alan@acme.test")),
                        ]),
                    },
                    RedoOp::CreateRel {
                        id: r + 1,
                        start: alan,
                        end: acme,
                        rel_type: "WORKS_AT".to_string(),
                        properties: props(&[]),
                    },
                    RedoOp::CreateRel {
                        id: r + 2,
                        start: alan,
                        end: grace,
                        rel_type: "KNOWS".to_string(),
                        properties: props(&[("since", since)]),
                    },
                ]
            }
            1 => {
                let alan = find_node(graph, "Person", "id", &Value::Int(3));
                let acme = find_node(graph, "Company", "id", &s("acme"));
                let mut ops: Vec<RedoOp> = incident_rels(graph, alan)
                    .into_iter()
                    .map(|id| RedoOp::DeleteRel { id })
                    .collect();
                ops.extend([
                    RedoOp::DeleteNode { id: alan },
                    RedoOp::SetNodeProp {
                        id: acme,
                        key: "city".to_string(),
                        value: s("Munich"),
                    },
                ]);
                ops
            }
            other => panic!("unexpected csv step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        unmapped_node(graph, "id", Value::Int(99))
    }
}

struct StructuredLinesWorkload(Transport);

const LINES_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json
version: \"1\"
id: verify-lines
nodes:
  setting: { labels: { identifier: Setting }, properties: { name: { type: STRING }, value: { type: STRING } } }
  rule: { labels: { identifier: OwnerRule }, properties: { pattern: { type: STRING }, owners: { type: STRING } } }
extensions:
  data_source_tables:
    env: { source: local, columns: [{ name: name }, { name: value }], custom: { relate: { files: .env, format: lines, template: \"{name}={value}\", skip: \"#*\" } } }
    owners: { source: local, columns: [{ name: pattern }, { name: owners }], custom: { relate: { files: CODEOWNERS, format: lines, template: \"{pattern} {owners}\", skip: \"#*\" } } }
  data_source_mappings:
    repo:
      - { type: NODE, node: setting, table: env, identifying_properties: [name], properties: { name: { column: name }, value: { column: value } } }
      - { type: NODE, node: rule, table: owners, identifying_properties: [pattern], properties: { pattern: { column: pattern }, owners: { column: owners } } }
";

impl FolderWorkload for StructuredLinesWorkload {
    fn codec(&self) -> Arc<dyn FolderCodec> {
        transport_codec(self.0, StructuredCodec::open)
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "ontology.yaml".to_string(),
                LINES_ONTOLOGY.as_bytes().to_vec(),
            ),
            (
                ".env".to_string(),
                b"# local\nLOG_LEVEL=info\nFEATURE_A=on\n".to_vec(),
            ),
            (
                "CODEOWNERS".to_string(),
                b"# owners\n* @acme/core\n/docs/ @acme/docs\n".to_vec(),
            ),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let log_level = find_node(graph, "Setting", "name", &s("LOG_LEVEL"));
                vec![
                    RedoOp::SetNodeProp {
                        id: log_level,
                        key: "value".to_string(),
                        value: s("debug"),
                    },
                    RedoOp::CreateNode {
                        id: graph.next_node_id(),
                        labels: vec!["OwnerRule".to_string()].into(),
                        properties: props(&[
                            ("pattern", s("/examples/")),
                            ("owners", s("@acme/devrel")),
                        ]),
                    },
                ]
            }
            1 => {
                let docs_rule = find_node(graph, "OwnerRule", "pattern", &s("/docs/"));
                vec![
                    RedoOp::DeleteNode { id: docs_rule },
                    RedoOp::CreateNode {
                        id: graph.next_node_id(),
                        labels: vec!["Setting".to_string()].into(),
                        properties: props(&[("name", s("MODE")), ("value", s("strict"))]),
                    },
                ]
            }
            other => panic!("unexpected structured lines step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        unmapped_node(graph, "name", s("bad"))
    }
}

struct StructuredJsonWorkload(Transport);

const JSON_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json
version: \"1\"
id: verify-json
nodes:
  package: { labels: { identifier: Package }, properties: { path: { type: STRING }, name: { type: STRING }, version: { type: STRING } } }
  dependency: { labels: { identifier: Dependency }, properties: { package: { type: STRING }, name: { type: STRING }, range: { type: STRING } } }
  script: { labels: { identifier: Script }, properties: { package: { type: STRING }, name: { type: STRING }, command: { type: STRING } } }
relationships:
  requires: { type: REQUIRES, from: { node: package }, to: { node: dependency } }
  runs: { type: RUNS, from: { node: package }, to: { node: script } }
extensions:
  data_source_tables:
    packages: { source: local, columns: [{ name: path, custom: { relate: { path: $file } } }, { name: name }, { name: version }], custom: { relate: { files: \"**/package.json\" } } }
    dependencies: { source: local, columns: [{ name: package, custom: { relate: { path: $file } } }, { name: name, custom: { relate: { path: $key(0) } } }, { name: range, custom: { relate: { path: \"@\" } } }], custom: { relate: { files: \"**/package.json\", rows: \"$.dependencies.*\" } } }
    scripts: { source: local, columns: [{ name: package, custom: { relate: { path: $file } } }, { name: name, custom: { relate: { path: $key(0) } } }, { name: command, custom: { relate: { path: \"@\" } } }], custom: { relate: { files: \"**/package.json\", rows: \"$.scripts.*\" } } }
  data_source_mappings:
    npm:
      - { type: NODE, node: package, table: packages, identifying_properties: [path], properties: { path: { column: path }, name: { column: name }, version: { column: version } } }
      - { type: NODE, node: dependency, table: dependencies, identifying_properties: [package, name], properties: { package: { column: package }, name: { column: name }, range: { column: range } } }
      - { type: NODE, node: script, table: scripts, identifying_properties: [package, name], properties: { package: { column: package }, name: { column: name }, command: { column: command } } }
      - { type: RELATIONSHIP, relationship: requires, table: dependencies, from_node_identifier: [{ node_property: path, relationship_column: package }], to_node_identifier: [{ node_property: package, relationship_column: package }, { node_property: name, relationship_column: name }] }
      - { type: RELATIONSHIP, relationship: runs, table: scripts, from_node_identifier: [{ node_property: path, relationship_column: package }], to_node_identifier: [{ node_property: package, relationship_column: package }, { node_property: name, relationship_column: name }] }
";

impl FolderWorkload for StructuredJsonWorkload {
    fn codec(&self) -> Arc<dyn FolderCodec> {
        transport_codec(self.0, StructuredCodec::open)
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "ontology.yaml".to_string(),
                JSON_ONTOLOGY.as_bytes().to_vec(),
            ),
            (
                "package.json".to_string(),
                b"{\n  \"name\": \"acme\",\n  \"version\": \"0.1.0\",\n  \"scripts\": {\n    \"build\": \"npm run build\"\n  }\n}\n".to_vec(),
            ),
            (
                "packages/web/package.json".to_string(),
                b"{\n  \"name\": \"@acme/web\",\n  \"version\": \"1.2.0\",\n  \"dependencies\": {\n    \"react\": \"^19.0.0\"\n  }\n}\n".to_vec(),
            ),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let web = find_node(graph, "Package", "name", &s("@acme/web"));
                let zod = graph.next_node_id();
                vec![
                    RedoOp::SetNodeProp {
                        id: web,
                        key: "version".to_string(),
                        value: s("1.3.0"),
                    },
                    RedoOp::CreateNode {
                        id: zod,
                        labels: vec!["Dependency".to_string()].into(),
                        properties: props(&[
                            ("package", s("packages/web/package.json")),
                            ("name", s("zod")),
                            ("range", s("^3.23.8")),
                        ]),
                    },
                    RedoOp::CreateRel {
                        id: graph.next_rel_id(),
                        start: web,
                        end: zod,
                        rel_type: "REQUIRES".to_string(),
                        properties: props(&[]),
                    },
                ]
            }
            1 => {
                let build_script = find_node(graph, "Script", "name", &s("build"));
                let zod = find_node(graph, "Dependency", "name", &s("zod"));
                let mut ops: Vec<RedoOp> = incident_rels(graph, zod)
                    .into_iter()
                    .map(|id| RedoOp::DeleteRel { id })
                    .collect();
                ops.extend([
                    RedoOp::DeleteNode { id: zod },
                    RedoOp::SetNodeProp {
                        id: build_script,
                        key: "command".to_string(),
                        value: s("npm run build --workspaces"),
                    },
                ]);
                ops
            }
            other => panic!("unexpected json step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        unmapped_node(graph, "name", s("bad"))
    }
}

struct StructuredYamlWorkload(Transport);

const YAML_ONTOLOGY: &str = "\
schema: https://neo4j.com/docs/ontology-graph-spec/2.0.0/schema.json
version: \"1\"
id: verify-yaml
nodes:
  service: { labels: { identifier: Service }, properties: { name: { type: STRING }, image: { type: STRING } } }
  port: { labels: { identifier: Port }, properties: { mapping: { type: STRING } } }
relationships:
  exposes: { type: EXPOSES, from: { node: service }, to: { node: port } }
  depends_on: { type: DEPENDS_ON, from: { node: service }, to: { node: service } }
extensions:
  data_source_tables:
    services: { source: local, columns: [{ name: name, custom: { relate: { path: $key(0) } } }, { name: image }], custom: { relate: { files: docker-compose.yml, rows: \"$.services.*\" } } }
    ports: { source: local, columns: [{ name: service, custom: { relate: { path: $key(0) } } }, { name: mapping, custom: { relate: { path: \"@\" } } }], custom: { relate: { files: docker-compose.yml, rows: \"$.services.*.ports[*]\" } } }
    depends_on: { source: local, columns: [{ name: service, custom: { relate: { path: $key(0) } } }, { name: target, custom: { relate: { path: \"@\" } } }], custom: { relate: { files: docker-compose.yml, rows: \"$.services.*.depends_on[*]\" } } }
  data_source_mappings:
    compose:
      - { type: NODE, node: service, table: services, identifying_properties: [name], properties: { name: { column: name }, image: { column: image } } }
      - { type: NODE, node: port, table: ports, identifying_properties: [mapping], properties: { mapping: { column: mapping } } }
      - { type: RELATIONSHIP, relationship: exposes, table: ports, from_node_identifier: [{ node_property: name, relationship_column: service }], to_node_identifier: [{ node_property: mapping, relationship_column: mapping }] }
      - { type: RELATIONSHIP, relationship: depends_on, table: depends_on, from_node_identifier: [{ node_property: name, relationship_column: service }], to_node_identifier: [{ node_property: name, relationship_column: target }] }
";

impl FolderWorkload for StructuredYamlWorkload {
    fn codec(&self) -> Arc<dyn FolderCodec> {
        transport_codec(self.0, StructuredCodec::open)
    }

    fn seed_files(&self) -> Vec<(String, Vec<u8>)> {
        vec![
            (
                "ontology.yaml".to_string(),
                YAML_ONTOLOGY.as_bytes().to_vec(),
            ),
            (
                "docker-compose.yml".to_string(),
                b"services:\n  web:\n    image: \"nginx:1.27\"\n    ports:\n      - \"8080:80\"\n    depends_on: [api]\n  api:\n    image: ghcr.io/acme/api:1.4.0\n    ports:\n      - \"9000:9000\"\n    depends_on:\n      - db\n  db:\n    image: postgres:16\n    ports:\n      - \"5432:5432\"\n".to_vec(),
            ),
        ]
    }

    fn mutation_ops(&self, step: usize, graph: &Graph) -> Vec<RedoOp> {
        match step {
            0 => {
                let api = find_node(graph, "Service", "name", &s("api"));
                let (port, cache) = (graph.next_node_id(), graph.next_node_id() + 1);
                let r = graph.next_rel_id();
                vec![
                    RedoOp::SetNodeProp {
                        id: api,
                        key: "image".to_string(),
                        value: s("ghcr.io/acme/api:1.5.0"),
                    },
                    RedoOp::CreateNode {
                        id: port,
                        labels: vec!["Port".to_string()].into(),
                        properties: props(&[("mapping", s("9090:9090"))]),
                    },
                    RedoOp::CreateRel {
                        id: r,
                        start: api,
                        end: port,
                        rel_type: "EXPOSES".to_string(),
                        properties: props(&[]),
                    },
                    RedoOp::CreateNode {
                        id: cache,
                        labels: vec!["Service".to_string()].into(),
                        properties: props(&[("name", s("cache")), ("image", s("redis:7"))]),
                    },
                    RedoOp::CreateRel {
                        id: r + 1,
                        start: api,
                        end: cache,
                        rel_type: "DEPENDS_ON".to_string(),
                        properties: props(&[]),
                    },
                ]
            }
            1 => {
                let port = find_node(graph, "Port", "mapping", &s("9090:9090"));
                let cache = find_node(graph, "Service", "name", &s("cache"));
                let mut ops: Vec<RedoOp> = incident_rels(graph, port)
                    .into_iter()
                    .map(|id| RedoOp::DeleteRel { id })
                    .collect();
                ops.extend([
                    RedoOp::DeleteNode { id: port },
                    RedoOp::SetNodeProp {
                        id: cache,
                        key: "image".to_string(),
                        value: s("redis:7.4"),
                    },
                ]);
                ops
            }
            other => panic!("unexpected yaml step {other}"),
        }
    }

    fn rejected_mutation(&self, graph: &Graph) -> Option<Vec<RedoOp>> {
        unmapped_node(graph, "name", s("bad"))
    }
}

#[test]
fn lines_codec_direct_round_trip_and_crash_recovery() {
    verify(&LinesWorkload(Transport::Direct));
}

#[test]
fn lines_codec_loopback_round_trip_and_crash_recovery() {
    verify(&LinesWorkload(Transport::Loopback));
}

#[test]
fn markdown_codec_round_trip_and_crash_recovery() {
    verify(&MarkdownWorkload);
}

#[test]
fn structured_csv_direct_round_trip_and_crash_recovery() {
    verify(&StructuredCsvWorkload(Transport::Direct));
}

#[test]
fn structured_csv_loopback_round_trip_and_crash_recovery() {
    verify(&StructuredCsvWorkload(Transport::Loopback));
}

#[test]
fn structured_lines_direct_round_trip_and_crash_recovery() {
    verify(&StructuredLinesWorkload(Transport::Direct));
}

#[test]
fn structured_lines_loopback_round_trip_and_crash_recovery() {
    verify(&StructuredLinesWorkload(Transport::Loopback));
}

#[test]
fn structured_json_direct_round_trip_and_crash_recovery() {
    verify(&StructuredJsonWorkload(Transport::Direct));
}

#[test]
fn structured_json_loopback_round_trip_and_crash_recovery() {
    verify(&StructuredJsonWorkload(Transport::Loopback));
}

#[test]
fn structured_yaml_direct_round_trip_and_crash_recovery() {
    verify(&StructuredYamlWorkload(Transport::Direct));
}

#[test]
fn structured_yaml_loopback_round_trip_and_crash_recovery() {
    verify(&StructuredYamlWorkload(Transport::Loopback));
}
