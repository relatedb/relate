//! CSV text parsing: RFC 4180 record and field splitting and the `LOAD CSV`
//! row-value construction. Pure functions over text — no filesystem or
//! policy concerns (those live in [`super::policy`]).

use relate_core::{Error, Result, Value};

/// The one RFC 4180 quote-state rule (issue #91) shared by
/// [`RecordCursor::next_range`] and [`split_csv_line`], so the rule lives
/// once:
/// a `"` opens a quoted field only at a field start; inside quotes `""` is
/// one literal `"` and a lone `"` closes the field; every other character —
/// delimiter and newline included — is field data. After the closing `"`
/// only the delimiter (or a record break) may follow: any other character
/// is [`QuoteEvent::AfterClose`], which Neo4j refuses.
#[derive(Default)]
struct QuoteScan {
    state: FieldState,
    field_quoted: bool,
}

/// Where the scan is inside the current field.
#[derive(Default)]
enum FieldState {
    #[default]
    Start,
    Unquoted,
    Quoted,
    AfterClose,
}

/// What one input character means under the [`QuoteScan`] rule.
enum QuoteEvent {
    /// `c` is field data. Inside quotes that includes delimiters and
    /// newlines; outside quotes it includes a stray `"` that cannot open a
    /// field. Callers distinguish a record-breaking newline from quoted
    /// data by tracking the `EnterQuotes`/`ExitQuotes` events.
    Data(char),
    /// `c` opened a quoted field.
    EnterQuotes,
    /// `c` closed a quoted field.
    ExitQuotes,
    /// `c` starts a `""` escape inside quotes: one literal `"`; the caller
    /// consumes the second `"`.
    EscapedQuote,
    /// `c` is the field delimiter outside quotes: the field ends here.
    FieldEnd,
    /// `c` follows a quoted field's closing `"` and is not the delimiter.
    /// [`scan_record`] refuses it; [`split_csv_line`] keeps it as data.
    AfterClose(char),
}

impl QuoteScan {
    /// Classify `c` and advance the quote state. `next_is_quote` peeks the
    /// following character so a `""` escape is recognized without consuming
    /// it; `delim` is the field terminator.
    fn advance(&mut self, c: char, next_is_quote: bool, delim: char) -> QuoteEvent {
        match (&self.state, c) {
            (FieldState::Quoted, '"') if next_is_quote => QuoteEvent::EscapedQuote,
            (FieldState::Quoted, '"') => {
                self.state = FieldState::AfterClose;
                QuoteEvent::ExitQuotes
            }
            (FieldState::Quoted, _) => QuoteEvent::Data(c),
            (FieldState::Start, '"') => {
                self.state = FieldState::Quoted;
                self.field_quoted = true;
                QuoteEvent::EnterQuotes
            }
            (_, _) if c == delim => {
                self.state = FieldState::Start;
                QuoteEvent::FieldEnd
            }
            (FieldState::AfterClose, _) => QuoteEvent::AfterClose(c),
            (FieldState::Start | FieldState::Unquoted, _) => {
                self.state = FieldState::Unquoted;
                QuoteEvent::Data(c)
            }
        }
    }

    /// Whether the field just ended opened with a quote, resetting the
    /// flag for the next field.
    fn take_field_quoted(&mut self) -> bool {
        std::mem::take(&mut self.field_quoted)
    }
}

/// The record-breaking cursor — this module's one record policy, in its
/// streaming form: one record at a time, so a consumer (the `LOAD CSV`
/// feed, ADR-0555) walks a source's records without ever holding them.
/// The cursor owns its text — an `Arc<str>` from the reader's memo — and
/// one cursor spans one source; the feed drops both when the source is
/// spent.
pub(crate) struct RecordCursor<S> {
    text: S,
    pos: usize,
}

impl<S: AsRef<str>> RecordCursor<S> {
    pub(crate) fn new(text: S) -> Self {
        Self { text, pos: 0 }
    }

    /// The next physical record, or `None` once the text is spent. The
    /// record is a slice of the cursor's own text — the consumer copies
    /// only what it keeps, so a record is never cloned on the way out
    /// (the cursor holds the text for the whole source). A quoted field
    /// still open when the text ends is an error ([`missing_end_quote`]):
    /// the record that would have swallowed the rest of the source is
    /// refused, never returned.
    pub(crate) fn next_record(&mut self, delim: char) -> Result<Option<&str>> {
        let text = self.text.as_ref();
        let Some((start, end, next)) = Self::next_range(text, self.pos, delim)? else {
            return Ok(None);
        };
        self.pos = next;
        Ok(Some(&text[start..end]))
    }

    /// How many records remain from the cursor's position whose text
    /// `keep` admits — the materializing feed's charge fact (ADR-0463),
    /// counted without materializing any of them. `keep` is the
    /// consumer's own "this record yields a row" policy, so the count
    /// bills exactly what the walk will build. A source whose last quoted
    /// field never closes fails the count with the walk's own error.
    pub(crate) fn remaining_records(
        &self,
        delim: char,
        keep: impl Fn(&str) -> bool,
    ) -> Result<usize> {
        let text = self.text.as_ref();
        let mut count = 0;
        let mut pos = self.pos;
        while let Some((start, end, next)) = Self::next_range(text, pos, delim)? {
            if keep(&text[start..end]) {
                count += 1;
            }
            pos = next;
        }
        Ok(count)
    }

    /// The next record's `(start, end, next_pos)` byte range from `pos` —
    /// the one scan [`Self::next_record`] and [`Self::remaining_records`]
    /// both drive, so the record-breaking policy lives once. A record ends
    /// at a `\r\n`, a `\n` or a lone `\r` outside quotes, each one break.
    /// A `\n` field terminator would make every line break a field end,
    /// collapsing the whole text into one record, so the terminator never
    /// doubles as the record break: [`scan_record`] still ends a record at
    /// the line's end and each record's cells then split on the terminator
    /// (the one-row-per-line, single-cell behavior). A `\r` terminator is
    /// a field end, never a break.
    fn next_range(text: &str, pos: usize, delim: char) -> Result<Option<(usize, usize, usize)>> {
        if pos >= text.len() {
            return Ok(None);
        }
        match scan_record(&text[pos..], delim) {
            // A record break outside quotes ends the record.
            RecordScan::Break { end, next } => Ok(Some((pos, pos + end, pos + next))),
            // A quoted field still open at the end of the text (or of the
            // line, with a `\n` terminator) is malformed input, not a final
            // record: reading on would have folded every following line
            // into one field.
            RecordScan::Open(offset) => Err(missing_end_quote(text, pos + offset)),
            // Text after a closing quote is malformed too, in the header
            // record and data records alike.
            RecordScan::AfterClose(offset) => Err(text_after_closing_quote(text, pos + offset)),
            // The final record without a line ending still counts.
            RecordScan::Closed => Ok(Some((pos, text.len(), text.len()))),
        }
    }
}

/// What one scan of `text` under the [`QuoteScan`] rule found.
enum RecordScan {
    /// A record break outside quotes: the record ends at byte offset `end`
    /// and the next one starts at `next` (a `\r\n` pair is one break).
    Break { end: usize, next: usize },
    /// The text ended with a quoted field still open; it opened at this
    /// byte offset.
    Open(usize),
    /// A character other than the delimiter followed a quoted field's
    /// closing quote, at this byte offset.
    AfterClose(usize),
    /// The text ended with every quoted field closed.
    Closed,
}

/// The width of the record break `c` starts, or `None` when `c` is not one:
/// `\n` and a lone `\r` are one byte, a `\r\n` pair is one break of two. A
/// lone `\r` field terminator is a field end, never a break, but a `\r\n`
/// pair still is.
fn break_width(c: char, next: Option<char>, delim: char) -> Option<usize> {
    match (c, next) {
        ('\n', _) => Some(1),
        ('\r', Some('\n')) => Some(2),
        ('\r', _) if delim != '\r' => Some(1),
        _ => None,
    }
}

/// The one record scan: walk `text` under the [`QuoteScan`] rule to the
/// first record break outside quotes ([`break_width`]), or to its end,
/// remembering where the quoted field now open began. With a `'\n'`
/// terminator a line is its own record, so a `\n` also ends the scan inside
/// an open quote, which cannot carry past the line.
/// [`RecordCursor::next_range`] reads it, so the quote rule and the
/// open-field fact live once.
fn scan_record(text: &str, delim: char) -> RecordScan {
    let mut scan = QuoteScan::default();
    let mut quote_open: Option<usize> = None;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        let next = iter.peek().map(|&(_, next)| next);
        if let Some(width) = break_width(c, next, delim) {
            match quote_open {
                None => {
                    return RecordScan::Break {
                        end: i,
                        next: i + width,
                    }
                }
                Some(open) if c == '\n' && delim == '\n' => return RecordScan::Open(open),
                Some(_) => {}
            }
        }
        match scan.advance(c, next == Some('"'), delim) {
            QuoteEvent::EscapedQuote => {
                iter.next();
            }
            QuoteEvent::EnterQuotes => quote_open = Some(i),
            QuoteEvent::ExitQuotes => quote_open = None,
            QuoteEvent::AfterClose(_) => return RecordScan::AfterClose(i),
            QuoteEvent::Data(_) | QuoteEvent::FieldEnd => {}
        }
    }
    quote_open.map_or(RecordScan::Closed, RecordScan::Open)
}

/// The character position of byte offset `offset`, counted from the start
/// of the source — the one position policy both refusals report.
fn char_position(text: &str, offset: usize) -> usize {
    text[..offset].chars().count()
}

/// The refusal of a quoted field that never closes: Neo4j's wording
/// (`22NAD`, "missing end quote in CSV field"), with the character position
/// of the field's opening quote counted from the start of the source. The
/// message carries neither the source nor any of its text (ADR-0081's
/// no-leak rule) — the position is what lets the author find the field.
fn missing_end_quote(text: &str, quote_open: usize) -> Error {
    let position = char_position(text, quote_open);
    Error::execution(format!(
        "LOAD CSV field has no closing quote: Missing end quote at position {position}"
    ))
}

/// The refusal of a character after a quoted field's closing quote: Neo4j's
/// wording, with the character position of the offending character counted
/// from the start of the source. Like [`missing_end_quote`] it carries no
/// source text (ADR-0081's no-leak rule).
fn text_after_closing_quote(text: &str, offending: usize) -> Error {
    let position = char_position(text, offending);
    Error::execution(format!(
        "LOAD CSV field has text after its closing quote: Characters after an \
         ending quote in a CSV field are not supported at position {position}"
    ))
}

/// Split one CSV record on `delim`, honoring RFC 4180 double-quoting (issue
/// #91): a field starting with `"` runs to the closing `"` with delimiters
/// and newlines literal inside, and `""` inside a quoted field is one `"`.
/// Records come from [`RecordCursor`], which finds the record breaks with
/// the same [`QuoteScan`] rule, and a record whose quote never closes is
/// refused there ([`missing_end_quote`]), so this splitter only ever sees
/// terminated quotes from `LOAD CSV`; given a stray open quote directly it
/// keeps whatever was read (no silent data loss).
/// Leading/trailing spaces outside quotes are kept, matching the unquoted
/// splitter's behavior. An empty unquoted field is `None` — Neo4j reads it
/// as `null` — while a quoted empty field (`""`) is the empty string.
pub(crate) fn split_csv_line(line: &str, delim: char) -> Vec<Option<String>> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut scan = QuoteScan::default();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match scan.advance(c, chars.peek() == Some(&'"'), delim) {
            QuoteEvent::Data(c) | QuoteEvent::AfterClose(c) => cur.push(c),
            QuoteEvent::EscapedQuote => {
                cur.push('"');
                chars.next();
            }
            QuoteEvent::FieldEnd => {
                cells.push(field(std::mem::take(&mut cur), scan.take_field_quoted()))
            }
            QuoteEvent::EnterQuotes | QuoteEvent::ExitQuotes => {}
        }
    }
    cells.push(field(cur, scan.take_field_quoted()));
    cells
}

fn field(text: String, quoted: bool) -> Option<String> {
    (quoted || !text.is_empty()).then_some(text)
}

/// Split the `WITH HEADERS` header record into its names. An empty header
/// cell names the empty-string key (Neo4j's `keys()` reports `''`), quoted
/// or not.
pub(crate) fn split_csv_header(line: &str, delim: char) -> Vec<String> {
    split_csv_line(line, delim)
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect()
}

/// Resolve the `FIELDTERMINATOR` literal to the split delimiter. The
/// terminator must be exactly one character; a longer or empty string is a
/// type error rather than a silent truncation to its first character. The
/// parser already guarantees a string literal (relate-parser
/// `parse_load_csv`), but not its width — that is a property of the value,
/// so the check stays here at execution time rather than in the front-end's
/// lexical-shape validation.
pub(crate) fn field_terminator_char(field_terminator: Option<&str>) -> Result<char> {
    match field_terminator {
        None => Ok(','),
        Some(s) => {
            let mut chars = s.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => Ok(c),
                _ => Err(Error::ty(
                    "LOAD CSV FIELDTERMINATOR must be exactly one character",
                )),
            }
        }
    }
}

/// Zip header names with row cells under the ragged-row width rule
/// (docs/api/cli/spec.md): a row with fewer cells than the header maps the
/// missing names to `null` — Neo4j's `LOAD CSV WITH HEADERS` semantics —
/// as does an empty unquoted cell, and extra cells past the header width
/// are dropped, so the row map is keyed by exactly the header names.
fn zip_with_header_nulls<'a>(
    headers: &'a [String],
    cells: &'a [Option<String>],
) -> impl Iterator<Item = (&'a String, Value)> + 'a {
    headers
        .iter()
        .enumerate()
        .map(|(i, key)| (key, cell_value(cells.get(i).and_then(Option::as_deref))))
}

fn cell_value(cell: Option<&str>) -> Value {
    cell.map_or(Value::Null, |text| Value::String(text.into()))
}

/// Build the `LOAD CSV` row value for one parsed record: a `Map` keyed by
/// the header row under `WITH HEADERS` (ragged rows follow
/// [`zip_with_header_nulls`]), a `List` of every cell otherwise — list
/// rows keep their natural width, never padded or truncated.
pub(crate) fn record_value(headers: Option<&[String]>, cells: Vec<Option<String>>) -> Value {
    match headers {
        Some(headers) => Value::map(
            zip_with_header_nulls(headers, &cells)
                .map(|(key, value)| (key.clone(), value))
                .collect::<relate_core::ValueMap>(),
        ),
        None => Value::List(
            cells
                .into_iter()
                .map(|c| cell_value(c.as_deref()))
                .collect::<Vec<_>>()
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        field_terminator_char, split_csv_header, split_csv_line, text_after_closing_quote,
        RecordCursor,
    };

    /// The cursor's records as one vector — the record-breaking policy's
    /// one test spelling.
    fn split(text: &str, delim: char) -> Vec<String> {
        let mut cursor = RecordCursor::new(text);
        let mut out = Vec::new();
        while let Some(record) = cursor.next_record(delim).expect("terminated quotes") {
            out.push(record.to_owned());
        }
        out
    }

    #[test]
    fn final_record_without_line_ending_strips_trailing_cr() {
        let rs = split("a,b\r\nc,d\r", ',');
        assert_eq!(rs, ["a,b", "c,d"]);
    }

    #[test]
    fn a_lone_cr_ends_a_record_and_crlf_is_one_break() {
        assert_eq!(split("id,name\r1,a\r2,b", ','), ["id,name", "1,a", "2,b"]);
        assert_eq!(split("a\r\nb\nc\rd\r\n", ','), ["a", "b", "c", "d"]);
        assert_eq!(split("a\r\rb", ','), ["a", "", "b"]);
        assert_eq!(split("a\r\n\r\nb", ','), ["a", "", "b"]);
        assert_eq!(split("a,b\r", ','), ["a,b"]);
    }

    #[test]
    fn a_cr_inside_quotes_is_field_data() {
        let records = split("a,\"x\ry\"\rb,\"p\r\nq\"", ',');
        assert_eq!(records, ["a,\"x\ry\"", "b,\"p\r\nq\""]);
    }

    #[test]
    fn a_cr_terminator_splits_fields_never_records() {
        assert_eq!(split("a\rb\nc\rd", '\r'), ["a\rb", "c\rd"]);
        assert_eq!(split("a\rb\r\nc\r", '\r'), ["a\rb", "c\r"]);
        assert_eq!(
            split_csv_line("a\rb", '\r'),
            [Some("a".into()), Some("b".into())]
        );
    }

    #[test]
    fn a_newline_terminator_still_breaks_on_a_lone_cr() {
        assert_eq!(split("1\r2\r\n3\n4", '\n'), ["1", "2", "3", "4"]);
    }

    #[test]
    fn newline_field_terminator_keeps_one_row_per_line() {
        let rs = split("1\n2\n3", '\n');
        assert_eq!(rs, ["1", "2", "3"]);
        assert_eq!(split_csv_header("1", '\n'), vec!["1".to_string()]);
    }

    #[test]
    fn quoted_field_with_delimiter_stays_one_cell() {
        let cells = split_csv_header("1,\"Neo4j, Cypher and graphs\",x", ',');
        assert_eq!(cells, vec!["1", "Neo4j, Cypher and graphs", "x"]);
    }

    #[test]
    fn doubled_quote_inside_quoted_field_is_one_quote() {
        let cells = split_csv_header("\"a \"\"quoted\"\" b\",2", ',');
        assert_eq!(cells, vec!["a \"quoted\" b", "2"]);
    }

    #[test]
    fn header_row_is_quote_aware_too() {
        let cells = split_csv_header("id,\"the, header\",n", ',');
        assert_eq!(cells, vec!["id", "the, header", "n"]);
    }

    #[test]
    fn unquoted_lines_are_unchanged() {
        assert_eq!(split_csv_header("a,b,c", ','), vec!["a", "b", "c"]);
        assert_eq!(split_csv_header("a", ','), vec!["a"]);
    }

    #[test]
    fn unterminated_quote_is_preserved_not_dropped() {
        // RFC violation, but the row must not silently lose data.
        let cells = split_csv_header("\"open,ended", ',');
        assert_eq!(cells, vec!["open,ended"]);
    }

    #[test]
    fn quoted_field_with_newline_stays_one_record() {
        let records = split("1,\"line one\nline two\",3\n4,four,5\n", ',');
        assert_eq!(records, vec!["1,\"line one\nline two\",3", "4,four,5"]);
        assert_eq!(
            split_csv_header(&records[0], ','),
            vec!["1", "line one\nline two", "3"]
        );
    }

    #[test]
    fn quoted_record_break_with_crlf_and_blank_lines() {
        let records = split("a,\"b\r\nc\"\r\n\r\n\"d\",e", ',');
        assert_eq!(records, vec!["a,\"b\r\nc\"", "", "\"d\",e"]);
    }

    #[test]
    fn stray_quote_never_swallows_a_record_break() {
        // A `"` not at a field start is literal, so it cannot start a
        // quoted field that eats the following lines.
        let records = split("say \"hi\",1\nnext,2\n", ',');
        assert_eq!(records, vec!["say \"hi\",1", "next,2"]);
    }

    #[test]
    fn custom_field_terminator_respects_quotes() {
        let cells = split_csv_header("a\t\"b\tc\"\td", '\t');
        assert_eq!(cells, vec!["a", "b\tc", "d"]);
    }

    #[test]
    fn empty_fields_and_only_quotes() {
        assert_eq!(split_csv_header(",\"\",x", ','), vec!["", "", "x"]);
        assert_eq!(split_csv_header("a,,", ','), vec!["a", "", ""]);
    }

    #[test]
    fn an_unquoted_empty_field_is_absent_and_a_quoted_one_is_empty() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(
            split_csv_line(",\"\",x,,\"\"", ','),
            vec![None, s(""), s("x"), None, s("")]
        );
        assert_eq!(split_csv_line("", ','), vec![None]);
        assert_eq!(split_csv_line("a,", ','), vec![s("a"), None]);
    }

    #[test]
    fn field_terminator_must_be_exactly_one_char() {
        assert_eq!(field_terminator_char(None).unwrap(), ',');
        assert_eq!(field_terminator_char(Some("\t")).unwrap(), '\t');
        for invalid in ["||", ",;", ""] {
            assert!(
                field_terminator_char(Some(invalid)).is_err(),
                "{invalid:?} must be rejected"
            );
        }
    }

    /// The cursor's counted remainder always equals what walking it yields
    /// — the charge fact the streaming feed reads must not drift from the
    /// records the feed generates.
    #[test]
    fn the_cursor_counts_what_it_yields() {
        let cases: &[(&str, char)] = &[
            ("a,b\r\nc,d\r", ','),
            ("1\n2\n3", '\n'),
            ("1,\"line one\nline two\",3\n4,four,5\n", ','),
            ("a,\"b\r\nc\"\r\n\r\n\"d\",e", ','),
            ("say \"hi\",1\nnext,2\n", ','),
            ("a\r", ','),
            ("a\r", '\n'),
            ("id,name\r1,a\r2,b", ','),
            ("a\r\rb\r\n", ','),
            ("1\r2\r\n3", '\n'),
            ("a\rb\nc", '\r'),
            ("\r", ','),
            ("\n", '\n'),
            ("", ','),
            ("no breaks at all", ','),
        ];
        for &(text, delim) in cases {
            let walked = split(text, delim);
            assert_eq!(
                RecordCursor::new(text)
                    .remaining_records(delim, |_| true)
                    .unwrap(),
                walked.len(),
                "count parity on {text:?} delim {delim:?}"
            );
        }
    }

    /// The error a cursor ends in, or `None` when it walks clean.
    fn walk_error(text: &str) -> Option<String> {
        walk_error_with(text, ',')
    }

    fn walk_error_with(text: &str, delim: char) -> Option<String> {
        let mut cursor = RecordCursor::new(text);
        loop {
            match cursor.next_record(delim) {
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(error) => return Some(error.to_string()),
            }
        }
    }

    /// A quoted field still open when the text ends is refused with
    /// Neo4j's wording and the opening quote's character position — and
    /// never returned as a record that swallowed the lines after it.
    #[test]
    fn an_unterminated_quote_at_the_end_of_the_text_is_refused() {
        // Raw `"\""`: the quote opens, `\` is literal, `""` is an escaped
        // quote, and the line ends with the field still open.
        let text = "name,x\n'a',\"\"\n'b',\"\\\"\"\n'c',\"\"\"\"\n";
        let message = walk_error(text).expect("must be refused");
        assert!(
            message.contains("Missing end quote at position 18"),
            "{message}"
        );
        // The refusal carries none of the source text.
        assert!(
            !message.contains("'b'") && !message.contains("name"),
            "{message}"
        );
        // The rows before the bad record were produced first.
        let mut cursor = RecordCursor::new(text);
        assert_eq!(cursor.next_record(',').unwrap(), Some("name,x"));
        assert_eq!(cursor.next_record(',').unwrap(), Some("'a',\"\""));
        assert!(cursor.next_record(',').is_err());
    }

    #[test]
    fn the_count_fails_with_the_walks_own_error() {
        let text = "a,\"open\nb\n";
        let counted = RecordCursor::new(text)
            .remaining_records(',', |_| true)
            .unwrap_err()
            .to_string();
        assert_eq!(Some(counted), walk_error(text));
    }

    #[test]
    fn closed_and_edge_quotes_still_walk_clean() {
        for text in [
            "a,\"b\"",                      // quote closes at the last character
            "a,\"b\"\"\"",                  // doubled quote then the closing one
            "a,\"\"",                       // an empty quoted field at the end
            "1,\"line one\nline two\",3\n", // a terminated multi-line field
            "say \"hi\",1\nnext,2\n",       // a stray quote never opens a field
            "",
        ] {
            assert_eq!(walk_error(text), None, "{text:?}");
        }
    }

    /// With `FIELDTERMINATOR '\n'` every line is one record; a line whose
    /// quoted field never closes is refused like the general path's, and
    /// quote-balanced lines still come one per line.
    #[test]
    fn a_newline_terminator_refuses_a_line_with_an_open_quote() {
        assert_eq!(
            split("\"closed\"\nplain\nsay \"hi\"\n", '\n'),
            ["\"closed\"", "plain", "say \"hi\""]
        );
        let mut cursor = RecordCursor::new("plain\n\"open\nnext\n");
        assert_eq!(cursor.next_record('\n').unwrap(), Some("plain"));
        let message = cursor.next_record('\n').unwrap_err().to_string();
        assert!(
            message.contains("Missing end quote at position 6"),
            "{message}"
        );
    }

    #[test]
    fn a_doubled_quote_at_the_end_does_not_close_the_field() {
        let message = walk_error("a,\"b\"\"").expect("still open");
        assert!(
            message.contains("Missing end quote at position 2"),
            "{message}"
        );
    }

    /// The scan to the end of the text stays inside the one source the
    /// byte cap already bounds: a very long unterminated field is refused
    /// in one pass over borrowed text, nothing buffered beyond it.
    #[test]
    fn a_huge_unterminated_field_is_refused_in_one_pass() {
        let mut text = String::from("h\n\"");
        text.push_str(&"x".repeat(4 << 20));
        let message = walk_error(&text).expect("must be refused");
        assert!(
            message.contains("Missing end quote at position 2"),
            "{message}"
        );
        assert!(message.len() < 200, "the message must stay bounded");
    }

    /// The walk over `text` under `delim` refuses the character at byte
    /// `offending` after a closing quote — the typed refusal, not its text.
    fn assert_refused_after_close(text: &str, delim: char, offending: usize) {
        assert_eq!(
            walk_error_with(text, delim),
            Some(text_after_closing_quote(text, offending).to_string()),
            "{text:?} delim {delim:?}"
        );
    }

    fn assert_walks_clean(text: &str, delim: char) {
        assert_eq!(walk_error_with(text, delim), None, "{text:?} {delim:?}");
    }

    #[test]
    fn text_after_a_closing_quote_is_refused_with_its_position() {
        assert_refused_after_close("id,name\n2,\"d\"e\n", ',', 13);
        assert_refused_after_close("\"a\"b", ',', 3);
        assert_refused_after_close("\"d\" ,x", ',', 3);
        assert_refused_after_close("\"id\"x,name\n1,a", ',', 4);
        assert_refused_after_close("a,\"b\"\"c\"d", ',', 8);
    }

    #[test]
    fn a_quote_after_a_closing_quote_is_refused_unless_it_is_escaped() {
        assert_refused_after_close("\"a\"\"\"b", ',', 5);
        assert_refused_after_close("\"a\" \"b\"", ',', 3);
    }

    #[test]
    fn a_closing_quote_followed_by_a_delimiter_or_break_is_valid() {
        for text in [
            "\"a\",",
            "\"a\",b",
            "\"a\"\r\n",
            "\"a\"\r",
            "\"a\"\n",
            "\"a\"",
            "\"\"",
            "\"a\"\"b\"",
            "\"a\",\"b\"\n\"c\",\"d\"\r\n",
        ] {
            assert_walks_clean(text, ',');
        }
    }

    #[test]
    fn the_refusal_follows_the_field_terminator() {
        assert_walks_clean("\"a\";\"b\"", ';');
        assert_refused_after_close("\"a\",b", ';', 3);
        assert_walks_clean("\"a\" \"b\"", ' ');
        assert_walks_clean("\"a\"\tb", '\t');
        assert_refused_after_close("\"a\" b", '\t', 3);
        assert_walks_clean("\"a\"\n\"b\"\n", '\n');
        assert_refused_after_close("\"a\"x\n", '\n', 3);
        assert_walks_clean("\"a\"\r\"b\"", '\r');
    }

    #[test]
    fn the_count_fails_with_the_walks_own_error_after_a_closing_quote() {
        let text = "a,\"b\"c\n";
        let counted = RecordCursor::new(text)
            .remaining_records(',', |_| true)
            .unwrap_err()
            .to_string();
        assert!(counted.contains("after an ending quote"), "{counted}");
        assert_refused_after_close(text, ',', 5);
    }

    #[test]
    fn a_refusal_carries_none_of_the_source_text() {
        let mut cursor = RecordCursor::new("secret,\"hidden\"x");
        let message = cursor.next_record(',').unwrap_err().to_string();
        assert!(!message.contains("secret") && !message.contains("hidden"));
    }
}
