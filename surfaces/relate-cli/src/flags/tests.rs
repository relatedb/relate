//! Flag-parser tests (moved out of flags.rs, the skill_cmd/serve_cmd
//! dir-module pattern, to keep both under the repo's 1k-line file budget).

use super::lifecycle::{help_or, rider_conflict, RiderSightings as Sightings, COMMAND_WORDS};
use super::*;
use crate::help::RiderPolicy;

fn clone_command() -> LifecycleCommand {
    LifecycleCommand::Clone {
        cmd: crate::clone_cmd::CloneCmd {
            source: "a".into(),
            dest: "b".into(),
            options: Default::default(),
        },
    }
}

#[test]
fn clone_rejects_a_query_and_owns_its_verb() {
    let cmd = clone_command();
    // The descriptor row owns the policy (ADR-0306 §6): clone runs no
    // query engine, so its row is `RiderPolicy::Refused`.
    assert!(matches!(
        HelpTopic::Clone.spec().riders,
        RiderPolicy::Refused { .. }
    ));
    assert_eq!(cmd.name(), "clone");
}

#[test]
fn a_refusing_command_conflicts_with_a_query_or_any_access_flag() {
    // The rider-conflict evaluation (ADR-0306 §6's shared check): a
    // command that runs no query engine refuses a query — the
    // pre-existing case — and a pre-verb access flag alike. A pre-verb
    // `--read-only` before `clone`, a command that writes, is the user's
    // fence, not a suggestion to drop.
    let conflict = "clone cannot be combined with a query or an access flag (--read-only)";
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                query: true,
                ..Default::default()
            }
        ),
        Some(conflict.to_string())
    );
    // The refusal keys on the sighting's supplied-ness, not the
    // freshness value (ADR-0480) — the sightings fact carries no mode.
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                access: true,
                ..Default::default()
            }
        ),
        Some(conflict.to_string())
    );
    // A clean combination conflicts with nothing — the store slot
    // included: clone's row homes no store flag, so the sighting stays
    // its positional grammar's own business (the documented exception).
    assert_eq!(
        rider_conflict(HelpTopic::Clone.spec(), Sightings::default()),
        None
    );
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                store: true,
                ..Default::default()
            }
        ),
        None
    );
    // The walk continues past a storeless store sighting: a query
    // riding the same line still takes its refusal — the storeless
    // exception must not swallow the query step (REL8-2959's ordered
    // walk).
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                query: true,
                store: true,
                ..Default::default()
            }
        ),
        Some(conflict.to_string())
    );
}

#[cfg(feature = "info")]
#[test]
fn info_conflicts_with_a_preverb_access_flag() {
    // `--read-only info --database X`, the second new case of the
    // generalized check, at the evaluation level.
    assert_eq!(
        rider_conflict(
            HelpTopic::Info.spec(),
            Sightings {
                access: true,
                ..Default::default()
            }
        ),
        Some("info cannot be combined with a query or an access flag (--read-only)".to_string())
    );
    // REL8-2959's store rider through the same row: info's own grammar
    // takes `--database` after the verb, so a pre-verb sighting
    // redirects there — it used to be silently dropped, and info then
    // demanded the flag again ("info requires --database").
    assert_eq!(
        rider_conflict(
            HelpTopic::Info.spec(),
            Sightings {
                store: true,
                ..Default::default()
            }
        ),
        Some(
            "info takes --database after the verb, not before it \
             (relate info --database PATH)"
                .to_string()
        )
    );
    // The ordered walk: when the access fence rides the same line as
    // the store flag, the fence answers — info homes no access flag,
    // so its refusal fires first and the store redirect never
    // swallows it.
    assert_eq!(
        rider_conflict(
            HelpTopic::Info.spec(),
            Sightings {
                access: true,
                store: true,
                ..Default::default()
            }
        ),
        Some("info cannot be combined with a query or an access flag (--read-only)".to_string())
    );
    // A clean combination conflicts with nothing.
    assert_eq!(
        rider_conflict(HelpTopic::Info.spec(), Sightings::default()),
        None
    );
}

#[cfg(feature = "serve")]
#[test]
fn serve_rejects_a_preverb_access_flag_naming_the_postverb_spelling() {
    // ADR-0306 §6: a pre-verb `--read-only` (either freshness) may not
    // reach a writable serve; the evaluation's serve row answers it with
    // the post-verb spelling — structurally first, even when a query
    // rides the same line.
    let redirect = "serve takes --read-only after the verb, not before it \
             (relate serve --read-only …)"
        .to_string();
    // The precedence is structural, not call order: a query beside the
    // pre-verb flag still gets serve's own message (and a no-flag serve
    // with a query falls through to the shared conflict, pinned below).
    for query in [false, true] {
        assert_eq!(
            rider_conflict(
                HelpTopic::Serve.spec(),
                Sightings {
                    query,
                    access: true,
                    ..Default::default()
                }
            ),
            Some(redirect.clone()),
            "query={query}"
        );
    }
    // REL8-2959's store rider, the same redirect shape: a pre-verb
    // `-d`/`--database` sighting gets serve's own message naming the
    // post-verb spelling — never a silently-dropped store (the access
    // redirect keeps precedence when both ride the same line).
    let store_redirect = "serve takes --database after the verb, not before it \
              (relate serve --database PATH)"
        .to_string();
    assert_eq!(
        rider_conflict(
            HelpTopic::Serve.spec(),
            Sightings {
                store: true,
                ..Default::default()
            }
        ),
        Some(store_redirect)
    );
    assert_eq!(
        rider_conflict(
            HelpTopic::Serve.spec(),
            Sightings {
                access: true,
                store: true,
                ..Default::default()
            }
        ),
        Some(redirect.clone()),
        "the access redirect outranks the store redirect structurally"
    );
    assert_eq!(
        rider_conflict(
            HelpTopic::Serve.spec(),
            Sightings {
                query: true,
                ..Default::default()
            }
        ),
        Some("serve cannot be combined with a query or an access flag (--read-only)".to_string())
    );
    // A clean serve conflicts with nothing; every other command's
    // pre-verb access flags stay the shared conflict's business (pinned
    // above, for clone and info).
    assert_eq!(
        rider_conflict(HelpTopic::Serve.spec(), Sightings::default()),
        None
    );
}

/// REL8-2959's ordering pin, the `--version` half: a pending version
/// exit is a no-side-effect exit the caller owns, so no rider conflict
/// may precede it — `--version -d x clone …` parses (the version
/// prints, the conflict never runs), where the conflict-first shape
/// exited 2.
#[test]
fn a_pending_version_exit_wins_over_the_rider_conflict() {
    let flags = parse(&argv(&["--version", "-d", "x", "clone", "a", "b"]));
    assert!(flags.show_version, "the version exit must stay pending");
    assert!(
        matches!(flags.lifecycle, Some(LifecycleCommand::Clone { .. })),
        "the rider-ridden clone line must parse, not exit 2 on the conflict"
    );
}

/// The store slot's presence is the flag's supplied-ness, not its value:
/// an explicit `-d :memory:` stays a given sighting (it must redirect on
/// a store-homing row), which a parked `":memory:"` default would have
/// erased (REL8-2959).
#[test]
fn an_explicit_memory_target_is_a_given_store_sighting() {
    let flags = parse(&argv(&["-d", ":memory:", "RETURN 1"]));
    assert_eq!(flags.db_path.as_deref(), Some(":memory:"));
    // And the one resolution reads the given spelling, not the default.
    assert_eq!(flags.db_target(), ":memory:");
    assert_eq!(parse(&argv(&[])).db_target(), DEFAULT_DB_TARGET);
}

fn argv(args: &[&str]) -> Vec<String> {
    std::iter::once("relate".to_string())
        .chain(args.iter().map(|s| (*s).to_string()))
        .collect()
}

#[test]
fn query_parses_statement_and_database_in_either_order() {
    for args in [
        argv(&["query", "RETURN 2", "--database", "/tmp/triha/my-db"]),
        argv(&["query", "--database", "/tmp/triha/my-db", "RETURN 2"]),
    ] {
        let flags = parse(&args);
        assert!(flags.lifecycle.is_none(), "{args:?}");
        assert_eq!(flags.db_path.as_deref(), Some("/tmp/triha/my-db"));
        assert_eq!(flags.query.as_deref(), Some("RETURN 2"));
    }
}

#[test]
fn query_leaves_the_database_slot_absent_and_the_statement_unset() {
    let flags = parse(&argv(&["query"]));
    assert!(flags.lifecycle.is_none());
    assert!(flags.explicit_query);
    // The slot's absence is `None` — the `:memory:` default resolves at
    // the query path's store resolution, so "given" and "absent" stay
    // distinct for the rider conflict (REL8-2959).
    assert_eq!(flags.db_path, None);
    assert!(flags.query.is_none());
    assert_eq!(flags.db_target(), DEFAULT_DB_TARGET);

    let bare = parse(&argv(&[]));
    assert!(!bare.explicit_query);
    assert!(bare.query.is_none());
    assert_eq!(bare.db_path, None);
}

#[test]
fn query_accepts_command_flag_and_session_flags() {
    let flags = parse(&argv(&[
        "query",
        "-c",
        "RETURN 1",
        "--database",
        "./db",
        "--json",
    ]));
    assert_eq!(flags.db_path.as_deref(), Some("./db"));
    assert_eq!(flags.query.as_deref(), Some("RETURN 1"));
    assert_eq!(flags.mode, Some(Mode::Json));
}

#[test]
fn classify_parses_only_in_the_query_verbs_scope() {
    // ADR-0773: `--classify` rides the `query` statement-session verb, in
    // either argument order, with or without a statement.
    for args in [
        argv(&["query", "--classify", "RETURN 2"]),
        argv(&["query", "RETURN 2", "--classify"]),
        argv(&["query", "--classify"]),
    ] {
        let flags = parse(&args);
        assert!(flags.classify, "{args:?}");
        assert!(flags.explicit_query, "{args:?}");
    }
    // The bare path-first form never sets it (its rejection is the
    // unknown-flag exit, pinned by the e2e suite — `usage_error` exits
    // the process, so no unit form exists).
    let bare = parse(&argv(&["RETURN 2"]));
    assert!(!bare.classify);
}

#[test]
fn markdown_body_properties_flag_parses_the_one_grammar() {
    // ADR-0460: the same SPEC grammar the env variable and the clone
    // flag use — bare entries as the ordered default, Label= overrides.
    let flags = parse(&argv(&[
        "--database",
        "./vault",
        "--markdown-body-properties",
        "summary,notes;Book=summary,review",
        "RETURN 1",
    ]));
    let config = flags.markdown_body_properties.expect("flag must parse");
    assert_eq!(config.default, vec!["summary", "notes"]);
    assert_eq!(
        config.per_label.get("Book").unwrap(),
        &vec!["summary", "review"]
    );
    // A bad value is the flag's usage error (exit 2) through
    // parse_value — the contract every value flag shares; the grammar's
    // own rejection cases are unit-tested on
    // `MarkdownBodyProperties::parse` in relate-storage.
}

#[test]
fn database_flag_names_a_store_even_when_the_path_is_a_command_word() {
    let dotted = parse(&argv(&["--database", "./query", "RETURN 1"]));
    assert!(dotted.lifecycle.is_none());
    assert_eq!(dotted.db_path.as_deref(), Some("./query"));
    assert_eq!(dotted.query.as_deref(), Some("RETURN 1"));

    let word = parse(&argv(&["--database", "query", "RETURN 1"]));
    assert!(word.lifecycle.is_none());
    assert_eq!(word.db_path.as_deref(), Some("query"));
    assert_eq!(word.query.as_deref(), Some("RETURN 1"));
}

#[test]
fn end_of_options_keeps_a_command_word_as_a_statement() {
    let flags = parse(&argv(&["--", "upgrade"]));
    assert!(flags.lifecycle.is_none());
    assert_eq!(flags.query.as_deref(), Some("upgrade"));

    let tail = parse(&argv(&["query", "clone"]));
    assert!(tail.lifecycle.is_none());
    assert_eq!(tail.query.as_deref(), Some("clone"));
}

#[test]
fn short_database_flag_is_the_store() {
    for args in [
        argv(&["-d", "/tmp/triha/my-db", "RETURN 2"]),
        argv(&["query", "-d", "/tmp/triha/my-db", "RETURN 2"]),
        argv(&["query", "RETURN 2", "-d", "/tmp/triha/my-db"]),
    ] {
        let flags = parse(&args);
        assert!(flags.lifecycle.is_none(), "{args:?}");
        assert_eq!(flags.db_path.as_deref(), Some("/tmp/triha/my-db"));
        assert_eq!(flags.query.as_deref(), Some("RETURN 2"));
    }
}

#[test]
fn format_is_an_alias_of_mode_and_toon_is_a_shortcut() {
    // ADR-0239 (LABS-232).
    let flags = parse(&argv(&["--format", "json", "RETURN 1"]));
    assert_eq!(flags.mode, Some(Mode::Json));
    let flags = parse(&argv(&["query", "--format", "toon", "RETURN 1"]));
    assert_eq!(flags.mode, Some(Mode::Toon));
    let flags = parse(&argv(&["--toon", "RETURN 1"]));
    assert_eq!(flags.mode, Some(Mode::Toon));
    // Last output flag wins, across the alias family.
    let flags = parse(&argv(&["--mode", "csv", "--format", "json", "RETURN 1"]));
    assert_eq!(flags.mode, Some(Mode::Json));
}

#[test]
fn timeout_parses_a_duration_and_zero_disables() {
    // ADR-0241 (LABS-234).
    let flags = parse(&argv(&["--timeout", "250ms", "RETURN 1"]));
    assert_eq!(flags.timeout, Some(std::time::Duration::from_millis(250)));
    let flags = parse(&argv(&["query", "--timeout", "2m", "RETURN 1"]));
    assert_eq!(flags.timeout, Some(std::time::Duration::from_secs(120)));
    let flags = parse(&argv(&["--timeout", "0", "RETURN 1"]));
    assert_eq!(flags.timeout, None);
    let flags = parse(&argv(&["RETURN 1"]));
    assert_eq!(flags.timeout, None);
}

#[test]
fn query_is_a_command_word_in_every_bundle() {
    assert!(COMMAND_WORDS.contains(&"query"));
}

#[test]
fn every_compiled_in_command_word_is_a_command_word() {
    // The descriptor table never names a word the first-positional scan
    // wouldn't recognize (COMMAND_WORDS is a superset: it also lists the
    // compiled-out words and the `update` alias).
    for spec in crate::help::commands() {
        assert!(
            COMMAND_WORDS.contains(&spec.word),
            "{} missing from COMMAND_WORDS",
            spec.word
        );
    }
}

#[test]
fn snapshot_is_no_longer_a_command_word() {
    // ADR-0282: the verb shipped in internal releases only, so it breaks
    // cleanly. `snapshot` is not a command word; as a first positional
    // it is a statement.
    assert!(!COMMAND_WORDS.contains(&"snapshot"));
}

#[test]
fn not_included_keeps_its_word_and_stays_help_shaped() {
    // A NotIncluded word has no compiled-in row, so `parse_lifecycle_command`'s
    // rider lookup finds no spec and the not-included error itself answers
    // the line (REL8-2959's check never runs for it); what this pins is the
    // word it reports and the help-shaped exemption the end-of-parse gate
    // reads.
    let cmd = LifecycleCommand::NotIncluded { command: "pull" };
    assert_eq!(cmd.name(), "pull");
    assert!(cmd.is_help_shaped());
}

#[cfg(feature = "info")]
#[test]
fn info_rejects_a_query_and_owns_its_verb() {
    let cmd = LifecycleCommand::Info {
        cmd: crate::info_cmd::InfoCmd {
            database: "a".into(),
            json: false,
        },
    };
    assert!(matches!(
        HelpTopic::Info.spec().riders,
        RiderPolicy::Refused { .. }
    ));
    assert_eq!(cmd.name(), "info");
}

#[test]
fn a_help_token_in_the_tail_wins_over_the_rider_conflict() {
    // REL8-2959's ordering: the conflict runs inside the lifecycle
    // parse, after the help pre-scan — so a rider-ridden line with a
    // help token in the tail prints the page. The parse RETURNS (the
    // help exit is the caller's); a conflict would have exited 2 here.
    for args in [
        argv(&["-d", "x", "clone", "--help"]),
        argv(&["--read-only", "clone", "-h"]),
    ] {
        let flags = parse(&args);
        assert!(
            matches!(flags.lifecycle, Some(LifecycleCommand::Help { .. })),
            "{args:?}: help must win over the rider conflict"
        );
    }
}

#[test]
fn help_or_prescans_the_rest_for_both_help_spellings() {
    let topic = HelpTopic::Clone;
    for rest in [
        vec!["a".to_string(), "--help".to_string()],
        vec!["--bogus".to_string(), "-h".to_string()],
        vec!["--help".to_string()],
    ] {
        match help_or(topic, &rest, || LifecycleCommand::NotIncluded {
            command: "x",
        }) {
            LifecycleCommand::Help { topic: got } => assert_eq!(got, topic),
            other => panic!("{rest:?}: expected help, got {other:?}"),
        }
    }
    // No help token: the sub-parser runs.
    match help_or(topic, &["a".to_string()], || {
        LifecycleCommand::NotIncluded { command: "x" }
    }) {
        LifecycleCommand::NotIncluded { command } => assert_eq!(command, "x"),
        other => panic!("expected the sub-parser result, got {other:?}"),
    }
}

/// ADR-0463: the expression cap takes the shared SIZE grammar plus the
/// explicit `none` opt-out.
#[test]
fn expression_memory_limit_flag_parses_size_and_none() {
    let flags = parse(&argv(&["--expression-memory-limit", "128mib", "RETURN 1"]));
    assert_eq!(flags.knobs.expression_memory_limit, Some(128 << 20));
    let flags = parse(&argv(&["--expression-memory-limit", "none", "RETURN 1"]));
    assert_eq!(flags.knobs.expression_memory_limit, Some(0));
    let flags = parse(&argv(&["--expression-memory-limit", "0", "RETURN 1"]));
    assert_eq!(flags.knobs.expression_memory_limit, Some(0));
}

/// ADR-0081: the per-file LOAD CSV cap takes the shared SIZE grammar and
/// the option's 1..=64 MiB range — both ends included. A bad value exits
/// 2 at the arm (the enforcer's authored line), so the e2e suite owns
/// that arm; this pins the accepted spellings.
#[test]
fn load_csv_max_bytes_flag_parses_size_and_the_range() {
    let flags = parse(&argv(&["--load-csv-max-bytes", "16mib", "RETURN 1"]));
    assert_eq!(flags.load_csv_max_bytes, Some(16 << 20));
    let flags = parse(&argv(&["--load-csv-max-bytes", "20mb", "RETURN 1"]));
    assert_eq!(flags.load_csv_max_bytes, Some(20_000_000));
    let flags = parse(&argv(&["--load-csv-max-bytes", "1", "RETURN 1"]));
    assert_eq!(flags.load_csv_max_bytes, Some(1));
    let flags = parse(&argv(&["--load-csv-max-bytes", "64mib", "RETURN 1"]));
    assert_eq!(
        flags.load_csv_max_bytes,
        Some(relate::LOAD_CSV_MAX_BYTES_CEILING)
    );
}

/// LABS-903 (ADR-0500): the `--load` source parses (value-taking,
/// last-one-wins, in every build), and the memory-target load implies the
/// ephemeral open through the one resolution — any other target keeps the
/// access slot's, and a bare `:memory:` `--database` is the plain memory
/// open.
#[test]
fn the_load_flag_parses_and_implies_the_ephemeral_mode_for_the_memory_target() {
    let flags = parse(&argv(&[
        "--load",
        "a.rl",
        "--load",
        "https://example.com/b.rl",
        "RETURN 1",
    ]));
    assert_eq!(
        flags.load.as_deref(),
        Some("https://example.com/b.rl"),
        "last one wins"
    );
    assert_eq!(flags.db_path, None, "the target default is absence");
    assert_eq!(flags.open_mode(), relate::OpenMode::Ephemeral);

    // Any other target keeps the access slot's resolution. (A `--read-only`
    // beside a durable-target `--load` is a parse-time usage error — it
    // exits, so it is pinned by the e2e suite, not here.)
    let flags = parse(&argv(&[
        "--database",
        "out.rl",
        "--load",
        "a.rl",
        "RETURN 1",
    ]));
    assert_eq!(flags.open_mode(), relate::OpenMode::Writable);

    // A bare :memory: --database is the plain memory open, and a load-less
    // run never implies anything.
    let flags = parse(&argv(&["RETURN 1"]));
    assert_eq!(flags.load, None);
    assert_eq!(flags.open_mode(), relate::OpenMode::Writable);
}

#[test]
fn help_and_version_win_over_the_load_conflict() {
    // Round 4, F-2-6: the end-of-parse conflict stage is one block under
    // one precedence — `--help` (which breaks the parse loop) and
    // `--version` are no-side-effect exits the caller owns, so the
    // `--load` + `--read-only=live` conflict cannot exit 2 ahead of them.
    // The pin is that parse RETURNS with the exit flag set — the previous
    // shape died on the conflict's `usage_error` before reaching here.
    let flags = parse(&argv(&["--load", "x.rl", "--read-only=live", "--help"]));
    assert!(flags.show_help, "help must win over the --load conflict");
    let flags = parse(&argv(&["--load", "x.rl", "--read-only=live", "--version"]));
    assert!(
        flags.show_version,
        "version must win over the --load conflict"
    );
    // Without the exit flags the conflict still refuses (exit 2 through
    // `usage_error`) — pinned end-to-end by the e2e suite; here the
    // no-conflict shape stays parseable.
    let flags = parse(&argv(&["--load", "x.rl"]));
    assert!(flags.load.as_deref() == Some("x.rl"));
    // A lifecycle verb's own help page wins the same way: the conflict
    // stage exempts the help-shaped commands (`Help`/`RunHelp`/
    // `NotIncluded`) beside the two exit flags, so this parse returns
    // the page instead of exiting 2 on the conflict.
    let flags = parse(&argv(&[
        "--load",
        "x.rl",
        "--read-only=live",
        "serve",
        "--help",
    ]));
    assert!(
        flags
            .lifecycle
            .as_ref()
            .is_some_and(LifecycleCommand::is_help_shaped),
        "a verb's help page must win over the --load conflict"
    );
}

#[test]
fn snapshot_format_parses_codecs() {
    // ADR-0163: the flag's values are the codec names. An uncompiled
    // choice parses and fails closed at open (ADR-0105), so parsing is
    // unconditional here.
    let flags = parse(&argv(&["--snapshot-format", "parquet"]));
    assert_eq!(
        flags.snapshot_format,
        Some(relate::SnapshotCodecKind::Parquet)
    );
    // The flag's grammar owns its unknown-value error: the expected
    // list names every codec, never the codec parser's narrower set.
    let err = parse_snapshot_format("parquet-wdie")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("unknown snapshot format 'parquet-wdie'"),
        "{err}"
    );
    // A codec spelling is unchanged, case-insensitive like the codec
    // parser.
    let flags = parse(&argv(&["--snapshot-format", "JSON"]));
    assert_eq!(flags.snapshot_format, Some(relate::SnapshotCodecKind::Json));
}

#[test]
fn a_repeated_preview_flag_accumulates() {
    // ADR-0719: the flag is a set, additive like the other preview
    // sources — a repeat adds, whatever the argv order.
    let expected = relate::PreviewFeatures::parse("ontology,local-callables").unwrap();
    for args in [
        argv(&[
            "--preview",
            "ontology",
            "--preview",
            "local-callables",
            "RETURN 1",
        ]),
        argv(&[
            "--preview",
            "local-callables",
            "--preview",
            "ontology",
            "RETURN 1",
        ]),
        argv(&["--preview", "ontology,local-callables", "RETURN 1"]),
    ] {
        assert_eq!(parse(&args).preview, expected, "{args:?}");
    }
}

#[test]
fn a_preverb_snapshot_format_is_refused_or_redirected_by_the_row() {
    // REL8-1207: the statement session consumes `--snapshot-format`; a
    // refusing row must not run as if it had. A row with its own
    // post-verb spelling names it, the rest state the refusal.
    let format = Sightings {
        format: true,
        ..Default::default()
    };
    assert_eq!(
        rider_conflict(HelpTopic::Clone.spec(), format),
        Some(
            "clone does not take --snapshot-format before the verb \
             (try: relate clone --to-snapshot-format F SOURCE DEST)"
                .to_string()
        )
    );
    #[cfg(feature = "info")]
    assert_eq!(
        rider_conflict(HelpTopic::Info.spec(), format),
        Some("info does not take --snapshot-format".to_string())
    );
    // An accepted row never conflicts: the query verb consumes it, and
    // the no-store verbs take it as inert.
    assert_eq!(rider_conflict(HelpTopic::Query.spec(), format), None);
    // The ordered walk: access, then store (on a row that homes it), then
    // the format flag, then the query.
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                access: true,
                format: true,
                query: true,
                ..Default::default()
            }
        ),
        Some("clone cannot be combined with a query or an access flag (--read-only)".to_string())
    );
    #[cfg(feature = "info")]
    assert_eq!(
        rider_conflict(
            HelpTopic::Info.spec(),
            Sightings {
                store: true,
                format: true,
                ..Default::default()
            }
        ),
        Some(
            "info takes --database after the verb, not before it \
             (relate info --database PATH)"
                .to_string()
        )
    );
    assert_eq!(
        rider_conflict(
            HelpTopic::Clone.spec(),
            Sightings {
                format: true,
                query: true,
                ..Default::default()
            }
        ),
        rider_conflict(HelpTopic::Clone.spec(), format),
        "the format flag answers before the query"
    );
}
