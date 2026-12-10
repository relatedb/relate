//! Hand-rolled CLI flag parser (ADR-0069, ADR-0104): the flag-state struct
//! and the argv parse loop (the help text itself lives in
//! [`crate::help`]; lifecycle verbs live in [`lifecycle`]; the usage-error
//! convention and its suggestion slot live in [`usage`]). Extracted from
//! `main.rs` to keep the entry point under the repo's 1k-line file budget.

use indexmap::IndexMap;

use relate_formatter::Mode;

use crate::help::{HelpScope, HelpTopic};
use crate::params;
use crate::parse_error::{is_access_sighting, parse_access_sighting, set_access_once, Rider};
use crate::print_error;

mod lifecycle;
pub(crate) use lifecycle::LifecycleCommand;

// The env-var default resolvers (one fail-open convention per knob):
// extracted beside `lifecycle`/`snapshot_format`/`usage` so this file
// stays under the repo's 1k-line budget; the re-exports keep the
// `flags::…` call sites in `main` unchanged.
pub(crate) mod env;

// The LOAD CSV flag family (ADR-0081, ADR-0723): `--load-csv-dir`,
// `--load-csv-max-bytes`, `--load-csv-remote` parse in their own module —
// the `env`/`snapshot_format` extraction precedent, keeping this loop
// under the file budget while the family grows.
mod load_csv;

// The --snapshot-format value: the grammar and the accepted-value list
// (ADR-0163).
mod snapshot_format;
pub(crate) use snapshot_format::{parse_session as parse_session_format, SnapshotFormat};

// The usage-error presentation (renderer, suggestion slot, shared
// assemblies). The private `use` serves this module's parse loop (and
// the lifecycle grammars via `super::`); the `pub(crate)` re-exports are
// exactly the items the extensions-gated `run` mount consumes — the
// render body (its manifest-scope entry) and the suggestion type it
// takes — plus the shared command-scope assembly, so the ungated lanes
// never see an unused re-export.
mod usage;
pub(crate) use usage::command_usage_error;
use usage::usage_error;
#[cfg(feature = "extensions")]
pub(crate) use usage::{render_usage_error, UsageSuggestion};
// The reserved-word lookup (ADR-0069, ADR-0429 §6), for the extension
// registry's collision refusal and the verbs that pre-flight it — the
// lifecycle module itself stays private to this parser; the re-export rides
// the consumers that read it from outside.
#[cfg(feature = "extensions")]
pub(crate) use lifecycle::reserved_word;
// The `-h`/`--help` pre-scan (the help-wins rule every compiled-in
// command's tail gets), for the `run` mount's dynamic help decision
// (LABS-552) — one policy fn, re-exported the way `reserved_word` is.
#[cfg(feature = "extensions")]
pub(crate) use lifecycle::wants_help;

/// The default store target (ADR-0286): what a run with no
/// `-d`/`--database` opens — the in-memory store. Stated once here and
/// consulted at every resolution site (the query path's store
/// resolution, [`Flags::open_mode`]'s load-target classification, and
/// the `run` host's own default), so no site hand-spells it.
pub(crate) const DEFAULT_DB_TARGET: &str = ":memory:";

/// Parsed command-line state: every knob the flag loop can set, with the
/// same defaults `main` used before the extraction.
pub(crate) struct Flags {
    /// `-d`/`--database`'s target (ADR-0200): the store a query run
    /// opens, or a lifecycle verb's pre-verb store sighting — the
    /// supplied-ness is the one fact `rider_conflict` reads (a row that
    /// homes the store rider redirects the sighting to the verb's own
    /// post-verb spelling, REL8-2959). `None` when the flag
    /// was not given; [`DEFAULT_DB_TARGET`] is the query path's default,
    /// resolved once at the store resolution, never parked here — a bare
    /// `":memory:"` default would erase the difference between "given"
    /// and "absent".
    pub db_path: Option<String>,
    pub query: Option<String>,
    /// The `query` verb was the first positional. With no statement, that
    /// verb is the session (stdin script or the shell). Without it, no
    /// statement prints help.
    pub explicit_query: bool,
    pub mode: Option<Mode>,
    pub no_header: bool,
    /// `--pretty`: force indented JSON even when stdout is not a terminal
    /// (ADR-0240).
    pub pretty: bool,
    /// `--timings` (ADR-0581): the jsonl terminal timing line's opt-in;
    /// off by default, so the jsonl stream is pure rows.
    pub timings: bool,
    pub show_version: bool,
    pub show_help: bool,
    pub lifecycle: Option<LifecycleCommand>,
    pub assignments: IndexMap<String, params::Assignment>,
    /// `--snapshot-format` (ADR-0163): a codec name, or an installed
    /// codec extension's format (ADR-0834). `None` defers to
    /// `RELATE_SNAPSHOT_FORMAT`, then the build default.
    pub snapshot_format: Option<SnapshotFormat>,
    /// `--markdown-body-properties` (ADR-0460): the markdown vault's
    /// body-property configuration — the ordered default list plus
    /// `Label=…` per-label overrides. `None` defers to
    /// `RELATE_MARKDOWN_BODY_PROPERTIES` or the sidecar manifest's
    /// recorded configuration.
    pub markdown_body_properties: Option<relate::MarkdownBodyProperties>,
    pub wal_dir: Option<std::path::PathBuf>,
    pub checkpoint_interval_secs: Option<u64>,
    /// The six env-backed open knobs' flag slots, one embedded carrier —
    /// the vocabulary is declared once (here), resolved once
    /// (`resolve_open_knobs`), applied once (`OpenKnobs::apply`).
    pub knobs: env::OpenKnobFlags,
    /// `--vortex-store` (ADR-0703): the experimental columnar property
    /// store's opt-in — `false` unless the flag was given. The arm that
    /// parses it exists only in `vortex-store` feature builds, so the
    /// flag is an unknown flag everywhere else.
    pub vortex_store: bool,
    /// `--preview NAME[,NAME]` (ADR-0719): the typed preview opt-in —
    /// the same grammar as `RELATE_PREVIEW`, resolved once at argv-parse
    /// time with the flag named as the source; the open unions it with
    /// the variable and the store's `relate.yaml` declaration. A repeat
    /// accumulates; empty opts into nothing.
    pub preview: relate::PreviewFeatures,
    /// `--max-rows`; `None` when absent (the default policy is resolved in
    /// `row_cap`, after help/version/lifecycle exits).
    pub max_rows: Option<usize>,
    /// The agent-mode override (ADR-0407): `Some(true)` for
    /// `--agent-mode`, `Some(false)` for `--no-agent-mode`, `None` when
    /// neither was given — the
    /// ladder (flag, then `RELATE_AGENT_MODE`, then detection) resolves
    /// in `agent_vars` after the no-side-effect exits.
    pub agent: Option<bool>,
    /// `--width` — the total display width the human table wraps to
    /// (LABS-399); `None` when absent (the terminal width is auto-detected
    /// in `main`, and a piped run keeps the natural width).
    pub width: Option<usize>,
    /// `--timeout` per-statement wall-clock bound (ADR-0241); `None` when
    /// absent or `0` (no bound).
    pub timeout: Option<std::time::Duration>,
    pub load_csv_dir: Option<std::path::PathBuf>,
    /// `--load-csv-max-bytes SIZE` (ADR-0081): the per-file byte cap for a
    /// local or remote `LOAD CSV` source — the SIZE grammar of the other
    /// memory knobs, `1` through the 64 MiB ceiling, both enforced at this
    /// arm so a bad value is a usage error. `None` defers to
    /// `RELATE_LOAD_CSV_MAX_BYTES`, then the 8 MiB default (both resolved
    /// at the open).
    pub load_csv_max_bytes: Option<u64>,
    /// `--load-csv-remote` (ADR-0723): allow http(s) `LOAD CSV` sources
    /// through the CLI's fetcher. Parses in every build (ADR-0270); a build
    /// without the `load-csv-remote` feature fails closed when it is set.
    pub load_csv_remote: bool,
    /// The `--read-only` sighting's open mode (ADR-0480): `None` is the
    /// no-flag `OpenMode::Writable` default, `Some(mode)` the witnessed
    /// freshness's mode — one fact, parked once-only through
    /// `set_access_once`. Resolve through [`Flags::open_mode`], never
    /// re-derive the default.
    pub access: Option<relate::OpenMode>,
    /// `None` when `--namespace` was not given; the supplied-ness of the
    /// flag is exactly the `Option` (default `neo4j` is applied by the
    /// caller).
    pub namespace: Option<relate::Namespace>,
    /// `--load SOURCE` (LABS-903, ADR-0500): the store-content source — a
    /// `.rl` path, a directory, or an `https` URL. With the `:memory:`
    /// target (the `--database` default) it is the memory turn-into; with
    /// a path target it creates the store there. `None` when not given.
    /// Parses in every build (the remote fetch fails closed without the
    /// `remote-database` feature).
    pub load: Option<String>,
    /// `--classify` (ADR-0773): classify each statement instead of running
    /// it — `Connection::classify`'s plan-only result, rendered exactly
    /// like an `EXPLAIN` run's. Verb-scoped to `query` (the bare
    /// path-first form never sees it: the parse arm matches only in the
    /// `query` scope, so the flag is an unknown flag there).
    pub classify: bool,
}

impl Default for Flags {
    fn default() -> Self {
        Self {
            db_path: None,
            query: None,
            explicit_query: false,
            mode: None,
            no_header: false,
            pretty: false,
            timings: false,
            show_version: false,
            show_help: false,
            lifecycle: None,
            assignments: IndexMap::new(),
            snapshot_format: None,
            markdown_body_properties: None,
            preview: relate::PreviewFeatures::none(),
            wal_dir: None,
            checkpoint_interval_secs: None,
            knobs: env::OpenKnobFlags::default(),
            vortex_store: false,
            max_rows: None,
            agent: None,
            width: None,
            timeout: None,
            load_csv_dir: None,
            load_csv_max_bytes: None,
            load_csv_remote: false,
            access: None,
            namespace: None,
            load: None,
            classify: false,
        }
    }
}

impl Flags {
    /// The riders this parse state carries for a lifecycle verb's
    /// conflict check (REL8-2959): each one's supplied-ness, read where
    /// the state lives so the parse loop passes one value and a new rider
    /// adds a line here, not a call-site field.
    fn rider_sightings(&self) -> Vec<Rider> {
        Rider::WALK
            .into_iter()
            .filter(|rider| match rider {
                Rider::Access => self.access.is_some(),
                Rider::Store => self.db_path.is_some(),
                Rider::Format => self.snapshot_format.is_some(),
                Rider::Query => self.query.is_some(),
            })
            .collect()
    }

    /// The store target's one absent→default resolution (REL8-2959):
    /// `--database`'s slot when given, [`DEFAULT_DB_TARGET`] when not —
    /// the single spelling every in-crate consumer reads ([`Self::open_mode`]'s
    /// load-target classification, the parse tail's `--load` conflict,
    /// and `main`'s store resolution), so the policy is stated once and
    /// callers never re-derive it — the `access` slot's
    /// [`Self::open_mode`] precedent.
    pub(crate) fn db_target(&self) -> &str {
        resolve_db_target(self.db_path.as_deref())
    }

    /// The access slot's resolution — [`parse_error::resolve_access`]'s
    /// one statement of the no-flag default (ADR-0480) — with the one
    /// implication layered on it (LABS-903, ADR-0500): a `--load` whose
    /// target is a memory URI opens as [`OpenMode::Ephemeral`] — the
    /// memory turn-into — whatever the access slot said. The resolution
    /// itself is [`crate::load::access_mode`]'s, the one statement both
    /// surfaces delegate to (serve's access build is its sibling caller),
    /// so the implication cannot drift between them; the refused
    /// combinations (`--load` with `--read-only=live`, or with any
    /// `--read-only` sighting beside a durable target) are caught at
    /// parse time ([`crate::load::parse_conflict`]), so this resolution
    /// never sees them. The only open-mode resolution the query path has:
    /// callers never re-derive the default or the implication.
    pub(crate) fn open_mode(&self) -> relate::OpenMode {
        crate::load::access_mode(self.db_target(), self.load.is_some(), self.access)
    }
}

/// The one absent→default resolution for a store-target slot:
/// [`Flags::db_target`] and the `run` host's own parsed flag both
/// resolve through this, so the in-memory default policy has exactly
/// one statement.
pub(crate) fn resolve_db_target(db: Option<&str>) -> &str {
    db.unwrap_or(DEFAULT_DB_TARGET)
}

/// Advance past a flag to its value. A missing value exits through
/// [`usage_error`] for `scope`. The next token is the value even when it
/// starts with `-`.
fn take_value<'a>(
    args: &'a [String],
    i: &mut usize,
    arg: &str,
    scope: HelpScope,
    what: &str,
) -> &'a str {
    *i += 1;
    if *i >= args.len() {
        usage_error(scope, &format!("{arg} requires {what}"), None);
    }
    &args[*i]
}

/// The caller-nameable namespaces joined by `sep` (`neo4j or system`,
/// `neo4j|system`), derived from [`relate::Namespace::listed`] so a hidden
/// namespace (ADR-0830) is never advertised — the one vocabulary the
/// `--namespace` usage errors and its `--help` headline both render.
pub(crate) fn namespace_names(sep: &str) -> String {
    relate::Namespace::listed()
        .map(|ns| ns.as_str())
        .collect::<Vec<_>>()
        .join(sep)
}

/// The single writer of the query slot: `--command` and the positional
/// `QUERY` are mutually exclusive in either argument order, so both route
/// through here.
fn set_query(query: &mut Option<String>, value: &str) {
    if query.is_some() {
        print_error("Error: --command cannot be combined with a positional query");
        std::process::exit(2);
    }
    *query = Some(value.to_string());
}

/// `take_value`'s sibling epilogue: parse a flag's value or die with the
/// shared "invalid" text.
fn parse_value<T, E: std::fmt::Display>(
    arg: &str,
    value: &str,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> T {
    match parse(value) {
        Ok(v) => v,
        Err(e) => {
            print_error(format!("Error: invalid {arg}: {e}"));
            std::process::exit(2);
        }
    }
}

/// `parse_value`'s sibling for a value whose rejection is already
/// authored in full — the range-gated knobs whose enforcer names the flag
/// (`--max-traversal-depth`, `--load-csv-max-bytes`): the engine's typed
/// error carries the whole line, so it prints as the `Error:` line with
/// no `invalid {arg}:` prefix added and no `semantic error:` display
/// prefix left on ([`env::semantic_message`]). One epilogue, never a
/// second inline print-and-exit beside an authored enforcer.
fn parse_authored_value<T>(parse: impl FnOnce() -> relate::Result<T>) -> T {
    match parse() {
        Ok(v) => v,
        Err(e) => {
            print_error(format!("Error: {}", env::semantic_message(e)));
            std::process::exit(2);
        }
    }
}

/// Apply one session flag into `state`. Returns `true` when `arg` was a
/// known session flag. Unknown flags return `false` so the caller can emit
/// a scoped usage error. `scope` selects the synopsis for a missing or
/// invalid value.
fn apply_session_flag(
    arg: &str,
    args: &[String],
    i: &mut usize,
    state: &mut Flags,
    scope: HelpScope,
) -> bool {
    // The LOAD CSV family (ADR-0081, ADR-0723) probes first, before the
    // general match: its module owns the family's membership outright (the
    // three names are spelled once, there), and `apply` returns false for
    // a non-family token without consuming any argv.
    if load_csv::apply(arg, args, i, state, scope) {
        return true;
    }
    match arg {
        "-h" | "--help" => {
            // Help wins instantly: stop parsing (later args are never
            // validated) and let the shared telemetry handle below emit
            // the events. Callers that break on `show_help` honor this.
            state.show_help = true;
            true
        }
        "-version" | "--version" | "-v" => {
            state.show_version = true;
            true
        }
        "-json" | "--json" => {
            state.mode = Some(Mode::Json);
            true
        }
        "-csv" | "--csv" => {
            state.mode = Some(Mode::Csv);
            true
        }
        "-markdown" | "--markdown" => {
            state.mode = Some(Mode::Markdown);
            true
        }
        "-jsonl" | "--jsonl" => {
            state.mode = Some(Mode::Jsonl);
            true
        }
        "--toon" => {
            state.mode = Some(Mode::Toon);
            true
        }
        "-noheader" | "--noheader" => {
            state.no_header = true;
            true
        }
        "--pretty" => {
            state.pretty = true;
            true
        }
        // ADR-0581: the jsonl terminal timing line's opt-in — double-dash
        // only, like every newer flag spelling (no legacy alias).
        "--timings" => {
            state.timings = true;
            true
        }
        "-d" | "--database" => {
            // ADR-0200: the store is a flag, not a positional. The error
            // names `--database` for both spellings (STORE_FLAG, the one
            // vocabulary fact). A value that starts with `-` is still a
            // path (`-d -dashed`).
            state.db_path = Some(
                take_value(args, i, crate::parse_error::STORE_FLAG, scope, "a path").to_string(),
            );
            true
        }
        "--wal-dir" => {
            state.wal_dir = Some(std::path::PathBuf::from(take_value(
                args, i, arg, scope, "a path",
            )));
            true
        }
        "--checkpoint-interval-secs" => {
            let value = take_value(args, i, arg, scope, "a number");
            state.checkpoint_interval_secs = Some(parse_value(arg, value, |v| {
                v.parse::<u64>()
                    .map_err(|_| format!("'{v}' is not a number"))
            }));
            true
        }
        "--durability-mode" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                "a value (full, everysecond, or snapshot)",
            );
            state.knobs.durability_mode = Some(parse_value(arg, value, |v| {
                v.parse::<relate::DurabilityMode>()
            }));
            true
        }
        token if is_access_sighting(token) => {
            // A sighting token (parse_error's one grammar) is parsed and
            // parked through the shared helpers, whose docs own the
            // freshness and once-only policy; a bad value dies through
            // `usage_error` like every other flag. The removed `--follow`
            // spelling matches nothing here and falls to the unknown-flag
            // arm.
            let next = args.get(*i + 1).map(String::as_str);
            let die = |e: crate::parse_error::ParseError| usage_error(scope, &e.to_string(), None);
            parse_access_sighting(token, next)
                .and_then(|freshness| set_access_once("relate", &mut state.access, freshness))
                .unwrap_or_else(die);
            true
        }
        "--logical-graph-size-limit" => {
            let value = take_value(args, i, arg, scope, "a SIZE (bytes or mb/mib/gb/gib)");
            state.knobs.logical_graph_size_limit =
                Some(parse_value(arg, value, relate::parse_memory_limit));
            true
        }
        "--expression-memory-limit" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                "a SIZE (bytes, mb/mib/gb/gib, or none)",
            );
            state.knobs.expression_memory_limit = Some(parse_value(
                arg,
                value,
                relate::parse_expression_memory_limit,
            ));
            true
        }
        "--concurrent-logical-workspace-limit" => {
            let value = take_value(args, i, arg, scope, "a SIZE (bytes or mb/mib/gb/gib)");
            state.knobs.concurrent_logical_workspace_limit =
                Some(parse_value(arg, value, relate::parse_memory_limit));
            true
        }
        "--max-traversal-depth" => {
            let desc = format!(
                "a hop count (1 through {})",
                relate::MAX_TRAVERSAL_DEPTH_CEILING
            );
            let value = take_value(args, i, arg, scope, &desc);
            // The range decision is the engine's one enforcer; its typed
            // error already carries the full authored line, so this arm
            // prints it through `parse_authored_value` — never re-spelled
            // through `parse_value`'s prefix.
            let n = parse_authored_value(|| {
                value
                    .parse::<u32>()
                    .map_err(|_| {
                        relate::Error::semantic(format!("invalid {arg}: '{value}' is not a number"))
                    })
                    .and_then(|n| relate::require_traversal_depth(arg, n))
            });
            state.knobs.max_traversal_depth = Some(n);
            true
        }
        "--load" => {
            // LABS-903 (ADR-0500): the store-content source — a `.rl`
            // path, a directory, or an `https` URL — parsed in every
            // build (the remote fetch is the `remote-database` feature's,
            // failing closed without it, ADR-0104). Value-taking and
            // last-one-wins, like every session value flag; the
            // target/disposition resolution is `crate::load`'s.
            state.load = Some(
                take_value(
                    args,
                    i,
                    arg,
                    scope,
                    "a store source (a .rl path, a directory, or an https URL)",
                )
                .to_string(),
            );
            true
        }
        "--safe" | "--no-safe" => {
            // LABS-680 (ADR-0477): value-less, last one wins, resolved with
            // the environment after the no-side-effect exits.
            state.knobs.safe = Some(arg == "--safe");
            true
        }
        #[cfg(feature = "vortex-store")]
        "--vortex-store" => {
            // ADR-0703: the experimental Vortex columnar property store —
            // value-less, no negation (the store off IS the default; the
            // open fails closed on a feature-less build). The arm exists
            // only in feature builds: without it the flag falls through to
            // the unknown-flag error, so `--help` never advertises what
            // the build cannot serve.
            state.vortex_store = true;
            true
        }
        "--namespace" => {
            // ADR-0118: an unknown name fails here, before the store is
            // opened, with the caller's usage scope. A hidden namespace
            // (ADR-0830) is unknown to `Namespace::parse` and never listed.
            let listed = namespace_names(" or ");
            let value = take_value(args, i, arg, scope, &format!("a value ({listed})"));
            match relate::Namespace::parse(value) {
                Some(ns) => state.namespace = Some(ns),
                None => usage_error(
                    scope,
                    &format!(
                        "invalid --namespace: unknown namespace '{value}' (expected {listed})"
                    ),
                    None,
                ),
            }
            true
        }
        "-c" | "--command" => {
            let value = take_value(args, i, arg, scope, "a Cypher statement");
            set_query(&mut state.query, value);
            true
        }
        "--width" => {
            let value = take_value(args, i, arg, scope, "a value (a terminal width in columns)");
            state.width = Some(parse_value(arg, value, crate::width::parse_width));
            true
        }
        "--max-rows" => {
            let value = take_value(args, i, arg, scope, "a value (a row count; 0 = unlimited)");
            state.max_rows = Some(parse_value(arg, value, crate::row_cap::parse_max_rows));
            true
        }
        "--agent-mode" | "--no-agent-mode" => {
            // ADR-0407: the explicit agent-mode override — value-less
            // flags, last one wins, resolved in `agent_vars` after the
            // no-side-effect exits. The `-mode` suffix keeps the spelling
            // clear of `skill install --agent NAME`'s harness selector.
            state.agent = Some(arg == "--agent-mode");
            true
        }
        "--timeout" => {
            // ADR-0241: 0 (any unit) is no bound, matching --max-rows 0.
            let value = take_value(args, i, arg, scope, "a duration (e.g. 500ms, 10s, 2m)");
            let parsed = parse_value(arg, value, crate::timeout::parse_timeout);
            state.timeout = (!parsed.is_zero()).then_some(parsed);
            true
        }
        "--snapshot-format" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                &format!("a value ({})", crate::snapshot_codecs::codec_names(" or ")),
            );
            state.snapshot_format = Some(parse_value(arg, value, parse_session_format));
            true
        }
        "--markdown-body-properties" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                "a value (property list, or Label=property list; entries separated by ';')",
            );
            state.markdown_body_properties = Some(parse_value(arg, value, |v| {
                relate::MarkdownBodyProperties::parse(v)
            }));
            true
        }
        "--preview" => {
            let value = take_value(args, i, arg, scope, crate::parse_error::PREVIEW_HINT);
            // Resolved here, once, at argv-parse time, with the flag
            // named as the source (ADR-0719) — a bad name is the usage
            // error every other bad flag value is (exit 2), never a
            // failed open. The flag is a set, additive like the other
            // preview sources, so a repeat accumulates (`serve` agrees).
            let named = parse_value(arg, value, |v| relate::PreviewFeatures::parse_named(arg, v));
            state.preview = state.preview.union(named);
            true
        }
        // ADR-0239: `--format` is the documented alias of `--mode` (the
        // neo4j-cli spelling); `-mode` is the legacy single-dash form.
        "-mode" | "--mode" | "--format" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                &format!("a value (one of: {})", Mode::names()),
            );
            match Mode::parse(value) {
                Some(m) => state.mode = Some(m),
                None => {
                    print_error(format!(
                        "Error: invalid mode '{value}' (expected one of: {})",
                        Mode::names()
                    ));
                    std::process::exit(2);
                }
            }
            true
        }
        "-param" | "--param" => {
            let value = take_value(args, i, arg, scope, "a value (name=value)");
            match params::parse_param_pair(value) {
                Ok((k, v)) => {
                    state.assignments.insert(k, params::Assignment::Param(v));
                }
                Err(e) => {
                    print_error(format!("Error: invalid --param value: {e}"));
                    std::process::exit(2);
                }
            }
            true
        }
        // Every flag parses in every build (ADR-0104): splitting and
        // classification are ungated (ADR-0270); only the fetch is
        // feature-gated, and resolution fails closed without it.
        // `--fetch-params` only: per AGENTS.md, single-dash spellings are
        // legacy aliases, not a pattern to extend.
        "--fetch-params" => {
            let value = take_value(
                args,
                i,
                arg,
                scope,
                "a value (NAME=SOURCE, a URL or file path)",
            );
            match params::parse_fetch_assignment(value) {
                Ok((name, source)) => {
                    state
                        .assignments
                        .insert(name, params::Assignment::Source(source));
                }
                Err(e) => {
                    print_error(format!("Error: invalid --fetch-params value: {e}"));
                    std::process::exit(2);
                }
            }
            true
        }
        // ADR-0773: the plan-only classification run — a flag on the
        // `query` statement-session verb (ADR-0069/ADR-0200: it configures
        // the query-engine run), never the bare path-first form. The
        // verb-scope membership's one home is the help table
        // (`QUERY_OPTION_ENTRIES`); this arm — last, so every literal flag
        // was tried above — consults it and applies the typed action; a
        // non-scoped flag falls to the unknown-flag error.
        flag if matches!(scope, HelpScope::Command(HelpTopic::Query)) => {
            match crate::help::query_scoped(flag) {
                Some(crate::help::QueryScoped::Classify) => {
                    state.classify = true;
                    true
                }
                None => false,
            }
        }
        _ => false,
    }
}

/// Parse `args` (including argv[0], which is skipped) into [`Flags`]. Usage
/// errors print and exit(2) from inside the loop and from the final
/// lifecycle/query conflict check.
pub(crate) fn parse(args: &[String]) -> Flags {
    let mut state = Flags::default();
    // Parameter assignments: the last flag for a name wins, whether it was
    // bound by --param or --fetch-params (IndexMap::insert overwrites in place).
    // --param values parse now (cheap, no I/O); --fetch-params sources only
    // resolve after the help/version/lifecycle exits, so those no-side-effect
    // paths never fetch.

    // `query` stays in this loop (ADR-0200). After the verb the scope
    // switches so the tail shares the same walk as the path-first form,
    // with the query synopsis and suggestion list.
    let mut scope = HelpScope::TopLevel;

    let mut end_of_options = false;
    let mut i = 1;
    let mut positional_count = 0;
    while i < args.len() {
        // Borrow the current argument; only values stored into parse state
        // (db_path, query, …) are cloned, at the point they are stored.
        let arg = &args[i];

        if !end_of_options && arg == "--" {
            end_of_options = true;
            i += 1;
            continue;
        }

        if !end_of_options && arg.starts_with('-') && arg != "-" {
            if apply_session_flag(arg.as_str(), args, &mut i, &mut state, scope) {
                if state.show_help {
                    // Help wins instantly: stop parsing (later args are
                    // never validated) and let the shared telemetry handle
                    // below emit the events.
                    break;
                }
            } else {
                // ADR-0518: this exit(2) means the pending statement never
                // reaches the engine, so ADR-0230's fallback never runs — a
                // mistyped command word followed by a bad flag keeps its
                // suggestion by carrying it on the exit itself.
                // `unknown_flag_suggestion` owns the command-over-flag
                // precedence and its rationale.
                usage_error(
                    scope,
                    &format!("unknown flag: {arg}"),
                    usage::unknown_flag_suggestion(scope, arg, state.query.as_deref()),
                );
            }
        } else {
            // ADR-0069 / ADR-0200: command words are recognized only as the
            // FIRST positional, never after `--`, and never in the `query`
            // tail. A store whose name is a command word is `--database
            // <word>`. The static word found here travels into the command
            // parse, so a verb whose feature is compiled out keeps its
            // &'static str (NotIncluded) without a second COMMAND_WORDS lookup.
            if positional_count == 0 && !end_of_options && matches!(scope, HelpScope::TopLevel) {
                if let Some(word) = lifecycle::COMMAND_WORDS
                    .iter()
                    .copied()
                    .find(|w| *w == arg.as_str())
                {
                    if word == "query" {
                        // Statement-session verb. Help prints and exits;
                        // otherwise the same loop fills the session. The
                        // verb itself opts into stdin or the shell when no
                        // statement is given.
                        if lifecycle::wants_help(&args[i + 1..]) {
                            state.lifecycle = Some(LifecycleCommand::Help {
                                topic: HelpTopic::Query,
                            });
                            break;
                        }
                        state.explicit_query = true;
                        scope = HelpScope::Command(HelpTopic::Query);
                        i += 1;
                        continue;
                    }
                    // REL8-2959: the rider facts ride the call so the
                    // conflict runs inside, between the no-side-effect
                    // exits and the sub-parser (its doc owns the
                    // ordering). A pending `--version` is a no-side-effect
                    // exit this parse owns: no rider conflict may precede
                    // it, so the call carries no riders.
                    let riders = if state.show_version {
                        Vec::new()
                    } else {
                        state.rider_sightings()
                    };
                    state.lifecycle = Some(lifecycle::parse_lifecycle_command(
                        word,
                        &args[i + 1..],
                        state.namespace,
                        &riders,
                    ));
                    break;
                }
            }
            // The only positional on a statement session is the statement.
            // The store is `--database` (default `:memory:`).
            match positional_count {
                0 => set_query(&mut state.query, arg),
                // ADR-0518: same cut-off as the unknown-flag exit — the
                // pending statement (the first positional, the mistyped
                // command) never reaches the engine, so its suggestion
                // rides this exit.
                _ => usage_error(
                    scope,
                    &format!("unexpected argument: {arg}"),
                    usage::statement_usage_suggestion(state.query.as_deref()),
                ),
            }
            positional_count += 1;
        }
        i += 1;
    }

    // The one end-of-parse conflict stage (round 4, F-2-6): the
    // no-side-effect exits still win — `--help` and `--version` (the
    // caller owns both) and a lifecycle verb's own help page (`Help`,
    // `RunHelp`, `NotIncluded` — `is_help_shaped`'s set, one gate with
    // the flags') — so no conflict can precede any of them. The
    // lifecycle riders' own conflict (ADR-0306 §6, REL8-2959) already
    // answered inside `parse_lifecycle_command` — between the help
    // pre-scan and the sub-parser, `rider_conflict`'s doc owns the
    // ordering — so what remains here is the `--load` policy,
    // `load::parse_conflict`'s, stated once (LABS-903, ADR-0500) —
    // refused here at parse time, before any post-parse resolution (a
    // `--fetch-params` source would otherwise be fetched before the
    // usage error). This site only routes its answer through
    // `usage_error` like every other usage error.
    if !(state.show_help
        || state.show_version
        || state
            .lifecycle
            .as_ref()
            .is_some_and(LifecycleCommand::is_help_shaped))
    {
        if let Some(msg) =
            crate::load::parse_conflict(state.db_target(), state.load.is_some(), state.access)
        {
            usage_error(HelpScope::TopLevel, &msg, None);
        }
    }

    state
}

// flags' unit tests live in `tests.rs` (the skill_cmd/serve_cmd
// dir-module pattern) so this file stays under the repo's 1k-line file budget.
#[cfg(test)]
mod tests;
