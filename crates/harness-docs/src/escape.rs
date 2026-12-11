//! Typst markup escaping and safe raw-code emission.
//!
//! Every string that originates from an LLM, a user draft, a CSV cell, or a
//! diagnostic must pass through this module before it is interpolated into a
//! Typst source template. The helpers are deliberately conservative: they may
//! lose exotic control characters, but they must never let untrusted text
//! change the structure of the surrounding Typst document.

/// Characters that carry structural meaning in Typst markup.
const MARKUP_SPECIALS: &[char] = &[
    '\\', '`', '#', '$', '@', '<', '>', '*', '_', '[', ']', '{', '}', '~', '=', '+', '/',
];

fn is_disallowed_control(character: char) -> bool {
    character.is_control() && character != '\n' && character != '\t'
}

/// Escapes arbitrary prose so Typst treats it as literal text.
///
/// The function escapes every structural markup character and removes NUL and
/// other non-printable control characters (while preserving tabs and newlines).
/// The result can be interpolated directly into a Typst markup block.
#[must_use]
pub fn escape_typst_markup(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for character in input.chars() {
        if is_disallowed_control(character) {
            continue;
        }
        if MARKUP_SPECIALS.contains(&character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Emits `content` as a Typst raw code block with a fence that cannot be
/// terminated by the payload itself.
///
/// The fence is always at least three backticks long and is one character
/// longer than the longest backtick run inside `content`, so arbitrary code
/// snippets (including Markdown fences) can never escape the block. Control
/// characters other than tabs and newlines are stripped for compile safety.
#[must_use]
pub fn raw_code_block(language: Option<&str>, content: &str) -> String {
    let mut longest_run = 0usize;
    let mut current_run = 0usize;
    for character in content.chars() {
        if character == '`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }

    let fence_length = (longest_run + 1).max(3);
    let fence = "`".repeat(fence_length);

    let mut block = String::new();
    block.push_str(&fence);
    if let Some(language) = language {
        let language: String = language
            .chars()
            .take_while(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '_')
            })
            .take(32)
            .collect();
        block.push_str(&language);
    }
    block.push('\n');
    for character in content.chars() {
        if is_disallowed_control(character) {
            continue;
        }
        block.push(character);
    }
    if !block.ends_with('\n') {
        block.push('\n');
    }
    block.push_str(&fence);
    block
}

#[cfg(test)]
mod tests {
    use super::{escape_typst_markup, raw_code_block};

    #[test]
    fn escapes_every_structural_character() {
        let raw = r"\ ` # $ @ < > * _ [ ] { } ~ = + /";
        let escaped = escape_typst_markup(raw);

        for token in [
            r"\\", r"\`", r"\#", r"\$", r"\@", r"\<", r"\>", r"\*", r"\_", r"\[", r"\]", r"\{",
            r"\}", r"\~", r"\=", r"\+", r"\/",
        ] {
            assert!(
                escaped.contains(token),
                "expected {token:?} inside {escaped:?}"
            );
        }
    }

    #[test]
    fn strips_nul_and_non_printable_controls() {
        let escaped = escape_typst_markup("a\0b\u{1}c\t\n");
        assert_eq!(escaped, "abc\t\n");
    }

    #[test]
    fn preserves_plain_text_unchanged() {
        let text = "Normal engineering prose with 42 numbers and a comma.";
        assert_eq!(escape_typst_markup(text), text);
    }

    #[test]
    fn raw_code_block_outgrows_embedded_fences() {
        let payload = "before\n```\nafter";
        let block = raw_code_block(Some("text"), payload);

        assert!(
            block.starts_with("````text\n"),
            "unexpected opening: {block}"
        );
        assert!(block.ends_with("\n````"), "unexpected closing: {block}");
        assert!(block.contains("```"));
    }

    #[test]
    fn raw_code_block_handles_missing_language_and_newline() {
        let block = raw_code_block(None, "let x = 1;");
        assert!(block.starts_with("```\n"));
        assert!(block.ends_with("\n```"));
    }

    #[test]
    fn raw_code_block_strips_nul() {
        let block = raw_code_block(Some("rust"), "fn main() {}\0");
        assert!(!block.contains('\0'));
    }

    #[test]
    fn raw_code_block_sanitizes_language_token() {
        let block = raw_code_block(Some("rust\n```\n#let evil = 1"), "let x = 1;");
        assert!(block.starts_with("```rust\n"), "unexpected block: {block}");
        assert!(!block.contains("#let"));
    }
}
