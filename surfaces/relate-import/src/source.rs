//! Input files: local paths (with `*`/`?` globs in the file name), `http(s)`
//! URLs streamed from the response body, CSV and Parquet row readers behind
//! one [`RowReader`]. The format comes from the extension (Parquet) or the
//! `PAR1` magic of a local file, never a flag.

use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use arrow_array::cast::AsArray;
use arrow_array::temporal_conversions::{as_date, as_datetime};
use arrow_array::types::{Date32Type, Date64Type, UInt64Type};
use arrow_array::types::{
    Float32Type, Float64Type, Int16Type, Int32Type, Int64Type, Int8Type, UInt16Type, UInt32Type,
    UInt8Type,
};
use arrow_array::{Array, RecordBatch};
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use relate_core::temporal::Temporal;

use crate::csv::{CsvError, CsvReader};
use crate::error::{ImportError, Location, Result};
use crate::header::Cell;

pub struct Row {
    pub line: u64,
    pub cells: Vec<Cell>,
}

pub struct Input {
    pub name: String,
    reader: RowReader,
    /// A CSV cell equal to this text is a null (`--null`).
    null: Option<String>,
}

enum RowReader {
    Csv(CsvReader<Box<dyn BufRead + Send>>),
    Parquet(ParquetRows),
}

struct ParquetRows {
    /// The file's own column names.
    columns: Vec<String>,
    /// The names rows are presented under (`columns`, or a mapping's header).
    out: Vec<String>,
    /// Which file column feeds each output cell.
    picks: Vec<usize>,
    reader: ParquetRecordBatchReader,
    batch: Option<RecordBatch>,
    next: usize,
    row_number: u64,
    /// Keeps a spooled remote file alive while it is read.
    _spool: Option<tempfile::NamedTempFile>,
}

/// The scheme test is case-insensitive (`HTTPS://` is https).
fn scheme_is(spec: &str, scheme: &str) -> bool {
    spec.get(..scheme.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
}

fn is_https(spec: &str) -> bool {
    scheme_is(spec, "https://")
}

/// A remote Parquet object is spooled to a temporary file before it is
/// read; past this many bytes the download is refused.
const MAX_REMOTE_PARQUET_BYTES: u64 = 64 << 30;

/// Copy a remote body to `tmp`, refusing more than `cap` bytes.
fn spool_remote(
    body: &mut dyn Read,
    tmp: &mut impl std::io::Write,
    spec: &str,
    cap: u64,
) -> Result<()> {
    let copied = std::io::copy(&mut body.take(cap + 1), tmp)
        .map_err(|e| ImportError::Fatal(format!("{spec}: download failed: {e}")))?;
    if copied > cap {
        return Err(ImportError::Validation {
            location: locate(spec),
            message: format!(
                "the remote Parquet file is larger than {cap} bytes; download it and import the local file"
            ),
        });
    }
    Ok(())
}

pub fn is_url(spec: &str) -> bool {
    scheme_is(spec, "http://") || is_https(spec)
}

/// Expand one `--nodes`/`--relationships` file spec: a URL stays one input;
/// a path with `*` or `?` in its file name expands to its sorted matches.
pub fn expand(spec: &str) -> Result<Vec<String>> {
    if is_url(spec) || !spec.contains(['*', '?']) {
        return Ok(vec![spec.to_string()]);
    }
    let path = Path::new(spec);
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let pattern = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ImportError::Usage(format!("'{spec}' has no file-name pattern")))?;
    let mut hits: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| ImportError::Usage(format!("cannot list '{}': {e}", dir.display())))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| ImportError::Usage(format!("cannot list '{}': {e}", dir.display())))?
        .into_iter()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| glob_match(pattern.as_bytes(), n.as_bytes()))
        })
        .collect();
    hits.sort();
    if hits.is_empty() {
        return Err(ImportError::Usage(format!("'{spec}' matches no file")));
    }
    Ok(hits
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect())
}

fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    match (pat.first(), text.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            glob_match(&pat[1..], text) || (!text.is_empty() && glob_match(pat, &text[1..]))
        }
        (Some(b'?'), Some(_)) => glob_match(&pat[1..], &text[1..]),
        (Some(p), Some(t)) if p == t => glob_match(&pat[1..], &text[1..]),
        _ => false,
    }
}

pub fn is_parquet_name(spec: &str) -> bool {
    let end = spec.split(['?', '#']).next().unwrap_or(spec);
    end.to_ascii_lowercase().ends_with(".parquet")
}

fn fetch(url: &str) -> Result<Box<dyn Read + Send>> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_recv_response(Some(Duration::from_secs(60)))
            // An https URL stays https: a redirect to plaintext is refused.
            .https_only(is_https(url))
            .http_status_as_error(false)
            .build(),
    );
    let response = agent
        .get(url)
        .call()
        .map_err(|e| ImportError::Fatal(format!("{url}: request failed: {e}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(ImportError::Validation {
            location: Location {
                file: url.to_string(),
                ..Location::default()
            },
            message: format!(
                "HTTP {}; check the URL is reachable and public",
                status.as_u16()
            ),
        });
    }
    Ok(Box::new(response.into_body().into_reader()))
}

fn locate(name: &str) -> Location {
    Location {
        file: name.to_string(),
        ..Location::default()
    }
}

/// A name-mapping header (neo4j-admin's Parquet extension): two CSV rows, the
/// column vocabulary of an import header, then the Parquet column each reads.
#[derive(Debug, Clone)]
pub struct Mapping {
    pub header: Vec<String>,
    pub source: Vec<String>,
}

/// Is this file list `MAPPING.csv` followed only by Parquet files?
pub fn leads_with_mapping(files: &[String]) -> bool {
    files.len() > 1 && !is_parquet_name(&files[0]) && files[1..].iter().all(|f| is_parquet_name(f))
}

/// Split `text` at `sep` outside double quotes (a `""` inside quotes is a
/// literal quote and toggles twice, so it needs no special case).
fn split_top(text: &str, sep: char) -> Vec<&str> {
    let (mut parts, mut start, mut quoted) = (Vec::new(), 0, false);
    for (i, c) in text.char_indices() {
        if c == '"' {
            quoted = !quoted;
        } else if c == sep && !quoted {
            parts.push(&text[start..i]);
            start = i + c.len_utf8();
        }
    }
    parts.push(&text[start..]);
    parts
}

/// One name, bare or `"quoted"` (`""` = a literal quote).
fn unquote(raw: &str) -> std::result::Result<String, String> {
    let raw = raw.trim();
    match raw.strip_prefix('"') {
        Some(rest) => rest
            .strip_suffix('"')
            .map(|inner| inner.replace("\"\"", "\""))
            .ok_or_else(|| format!("'{raw}' has an unclosed quote")),
        None if raw.contains('"') => Err(format!("'{raw}': quote the whole name")),
        None => Ok(raw.to_string()),
    }
}

/// If `files` opens with an inline mapping `{entry;entry;...}`, parse it and
/// return it with the rest of the spec. An entry is `header=SOURCE`; a bare
/// `header` reads the Parquet column of the same property name. Either side
/// may be `"double-quoted"` to hold spaces, `;`, `,`, `=` or `}`.
pub fn split_inline_mapping(files: &str) -> std::result::Result<Option<(Mapping, &str)>, String> {
    let Some(body) = files.strip_prefix('{') else {
        return Ok(None);
    };
    let parts = split_top(body, '}');
    if parts.len() < 2 {
        return Err("the mapping is missing its closing '}' (or a quote is unclosed)".into());
    }
    let close = parts[0].len();

    let (mut header, mut source) = (Vec::new(), Vec::new());
    for entry in split_top(&body[..close], ';')
        .into_iter()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        let sides = split_top(entry, '=');
        if sides.len() > 2 {
            return Err(format!(
                "'{entry}' has more than one '='; quote a name that contains one"
            ));
        }
        let field = unquote(sides[0])?;
        let column = crate::header::parse_column(&field)?;
        let from = match sides.get(1).map(|s| unquote(s)).transpose()? {
            Some(from) if !from.is_empty() => from,
            _ if !column.name.is_empty() => column.name,
            _ => {
                return Err(format!(
                    "'{entry}' has no property name to read the Parquet column from; write '{entry}=COLUMN'"
                ))
            }
        };
        header.push(field);
        source.push(from);
    }
    if header.is_empty() {
        return Err("the inline mapping names no column".into());
    }
    let rest = body[close + 1..].trim_start();
    let files = match rest.strip_prefix(',') {
        Some(files) => files,
        None if rest.is_empty() => rest,
        None => {
            return Err(format!(
                "expected ',' after the mapping's '}}', found '{rest}'"
            ))
        }
    };
    Ok(Some((Mapping { header, source }, files)))
}

pub fn read_mapping(path: &str, null: Option<&str>) -> Result<Mapping> {
    let bad = |message: &str| ImportError::Validation {
        location: locate(path),
        message: message.into(),
    };
    let mut input = open(path, null)?;
    let mut row = || -> Result<Option<Vec<String>>> {
        let Some(row) = input.next_row()? else {
            return Ok(None);
        };
        row.cells
            .into_iter()
            .map(|c| match c {
                Cell::Str(s) => Ok(s.trim().to_string()),
                Cell::Null => Ok(String::new()),
                _ => Err(bad("a mapping file holds text only")),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some)
    };
    let (Some(header), Some(source)) = (row()?, row()?) else {
        return Err(bad(
            "a mapping file has two rows: the header (e.g. id:ID(Tag),name) and the Parquet column each reads",
        ));
    };
    if row()?.is_some() {
        return Err(bad("a mapping file has exactly two rows; found a third"));
    }
    if header.len() != source.len() {
        return Err(bad(&format!(
            "the mapping's header row has {} fields but its column row has {}",
            header.len(),
            source.len()
        )));
    }
    if let Some(i) = source.iter().position(String::is_empty) {
        return Err(bad(&format!(
            "the mapping's column row is empty at field {}; name the Parquet column",
            i + 1
        )));
    }
    Ok(Mapping { header, source })
}

/// Open one concrete input (no glob).
pub fn open(spec: &str, null: Option<&str>) -> Result<Input> {
    let io = |e: std::io::Error| {
        if e.kind() == std::io::ErrorKind::NotFound {
            // a path that does not exist is a mistake in the arguments
            ImportError::Usage(format!("'{spec}' does not exist"))
        } else {
            ImportError::Validation {
                location: locate(spec),
                message: format!("cannot read: {e}"),
            }
        }
    };
    let url = is_url(spec);
    let raw: Box<dyn Read + Send> = if url {
        fetch(spec)?
    } else {
        Box::new(File::open(spec).map_err(io)?)
    };
    let mut buffered = BufReader::with_capacity(1 << 20, raw);
    // One detection rule for paths and URLs: the name, or the PAR1 magic.
    let parquet = is_parquet_name(spec) || buffered.fill_buf().map_err(io)?.starts_with(b"PAR1");
    let reader = if parquet {
        let (file, spool) = if url {
            let mut tmp = tempfile::NamedTempFile::new().map_err(ImportError::fatal)?;
            spool_remote(&mut buffered, &mut tmp, spec, MAX_REMOTE_PARQUET_BYTES)?;
            (tmp.reopen().map_err(ImportError::fatal)?, Some(tmp))
        } else {
            (File::open(spec).map_err(io)?, None)
        };
        RowReader::Parquet(parquet_rows(spec, file, spool)?)
    } else {
        let buffered: Box<dyn BufRead + Send> = Box::new(buffered);
        RowReader::Csv(CsvReader::new(buffered).map_err(io)?)
    };
    Ok(Input {
        name: spec.to_string(),
        reader,
        null: null.map(String::from),
    })
}

fn parquet_rows(
    spec: &str,
    file: File,
    spool: Option<tempfile::NamedTempFile>,
) -> Result<ParquetRows> {
    let bad = |e: parquet::errors::ParquetError| ImportError::Validation {
        location: locate(spec),
        message: format!("not a readable Parquet file: {e}"),
    };
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(bad)?;
    let columns: Vec<String> = builder
        .schema()
        .fields()
        .iter()
        .map(|f| f.name().clone())
        .collect();
    let reader = builder.with_batch_size(8192).build().map_err(bad)?;
    Ok(ParquetRows {
        picks: (0..columns.len()).collect(),
        out: columns.clone(),
        columns,
        reader,
        batch: None,
        next: 0,
        row_number: 0,
        _spool: spool,
    })
}

impl Input {
    /// Parquet inputs know their column names; CSV learns them from row 1.
    pub fn parquet_columns(&self) -> Option<&[String]> {
        match &self.reader {
            RowReader::Parquet(p) => Some(&p.out),
            RowReader::Csv(_) => None,
        }
    }

    /// Present a Parquet file under a mapping's header: only the named
    /// source columns are read (in header order), the rest are ignored.
    pub fn apply_mapping(&mut self, mapping: &Mapping) -> Result<()> {
        let at = |message: String| ImportError::Validation {
            location: locate(&self.name),
            message,
        };
        let RowReader::Parquet(p) = &mut self.reader else {
            return Err(at(
                "a mapping file applies to Parquet files only; this file is CSV".into(),
            ));
        };
        let picks = mapping
            .source
            .iter()
            .map(|name| {
                p.columns.iter().position(|c| c == name).ok_or_else(|| {
                    at(format!(
                        "the mapping names column '{name}', which the file lacks (columns: {})",
                        p.columns.join(", ")
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        p.picks = picks;
        p.out = mapping.header.clone();
        Ok(())
    }

    pub fn next_row(&mut self) -> Result<Option<Row>> {
        let name = &self.name;
        let null = self.null.as_deref();
        match &mut self.reader {
            RowReader::Csv(r) => match r.next_record() {
                Ok(Some(rec)) => Ok(Some(Row {
                    line: rec.line,
                    cells: rec
                        .fields
                        .into_iter()
                        .map(|f| {
                            if null == Some(f.as_str()) {
                                Cell::Null
                            } else {
                                Cell::Str(f)
                            }
                        })
                        .collect(),
                })),
                Ok(None) => Ok(None),
                Err(CsvError::Io(e)) => {
                    Err(ImportError::Fatal(format!("{name}: read failed: {e}")))
                }
                Err(CsvError::Malformed { line, reason }) => Err(ImportError::Validation {
                    location: Location {
                        file: name.clone(),
                        line: Some(line),
                        column: None,
                    },
                    message: format!("{reason}; fix the quoting"),
                }),
            },
            RowReader::Parquet(p) => p.next_row(name),
        }
    }
}

impl ParquetRows {
    fn next_row(&mut self, name: &str) -> Result<Option<Row>> {
        loop {
            if let Some(batch) = &self.batch {
                if self.next < batch.num_rows() {
                    let row = self.next;
                    self.next += 1;
                    self.row_number += 1;
                    let cells = self
                        .picks
                        .iter()
                        .map(|&c| cell_at(batch.column(c).as_ref(), row, &self.columns[c], name))
                        .collect::<Result<Vec<_>>>()?;
                    return Ok(Some(Row {
                        line: self.row_number,
                        cells,
                    }));
                }
            }
            match self.reader.next() {
                None => return Ok(None),
                Some(Err(e)) => {
                    return Err(ImportError::Fatal(format!(
                        "{name}: Parquet read failed: {e}"
                    )))
                }
                Some(Ok(batch)) => {
                    self.batch = Some(batch);
                    self.next = 0;
                }
            }
        }
    }
}

fn out_of_range(file: &str, column: &str, what: &str) -> ImportError {
    ImportError::Validation {
        location: Location {
            file: file.into(),
            line: None,
            column: Some(column.into()),
        },
        message: format!("the {what} is outside the supported calendar range"),
    }
}

fn cell_at(array: &dyn Array, row: usize, column: &str, file: &str) -> Result<Cell> {
    use arrow_schema::DataType::*;
    if array.is_null(row) {
        return Ok(Cell::Null);
    }
    Ok(match array.data_type() {
        Int8 => Cell::Int(array.as_primitive::<Int8Type>().value(row).into()),
        Int16 => Cell::Int(array.as_primitive::<Int16Type>().value(row).into()),
        Int32 => Cell::Int(array.as_primitive::<Int32Type>().value(row).into()),
        Int64 => Cell::Int(array.as_primitive::<Int64Type>().value(row)),
        UInt8 => Cell::Int(array.as_primitive::<UInt8Type>().value(row).into()),
        UInt16 => Cell::Int(array.as_primitive::<UInt16Type>().value(row).into()),
        UInt32 => Cell::Int(array.as_primitive::<UInt32Type>().value(row).into()),
        UInt64 => {
            let v = array.as_primitive::<UInt64Type>().value(row);
            Cell::Int(i64::try_from(v).map_err(|_| ImportError::Validation {
                location: Location {
                    file: file.into(),
                    line: None,
                    column: Some(column.into()),
                },
                message: format!("{v} does not fit a 64-bit signed integer"),
            })?)
        }
        Float32 => Cell::Float(array.as_primitive::<Float32Type>().value(row).into()),
        Float64 => Cell::Float(array.as_primitive::<Float64Type>().value(row)),
        Boolean => Cell::Bool(array.as_boolean().value(row)),
        Utf8 => Cell::Str(array.as_string::<i32>().value(row).to_string()),
        LargeUtf8 => Cell::Str(array.as_string::<i64>().value(row).to_string()),
        List(_) | LargeList(_) | FixedSizeList(..) => {
            let inner = match array.data_type() {
                List(_) => array.as_list::<i32>().value(row),
                LargeList(_) => array.as_list::<i64>().value(row),
                _ => array.as_fixed_size_list().value(row),
            };
            let mut items = Vec::with_capacity(inner.len());
            for i in 0..inner.len() {
                items.push(cell_at(&*inner, i, column, file)?);
            }
            // a null element is not a coordinate: the cell stays a list of
            // `Null`s and the vector coercion names it
            Cell::List(items)
        }
        Timestamp(unit, zone) => {
            use arrow_array::types::{
                TimestampMicrosecondType as Us, TimestampMillisecondType as Ms,
                TimestampNanosecondType as Ns, TimestampSecondType as S,
            };
            use arrow_schema::TimeUnit;
            let naive = match unit {
                TimeUnit::Second => as_datetime::<S>(array.as_primitive::<S>().value(row)),
                TimeUnit::Millisecond => as_datetime::<Ms>(array.as_primitive::<Ms>().value(row)),
                TimeUnit::Microsecond => as_datetime::<Us>(array.as_primitive::<Us>().value(row)),
                TimeUnit::Nanosecond => as_datetime::<Ns>(array.as_primitive::<Ns>().value(row)),
            }
            .ok_or_else(|| out_of_range(file, column, "timestamp"))?;
            // a zoned column is an instant (UTC); a zone-less one is a wall clock
            Cell::Temporal(if zone.is_some() {
                Temporal::DateTime {
                    utc: naive,
                    offset: 0,
                    zone: None,
                }
            } else {
                Temporal::LocalDateTime(naive)
            })
        }
        Date32 => Cell::Temporal(Temporal::Date(
            as_date::<Date32Type>(array.as_primitive::<Date32Type>().value(row).into())
                .ok_or_else(|| out_of_range(file, column, "date"))?,
        )),
        Date64 => Cell::Temporal(Temporal::Date(
            as_date::<Date64Type>(array.as_primitive::<Date64Type>().value(row))
                .ok_or_else(|| out_of_range(file, column, "date"))?,
        )),
        other => {
            return Err(ImportError::Validation {
                location: Location {
                    file: file.into(),
                    line: None,
                    column: Some(column.into()),
                },
                message: format!(
                "column type {other} is not importable; cast it to int, float, boolean, string, date or timestamp"
            ),
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_recognized_whatever_the_scheme_case_and_the_spool_is_capped() {
        assert!(is_url("HTTPS://h/x.csv") && is_url("Http://h/x.csv") && !is_url("htt"));
        assert!(is_https("HTTPS://h/x") && !is_https("http://h/x"));
        let mut sink = Vec::new();
        spool_remote(&mut &b"0123456789"[..], &mut sink, "u", 10).unwrap();
        let err = spool_remote(&mut &b"0123456789a"[..], &mut sink, "u", 10).unwrap_err();
        assert!(matches!(err, ImportError::Validation { .. }), "{err:?}");
    }

    #[test]
    fn glob_expands_sorted_and_urls_pass_through() {
        let dir = tempfile::tempdir().unwrap();
        for n in ["b1.csv", "a1.csv", "a2.txt"] {
            std::fs::write(dir.path().join(n), "x").unwrap();
        }
        let spec = format!("{}/*.csv", dir.path().display());
        let hits = expand(&spec).unwrap();
        assert!(hits[0].ends_with("a1.csv") && hits[1].ends_with("b1.csv") && hits.len() == 2);
        assert!(expand(&format!("{}/*.nope", dir.path().display())).is_err());
        assert_eq!(expand("https://h/x*.csv").unwrap(), ["https://h/x*.csv"]);
    }
}
