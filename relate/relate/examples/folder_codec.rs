//! Open a folder of foreign files as a live writable store through an
//! in-process folder codec (ADR-0834): the files decode into the graph,
//! and a checkpoint writes the codec's patch back. A write the codec
//! cannot express is refused at commit (ADR-0837).
//! Run: cargo run -p relate --example folder_codec

use std::collections::BTreeMap;
use std::sync::Arc;

use relate::folder_codec::{
    CodecError, CodecGraph, CodecNode, CodecOntology, CypherValue, EncodeGraph, FolderCodec,
    FolderCodecError, FolderFile, FolderPatch, NodeKey,
};
use relate::{Database, Error, OpenOptions, Result, Value};

/// One `<key> <name>` line per node in `*.names` files.
#[derive(Debug)]
struct Names;

impl FolderCodec for Names {
    fn name(&self) -> &str {
        "names"
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    fn wants_ontology(&self) -> bool {
        false
    }

    fn select(
        &self,
        paths: &[String],
        _: Option<&CodecOntology>,
    ) -> std::result::Result<Vec<String>, FolderCodecError> {
        Ok(paths
            .iter()
            .filter(|path| path.ends_with(".names"))
            .cloned()
            .collect())
    }

    fn decode(
        &self,
        files: &[FolderFile],
        _: Option<&CodecOntology>,
    ) -> std::result::Result<CodecGraph, FolderCodecError> {
        let mut graph = CodecGraph::default();
        for file in files {
            let text = std::str::from_utf8(&file.bytes)
                .map_err(|e| CodecError::malformed(format!("{}: {e}", file.path)))?;
            for line in text.lines() {
                let (key, name) = line
                    .split_once(' ')
                    .ok_or_else(|| CodecError::malformed(format!("{}: '{line}'", file.path)))?;
                graph.nodes.push(CodecNode {
                    key: key.to_string(),
                    labels: vec!["Person".to_string()],
                    props: [("name".to_string(), CypherValue::Str(name.to_string()))]
                        .into_iter()
                        .collect(),
                });
            }
        }
        Ok(graph)
    }

    fn encode(
        &self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        _: Option<&CodecOntology>,
    ) -> std::result::Result<FolderPatch, FolderCodecError> {
        // Every keyed node stays in the file that holds its line; a new
        // node joins `people.names`. A file left with no node is deleted.
        let mut home = BTreeMap::new();
        for file in files {
            let text = std::str::from_utf8(&file.bytes)
                .map_err(|e| CodecError::malformed(format!("{}: {e}", file.path)))?;
            for line in text.lines() {
                let key = line.split_once(' ').map_or(line, |(key, _)| key);
                home.insert(key.to_string(), file.path.clone());
            }
        }
        let mut rendered: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut keys = Vec::new();
        for node in &graph.nodes {
            let key = node.key.clone().unwrap_or_else(|| {
                let key = format!("p{}", node.id);
                keys.push(NodeKey {
                    id: node.id,
                    key: key.clone(),
                });
                key
            });
            let Some(CypherValue::Str(name)) = node.props.get("name") else {
                return Err(CodecError::unsupported("a person needs a string name").into());
            };
            let path = home.get(&key).map_or("people.names", String::as_str);
            rendered
                .entry(path.to_string())
                .or_default()
                .push(format!("{key} {name}\n"));
        }
        let deletes = files
            .iter()
            .filter(|file| !rendered.contains_key(&file.path))
            .map(|file| file.path.clone())
            .collect();
        let writes = rendered
            .into_iter()
            .map(|(path, mut lines)| {
                lines.sort();
                FolderFile {
                    path,
                    bytes: lines.concat().into_bytes(),
                }
            })
            .collect();
        Ok(FolderPatch {
            writes,
            deletes,
            keys,
        })
    }
}

fn main() -> Result<()> {
    let tmp = tempfile::tempdir().map_err(|e| Error::io(e.to_string()))?;
    let dir = tmp.path();
    let write = |name: &str, text: &str| {
        std::fs::write(dir.join(name), text).map_err(|e| Error::io(e.to_string()))
    };
    write("people.names", "a Ada\ng Grace\n")?;
    write("more.names", "l Lin\n")?;
    let uri = dir.to_str().expect("a UTF-8 temp path");
    let opts = || OpenOptions {
        folder_codec: Some(Arc::new(Names)),
        ..OpenOptions::default()
    };

    {
        let db = Database::open_with(uri, opts())?;
        let mut conn = db.connect()?;
        let count = conn.query("MATCH (p:Person) RETURN count(p) AS n")?;
        assert_eq!(count.rows, vec![vec![Value::Int(3)]]);
        conn.query("MATCH (p:Person {name: 'Grace'}) SET p.name = 'Hopper'")?;
        conn.query("MATCH (p:Person {name: 'Lin'}) DELETE p")?;
        conn.query("CREATE (:Person {name: 'Mary'})")?;
        let refused = conn.query("CREATE (:Person {name: 7})").unwrap_err();
        assert!(matches!(refused, Error::CodecRefused { .. }), "{refused}");
        db.checkpoint()?;
    }
    let text =
        std::fs::read_to_string(dir.join("people.names")).map_err(|e| Error::io(e.to_string()))?;
    assert!(text.starts_with("a Ada\ng Hopper\np"), "{text}");
    assert!(
        !dir.join("more.names").exists(),
        "a file left empty is deleted"
    );

    let reopened = Database::open_with(uri, opts())?;
    let names = reopened
        .connect()?
        .query("MATCH (p:Person) RETURN p.name AS name ORDER BY name")?;
    println!("{:?}", names.rows);
    Ok(())
}
