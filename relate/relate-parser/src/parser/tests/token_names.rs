// ADR-1027: a label, relationship type or property key read from the query
// text is a valid token name, refused at the name's token; a name that makes
// no token (a map-literal key, a variable, an alias) is not.

use super::*;

/// The refusal at `statement`, which must fail: its message and the 1-based
/// column of the token it points at.
fn refusal(statement: &str) -> (String, usize) {
    let error =
        parse_with_options(statement, crate::lexer::ParseOptions::default()).expect_err(statement);
    (error.message.clone(), error.col)
}

#[test]
fn an_empty_name_is_refused_at_its_token_in_every_token_position() {
    for (statement, column) in [
        ("CREATE (:``)", 10),
        ("CREATE ()-[:``]->()", 13),
        ("CREATE ({``: 1})", 10),
        ("CREATE ({'': 1})", 10),
        ("MATCH (n) WHERE n.`` = 1 RETURN n", 19),
        ("MATCH (n) RETURN n {.``}", 22),
        ("MATCH (n) SET n.`` = 1", 17),
        ("MATCH (n) SET n:``", 17),
        ("MATCH (n:A|``) RETURN n", 12),
        ("MATCH (n) WHERE PROPERTY_EXISTS(n, ``) RETURN n", 36),
        ("MATCH (n:A) USING INDEX n:A(``) WHERE n.x = 1 RETURN n", 29),
    ] {
        let (message, at) = refusal(statement);
        assert!(
            message.starts_with(
                "42I11: '' is not a valid token name. Token names cannot be empty or contain any null-bytes."
            ),
            "{statement}: {message}"
        );
        assert_eq!(at, column, "{statement}");
    }
}

#[test]
fn a_null_byte_name_is_refused_like_an_empty_one() {
    let (message, _) = refusal("CREATE (:`a\0b`)");
    assert!(message.contains("is not a valid token name"), "{message}");
}

#[test]
fn a_name_that_makes_no_token_stays_accepted() {
    for statement in [
        "RETURN {``: 1} AS m",
        "RETURN 1 AS ``",
        "WITH 1 AS `` RETURN ``",
        "MATCH (``) RETURN ``",
        "RETURN {a: 1}[``]",
        "RETURN keys({``: 1})",
    ] {
        parse_ok(statement);
    }
}
