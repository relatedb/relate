//! The remediation block a failing Rust gate ends with: why the rule exists,
//! how to fix it, and where to escalate. The same shape as
//! `scripts/remediation.py` and `scripts/remediation.sh`, which print it for
//! script gates; nothing here decides a verdict.
//!
//! A gate keeps its text in one `block(..)` call (usually a `fn` or `LazyLock`
//! beside the check) and a test that runs [`assert_block`] on it, so the text
//! cannot be dropped without a red test.

const GATES_DOC: &str = "docs/testing/verification-gates.md";

/// The block, starting with a newline so it appends to a failure message.
pub fn block(gate: &str, rule: &str, fix: &str, escalate: &str) -> String {
    format!(
        "\n---- {gate} failed ----\nWhy it is a rule: {rule}\nHow to fix: {fix}\nEscalate when: {escalate}\nAll gates: {GATES_DOC}"
    )
}

/// A failure `message` followed by its remediation block.
pub fn with_block(message: &str, gate: &str, rule: &str, fix: &str, escalate: &str) -> String {
    format!("{message}{}", block(gate, rule, fix, escalate))
}

/// Panics unless `text` carries every part of a remediation block.
pub fn assert_block(text: &str) {
    for part in [
        "failed ----",
        "Why it is a rule: ",
        "How to fix: ",
        "Escalate when: ",
        GATES_DOC,
    ] {
        assert!(
            text.contains(part),
            "remediation block lacks `{part}`:\n{text}"
        );
    }
}

/// Prints a remediation block to stderr if the test panics while it is alive.
/// For a gate whose failures come from many `assert!`/`unwrap` sites: one
/// `let _fix = print_on_panic(block(..));` at the top of the test covers
/// them all, and the block lands after the panic message.
#[must_use = "bind it: the block prints when the guard drops during a panic"]
pub struct PrintOnPanic(String);

/// See [`PrintOnPanic`].
pub fn print_on_panic(block: String) -> PrintOnPanic {
    assert_block(&block);
    PrintOnPanic(block)
}

impl Drop for PrintOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("{}", self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_carries_why_how_escalation_and_the_gates_doc() {
        let text = with_block("it broke", "g", "ADR-1: why", "do this", "ask a human");
        assert!(text.starts_with("it broke\n---- g failed ----"));
        assert_block(&text);
        assert!(text.contains("Why it is a rule: ADR-1: why"));
        assert!(text.contains("How to fix: do this"));
        assert!(text.contains("Escalate when: ask a human"));
    }

    #[test]
    #[should_panic(expected = "remediation block lacks")]
    fn a_guard_refuses_a_block_without_the_parts() {
        let _fix = print_on_panic("only a message".to_string());
    }

    #[test]
    #[should_panic(expected = "remediation block lacks")]
    fn a_text_without_the_block_is_refused() {
        assert_block("peak RSS 3 exceeds 2");
    }
}
