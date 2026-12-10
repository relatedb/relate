//! Pre-verb riders on lifecycle verbs (ADR-0306 §6, REL8-2959, REL8-1207):
//! the flags a command line can carry before the verb — here the snapshot
//! format and the access flag — are refused or redirected with exit 2 at
//! parse, never silently dropped. Split from `e2e_flags.rs` to keep the
//! flag-parsing suite well under the repo's 1k-line budget.

use crate::support;

use support::{run_cli, seed_database, CliRunOptions as Opts};

/// REL8-1207: a pre-verb `--snapshot-format` configures the statement
/// session's open of an empty store, so every lifecycle verb that refuses
/// riders refuses it too — `clone` used to exit 0 and keep the source
/// codec. The scaffold: the flag and `extra` before the verb, `tail` after
/// it, pinned to exit 2 and the refusal message, at parse (no connection,
/// no destination).
fn refused_format_rider(extra: &[&str], tail: &[&str], message: &str) {
    let home = tempfile::tempdir().expect("tempdir");
    let mut args = vec!["--snapshot-format", "json"];
    args.extend_from_slice(extra);
    args.extend_from_slice(tail);
    let (status, stdout, stderr) = run_cli(Opts::new(&args).in_home(home.path()));
    assert_eq!(status.code(), Some(2), "{args:?}: {stderr}");
    assert!(stdout.is_empty(), "{args:?}: nothing on stdout: {stdout}");
    assert!(
        stderr.contains(message),
        "{args:?}: expected {message:?}, got: {stderr}"
    );
}

/// The ticket's own repro: the clone destination is not created and the
/// refusal names the verb's own spelling of the destination codec.
#[test]
fn test_a_preverb_snapshot_format_before_clone_is_a_redirect_not_a_dropped_flag() {
    let home = tempfile::tempdir().expect("tempdir");
    let src = home.path().join("a");
    seed_database(home.path(), &src, &[], "CREATE (:A)");
    let dest = home.path().join("b");
    let (status, _stdout, stderr) = run_cli(
        Opts::new(&[
            "--snapshot-format",
            "json",
            "clone",
            src.to_str().unwrap(),
            dest.to_str().unwrap(),
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "clone does not take --snapshot-format before the verb \
             (try: relate clone --to-snapshot-format F SOURCE DEST)"
        ),
        "{stderr}"
    );
    assert!(!dest.exists(), "the refusal fires before the destination");
}

#[cfg(feature = "info")]
#[test]
fn test_a_preverb_snapshot_format_before_info_is_refused() {
    refused_format_rider(&[], &["info"], "info does not take --snapshot-format");
}

#[cfg(feature = "push")]
#[test]
fn test_a_preverb_snapshot_format_before_push_is_refused() {
    refused_format_rider(
        &[],
        &["push", "-d", "./a", "--to", "bolt://127.0.0.1:1"],
        "push does not take --snapshot-format",
    );
}

#[cfg(feature = "pull")]
#[test]
fn test_a_preverb_snapshot_format_before_pull_is_refused() {
    refused_format_rider(
        &[],
        &[
            "pull",
            "--from",
            "n.env",
            "--query",
            "MATCH (n) RETURN n",
            "-d",
            "./a",
        ],
        "pull does not take --snapshot-format",
    );
}

#[cfg(feature = "serve")]
#[test]
fn test_a_preverb_snapshot_format_before_serve_names_the_post_verb_spelling() {
    refused_format_rider(
        &[],
        &["serve", "--database", "./a"],
        "serve does not take --snapshot-format before the verb \
         (try: relate serve --database PATH --snapshot-format F)",
    );
}

/// The ordered walk (REL8-2959's, extended): the access fence answers
/// before the format flag, the store redirect before it too.
#[test]
fn test_the_access_fence_answers_before_a_preverb_snapshot_format() {
    refused_format_rider(
        &["--read-only"],
        &["clone", "a", "b"],
        "clone cannot be combined with a query or an access flag (--read-only)",
    );
}

/// The flag keeps its meaning on the statement session — the refusal is
/// the lifecycle verbs', not the flag's.
#[test]
fn test_the_snapshot_format_flag_still_takes_effect_on_a_statement_session() {
    let home = tempfile::tempdir().expect("tempdir");
    let db = home.path().join("db");
    let (status, _stdout, stderr) = run_cli(
        Opts::new(&[
            "--snapshot-format",
            "json",
            "query",
            "-d",
            db.to_str().unwrap(),
            "-c",
            "CREATE (:A)",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(db.join("graph.json").exists(), "the store is JSON");
}

/// REL8-1207's second symptom, already fixed by REL8-2959 and pinned
/// here: a pre-verb `--read-only` before `push` is a usage error, never a
/// silently-dropped fence on a verb that opens its source.
#[cfg(feature = "push")]
#[test]
fn test_a_preverb_read_only_before_push_is_a_usage_error() {
    let home = tempfile::tempdir().expect("tempdir");
    let (status, _stdout, stderr) = run_cli(
        Opts::new(&[
            "--read-only",
            "push",
            "-d",
            "./a",
            "--to",
            "bolt://127.0.0.1:1",
        ])
        .in_home(home.path()),
    );
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("push cannot be combined with a query or an access flag (--read-only)"),
        "{stderr}"
    );
}
