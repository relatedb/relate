use super::*;
use relate_names::SmallName;

// ---- CIP-28 quantified path patterns ----

#[test]
fn test_qpp_quantifier_star_is_zero_or_more() {
    let q = qpp_quantifier("MATCH (x)((a)-->(b))*(y) RETURN 1");
    assert_eq!(q, PathQuantifier { min: 0, max: None });
}

#[test]
fn test_qpp_quantifier_plus_is_one_or_more() {
    let q = qpp_quantifier("MATCH (x)((a)-->(b))+(y) RETURN 1");
    assert_eq!(q, PathQuantifier { min: 1, max: None });
}

#[test]
fn test_qpp_quantifier_normalizes_empty_braces_to_zero_unbounded() {
    // `{,}` normalizes to `{0,}`.
    let q = qpp_quantifier("MATCH (x)((a)-->(b)){,}(y) RETURN 1");
    assert_eq!(q, PathQuantifier { min: 0, max: None });
}

#[test]
fn test_qpp_quantifier_fixed_braces_equivalent_to_matching_bounds() {
    // `{m,m}` is a fixed quantifier, same as `{m}`.
    let fixed = qpp_quantifier("MATCH (x)((a)-->(b)){2}(y) RETURN 1");
    let general = qpp_quantifier("MATCH (x)((a)-->(b)){2,2}(y) RETURN 1");
    assert_eq!(fixed, general);
    assert_eq!(
        fixed,
        PathQuantifier {
            min: 2,
            max: Some(2)
        }
    );
}

#[test]
fn test_qpp_quantifier_zero_upper_bound_rejected() {
    assert!(parse("MATCH (x)-[r]->{0}(y) RETURN 1").is_err());
    assert!(parse("MATCH (x)-[r]->{,0}(y) RETURN 1").is_err());
}

#[test]
fn test_qpp_quantifier_lower_exceeds_upper_rejected() {
    assert!(parse("MATCH (x)-[r]->{3,2}(y) RETURN 1").is_err());
}

#[test]
fn test_qpp_top_level_star_alone_is_minimum_node_count_zero() {
    // A lone star-quantified pattern has no guaranteed node.
    assert!(parse("MATCH ((a)-[]->(b))* RETURN 1").is_err());
    // But anchored on either side, it's fine (Form 2/3/4).
    assert!(parse("MATCH (x)((a)-[]->(b))* RETURN 1").is_ok());
    assert!(parse("MATCH ((a)-[]->(b))*(y) RETURN 1").is_ok());
}

#[test]
fn test_qpp_single_node_operand_is_minimum_path_length_zero() {
    // The operand must have a minimum path length > 0.
    assert!(parse("MATCH ((a)){1,5} RETURN 1").is_err());
}

#[test]
fn test_qpp_nested_quantification_rejected() {
    // No nesting, whether direct or through a quantified
    // relationship inside the operand.
    assert!(parse("MATCH (((a)-[b]->(c))*)+ RETURN 1").is_err());
    assert!(parse("MATCH ((a)-->(b)-[r]->*(c))+ RETURN 1").is_err());
}

#[test]
fn test_qpp_unquantified_parenthesized_pattern_juxtaposition() {
    // An unquantified parenthesized pattern juxtaposed with a quantified path
    // pattern flattens into the enclosing path's element list.
    let stmt = parse("MATCH ((a)-->(b)) ((x)-->(y))* RETURN x").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(mc) => {
            assert_eq!(mc.pattern[0].elements.len(), 4);
            assert!(matches!(mc.pattern[0].elements[0], PatternElement::Node(_)));
            assert!(matches!(
                mc.pattern[0].elements[1],
                PatternElement::Relationship(_)
            ));
            assert!(matches!(mc.pattern[0].elements[2], PatternElement::Node(_)));
            assert!(matches!(
                mc.pattern[0].elements[3],
                PatternElement::Quantified(_)
            ));
        }
        other => panic!("expected match, got {other:?}"),
    }
    assert!(parse("MATCH ((x)-->(y))* ((a)-->(b)) RETURN x").is_ok());
    assert!(parse("MATCH ((a)-->(b) WHERE a.x = 1) ((x)-->(y))* RETURN x").is_ok());
    // Connecting directly to a relationship or binding a sub-path variable on
    // a juxtaposed unquantified group remains a parse error.
    assert!(parse("MATCH ((a)-->(b))-->(c) RETURN a").is_err());
    assert!(parse("MATCH (a)-->((b)-->(c)) RETURN a").is_err());
    assert!(parse("MATCH (p = (a)-->(b)) ((x)-->(y))* RETURN x").is_err());
}

#[test]
fn test_subquery_bare_pattern_selectors_and_path_variables() {
    // Selector shorthand without MATCH inside EXISTS / COUNT.
    assert!(parse("MATCH (b) RETURN EXISTS { SHORTEST 1 (b)-->+(b)-->+(c) } AS exists").is_ok());
    assert!(parse(
        "MATCH (b) RETURN EXISTS { SHORTEST 1 ((b)-->+(`  b@0`)-->+(c) WHERE `  b@0` = b) } AS exists"
    )
    .is_ok());
    assert!(parse("MATCH (b) WHERE EXISTS { SHORTEST 1 (b)-->+(b)-->+(c) } RETURN b").is_ok());
    assert!(parse("MATCH (a) RETURN EXISTS { ANY (a)-->+(b) }").is_ok());
    assert!(parse("MATCH (a) RETURN EXISTS { ALL SHORTEST (a)-->+(b) }").is_ok());
    assert!(parse("MATCH (a) RETURN EXISTS { WALK (a)-->(b) }").is_ok());
    assert!(parse("MATCH (a) RETURN COUNT { SHORTEST 1 (a)-->+(b) }").is_ok());
    // Path variable shorthand without MATCH inside COUNT / EXISTS.
    assert!(parse("MATCH (a) WHERE COUNT { pt = (a)-[]->(b) } >= 5 RETURN a").is_ok());
    assert!(parse("MATCH (a) WHERE EXISTS { pt = (a)-[]->(b) WHERE b.x > 0 } RETURN a").is_ok());
    assert!(parse("MATCH (a) RETURN COUNT { pt = SHORTEST 1 (a)-->+(b) }").is_ok());
    // Selective selector on multi-pattern stays rejected inside bare-pattern subquery.
    assert!(parse("MATCH (a) RETURN EXISTS { SHORTEST 1 (a)-->+(b), (c)-->(d) }").is_err());
}

#[test]
fn test_match_all_shortest_path_functions() {
    assert!(parse("MATCH ALL shortestPath((a)-->(b)) RETURN *").is_ok());
    assert!(parse("MATCH ALL allShortestPaths((a)-->(b)) RETURN *").is_ok());
    assert!(parse("MATCH p = ALL shortestPath((a)-->(b)) RETURN p").is_ok());
    assert!(parse("MATCH ALL PATHS shortestPath((a)-->(b)) RETURN *").is_ok());
    // Selective selectors, explicit path modes, and explicit match modes stay rejected.
    assert!(parse("MATCH SHORTEST 1 shortestPath((a)-->(b)) RETURN *").is_err());
    assert!(parse("MATCH ANY shortestPath((a)-->(b)) RETURN *").is_err());
    assert!(parse("MATCH WALK shortestPath((a)-->(b)) RETURN *").is_err());
    assert!(parse("MATCH ALL WALK shortestPath((a)-->(b)) RETURN *").is_err());
    assert!(parse("MATCH REPEATABLE ELEMENTS ALL shortestPath((a)-->(b)) RETURN *").is_err());
}

#[test]
fn test_qpp_quantified_relationship_form5_lowers_to_var_length_rel_pattern() {
    // `-[r]->*` normalizes to an ordinary variable-length RelPattern,
    // not a `Quantified` element, and its bare-star default (0 or more)
    // differs from the legacy bracket form's bare-star default (1 or
    // more).
    let stmt = parse("MATCH (x)-[r:R]->*(y) RETURN 1").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(mc) => match &mc.pattern[0].elements[1] {
            PatternElement::Relationship(rp) => {
                assert_eq!(rp.length, RelLength::Quantified { min: 0, max: None });
            }
            other => panic!("expected a Relationship element, got {other:?}"),
        },
        other => panic!("expected match, got {other:?}"),
    }
}

#[test]
fn test_qpp_subpath_variable_inside_quantification_parses() {
    let stmt = parse("MATCH (x)(p2 = (a)-->(b))*(y) RETURN p2").unwrap();
    match &stmt.clauses[0] {
        Clause::Match(mc) => match &mc.pattern[0].elements[1] {
            PatternElement::Quantified(qpp) => {
                assert_eq!(
                    qpp.subpath_variable.as_ref(),
                    Some(&SmallName::from_name("p2"))
                );
            }
            other => panic!("expected a Quantified element, got {other:?}"),
        },
        other => panic!("expected match, got {other:?}"),
    }
}

#[test]
fn test_qpp_zero_lower_bound_braces_keep_their_bounds() {
    // Cypher 25 zero-lower-bound quantifiers: `{0,3}` is zero-or-more-up-to
    // 3, `{0,}` is the braces spelling of `*`. Both keep a zero lower
    // bound distinct from `+`/`{1,}`.
    let bounded = qpp_quantifier("MATCH (x)((a)-->(b)){0,3}(y) RETURN 1");
    assert_eq!(
        bounded,
        PathQuantifier {
            min: 0,
            max: Some(3)
        }
    );
    let unbounded = qpp_quantifier("MATCH (x)((a)-->(b)){0,}(y) RETURN 1");
    assert_eq!(unbounded, PathQuantifier { min: 0, max: None });
}
