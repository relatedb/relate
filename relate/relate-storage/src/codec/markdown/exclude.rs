//! The vault-admission exclusion set (ADR-0804): the one compiled form
//! of the store's declared `markdown.exclude` patterns, consulted by
//! every walk role — the load's parse, the guards, the checkpoint's
//! census and plan, the journal, and the pruning. The patterns arrive
//! validated and canonicalized from the store config's one reader (or
//! from the engine-authored sidecar, which records the load's resolved
//! list); compiling is total over strings, so no consumer has a failure
//! mode to fall back from — a pattern that would not validate simply
//! matches nothing (walked paths carry no `..` or backslash bytes).

use super::manifest::VaultManifest;
use relate_markdown as md;

/// One compiled `markdown.exclude` pattern, as its `/`-separated
/// segments: a whole `**` segment (zero or more path segments) or one
/// segment's wildcard text (`*` within the segment, `?` one character,
/// every other character literal — case-sensitive, the way path bytes
/// are).
#[derive(Debug, PartialEq, Eq)]
enum PatternSegment {
    DoubleStar,
    Chars(String),
}

/// One compiled `markdown.exclude` pattern: its declared canonical
/// spelling (the manifest's record, the frozen publication value)
/// beside both compilations of it — the byte-exact form the walk
/// matches and the case-folded form the write gate consults — so the
/// three facts of one pattern can never desync; the set is one list
/// of these, never three index-parallel lists.
#[derive(Debug, PartialEq, Eq)]
struct CompiledPattern {
    declared: String,
    exact: Vec<PatternSegment>,
    /// The same pattern under the codec's identity fold — compiled
    /// once here, never re-folded per gate check.
    folded: Vec<PatternSegment>,
}

/// The exclusion set — the compiled form of the store's
/// `markdown.exclude` list (ADR-0804), and the open's **resolved
/// admission carrier**: one compile per open (the load's walk and the
/// dirty-WAL guard share the one value, never a re-compile per role),
/// one `CompiledPattern` per declared pattern. [`Self::none`] is every
/// walk over engine-owned state (the checkpoint journal's own
/// directory, through the engine-owned-tree enumeration) and the
/// empty half of every store that declares no list; it is the one
/// spelling of the empty set (no `Default` — one constructor per
/// fact, and [`Self::of`] short-circuits an empty input to it). The
/// write gate's [`Self::excludes_case_folded`] consults each
/// pattern's folded half; the walk's [`Self::excludes`] stays
/// byte-exact, the matching semantics ADR-0804 §2 documents.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct VaultExclusions {
    patterns: Vec<CompiledPattern>,
}

impl VaultExclusions {
    /// The empty set: nothing excluded, the pre-ADR-0804 walk exactly.
    pub(crate) const fn none() -> Self {
        Self {
            patterns: Vec::new(),
        }
    }

    /// Compile the declared patterns — the canonical spellings the
    /// config reader (or the sidecar that recorded a load's resolution)
    /// produced, never a re-derived form. An empty input list is the
    /// empty set: short-circuited to [`Self::none`], so the empty fact
    /// has exactly one constructor.
    pub(crate) fn of(patterns: &[String]) -> Self {
        if patterns.is_empty() {
            return Self::none();
        }
        let compile = |spelled: &str| -> Vec<PatternSegment> {
            spelled
                .split('/')
                .map(|segment| {
                    if segment == "**" {
                        PatternSegment::DoubleStar
                    } else {
                        PatternSegment::Chars(segment.to_string())
                    }
                })
                .collect()
        };
        Self {
            patterns: patterns
                .iter()
                .map(|declared| CompiledPattern {
                    declared: declared.clone(),
                    exact: compile(declared),
                    folded: compile(&md::fold_case(declared)),
                })
                .collect(),
        }
    }

    /// The set a sidecar's manifest records (ADR-0804) — the one
    /// resolution every walk role beyond the load itself consults:
    /// the recorded list, or the empty set when the store has no
    /// sidecar yet (nothing recorded, nothing excluded).
    pub(super) fn of_manifest(manifest: Option<&VaultManifest>) -> Self {
        match manifest {
            Some(manifest) => Self::of(&manifest.exclude),
            None => Self::none(),
        }
    }

    /// The declared spellings, canonical form — the manifest's record
    /// and the frozen publication value (what the file said, never a
    /// re-derivation from the compiled segments). A projection that
    /// materializes the list the two record shapes consume (the
    /// manifest's `exclude` vector, the publication cut's slice).
    pub(crate) fn declared(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|pattern| pattern.declared.clone())
            .collect()
    }

    /// Whether `path` — a walked vault-relative path — is excluded:
    /// some pattern matches the path or one of its ancestor
    /// directories, so a pattern naming a directory keeps its whole
    /// subtree out of the walk (ADR-0804 decision 2).
    pub(super) fn excludes(&self, path: &str) -> bool {
        self.matches_in(|pattern| &pattern.exact, path)
    }

    /// The write gate's fold-aware safety match (ADR-0804 decision 5,
    /// the filesystem-reality half): a case-insensitive — or
    /// normalizing — filesystem makes a case- or normalization-variant
    /// planned path land **inside** the excluded subtree physically,
    /// where the next open's walk enumerates it under the excluded
    /// spelling and drops it, the silent loss the gate exists to
    /// refuse. So the gate also tests the codec's identity fold
    /// ([`md::fold_case`], ADR-0647) of the planned path against each
    /// pattern's folded half. Fail-closed direction: it may refuse a
    /// case-variant write a case-sensitive filesystem would have kept —
    /// never pass one any filesystem drops. The walk's
    /// [`Self::excludes`] stays byte-exact, the matching semantics
    /// ADR-0804 §2 documents.
    pub(super) fn excludes_case_folded(&self, path: &str) -> bool {
        self.matches_in(|pattern| &pattern.folded, &md::fold_case(path))
    }

    /// The one match body both spellings share, over the compiled half
    /// each caller selects (the empty compiled set excludes nothing
    /// before the path pays segmentation; the common store — no
    /// `markdown.exclude` at all — never reaches it).
    fn matches_in(&self, compiled: fn(&CompiledPattern) -> &[PatternSegment], path: &str) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let segments: Vec<&str> = path.split('/').collect();
        self.patterns
            .iter()
            .any(|pattern| pattern_matches(compiled(pattern), &segments))
    }
}

/// The one matcher (ADR-0804 decision 2), as a forward reachability
/// pass over the path's segments — linear in pattern segments × path
/// segments, never the exponential split enumeration a recursive `**`
/// backtracking would cost a deep path. `reachable[i]` is the set of
/// path positions the pattern's consumed segments can end at: a
/// literal segment steps a position when it matches that one path
/// segment, a `**` segment reaches every position from the earliest
/// live one onward (it consumes zero or more segments). The pattern
/// exhausting itself over ANY position — the whole path or a prefix —
/// is the ancestor rule: the path is excluded with the directory the
/// prefix names.
fn pattern_matches(pattern: &[PatternSegment], path: &[&str]) -> bool {
    let n = path.len();
    // Only position 0 is live before the first pattern segment.
    let mut reachable = vec![false; n + 1];
    reachable[0] = true;
    for segment in pattern {
        match segment {
            PatternSegment::DoubleStar => {
                // `**` consumes zero or more segments: every position
                // from the earliest live one onward is reachable — the
                // live set becomes one contiguous tail range.
                let Some(first) = reachable.iter().position(|live| *live) else {
                    return false;
                };
                for (position, live) in reachable.iter_mut().enumerate() {
                    *live = position >= first;
                }
            }
            PatternSegment::Chars(one) => {
                let mut next = vec![false; n + 1];
                for (position, live) in reachable.iter().enumerate() {
                    if *live && position < n && segment_matches(one, path[position]) {
                        next[position + 1] = true;
                    }
                }
                reachable = next;
            }
        }
        if !reachable.iter().any(|live| *live) {
            return false;
        }
    }
    // Pattern exhausted over any position — the whole path, or a
    // prefix (the ancestor rule).
    reachable.iter().any(|live| *live)
}

/// One segment's wildcard match: `*` any run within the segment, `?`
/// exactly one character, every other character literal — the classic
/// backtracking scan, never crossing a `/` (segments were split on it).
fn segment_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    // The last `*` seen and the text position it consumed up to — the
    // backtrack point when a later literal fails.
    let (mut star, mut mark) = (None, 0usize);
    while ti < text.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(at) = star {
            // Retry from the last `*`, letting it absorb one more char.
            pi = at + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn excludes(patterns: &[&str], path: &str) -> bool {
        let owned: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
        VaultExclusions::of(&owned).excludes(path)
    }

    #[test]
    fn an_exact_path_matches_itself_and_nothing_else() {
        assert!(excludes(&["Person/Ada.md"], "Person/Ada.md"));
        assert!(!excludes(&["Person/Ada.md"], "Person/Grace.md"));
        assert!(!excludes(&["Person/Ada.md"], "Person/Ada/Note.md"));
    }

    #[test]
    fn a_bare_directory_name_excludes_its_whole_subtree() {
        assert!(excludes(&["inbox"], "inbox/Clip.md"));
        assert!(excludes(&["inbox"], "inbox/nested/Clip.md"));
        assert!(!excludes(&["inbox"], "inboxy/Clip.md"));
        assert!(!excludes(&["inbox"], "Person/Ada.md"));
        // The same subtree, spelled with an explicit `**`.
        assert!(excludes(&["inbox/**"], "inbox/Clip.md"));
        assert!(excludes(&["inbox/**"], "inbox/nested/Clip.md"));
        assert!(!excludes(&["inbox/**"], "Person/Ada.md"));
    }

    #[test]
    fn a_star_stays_inside_its_segment() {
        // `*.md` matches root files only: `*` never crosses a `/`, and
        // the prefix rule never reaches a deeper file through a
        // shorter path.
        assert!(excludes(&["*.md"], "Notes.md"));
        assert!(!excludes(&["*.md"], "Person/Ada.md"));
        // `**/*.md` reaches every depth, root included: a `**` segment
        // may consume zero segments.
        assert!(excludes(&["**/*.md"], "Notes.md"));
        assert!(excludes(&["**/*.md"], "Person/Ada.md"));
        assert!(excludes(&["**/*.md"], "a/b/c/Ada.md"));
        // `drafts/*.md` admits the subtree below its matched segment:
        // it does not match `drafts/sub/Note.md` at any depth.
        assert!(excludes(&["drafts/*.md"], "drafts/Note.md"));
        assert!(!excludes(&["drafts/*.md"], "drafts/sub/Note.md"));
    }

    #[test]
    fn a_directory_wildcard_excludes_the_subtree_under_what_it_matched() {
        // `Person/*` matches the ancestor `Person/sub`, so the whole
        // subtree under every direct child goes too — exclusion is
        // hereditary downward (ADR-0804 decision 2).
        assert!(excludes(&["Person/*"], "Person/Ada.md"));
        assert!(excludes(&["Person/*"], "Person/sub/Ada.md"));
        assert!(!excludes(&["Person/*"], "Team/Ada.md"));
    }

    #[test]
    fn a_question_mark_matches_exactly_one_character() {
        assert!(excludes(&["Person/Ad?.md"], "Person/Ada.md"));
        assert!(excludes(&["Person/Ad?.md"], "Person/Add.md"));
        // Exactly one: a segment one char longer does not match.
        assert!(!excludes(&["Person/Ad?.md"], "Person/Adddd.md"));
        assert!(!excludes(&["Person/Ad?.md"], "Person/Ad.md"));
    }

    /// The write gate's fold-aware half (ADR-0804 decision 5): a
    /// case-variant — or normalization-variant — planned path matches
    /// the folded patterns, because a case-insensitive filesystem
    /// lands it inside the excluded subtree physically. The walk's
    /// `excludes` stays byte-exact beside it.
    #[test]
    fn the_fold_aware_match_catches_case_and_normalization_variants() {
        let owned = vec!["inbox/**".to_string()];
        let exclusions = VaultExclusions::of(&owned);
        // The walk's byte-exact half: the variant is NOT excluded.
        assert!(!exclusions.excludes("INBOX/Clip.md"));
        // The gate's folded half: it IS caught.
        assert!(exclusions.excludes_case_folded("INBOX/Clip.md"));
        assert!(exclusions.excludes_case_folded("Inbox/Clip.md"));
        // A normalization variant (composed vs decomposed) folds equal.
        let owned = vec!["caf\u{e9}/**".to_string()];
        let exclusions = VaultExclusions::of(&owned);
        assert!(!exclusions.excludes("cafe\u{301}/Clip.md"));
        assert!(exclusions.excludes_case_folded("cafe\u{301}/Clip.md"));
        // A path no spelling of the patterns reaches matches neither.
        let owned = vec!["inbox/**".to_string()];
        let exclusions = VaultExclusions::of(&owned);
        assert!(!exclusions.excludes("Person/Ada.md"));
        assert!(!exclusions.excludes_case_folded("Person/Ada.md"));
    }

    #[test]
    fn matching_is_case_sensitive_the_way_path_bytes_are() {
        assert!(!excludes(&["Inbox/**"], "inbox/Clip.md"));
        assert!(excludes(&["Inbox/**"], "Inbox/Clip.md"));
    }

    #[test]
    fn a_lone_double_star_excludes_everything() {
        for path in ["Notes.md", "Person/Ada.md", "a/b/c/Ada.md"] {
            assert!(excludes(&["**"], path), "{path}");
        }
    }

    /// A pathological pattern — many `**` segments over a deep path —
    /// answers in linear time: the matcher is a reachability pass, not
    /// the exponential split enumeration recursion would cost (the
    /// security review's resource-exhaustion finding). Ten `**` over a
    /// sixty-segment path is instant either way; the pin is that it
    /// terminates and answers at all, where the recursive form's step
    /// count was C(n+k, k).
    #[test]
    fn a_many_double_star_pattern_matches_a_deep_path_in_linear_time() {
        let pattern = "**/**/**/**/**/**/**/**/**/*.md".to_string();
        let mut deep: Vec<&str> = (0..59)
            .map(|i| Box::leak(format!("seg{i}").into_boxed_str()) as &str)
            .collect();
        deep.push("note.md");
        let path = deep.join("/");
        let owned = vec![pattern];
        // Excludes: the `**` ladder swallows any depth and `*.md` needs
        // the last segment — both halves of the answer are the pin.
        assert!(VaultExclusions::of(&owned).excludes(&path));
        let flat = "note.md";
        assert!(VaultExclusions::of(&owned).excludes(flat));
    }

    #[test]
    fn the_empty_set_excludes_nothing() {
        assert!(!VaultExclusions::none().excludes("Person/Ada.md"));
        assert!(!VaultExclusions::of(&[]).excludes("Person/Ada.md"));
        // The one-constructor rule, pinned: `of` over an empty input
        // list and `none` build the same value, never two spellings
        // of the empty fact callers could pick between.
        assert_eq!(VaultExclusions::of(&[]), VaultExclusions::none());
    }

    #[test]
    fn several_patterns_are_one_union() {
        let patterns = ["inbox", "drafts/*.md", "**/tmp/**"];
        assert!(excludes(&patterns, "inbox/Clip.md"));
        assert!(excludes(&patterns, "drafts/Note.md"));
        assert!(excludes(&patterns, "Person/tmp/x.md"));
        assert!(!excludes(&patterns, "Person/Ada.md"));
    }
}
