//! End-to-end: import files into a new store, reopen it with the engine.

use std::fs;
use std::path::Path;

use relate::{Database, Value};
use relate_import::{parse_group, run, ImportError, OnError, Options};

fn write(dir: &Path, name: &str, body: &str) -> String {
    let p = dir.join(name);
    fs::write(&p, body).unwrap();
    p.to_string_lossy().into_owned()
}

fn opts(db: &Path, nodes: &[String], rels: &[String]) -> Options {
    Options {
        database: db.to_string_lossy().into_owned(),
        nodes: nodes.iter().map(|n| parse_group(n).unwrap()).collect(),
        relationships: rels.iter().map(|n| parse_group(n).unwrap()).collect(),
        on_error: OnError::Fail,
        check: false,
        progress: false,
        null: None,
    }
}

fn count(db: &Database, q: &str) -> i64 {
    let mut c = db.connect().unwrap();
    match &c.query(q).unwrap().rows[0][0] {
        Value::Int(i) => *i,
        other => panic!("not an int: {other:?}"),
    }
}

#[test]
fn lsqb_shaped_pipe_files_import_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let city = write(dir.path(), "City.csv", "id:ID(City)\n111\n112\n");
    let country = write(dir.path(), "Country.csv", "id:ID(Country)\n0\n1\n");
    let part = write(
        dir.path(),
        "City_isPartOf_Country.csv",
        ":START_ID(City)|:END_ID(Country)\n111|0\n112|1\n",
    );
    let db_path = dir.path().join("store");
    let report = run(&opts(
        &db_path,
        &[format!("City={city}"), format!("Country={country}")],
        &[format!("isPartOf={part}")],
    ))
    .unwrap();
    assert_eq!((report.nodes, report.relationships), (4, 2));
    assert_eq!(report.nodes_by_label["City"], 2);
    assert_eq!(report.relationships_by_type["isPartOf"], 2);

    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(count(&db, "MATCH (n) RETURN count(n)"), 4);
    assert_eq!(
        count(
            &db,
            "MATCH (:City)-[r:isPartOf]->(:Country) RETURN count(r)"
        ),
        2
    );
    assert_eq!(count(&db, "MATCH (c:City {id: 112}) RETURN c.id"), 112);
    let mut c = db.connect().unwrap();
    let rows = c
        .query("SHOW INDEXES YIELD labelsOrTypes RETURN count(*)")
        .unwrap()
        .rows;
    assert!(matches!(rows[0][0], Value::Int(n) if n >= 2));
    // The store opens with a clean WAL: the first write commits normally.
    c.query("CREATE (:City {id: 999})").unwrap();
    assert_eq!(count(&db, "MATCH (n:City) RETURN count(n)"), 3);
}

#[test]
fn typed_properties_arrays_and_headerless_snap_files() {
    let dir = tempfile::tempdir().unwrap();
    let people = write(
        dir.path(),
        "people.csv",
        "pid:ID(P),name:string,age:int,score:float,ok:boolean,tags:string[]\n1,Ann,30,1.5,true,a;b\n2,Bo,,2.5,false,\n",
    );
    let nodes = write(dir.path(), "snap-nodes.tsv", "0\n1\n2\n");
    let edges = write(dir.path(), "snap-edges.tsv", "0\t1\n1\t2\n");
    let db_path = dir.path().join("store");
    let report = run(&opts(
        &db_path,
        &[format!("Person={people}"), format!("N={nodes}")],
        &[format!("E={edges}")],
    ))
    .unwrap();
    assert_eq!(report.nodes, 5);
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        count(&db, "MATCH (p:Person {name: 'Ann'}) RETURN p.age"),
        30
    );
    assert_eq!(
        count(&db, "MATCH (p:Person {name: 'Ann'}) RETURN size(p.tags)"),
        2
    );
    assert_eq!(
        count(&db, "MATCH (p:Person {name: 'Bo'}) RETURN count(p.age)"),
        0
    );
    assert_eq!(count(&db, "MATCH (:N)-[:E]->(:N) RETURN count(*)"), 2);
}

#[test]
fn bad_rows_fail_or_skip_with_file_and_line() {
    let dir = tempfile::tempdir().unwrap();
    let nodes = write(dir.path(), "n.csv", "id:ID(A)\n1\n1\n2\n");
    let rels = write(dir.path(), "r.csv", ":START_ID(A),:END_ID(A)\n1,2\n1,99\n");
    let db_path = dir.path().join("store");
    let err = run(&opts(&db_path, &[format!("A={nodes}")], &[])).unwrap_err();
    match &err {
        ImportError::Validation { location, message } => {
            assert_eq!(location.line, Some(3));
            assert!(message.contains("duplicate id") && message.contains("--on-error skip"));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
    assert!(!db_path.exists(), "a failed run leaves no store");

    let mut o = opts(&db_path, &[format!("A={nodes}")], &[format!("R={rels}")]);
    o.on_error = OnError::Skip;
    let report = run(&o).unwrap();
    assert_eq!(
        (report.nodes, report.relationships, report.rejected_total),
        (2, 1, 2)
    );
    assert_eq!(report.rejected[1].line, 3);
    assert!(report.rejected[1].reason.contains("no node with id 99"));
}

#[test]
fn an_existing_target_is_a_conflict_and_check_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let nodes = write(dir.path(), "n.csv", "id:ID(A)\n1\n");
    let db_path = dir.path().join("store");
    let mut o = opts(&db_path, &[format!("A={nodes}")], &[]);
    o.check = true;
    let report = run(&o).unwrap();
    assert!(report.check && report.nodes == 1 && !db_path.exists());
    assert_eq!(report.schema[0].columns[0].0, "id:ID(A)");
    o.check = false;
    run(&o).unwrap();
    let err = run(&o).unwrap_err();
    assert!(matches!(err, ImportError::Conflict(_)), "{err:?}");
}

#[test]
fn a_relationship_header_naming_an_undeclared_id_group_is_one_structural_error() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "A.csv", "id:ID(A)\n1\n2\n");
    let r = write(dir.path(), "R.csv", ":START_ID(A)|:END_ID(Typo)\n1|2\n");
    let db_path = dir.path().join("store");
    let err = run(&opts(&db_path, &[format!("A={a}")], &[format!("R={r}")])).unwrap_err();
    match err {
        ImportError::Validation { message, .. } => {
            assert!(
                message.contains("'Typo'") && message.contains("declared: A"),
                "{message}"
            );
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
    assert!(!db_path.exists(), "a failed import leaves no store");
}

fn write_parquet(path: &Path, columns: Vec<(&str, arrow_array::ArrayRef)>) {
    let batch = arrow_array::RecordBatch::try_from_iter(columns).unwrap();
    let file = fs::File::create(path).unwrap();
    let mut w = parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
}

fn parquet_fixture(dir: &Path) -> (String, String) {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use std::sync::Arc;
    let people = dir.join("people.parquet");
    write_parquet(
        &people,
        vec![
            (
                "id:ID(Person)",
                Arc::new(Int64Array::from(vec![1, 2, 3])) as ArrayRef,
            ),
            (
                "name",
                Arc::new(StringArray::from(vec!["ada", "bob", "cy"])) as ArrayRef,
            ),
            (
                "age:int",
                Arc::new(Int64Array::from(vec![36, 41, 29])) as ArrayRef,
            ),
        ],
    );
    let knows = dir.join("knows.parquet");
    write_parquet(
        &knows,
        vec![
            (
                ":START_ID(Person)",
                Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef,
            ),
            (
                ":END_ID(Person)",
                Arc::new(Int64Array::from(vec![2, 3])) as ArrayRef,
            ),
        ],
    );
    (
        people.to_string_lossy().into_owned(),
        knows.to_string_lossy().into_owned(),
    )
}

#[test]
fn parquet_files_import_with_typed_columns() {
    let dir = tempfile::tempdir().unwrap();
    let (people, knows) = parquet_fixture(dir.path());
    let db_path = dir.path().join("store");
    let report = run(&opts(
        &db_path,
        &[format!("Person={people}")],
        &[format!("KNOWS={knows}")],
    ))
    .unwrap();
    assert_eq!((report.nodes, report.relationships), (3, 2));
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        count(&db, "MATCH (p:Person {name: 'bob'}) RETURN p.age"),
        41
    );
    assert_eq!(
        count(&db, "MATCH (:Person)-[r:KNOWS]->(:Person) RETURN count(r)"),
        2
    );
}

/// Serve `body` once per connection on a loopback port; returns the base URL.
fn serve(files: Vec<(&'static str, Vec<u8>)>) -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { return };
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
            let hit = files.iter().find(|(p, _)| *p == path);
            let (status, body) = match hit {
                Some((_, b)) => ("200 OK", b.clone()),
                None => ("404 Not Found", Vec::new()),
            };
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = s.write_all(&body);
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn http_csv_and_parquet_stream_in_and_a_404_is_a_validation_error() {
    let dir = tempfile::tempdir().unwrap();
    let (people, knows) = parquet_fixture(dir.path());
    let base = serve(vec![
        (
            "/People.csv",
            b"id:ID(Person),name\n1,ada\n2,bob\n".to_vec(),
        ),
        ("/knows.parquet", fs::read(&knows).unwrap()),
        ("/people.parquet", fs::read(&people).unwrap()),
    ]);

    let csv_store = dir.path().join("csv-store");
    let report = run(&opts(
        &csv_store,
        &[format!("Person={base}/People.csv")],
        &[],
    ))
    .unwrap();
    assert_eq!(report.nodes, 2);

    let pq_store = dir.path().join("pq-store");
    let report = run(&opts(
        &pq_store,
        &[format!("Person={base}/people.parquet")],
        &[format!("KNOWS={base}/knows.parquet")],
    ))
    .unwrap();
    assert_eq!((report.nodes, report.relationships), (3, 2));

    let missing = dir.path().join("missing-store");
    let err = run(&opts(&missing, &[format!("Person={base}/nope.csv")], &[])).unwrap_err();
    match err {
        ImportError::Validation { message, .. } => {
            assert!(message.contains("HTTP 404"), "{message}")
        }
        other => panic!("expected a validation error, got {other:?}"),
    }
    assert!(!missing.exists());
}

#[test]
fn parquet_files_with_reordered_columns_are_refused() {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.parquet");
    let b = dir.path().join("b.parquet");
    write_parquet(
        &a,
        vec![
            ("id:ID(P)", Arc::new(Int64Array::from(vec![1])) as ArrayRef),
            ("name", Arc::new(StringArray::from(vec!["ada"])) as ArrayRef),
        ],
    );
    write_parquet(
        &b,
        vec![
            ("name", Arc::new(StringArray::from(vec!["bob"])) as ArrayRef),
            ("id:ID(P)", Arc::new(Int64Array::from(vec![2])) as ArrayRef),
        ],
    );
    let spec = format!("P={},{}", a.display(), b.display());
    let err = run(&opts(&dir.path().join("store"), &[spec], &[])).unwrap_err();
    assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
}

#[test]
fn a_parquet_column_whose_first_value_is_null_keeps_its_type() {
    use arrow_array::{ArrayRef, Int64Array};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("p.parquet");
    write_parquet(
        &p,
        vec![
            (
                "id:ID(P)",
                Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef,
            ),
            (
                "n",
                Arc::new(Int64Array::from(vec![None, Some(7)])) as ArrayRef,
            ),
        ],
    );
    let db_path = dir.path().join("store");
    run(&opts(&db_path, &[format!("P={}", p.display())], &[])).unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(count(&db, "MATCH (p:P {id: 2}) RETURN p.n"), 7);
}

#[test]
fn uppercase_booleans_infer_as_boolean() {
    let dir = tempfile::tempdir().unwrap();
    let f = write(dir.path(), "F.csv", "id:ID(F),ok\n1,TRUE\n2,FALSE\n");
    let db_path = dir.path().join("a");
    let report = run(&opts(&db_path, &[format!("F={f}")], &[])).unwrap();
    assert_eq!(report.schema[0].columns[1].1, "boolean");
}

#[test]
fn null_text_is_a_null_in_typed_and_untyped_columns() {
    let dir = tempfile::tempdir().unwrap();
    let f = write(
        dir.path(),
        "P.csv",
        "id:ID(P)|age:int|nick\n1|null|null\n2|7|bo\n",
    );
    let db_path = dir.path().join("store");
    let mut o = opts(&db_path, &[format!("P={f}")], &[]);
    o.null = Some("null".into());
    let report = run(&o).unwrap();
    assert_eq!(report.nodes, 2);
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        count(&db, "MATCH (p:P) WHERE p.age IS NULL RETURN count(p)"),
        1
    );
    assert_eq!(
        count(&db, "MATCH (p:P) WHERE p.nick IS NULL RETURN count(p)"),
        1
    );
    // without --null the literal is not a null: the :int column rejects it
    let err = run(&opts(&dir.path().join("s2"), &[format!("P={f}")], &[])).unwrap_err();
    assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
}

#[test]
fn a_missing_literal_path_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = run(&opts(
        &dir.path().join("store"),
        &[format!("P={}", dir.path().join("nope.csv").display())],
        &[],
    ))
    .unwrap_err();
    assert!(matches!(err, ImportError::Usage(_)), "{err:?}");
}

#[test]
fn a_type_column_in_a_node_file_is_refused_not_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let f = write(dir.path(), "N.csv", "id:ID(N),:TYPE\n1,KNOWS\n");
    let err = run(&opts(&dir.path().join("store"), &[format!("N={f}")], &[])).unwrap_err();
    assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
}

/// Plain Parquet columns (no header syntax) and a mapping that names, types
/// and selects them.
fn plain_parquet(dir: &Path) -> (String, String) {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use std::sync::Arc;
    let tags = dir.join("tags.parquet");
    write_parquet(
        &tags,
        vec![
            (
                "Id",
                Arc::new(Int64Array::from(vec![10, 20, 30])) as ArrayRef,
            ),
            (
                "TagName",
                Arc::new(StringArray::from(vec!["rust", "go", "zig"])) as ArrayRef,
            ),
            (
                "Count",
                Arc::new(Int64Array::from(vec![5, 4, 3])) as ArrayRef,
            ),
            (
                "Unused",
                Arc::new(Int64Array::from(vec![0, 0, 0])) as ArrayRef,
            ),
        ],
    );
    let links = dir.join("links.parquet");
    write_parquet(
        &links,
        vec![
            ("src", Arc::new(Int64Array::from(vec![10, 20])) as ArrayRef),
            ("dst", Arc::new(Int64Array::from(vec![20, 30])) as ArrayRef),
            (
                "since",
                Arc::new(Int64Array::from(vec![2001, 2002])) as ArrayRef,
            ),
        ],
    );
    (
        tags.to_string_lossy().into_owned(),
        links.to_string_lossy().into_owned(),
    )
}

fn text(db: &Database, q: &str) -> String {
    let mut c = db.connect().unwrap();
    match &c.query(q).unwrap().rows[0][0] {
        Value::String(s) => s.to_string(),
        other => panic!("not a string: {other:?}"),
    }
}

#[test]
fn a_mapping_file_and_an_inline_mapping_import_plain_parquet() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, links) = plain_parquet(dir.path());
    let header = write(
        dir.path(),
        "tags_header.csv",
        "tagId:ID(Tag),name,count:string\nId,TagName,Count\n",
    );
    let db_path = dir.path().join("store");
    let report = run(&opts(
        &db_path,
        &[format!("Tag={header},{tags}")],
        &[format!(
            "LINKS={{:START_ID(Tag)=src;:END_ID(Tag)=dst;since:int}},{links}"
        )],
    ))
    .unwrap();
    assert_eq!((report.nodes, report.relationships), (3, 2));
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(text(&db, "MATCH (t:Tag {tagId: 20}) RETURN t.name"), "go");
    // the header's type wins over the file's int column
    assert_eq!(text(&db, "MATCH (t:Tag {tagId: 10}) RETURN t.count"), "5");
    // columns the mapping omits are not imported
    assert_eq!(
        count(&db, "MATCH (t:Tag) WHERE t.Unused IS NULL RETURN count(t)"),
        3
    );
    assert_eq!(
        count(&db, "MATCH (:Tag)-[r:LINKS]->(:Tag) RETURN sum(r.since)"),
        4003
    );
}

#[test]
fn an_inline_mapping_reads_same_named_columns_and_types_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, _) = plain_parquet(dir.path());
    let db_path = dir.path().join("store");
    run(&opts(
        &db_path,
        &[format!("Tag={{tagId:ID(Tag)=Id;Count}},{tags}")],
        &[],
    ))
    .unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(count(&db, "MATCH (t:Tag {tagId: 30}) RETURN t.Count"), 3);
}

#[test]
fn a_mapping_naming_a_missing_column_or_meeting_csv_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, _) = plain_parquet(dir.path());
    let store = |n: &str| dir.path().join(n);
    let err = run(&opts(
        &store("a"),
        &[format!("Tag={{tagId:ID(Tag)=Nope}},{tags}")],
        &[],
    ))
    .unwrap_err();
    assert!(
        matches!(&err, ImportError::Validation { message, .. } if message.contains("'Nope'") && message.contains("TagName")),
        "{err:?}"
    );
    let csv = write(dir.path(), "t.csv", "id:ID(Tag)\n1\n");
    let err = run(&opts(
        &store("b"),
        &[format!("Tag={{tagId:ID(Tag)=id}},{csv}")],
        &[],
    ))
    .unwrap_err();
    assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
    let header = write(dir.path(), "h.csv", "tagId:ID(Tag)\nId\n");
    let err = run(&opts(
        &store("c"),
        &[format!("Tag={{tagId:ID(Tag)=Id}},{header},{tags}")],
        &[],
    ))
    .unwrap_err();
    assert!(matches!(err, ImportError::Usage(_)), "{err:?}");
    assert!(matches!(
        parse_group("Tag={a:ID(T)=x,f.parquet"),
        Err(ImportError::Usage(_))
    ));
    assert!(matches!(
        parse_group("Tag={:ID(T)},f.parquet"),
        Err(ImportError::Usage(_))
    ));
}

#[test]
fn a_quoted_inline_mapping_holds_spaces_separators_and_braces() {
    use arrow_array::{ArrayRef, Int64Array, StringArray};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("odd.parquet");
    write_parquet(
        &path,
        vec![
            ("the id", Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef),
            (
                "full name; \"nick\", {x}=y",
                Arc::new(StringArray::from(vec!["ada", "bob"])) as ArrayRef,
            ),
        ],
    );
    let spec = format!(
        "P={{\"id:ID(P)\"=\"the id\"; \"who\"=\"full name; \"\"nick\"\", {{x}}=y\"}},{}",
        path.display()
    );
    let db_path = dir.path().join("store");
    run(&opts(&db_path, &[spec], &[])).unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(text(&db, "MATCH (p:P {id: 2}) RETURN p.who"), "bob");
    assert!(matches!(
        parse_group("P={\"a:ID(P)=x},f.parquet"),
        Err(ImportError::Usage(_))
    ));
}

#[test]
fn a_mapped_parquet_object_behind_a_presigned_style_url_imports() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, _) = plain_parquet(dir.path());
    // the server matches the request target exactly, query string included
    let query = "?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Signature=ab%2Fc%3D%3D&X-Amz-Expires=60";
    let target: &'static str = Box::leak(format!("/tags.parquet{query}").into_boxed_str());
    let base = serve(vec![(target, fs::read(&tags).unwrap())]);
    let db_path = dir.path().join("store");
    let spec = format!("Tag={{tagId:ID(Tag)=Id; name=TagName}},{base}{target}");
    let report = run(&opts(&db_path, &[spec], &[])).unwrap();
    assert_eq!(report.nodes, 3);
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(text(&db, "MATCH (t:Tag {tagId: 30}) RETURN t.name"), "zig");
    // a tampered signature is a different target: the server answers 404
    let bad = format!("Tag={{tagId:ID(Tag)=Id}},{base}/tags.parquet?X-Amz-Signature=nope");
    let err = run(&opts(&dir.path().join("bad"), &[bad], &[])).unwrap_err();
    assert!(
        matches!(&err, ImportError::Validation { message, .. } if message.contains("HTTP 404")),
        "{err:?}"
    );
}

#[test]
fn a_malformed_mapping_file_is_refused_with_its_own_message() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, _) = plain_parquet(dir.path());
    let refused = |body: &str, want: &str| {
        let header = write(dir.path(), "m.csv", body);
        let store = dir.path().join(format!("s{}", body.len()));
        let err = run(&opts(&store, &[format!("Tag={header},{tags}")], &[])).unwrap_err();
        assert!(
            matches!(&err, ImportError::Validation { message, .. } if message.contains(want)),
            "{body:?}: {err:?}"
        );
        assert!(!store.exists(), "a refused mapping creates nothing");
    };
    refused("tagId:ID(Tag)\n", "two rows");
    refused("tagId:ID(Tag)\nId\nextra\n", "exactly two rows");
    refused(
        "tagId:ID(Tag),name\nId\n",
        "has 2 fields but its column row has 1",
    );
    refused("tagId:ID(Tag),name\nId,\n", "empty at field 2");
}

#[test]
fn parquet_timestamps_and_dates_import_as_temporal_values_or_strings() {
    use arrow_array::{
        ArrayRef, Date32Array, Int64Array, TimestampMicrosecondArray, TimestampMillisecondArray,
    };
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("posts.parquet");
    write_parquet(
        &path,
        vec![
            ("Id", Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef),
            (
                "Created",
                // 2020-01-02T03:04:05Z, one row null
                Arc::new(
                    TimestampMicrosecondArray::from(vec![Some(1_577_934_245_000_000), None])
                        .with_timezone("UTC"),
                ) as ArrayRef,
            ),
            (
                "Wall",
                Arc::new(TimestampMillisecondArray::from(vec![
                    Some(1_577_934_245_000),
                    Some(0),
                ])) as ArrayRef,
            ),
            (
                "Day",
                Arc::new(Date32Array::from(vec![Some(18_262), Some(0)])) as ArrayRef,
            ),
        ],
    );
    let file = path.to_string_lossy();
    let db_path = dir.path().join("store");
    run(&opts(
        &db_path,
        &[format!(
            "Post={{id:ID(Post)=Id; created=Created; wall=Wall; day=Day; text:string=Created}},{file}"
        )],
        &[],
    ))
    .unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        count(
            &db,
            "MATCH (p:Post {id: 1}) WHERE p.created = datetime('2020-01-02T03:04:05Z') \
             AND p.wall = localdatetime('2020-01-02T03:04:05') AND p.day = date('2020-01-01') \
             RETURN count(p)"
        ),
        1
    );
    // a timestamp read as text is its ISO form; a null stays absent
    assert_eq!(
        count(
            &db,
            "MATCH (p:Post {id: 1}) WHERE p.text STARTS WITH '2020-01-02T03:04:05' RETURN count(p)"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "MATCH (p:Post {id: 2}) WHERE p.created IS NULL RETURN count(p)"
        ),
        1
    );
}

#[test]
fn a_space_after_a_comma_in_a_file_list_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let (tags, _) = plain_parquet(dir.path());
    let db_path = dir.path().join("store");
    run(&opts(
        &db_path,
        &[format!("Tag = {{tagId:ID(Tag)=Id; Count}},   {tags} , ")],
        &[],
    ))
    .unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(count(&db, "MATCH (t:Tag) RETURN count(t)"), 3);
}

#[test]
fn csv_temporal_columns_keep_their_offset_and_refuse_unstorable_forms() {
    let dir = tempfile::tempdir().unwrap();
    let f = write(
        dir.path(),
        "e.csv",
        "id:ID(E),at:datetime,day:date,local:localdatetime\n\
         1,2020-01-02T03:04:05+02:00,2020-01-02,2020-01-02T03:04:05\n\
         2,2020-01-02T03:04:05Z,2021-05-06,\n",
    );
    let db_path = dir.path().join("store");
    run(&opts(&db_path, &[format!("E={f}")], &[])).unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        count(
            &db,
            "MATCH (e:E {id: 1}) WHERE e.at = datetime('2020-01-02T03:04:05+02:00') \
             AND e.at.offset = '+02:00' AND e.day = date('2020-01-02') RETURN count(e)"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "MATCH (e:E {id: 2}) WHERE e.at = datetime('2020-01-02T03:04:05Z') \
             AND e.local IS NULL RETURN count(e)"
        ),
        1
    );
    for (n, bad) in [
        ("zone", "2020-01-02T03:04:05[Europe/Berlin]"),
        ("far", "+999999999-01-01T00:00:00Z"),
    ] {
        let f = write(
            dir.path(),
            &format!("{n}.csv"),
            &format!("id:ID(Z),at:datetime\n1,{bad}\n"),
        );
        let err = run(&opts(&dir.path().join(n), &[format!("Z={f}")], &[])).unwrap_err();
        assert!(
            matches!(&err, ImportError::Validation { message, .. } if message.contains("not importable")),
            "{n}: {err:?}"
        );
    }
}

#[test]
fn a_mapping_must_be_followed_by_a_comma() {
    let err = parse_group("P={id:ID(P)=id}file.parquet").unwrap_err();
    assert!(
        matches!(&err, ImportError::Usage(m) if m.contains("expected ','")),
        "{err:?}"
    );
}

#[test]
fn a_later_csv_file_with_a_different_header_is_refused_not_read_as_data() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "a.csv", "id:ID(P),name\n1,ann\n");
    let b = write(dir.path(), "b.csv", "id:ID(P),nick\n2,bo\n");
    let err = run(&opts(
        &dir.path().join("store"),
        &[format!("P={a},{b}")],
        &[],
    ))
    .unwrap_err();
    assert!(
        matches!(&err, ImportError::Validation { message, .. } if message.contains("differs from the group's")),
        "{err:?}"
    );
}

fn vector_dims(db: &Database, q: &str) -> i64 {
    count(db, q)
}

#[test]
fn csv_vector_columns_import_as_vector_values_of_the_declared_type() {
    let dir = tempfile::tempdir().unwrap();
    let f = write(
        dir.path(),
        "v.csv",
        "id:ID(V),\"emb:vector{coordinateType:float,dimensions:3}\",\"small:vector{coordinateType:byte,dimensions:2}\"\n\
         1,0.5;0.25;1.0,1;-2\n\
         2,,3;4\n",
    );
    let db_path = dir.path().join("store");
    run(&opts(&db_path, &[format!("V={f}")], &[])).unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        vector_dims(
            &db,
            "MATCH (v:V {id: 1}) RETURN vector_dimension_count(v.emb)"
        ),
        3
    );
    assert_eq!(
        vector_dims(
            &db,
            "MATCH (v:V {id: 2}) RETURN vector_dimension_count(v.small)"
        ),
        2
    );
    // a null cell is an absent property
    assert_eq!(
        count(
            &db,
            "MATCH (v:V {id: 2}) WHERE v.emb IS NULL RETURN count(v)"
        ),
        1
    );
    // the coordinate type is the declared one
    assert_eq!(
        count(
            &db,
            "MATCH (v:V {id: 1}) WHERE valueType(v.emb) STARTS WITH 'VECTOR<FLOAT32' RETURN count(v)"
        ),
        1
    );
}

#[test]
fn a_vector_of_the_wrong_length_or_out_of_range_is_a_rejected_row() {
    let dir = tempfile::tempdir().unwrap();
    for (n, header, row, needle) in [
        (
            "len",
            "emb:vector{coordinateType:float,dimensions:3}",
            "1;2",
            "declares 3",
        ),
        (
            "range",
            "emb:vector{coordinateType:byte,dimensions:2}",
            "1;300",
            "outside",
        ),
        (
            "text",
            "emb:vector{coordinateType:float,dimensions:2}",
            "1;x",
            "not a number",
        ),
    ] {
        let f = write(
            dir.path(),
            &format!("{n}.csv"),
            &format!("id:ID(V),\"{header}\"\n1,{row}\n"),
        );
        let err = run(&opts(&dir.path().join(n), &[format!("V={f}")], &[])).unwrap_err();
        assert!(
            matches!(&err, ImportError::Validation { message, .. } if message.contains(needle)),
            "{n}: {err:?}"
        );
    }
}

#[test]
fn a_malformed_vector_header_names_its_fix() {
    let dir = tempfile::tempdir().unwrap();
    for (n, header, needle) in [
        (
            "dim",
            "emb:vector{coordinateType:float,dimensions:5000}",
            "dimensions must be",
        ),
        ("key", "emb:vector{dimensions:3}", "both keys"),
        (
            "kind",
            "emb:vector{coordinateType:half,dimensions:3}",
            "not a vector coordinate type",
        ),
    ] {
        let f = write(
            dir.path(),
            &format!("{n}.csv"),
            &format!("id:ID(V),\"{header}\"\n1,1;2;3\n"),
        );
        let err = run(&opts(&dir.path().join(n), &[format!("V={f}")], &[])).unwrap_err();
        assert!(
            matches!(&err, ImportError::Validation { message, .. } if message.contains(needle)),
            "{n}: {err:?}"
        );
    }
}

#[test]
fn parquet_list_columns_import_as_vectors_when_declared() {
    use arrow_array::builder::{FixedSizeListBuilder, Float32Builder, Float64Builder, ListBuilder};
    use arrow_array::{ArrayRef, Int64Array};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let mut list = ListBuilder::new(Float64Builder::new());
    list.values().append_slice(&[0.5, 0.25]);
    list.append(true);
    list.append(false);
    let mut fixed = FixedSizeListBuilder::new(Float32Builder::new(), 2);
    fixed.values().append_slice(&[1.0, 2.0]);
    fixed.append(true);
    fixed.values().append_slice(&[3.0, 4.0]);
    fixed.append(true);
    let path = dir.path().join("e.parquet");
    write_parquet(
        &path,
        vec![
            ("Id", Arc::new(Int64Array::from(vec![1, 2])) as ArrayRef),
            ("Emb", Arc::new(list.finish()) as ArrayRef),
            ("Fix", Arc::new(fixed.finish()) as ArrayRef),
        ],
    );
    let file = path.to_string_lossy();
    let db_path = dir.path().join("store");
    run(&opts(
        &db_path,
        &[format!(
            "E={{id:ID(E)=Id; \"emb:vector{{coordinateType:double,dimensions:2}}\"=Emb; \"fix:vector{{coordinateType:float,dimensions:2}}\"=Fix}},{file}"
        )],
        &[],
    ))
    .unwrap();
    let db = Database::open(db_path.to_str().unwrap()).unwrap();
    assert_eq!(
        vector_dims(
            &db,
            "MATCH (e:E {id: 1}) RETURN vector_dimension_count(e.emb)"
        ),
        2
    );
    assert_eq!(
        count(
            &db,
            "MATCH (e:E {id: 2}) WHERE e.emb IS NULL RETURN count(e)"
        ),
        1
    );
    assert_eq!(
        vector_dims(
            &db,
            "MATCH (e:E {id: 2}) RETURN vector_dimension_count(e.fix)"
        ),
        2
    );
    // an undeclared list column is refused, naming the fix
    let err = run(&opts(
        &dir.path().join("store2"),
        &[format!("E={{id:ID(E)=Id; Emb}},{file}")],
        &[],
    ))
    .unwrap_err();
    assert!(
        matches!(&err, ImportError::Validation { message, .. } if message.contains("declared as vector")),
        "{err:?}"
    );
}
