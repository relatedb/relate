//! The key grammar the shared map-literal body runs under — the one
//! vocabulary point its call sites differ on, kept in this leaf (the
//! least-common-ancestor home for a grammar consumed by `expressions`,
//! `patterns`, `schema`, and `expressions::collections`).

use crate::token::TokenType;

/// The key rules [`Parser::parse_map_literal`](super::Parser) runs under:
/// whether a quoted string-literal key is accepted, and whether a key names a
/// token (so it must also be a valid token name, ADR-1027).
///
/// A `<map literal>` *expression* takes [`MapKeyGrammar::NAME`]: a Cypher map
/// key is a name (an identifier, a keyword, or a backticked name), and a
/// quoted string-literal key (`RETURN {'a': 1}`) is a syntax error, as in
/// Neo4j. Schema-DDL `OPTIONS {...}` maps keep Relate's historical wider
/// reading, [`MapKeyGrammar::NAME_OR_STRING`], which additionally accepts a
/// quoted string-literal key. Pattern property maps (`CREATE (n {...})`)
/// read the same wider shape and name a property key:
/// [`MapKeyGrammar::PROPERTY_KEY`].
#[derive(Clone, Copy)]
pub(in crate::parser) struct MapKeyGrammar {
    /// A quoted string-literal key is accepted beside a schema name.
    strings: bool,
    /// Each key names a token, so it must be a valid token name.
    names_token: bool,
}

impl MapKeyGrammar {
    /// Keys are schema names only — the map-literal expression grammar.
    pub(in crate::parser) const NAME: Self = Self {
        strings: false,
        names_token: false,
    };
    /// Schema names plus quoted string-literal keys — the `OPTIONS` map grammar.
    pub(in crate::parser) const NAME_OR_STRING: Self = Self {
        strings: true,
        names_token: false,
    };
    /// [`MapKeyGrammar::NAME_OR_STRING`] for a pattern property map, whose
    /// keys name property keys.
    pub(in crate::parser) const PROPERTY_KEY: Self = Self {
        strings: true,
        names_token: true,
    };

    /// True when a token of type `ty` can open a map key under this
    /// grammar. Any other token falls to the key-position rejection.
    pub(in crate::parser) fn accepts(self, ty: TokenType) -> bool {
        ty.is_schema_name() || (self.strings && ty == TokenType::String)
    }

    /// True when a key read under this grammar names a property key, so
    /// it must be a valid token name.
    pub(in crate::parser) fn names_token(self) -> bool {
        self.names_token
    }

    /// The `expected …` text of the key-rejection error, naming what this
    /// grammar accepts.
    pub(in crate::parser) fn expected(self) -> &'static str {
        if self.strings {
            "expected map key (identifier or string)"
        } else {
            "expected map key (identifier)"
        }
    }
}
