use super::*;

fn file(path: &str, text: &str) -> FolderFile {
    FolderFile {
        path: path.to_string(),
        bytes: text.as_bytes().to_vec(),
    }
}

/// The encode graph a host hands back for an unedited decode: node ids in
/// decode order, every node carrying its key.
fn loaded(graph: &CodecGraph) -> EncodeGraph {
    let ids: BTreeMap<&str, i64> = (0..)
        .zip(&graph.nodes)
        .map(|(id, node)| (node.key.as_str(), id))
        .collect();
    EncodeGraph {
        nodes: graph
            .nodes
            .iter()
            .map(|node| EncodeNode {
                id: ids[node.key.as_str()],
                key: Some(node.key.clone()),
                labels: node.labels.clone(),
                props: node.props.clone(),
            })
            .collect(),
        rels: (100..)
            .zip(&graph.rels)
            .map(|(id, rel)| relate_model::folder_codec::EncodeRel {
                id,
                rel_type: rel.rel_type.clone(),
                start: ids[rel.start.as_str()],
                end: ids[rel.end.as_str()],
                props: rel.props.clone(),
            })
            .collect(),
    }
}

/// The node `id`, panicking naming it when absent.
fn node_mut(graph: &mut EncodeGraph, id: i64) -> &mut EncodeNode {
    graph
        .nodes
        .iter_mut()
        .find(|node| node.id == id)
        .unwrap_or_else(|| panic!("no node {id}"))
}

/// The `HAS_LINE` ending at line node `id`, panicking naming it when
/// absent.
fn line_rel_mut(graph: &mut EncodeGraph, id: i64) -> &mut relate_model::folder_codec::EncodeRel {
    graph
        .rels
        .iter_mut()
        .find(|rel| rel.end == id)
        .unwrap_or_else(|| panic!("no relationship to {id}"))
}

fn node_id(graph: &EncodeGraph, key: &str) -> i64 {
    graph
        .nodes
        .iter()
        .find(|node| node.key.as_deref() == Some(key))
        .unwrap_or_else(|| panic!("no node {key}"))
        .id
}

fn text(value: &str) -> IndexMap<String, CypherValue> {
    IndexMap::from([(TEXT.to_string(), CypherValue::Str(value.to_string()))])
}

fn written(patch: &FolderPatch) -> Vec<(&str, &str)> {
    patch
        .writes
        .iter()
        .map(|file| {
            (
                file.path.as_str(),
                std::str::from_utf8(&file.bytes).unwrap(),
            )
        })
        .collect()
}

fn folder() -> Vec<FolderFile> {
    vec![file("a.txt", "alpha\n\nbeta\n"), file("sub/b.txt", "gamma")]
}

#[test]
fn select_keeps_the_visible_txt_files() {
    let offered = [
        "a.txt",
        "dir/b.txt",
        ".env",
        ".notes.txt",
        "dir/.c.txt",
        "CODEOWNERS",
        "a.txt.bak",
    ]
    .map(String::from);
    assert_eq!(
        LinesCodec
            .select(&LinesCodec::info(), &offered, None)
            .unwrap(),
        ["a.txt", "dir/b.txt"]
    );
}

#[test]
fn decode_keys_files_and_non_blank_lines() {
    let graph = decode(&folder()).unwrap();
    let keys: Vec<&str> = graph.nodes.iter().map(|node| node.key.as_str()).collect();
    assert_eq!(
        keys,
        ["a.txt", "a.txt#1", "a.txt#3", "sub/b.txt", "sub/b.txt#1"]
    );
    assert_eq!(graph.rels.len(), 3);
    assert_eq!(graph.rels[1].end, "a.txt#3");
    assert_eq!(graph.rels[1].props[ORDER], CypherValue::Int(3));
    assert_eq!(graph.nodes[2].props[TEXT], CypherValue::Str("beta".into()));
}

#[test]
fn an_unedited_graph_writes_nothing() {
    let files = folder();
    let patch = encode(&files, &loaded(&decode(&files).unwrap())).unwrap();
    assert_eq!(patch, FolderPatch::default());
}

#[test]
fn a_text_edit_rewrites_only_its_file() {
    let files = folder();
    let mut graph = loaded(&decode(&files).unwrap());
    let beta = node_id(&graph, "a.txt#3");
    node_mut(&mut graph, beta).props = text("BETA");
    let patch = encode(&files, &graph).unwrap();
    assert_eq!(written(&patch), [("a.txt", "alpha\n\nBETA\n")]);
    assert!(
        patch.deletes.is_empty() && patch.keys.is_empty(),
        "{patch:?}"
    );
}

#[test]
fn a_created_line_gets_its_key_and_a_deleted_line_leaves_a_blank() {
    let files = folder();
    let mut graph = loaded(&decode(&files).unwrap());
    let alpha = node_id(&graph, "a.txt#1");
    let a = node_id(&graph, "a.txt");
    graph.nodes.retain(|node| node.id != alpha);
    graph.rels.retain(|rel| rel.end != alpha);
    graph.nodes.push(EncodeNode {
        id: 50,
        key: None,
        labels: vec![LINE.to_string()],
        props: text("delta"),
    });
    graph.rels.push(relate_model::folder_codec::EncodeRel {
        id: 51,
        rel_type: HAS_LINE.to_string(),
        start: a,
        end: 50,
        props: IndexMap::from([(ORDER.to_string(), CypherValue::Int(5))]),
    });
    let patch = encode(&files, &graph).unwrap();
    assert_eq!(written(&patch), [("a.txt", "\n\nbeta\n\ndelta\n")]);
    assert_eq!(
        patch.keys,
        [NodeKey {
            id: 50,
            key: "a.txt#5".into()
        }]
    );

    // The written file decodes back into the encoded graph's keys.
    let reread = decode(&[patch.writes[0].clone()]).unwrap();
    let keys: Vec<&str> = reread.nodes.iter().map(|n| n.key.as_str()).collect();
    assert_eq!(keys, ["a.txt", "a.txt#3", "a.txt#5"]);
}

#[test]
fn files_are_created_renamed_and_deleted() {
    let files = folder();
    let mut graph = loaded(&decode(&files).unwrap());
    let b = node_id(&graph, "sub/b.txt");
    let b_line = node_id(&graph, "sub/b.txt#1");
    let a = node_id(&graph, "a.txt");
    graph.nodes.retain(|node| node.id != b && node.id != b_line);
    graph.rels.retain(|rel| rel.start != b);
    let renamed = node_mut(&mut graph, a);
    renamed.props[PATH] = CypherValue::Str("c.txt".into());
    graph.nodes.push(EncodeNode {
        id: 60,
        key: None,
        labels: vec![FILE.to_string()],
        props: IndexMap::from([(PATH.to_string(), CypherValue::Str("new.txt".into()))]),
    });
    let patch = encode(&files, &graph).unwrap();
    assert_eq!(
        written(&patch),
        [("c.txt", "alpha\n\nbeta\n"), ("new.txt", "")]
    );
    assert_eq!(patch.deletes, ["a.txt", "sub/b.txt"]);
    let keys: Vec<(i64, &str)> = patch
        .keys
        .iter()
        .map(|key| (key.id, key.key.as_str()))
        .collect();
    let alpha = node_id(&graph, "a.txt#1");
    let beta = node_id(&graph, "a.txt#3");
    assert_eq!(
        keys,
        [
            (a, "c.txt"),
            (alpha, "c.txt#1"),
            (beta, "c.txt#3"),
            (60, "new.txt")
        ]
    );
}

type Edit = Box<dyn Fn(&mut EncodeGraph)>;

#[test]
fn states_the_files_cannot_hold_are_unsupported() {
    let files = folder();
    let base = loaded(&decode(&files).unwrap());
    let beta = node_id(&base, "a.txt#3");
    let a = node_id(&base, "a.txt");
    let cases: Vec<(&str, Edit)> = vec![
        (
            "exactly :File or :Line",
            Box::new(|g| g.nodes[0].labels.push("Extra".into())),
        ),
        (
            "carries only 'text'",
            Box::new(move |g| {
                node_mut(g, beta)
                    .props
                    .insert("tag".into(), CypherValue::Int(1));
            }),
        ),
        (
            "not one non-blank line",
            Box::new(move |g| {
                node_mut(g, beta).props = text("a\nb");
            }),
        ),
        (
            "two lines at order 1",
            Box::new(move |g| {
                let rel = line_rel_mut(g, beta);
                rel.props[ORDER] = CypherValue::Int(1);
            }),
        ),
        (
            "has no file",
            Box::new(move |g| g.rels.retain(|r| r.end != beta)),
        ),
        (
            "only :HAS_LINE relationships, not :NEXT",
            Box::new(move |g| {
                let rel = line_rel_mut(g, beta);
                rel.rel_type = "NEXT".into();
            }),
        ),
        (
            "a :HAS_LINE runs from a :File to a :Line",
            Box::new(move |g| {
                let rel = line_rel_mut(g, beta);
                (rel.start, rel.end) = (rel.end, rel.start);
            }),
        ),
        (
            "non-hidden *.txt path",
            Box::new(move |g| {
                node_mut(g, a).props[PATH] = CypherValue::Str("../a.txt".into());
            }),
        ),
        (
            "share path 'a.txt'",
            Box::new(move |g| {
                g.nodes.push(EncodeNode {
                    id: 70,
                    key: None,
                    labels: vec![FILE.to_string()],
                    props: IndexMap::from([(PATH.to_string(), CypherValue::Str("a.txt".into()))]),
                })
            }),
        ),
    ];
    for (expected, edit) in cases {
        let mut graph = base.clone();
        edit(&mut graph);
        let error = encode(&files, &graph).unwrap_err();
        assert_eq!(
            error.kind,
            relate_model::folder_codec::CodecErrorKind::Unsupported
        );
        assert!(error.message.contains(expected), "{expected}: {error}");
    }
}

#[test]
fn a_file_that_is_not_utf8_is_malformed() {
    let bad = FolderFile {
        path: "bad.txt".into(),
        bytes: vec![0xff, 0xfe],
    };
    let error = decode(&[bad]).unwrap_err();
    assert_eq!(
        error.kind,
        relate_model::folder_codec::CodecErrorKind::Malformed
    );
    assert!(error.message.starts_with("bad.txt"), "{error}");
}

/// The identity the child answers is the committed package's, so the
/// handshake a host checks against the manifest passes.
#[test]
fn the_identity_is_the_committed_manifests() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../package/extension.json")).unwrap();
    let info = LinesCodec::info();
    assert_eq!(manifest["name"], info.name.as_str());
    assert_eq!(manifest["version"], info.version.as_str());
    assert_eq!(manifest["executable"], "lines-codec");
}
