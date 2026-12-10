use super::*;
use relate_model::folder_codec::{CodecNode, CodecRel, EncodeNode, EncodeRel, NodeKey};
use relate_model::{CypherValue, IndexMap};
use serde_json::json;

fn files() -> Vec<FolderFile> {
    vec![FolderFile {
        path: "a.txt".into(),
        bytes: b"alpha\n".to_vec(),
    }]
}

fn encode_graph() -> EncodeGraph {
    EncodeGraph {
        nodes: vec![
            EncodeNode {
                id: 0,
                key: Some("a.txt".into()),
                labels: vec!["File".into()],
                props: IndexMap::from([("kernel".to_string(), CypherValue::Str("py".into()))]),
            },
            EncodeNode {
                id: 1,
                key: None,
                labels: vec!["Line".into()],
                props: IndexMap::new(),
            },
        ],
        rels: vec![EncodeRel {
            id: 0,
            rel_type: "HAS_LINE".into(),
            start: 0,
            end: 1,
            props: IndexMap::new(),
        }],
    }
}

fn info() -> CodecInfo {
    CodecInfo {
        name: "lines".into(),
        version: "0.1.0".into(),
        file_extensions: vec!["txt".into()],
        wants_ontology: false,
    }
}

fn ontology() -> CodecOntology {
    CodecOntology(json!({"nodes": {"svc": {"extensions": {"custom": {"acme": {}}}}}}))
}

fn select_paths() -> Vec<String> {
    [
        "a.txt",
        ".env",
        "CODEOWNERS",
        "a.txt.bak",
        "dir.txt/b",
        "sub/c.txt",
    ]
    .map(String::from)
    .to_vec()
}

fn select_line(id: u64, paths: &[String], ontology: Option<&CodecOntology>) -> String {
    CodecRequest::Select(SelectParams {
        paths: Cow::Borrowed(paths),
        ontology: ontology.map(Cow::Borrowed),
    })
    .to_line(id)
    .unwrap()
}

fn decode_line(id: u64, files: &[FolderFile], ontology: Option<&CodecOntology>) -> String {
    CodecRequest::Decode(DecodeParams {
        files: Cow::Borrowed(files),
        ontology: ontology.map(Cow::Borrowed),
    })
    .to_line(id)
    .unwrap()
}

fn encode_line(
    id: u64,
    files: &[FolderFile],
    graph: &EncodeGraph,
    ontology: Option<&CodecOntology>,
) -> String {
    CodecRequest::Encode(EncodeParams {
        files: Cow::Borrowed(files),
        graph: Cow::Borrowed(graph),
        ontology: ontology.map(Cow::Borrowed),
    })
    .to_line(id)
    .unwrap()
}

fn saw(ontology: Option<&CodecOntology>) -> IndexMap<String, CypherValue> {
    IndexMap::from([(
        "ontology".to_string(),
        CypherValue::Bool(ontology.is_some()),
    )])
}

struct Fake;

impl CodecHandler for Fake {
    fn decode(
        &mut self,
        files: &[FolderFile],
        ontology: Option<&CodecOntology>,
    ) -> Result<CodecGraph, CodecError> {
        if files.is_empty() {
            return Err(CodecError::malformed("no files"));
        }
        Ok(CodecGraph {
            nodes: files
                .iter()
                .map(|file| CodecNode {
                    key: file.path.clone(),
                    labels: vec!["File".into()],
                    props: saw(ontology),
                })
                .collect(),
            rels: vec![CodecRel {
                rel_type: "SELF".into(),
                start: files[0].path.clone(),
                end: files[0].path.clone(),
                props: IndexMap::new(),
            }],
        })
    }

    fn encode(
        &mut self,
        files: &[FolderFile],
        graph: &EncodeGraph,
        ontology: Option<&CodecOntology>,
    ) -> Result<FolderPatch, CodecError> {
        if graph.nodes.iter().any(|node| node.labels.len() > 1) {
            return Err(CodecError::unsupported("two labels"));
        }
        Ok(FolderPatch {
            writes: files.to_vec(),
            deletes: match ontology {
                Some(_) => vec!["mapped.txt".into()],
                None => vec!["gone.txt".into()],
            },
            keys: graph
                .nodes
                .iter()
                .filter(|node| node.key.is_none())
                .map(|node| NodeKey {
                    id: node.id,
                    key: format!("a.txt#{}", node.id),
                })
                .collect(),
        })
    }
}

/// A codec selecting by the ontology: `.env` and `CODEOWNERS` only when
/// one arrives, nothing otherwise.
struct Picky;

impl CodecHandler for Picky {
    fn select(
        &mut self,
        _info: &CodecInfo,
        paths: &[String],
        ontology: Option<&CodecOntology>,
    ) -> Result<Vec<String>, CodecError> {
        if paths.iter().any(|path| path == "bad") {
            return Err(CodecError::malformed("bad: unreadable name"));
        }
        Ok(paths
            .iter()
            .filter(|path| ontology.is_some() && matches!(path.as_str(), ".env" | "CODEOWNERS"))
            .cloned()
            .collect())
    }

    fn decode(
        &mut self,
        _: &[FolderFile],
        _: Option<&CodecOntology>,
    ) -> Result<CodecGraph, CodecError> {
        Ok(CodecGraph::default())
    }

    fn encode(
        &mut self,
        _: &[FolderFile],
        _: &EncodeGraph,
        _: Option<&CodecOntology>,
    ) -> Result<FolderPatch, CodecError> {
        Ok(FolderPatch::default())
    }
}

fn session(lines: &[String], cap: u64) -> (Result<(), String>, Vec<String>) {
    session_with(&mut Fake, lines, cap)
}

fn session_with(
    handler: &mut impl CodecHandler,
    lines: &[String],
    cap: u64,
) -> (Result<(), String>, Vec<String>) {
    let input = lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>();
    let mut out = Vec::new();
    let outcome =
        serve_session(input.as_bytes(), &mut out, &info(), handler, cap).map_err(|e| e.to_string());
    let answers = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    (outcome, answers)
}

#[test]
fn every_request_round_trips_through_the_line() {
    let files = files();
    let graph = encode_graph();
    let ontology = ontology();
    let paths = select_paths();
    let requests = [
        CodecRequest::initialize(),
        CodecRequest::Select(SelectParams {
            paths: Cow::Borrowed(&paths),
            ontology: None,
        }),
        CodecRequest::Select(SelectParams {
            paths: Cow::Borrowed(&paths),
            ontology: Some(Cow::Borrowed(&ontology)),
        }),
        CodecRequest::Decode(DecodeParams {
            files: Cow::Borrowed(&files),
            ontology: None,
        }),
        CodecRequest::Decode(DecodeParams {
            files: Cow::Borrowed(&files),
            ontology: Some(Cow::Borrowed(&ontology)),
        }),
        CodecRequest::Encode(EncodeParams {
            files: Cow::Borrowed(&files),
            graph: Cow::Borrowed(&graph),
            ontology: None,
        }),
        CodecRequest::Encode(EncodeParams {
            files: Cow::Borrowed(&files),
            graph: Cow::Borrowed(&graph),
            ontology: Some(Cow::Borrowed(&ontology)),
        }),
    ];
    for (id, request) in requests.iter().enumerate() {
        let line = request.to_line(id as u64).unwrap();
        let decoded = decode_request(line.as_bytes()).unwrap();
        assert_eq!(decoded.id, Some(json!(id)));
        assert_eq!(decoded.method, request.method().as_str());
        let typed = CodecRequest::from_parts(&decoded.method, decoded.params).unwrap();
        assert_eq!(&typed, request);
    }
}

#[test]
fn the_method_vocabulary_parses_its_own_spellings() {
    for method in CodecMethod::ALL {
        assert_eq!(CodecMethod::parse(method.as_str()), Some(method));
    }
    assert_eq!(CodecMethod::parse("tools/call"), None);
    let refused = CodecRequest::from_parts("tools/call", Some(json!({}))).unwrap_err();
    assert_eq!(refused.code, METHOD_NOT_FOUND);
    let refused = CodecRequest::from_parts("decode", None).unwrap_err();
    assert_eq!(refused.code, INVALID_PARAMS);
    let refused =
        CodecRequest::from_parts("decode", Some(json!({"files": [], "x": 1}))).unwrap_err();
    assert_eq!(refused.code, INVALID_PARAMS);
}

#[test]
fn a_session_answers_every_method_with_its_typed_result() {
    let files = files();
    let graph = encode_graph();
    let (outcome, answers) = session(
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            decode_line(2, &files, None),
            encode_line(3, &files, &graph, None),
        ],
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert_eq!(outcome, Ok(()));
    let initialized: InitializeResult = decode_response(answers[0].as_bytes(), 1).unwrap();
    assert_eq!(initialized.into_info(), Ok(info()));
    let decoded: CodecGraph = decode_response(answers[1].as_bytes(), 2).unwrap();
    assert_eq!(decoded, Fake.decode(&files, None).unwrap());
    let patch: FolderPatch = decode_response(answers[2].as_bytes(), 3).unwrap();
    assert_eq!(patch, Fake.encode(&files, &graph, None).unwrap());
    assert_eq!(patch.keys[0].key, "a.txt#1");
}

#[test]
fn the_ontology_reaches_the_handler_on_decode_and_encode() {
    let files = files();
    let graph = encode_graph();
    let ontology = ontology();
    let (outcome, answers) = session(
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            decode_line(2, &files, Some(&ontology)),
            encode_line(3, &files, &graph, Some(&ontology)),
        ],
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert_eq!(outcome, Ok(()));
    let decoded: CodecGraph = decode_response(answers[1].as_bytes(), 2).unwrap();
    assert_eq!(decoded.nodes[0].props["ontology"], CypherValue::Bool(true));
    let patch: FolderPatch = decode_response(answers[2].as_bytes(), 3).unwrap();
    assert_eq!(patch.deletes, vec!["mapped.txt".to_string()]);
}

#[test]
fn the_ontology_opt_in_is_absent_from_the_old_wire_shape() {
    let files = files();
    let params = decode_request(decode_line(1, &files, None).as_bytes())
        .unwrap()
        .params
        .unwrap();
    assert_eq!(
        params,
        json!({"files": [{"path": "a.txt", "bytes": "YWxwaGEK"}]})
    );
    let old_encode = json!({"files": [], "graph": {"nodes": [], "rels": []}});
    assert_eq!(
        CodecRequest::from_parts("encode", Some(old_encode)).unwrap(),
        CodecRequest::Encode(EncodeParams {
            files: Cow::Owned(Vec::new()),
            graph: Cow::Owned(EncodeGraph::default()),
            ontology: None,
        })
    );

    let old_info = json!({"name": "lines", "version": "0.1.0", "fileExtensions": ["txt"]});
    assert_eq!(
        serde_json::from_value::<CodecInfo>(old_info.clone()).unwrap(),
        info()
    );
    assert_eq!(serde_json::to_value(info()).unwrap(), old_info);

    let opted_in = CodecInfo {
        wants_ontology: true,
        ..info()
    };
    let line = serde_json::to_value(&opted_in).unwrap();
    assert_eq!(line["wantsOntology"], json!(true));
    assert_eq!(serde_json::from_value::<CodecInfo>(line).unwrap(), opted_in);
    let refused = CodecRequest::from_parts(
        "decode",
        Some(json!({"files": [], "ontology": {}, "extra": 1})),
    )
    .unwrap_err();
    assert_eq!(refused.code, INVALID_PARAMS);
}

#[test]
fn a_codec_refusal_reaches_the_host_typed_and_the_session_continues() {
    let mut graph = encode_graph();
    graph.nodes[0].labels.push("Extra".into());
    let (outcome, answers) = session(
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            decode_line(2, &[], None),
            encode_line(3, &files(), &graph, None),
        ],
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert_eq!(outcome, Ok(()));
    assert_eq!(
        decode_response::<CodecGraph>(answers[1].as_bytes(), 2),
        Err(CodecWireError::Codec(CodecError::malformed("no files")))
    );
    assert_eq!(
        decode_response::<FolderPatch>(answers[2].as_bytes(), 3),
        Err(CodecWireError::Codec(CodecError::unsupported("two labels")))
    );
}

#[test]
fn a_request_before_initialize_or_a_foreign_protocol_ends_the_session() {
    let (outcome, answers) = session(&[decode_line(1, &files(), None)], MAX_CODEC_MESSAGE_BYTES);
    assert_eq!(
        outcome,
        Err("'decode' before 'initialize' (error -32600)".to_string())
    );
    assert!(matches!(
        decode_response::<CodecGraph>(answers[0].as_bytes(), 1),
        Err(CodecWireError::Rpc(RpcError {
            code: INVALID_REQUEST,
            ..
        }))
    ));

    let foreign = CodecRequest::Initialize(InitializeParams {
        protocol: "relate-codec/2".into(),
    });
    let (outcome, answers) = session(&[foreign.to_line(1).unwrap()], MAX_CODEC_MESSAGE_BYTES);
    assert!(outcome.unwrap_err().contains("relate-codec/2"));
    assert!(matches!(
        decode_response::<InitializeResult>(answers[0].as_bytes(), 1),
        Err(CodecWireError::Rpc(RpcError {
            code: INVALID_PARAMS,
            ..
        }))
    ));

    let twice = CodecRequest::initialize().to_line(1).unwrap();
    let (outcome, answers) = session(&[twice.clone(), twice], MAX_CODEC_MESSAGE_BYTES);
    assert_eq!(
        outcome,
        Err("the session is already initialized (error -32600)".to_string())
    );
    assert_eq!(answers.len(), 2);
}

/// A refusal ends the session typed: the JSON-RPC code it answered rides
/// the error beside its message.
#[test]
fn a_refusal_ends_the_session_with_its_code() {
    let line = format!("{}\n", decode_line(1, &files(), None));
    let mut out = Vec::new();
    let outcome = serve_session(
        line.as_bytes(),
        &mut out,
        &info(),
        &mut Fake,
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert!(matches!(
        outcome,
        Err(SessionError::Refused { code: INVALID_REQUEST, ref message })
            if message == "'decode' before 'initialize'"
    ));
}

#[test]
fn malformed_and_idless_lines_are_refused() {
    let (outcome, answers) = session(&["not json".to_string()], MAX_CODEC_MESSAGE_BYTES);
    assert!(outcome.is_err());
    let response: Response = serde_json::from_str(&answers[0]).unwrap();
    assert_eq!(response.id, Value::Null);

    let idless = r#"{"jsonrpc":"2.0","method":"decode","params":{"files":[]}}"#;
    let (outcome, _) = session(&[idless.to_string()], MAX_CODEC_MESSAGE_BYTES);
    assert!(outcome.unwrap_err().contains("no notifications"));
}

#[test]
fn the_message_cap_bounds_both_directions() {
    let initialize = CodecRequest::initialize().to_line(1).unwrap();
    let cap = initialize.len() as u64 + 8;
    let (outcome, _) = session(&[initialize.clone(), "x".repeat(cap as usize + 1)], cap);
    assert!(outcome.unwrap_err().contains("message cap"));

    let decode = decode_line(
        2,
        &[FolderFile {
            path: "p".repeat(60),
            bytes: Vec::new(),
        }],
        None,
    );
    let cap = 200;
    assert!(decode.len() < cap as usize);
    let (outcome, answers) = session(&[initialize, decode], cap);
    assert_eq!(outcome, Ok(()));
    assert!(decode_response::<InitializeResult>(answers[0].as_bytes(), 1).is_ok());
    let refused = decode_response::<CodecGraph>(answers[1].as_bytes(), 2).unwrap_err();
    assert!(
        matches!(&refused, CodecWireError::Rpc(RpcError { code: INTERNAL_ERROR, message })
            if message.contains("message cap")),
        "{refused:?}"
    );
}

#[test]
fn the_host_refuses_a_foreign_id_a_foreign_protocol_and_a_wrong_shape() {
    let line = Response::success(json!(9), json!({})).to_line();
    assert_eq!(
        decode_response::<FolderPatch>(line.as_bytes(), 1),
        Err(CodecWireError::IdMismatch {
            expected: 1,
            got: json!(9)
        })
    );
    let line = Response::success(json!(1), json!({"nodes": 1})).to_line();
    assert!(matches!(
        decode_response::<CodecGraph>(line.as_bytes(), 1),
        Err(CodecWireError::Malformed { .. })
    ));
    let foreign = InitializeResult {
        protocol: "relate-codec/0".into(),
        codec: info(),
    };
    assert_eq!(
        foreign.into_info(),
        Err(CodecWireError::ProtocolMismatch {
            spoke: "relate-codec/0".into()
        })
    );
}

#[test]
fn an_outgoing_line_is_typed_when_it_cannot_encode_or_is_past_the_cap() {
    let mut graph = encode_graph();
    graph.nodes[0]
        .props
        .insert("score".to_string(), CypherValue::Float(f64::NAN));
    let refused = CodecRequest::Encode(EncodeParams {
        files: Cow::Owned(files()),
        graph: Cow::Owned(graph),
        ontology: None,
    })
    .to_line(1)
    .unwrap_err();
    assert!(
        matches!(&refused, OutgoingLineError::Unencodable { detail } if detail.contains("finite")),
        "{refused:?}"
    );

    let big = CodecRequest::Decode(DecodeParams {
        files: Cow::Owned(vec![FolderFile {
            path: "a".into(),
            bytes: Vec::new(),
        }]),
        ontology: None,
    });
    let line = big.to_line(1).unwrap();
    let cap = line.len() as u64 - 1;
    let frame = RequestFrame {
        jsonrpc: JSONRPC_VERSION,
        id: 1,
        method: big.method().as_str(),
        params: &big,
    };
    assert_eq!(
        capped_line(&frame, cap),
        Err(OutgoingLineError::TooLarge {
            bytes: line.len() as u64,
            cap
        })
    );
}

#[test]
fn codec_error_codes_are_one_table() {
    for kind in CodecErrorKind::ALL {
        assert_eq!(error_kind(error_code(kind)), Some(kind));
    }
    assert_eq!(error_kind(INVALID_PARAMS), None);
}

#[test]
fn select_keeps_the_declared_extensions_by_default() {
    let paths = select_paths();
    let (outcome, answers) = session(
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            select_line(2, &paths, None),
            select_line(3, &[], None),
        ],
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert_eq!(outcome, Ok(()));
    let selected: SelectResult = decode_response(answers[1].as_bytes(), 2).unwrap();
    assert_eq!(selected.paths, ["a.txt", "sub/c.txt"]);
    let empty: SelectResult = decode_response(answers[2].as_bytes(), 3).unwrap();
    assert!(empty.paths.is_empty());
    assert_eq!(
        serde_json::from_str::<Value>(&answers[1]).unwrap()["result"],
        json!({"paths": ["a.txt", "sub/c.txt"]})
    );
}

#[test]
fn an_overriding_select_sees_the_ontology_and_refuses_typed() {
    let paths = select_paths();
    let ontology = ontology();
    let (outcome, answers) = session_with(
        &mut Picky,
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            select_line(2, &paths, None),
            select_line(3, &paths, Some(&ontology)),
            select_line(4, &["bad".to_string()], None),
            select_line(5, &paths, Some(&ontology)),
        ],
        MAX_CODEC_MESSAGE_BYTES,
    );
    assert_eq!(outcome, Ok(()));
    let without: SelectResult = decode_response(answers[1].as_bytes(), 2).unwrap();
    assert!(without.paths.is_empty());
    let with: SelectResult = decode_response(answers[2].as_bytes(), 3).unwrap();
    assert_eq!(with.paths, [".env", "CODEOWNERS"]);
    assert_eq!(
        decode_response::<SelectResult>(answers[3].as_bytes(), 4),
        Err(CodecWireError::Codec(CodecError::malformed(
            "bad: unreadable name"
        )))
    );
    let again: SelectResult = decode_response(answers[4].as_bytes(), 5).unwrap();
    assert_eq!(again, with, "a refusal keeps the session");
}

#[test]
fn select_params_are_closed_and_the_ontology_optional() {
    let params = decode_request(select_line(1, &["a.txt".to_string()], None).as_bytes())
        .unwrap()
        .params
        .unwrap();
    assert_eq!(params, json!({"paths": ["a.txt"]}));
    let refused =
        CodecRequest::from_parts("select", Some(json!({"paths": [], "x": 1}))).unwrap_err();
    assert_eq!(refused.code, INVALID_PARAMS);
    let refused = CodecRequest::from_parts("select", Some(json!({}))).unwrap_err();
    assert_eq!(refused.code, INVALID_PARAMS);
    let (outcome, _) = session(&[select_line(1, &[], None)], MAX_CODEC_MESSAGE_BYTES);
    assert_eq!(
        outcome,
        Err("'select' before 'initialize' (error -32600)".to_string())
    );
}

/// A codec that refuses every call with a message far past any small cap.
struct Verbose;

impl CodecHandler for Verbose {
    fn decode(
        &mut self,
        _: &[FolderFile],
        _: Option<&CodecOntology>,
    ) -> Result<CodecGraph, CodecError> {
        Err(CodecError::unsupported("x".repeat(10_000)))
    }

    fn encode(
        &mut self,
        _: &[FolderFile],
        _: &EncodeGraph,
        _: Option<&CodecOntology>,
    ) -> Result<FolderPatch, CodecError> {
        Err(CodecError::unsupported("x".repeat(10_000)))
    }
}

/// Every outgoing line rides the one capped encoder: a codec refusal whose
/// message would carry its line past the cap answers a capped line that
/// keeps the refusal's code, so the host reads a refusal — never an
/// oversized line it would take for a broken session — and the session
/// goes on.
#[test]
fn an_oversized_codec_refusal_answers_a_capped_refusal() {
    let cap = 4096;
    let (outcome, answers) = session_with(
        &mut Verbose,
        &[
            CodecRequest::initialize().to_line(1).unwrap(),
            decode_line(2, &files(), None),
            decode_line(3, &files(), None),
        ],
        cap,
    );
    assert_eq!(outcome, Ok(()));
    assert_eq!(answers.len(), 3);
    for (id, answer) in [(2, &answers[1]), (3, &answers[2])] {
        assert!(answer.len() as u64 <= cap, "{} bytes", answer.len());
        assert_eq!(
            decode_response::<CodecGraph>(answer.as_bytes(), id),
            Err(CodecWireError::Codec(CodecError::unsupported(
                TOO_LARGE_REFUSAL
            )))
        );
    }
}

/// The session's own refusals ride the same capped encoder: a refusal
/// quoting a request line near the cap keeps its JSON-RPC code under it.
#[test]
fn an_oversized_session_refusal_keeps_its_code_under_the_cap() {
    let cap = 4096;
    let request = |method: &str| {
        json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": {}}).to_string()
    };
    // The request fills the cap exactly, so its refusal — which quotes
    // the method — cannot fit uncapped.
    let method = "m".repeat(cap as usize - request("").len());
    let line = request(&method);
    assert_eq!(line.len() as u64, cap);
    let (outcome, answers) = session(&[line], cap);
    assert!(outcome.unwrap_err().contains("unknown codec method"));
    assert!(answers[0].len() as u64 <= cap, "{} bytes", answers[0].len());
    assert!(matches!(
        decode_response::<InitializeResult>(answers[0].as_bytes(), 1),
        Err(CodecWireError::Rpc(RpcError {
            code: METHOD_NOT_FOUND,
            ref message,
        })) if message == TOO_LARGE_REFUSAL
    ));
}
