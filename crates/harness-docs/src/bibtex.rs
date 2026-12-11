//! Deterministic, offline-safe BibTeX sanitization for Stage 1 reference bundles.
//!
//! LLM-authored BibTeX is frequently malformed: unbalanced braces, duplicate
//! cite keys, stray control characters, or values that would break the Typst
//! bibliography loader. [`sanitize_bibtex_bundle`] never panics. It salvages
//! every well-formed entry, drops malformed ones with a structured diagnostic,
//! and normalizes cite keys to the identifier alphabet Typst accepts.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// One structured diagnostic emitted while sanitizing a BibTeX bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BibtexDiagnostic {
    /// `"error"`, `"warning"`, or `"info"`.
    pub severity: String,
    /// Human-readable explanation of what was repaired or dropped.
    pub message: String,
    /// Raw cite key the diagnostic refers to, when one could be recovered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_key: Option<String>,
}

impl BibtexDiagnostic {
    fn error(message: impl Into<String>, entry_key: Option<String>) -> Self {
        Self {
            severity: "error".to_owned(),
            message: message.into(),
            entry_key,
        }
    }

    fn warning(message: impl Into<String>, entry_key: Option<String>) -> Self {
        Self {
            severity: "warning".to_owned(),
            message: message.into(),
            entry_key,
        }
    }

    fn info(message: impl Into<String>) -> Self {
        Self {
            severity: "info".to_owned(),
            message: message.into(),
            entry_key: None,
        }
    }
}

/// Sanitized, offline-safe BibTeX bundle plus diagnostics and key remapping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanitizedBibliography {
    /// Canonical BibTeX document safe for the Typst/Hayagriva parser.
    pub bibtex: String,
    /// Mapping from raw cite keys to canonical replacements (only when changed).
    #[serde(default)]
    pub cite_key_map: BTreeMap<String, String>,
    /// Diagnostics emitted while parsing and normalizing entries.
    #[serde(default)]
    pub diagnostics: Vec<BibtexDiagnostic>,
}

#[derive(Debug, Clone)]
struct ParsedEntry {
    entry_type: String,
    key: String,
    fields: Vec<(String, String)>,
}

/// Parses and normalizes an arbitrary BibTeX bundle without panicking.
///
/// The returned [`SanitizedBibliography::bibtex`] is always syntactically valid
/// BibTeX (possibly empty) and is safe to hand to `#bibliography(...)` in Typst.
#[must_use]
pub fn sanitize_bibtex_bundle(input: &str) -> SanitizedBibliography {
    let characters: Vec<char> = input.chars().collect();
    let mut result = SanitizedBibliography::default();
    let mut used_keys = BTreeSet::new();
    let mut entries: Vec<ParsedEntry> = Vec::new();
    let mut index = 0usize;

    while index < characters.len() {
        if characters[index] != '@' {
            index += 1;
            continue;
        }

        let at = index;
        index += 1;
        let type_start = index;
        while index < characters.len()
            && (characters[index].is_ascii_alphanumeric()
                || characters[index] == '_'
                || characters[index] == '-')
        {
            index += 1;
        }
        let raw_type: String = characters[type_start..index].iter().collect();

        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        if index >= characters.len() || (characters[index] != '{' && characters[index] != '(') {
            result.diagnostics.push(BibtexDiagnostic::error(
                format!("entry at character {at} is missing a `{{` or `(` delimiter"),
                None,
            ));
            index = next_entry_start(&characters, index).unwrap_or(characters.len());
            continue;
        }

        let open = characters[index];
        if let Some(end) = find_matching_close(&characters, index, open) {
            let body: String = characters[index + 1..end].iter().collect();
            index = end + 1;
            if let Some(entry) = parse_entry(
                &raw_type,
                &body,
                &mut used_keys,
                &mut result.diagnostics,
                &mut result.cite_key_map,
            ) {
                entries.push(entry);
            }
        } else {
            result.diagnostics.push(BibtexDiagnostic::error(
                format!("unterminated `@{raw_type}` entry"),
                None,
            ));
            index = next_entry_start(&characters, index + 1).unwrap_or(characters.len());
        }
    }

    if entries.is_empty() {
        if !result
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == "error")
        {
            result
                .diagnostics
                .push(BibtexDiagnostic::info("no bibliography entries were found"));
        }
        return result;
    }

    for entry in entries {
        result.bibtex.push('@');
        result.bibtex.push_str(&entry.entry_type);
        result.bibtex.push('{');
        result.bibtex.push_str(&entry.key);
        result.bibtex.push_str(",\n");
        for (name, value) in entry.fields {
            result.bibtex.push_str("  ");
            result.bibtex.push_str(&name);
            result.bibtex.push_str(" = ");
            result.bibtex.push_str(&value);
            result.bibtex.push_str(",\n");
        }
        result.bibtex.push_str("}\n\n");
    }
    result.bibtex = result.bibtex.trim_end().to_owned();
    result.bibtex.push('\n');
    result
}

fn parse_entry(
    raw_type: &str,
    body: &str,
    used_keys: &mut BTreeSet<String>,
    diagnostics: &mut Vec<BibtexDiagnostic>,
    cite_key_map: &mut BTreeMap<String, String>,
) -> Option<ParsedEntry> {
    let entry_type = raw_type.trim().to_ascii_lowercase();
    if entry_type.is_empty() {
        diagnostics.push(BibtexDiagnostic::error(
            "entry is missing a type name",
            None,
        ));
        return None;
    }
    if matches!(entry_type.as_str(), "comment" | "preamble" | "string") {
        diagnostics.push(BibtexDiagnostic::info(format!(
            "skipped `@{entry_type}` block"
        )));
        return None;
    }

    let (raw_key, field_source) = split_key_and_fields(body);
    let raw_key = raw_key.trim();
    let key = unique_key(raw_key, used_keys);

    if raw_key.is_empty() {
        diagnostics.push(BibtexDiagnostic::warning(
            "entry has an empty cite key; synthesized one",
            Some(key.clone()),
        ));
    } else if key != raw_key {
        diagnostics.push(BibtexDiagnostic::warning(
            format!("cite key `{raw_key}` was normalized to `{key}`"),
            Some(raw_key.to_owned()),
        ));
        cite_key_map
            .entry(raw_key.to_owned())
            .or_insert_with(|| key.clone());
    }

    let mut fields = Vec::new();
    for (name, value) in parse_fields(field_source) {
        match normalize_field(name, value) {
            Ok(pair) => fields.push(pair),
            Err(reason) => diagnostics.push(BibtexDiagnostic::warning(
                format!("dropped field from `{key}`: {reason}"),
                Some(key.clone()),
            )),
        }
    }

    Some(ParsedEntry {
        entry_type,
        key,
        fields,
    })
}

fn split_key_and_fields(body: &str) -> (&str, &str) {
    match find_top_level_byte(body, ',') {
        Some(index) => (&body[..index], &body[index + 1..]),
        None => (body, ""),
    }
}

fn parse_fields(source: &str) -> Vec<(&str, &str)> {
    let mut fields = Vec::new();
    for part in split_top_level(source, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(equals) = find_top_level_byte(part, '=') {
            let name = part[..equals].trim();
            let value = part[equals + 1..].trim();
            if !name.is_empty() && !value.is_empty() {
                fields.push((name, value));
            }
        }
    }
    fields
}

fn normalize_field(name: &str, value: &str) -> Result<(String, String), String> {
    let name: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let name = name.trim_matches('_').to_owned();
    if name.is_empty() {
        return Err("field name is empty".to_owned());
    }

    let value = value.trim();
    if value.is_empty() {
        return Err(format!("field `{name}` has an empty value"));
    }

    let inner = extract_inner(value);
    if !is_balanced(inner) {
        return Err(format!("field `{name}` has unbalanced braces"));
    }
    let inner = sanitize_control(inner);
    if inner.trim().is_empty() {
        return Err(format!("field `{name}` has an empty value"));
    }
    Ok((name, format!("{{{inner}}}")))
}

fn extract_inner(value: &str) -> &str {
    let length = value.len();
    if length >= 2 {
        let first = value.chars().next();
        let last = value.chars().next_back();
        if first == Some('{') && last == Some('}') && braces_wrap_whole(value) {
            return &value[1..length - 1];
        }
        if first == Some('"') && last == Some('"') && quotes_wrap_whole(value) {
            return &value[1..length - 1];
        }
    }
    value
}

fn braces_wrap_whole(value: &str) -> bool {
    let mut depth = 0i32;
    let mut escaped = false;
    let mut in_quote = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if in_quote {
            if character == '"' {
                in_quote = false;
            }
            continue;
        }
        match character {
            '"' => in_quote = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
                if depth == 0 {
                    return index + character.len_utf8() == value.len();
                }
            }
            _ => {}
        }
    }
    false
}

fn quotes_wrap_whole(value: &str) -> bool {
    let mut escaped = false;
    for (index, character) in value.char_indices().skip(1) {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' && index + 1 != value.len() {
            return false;
        }
    }
    true
}

fn is_balanced(value: &str) -> bool {
    let mut depth = 0i32;
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        match character {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn sanitize_control(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() && character != '\n' && character != '\t' {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn unique_key(raw: &str, used: &mut BTreeSet<String>) -> String {
    let base = sanitize_cite_key(raw, used.len() + 1);
    if used.insert(base.clone()) {
        return base;
    }

    let mut counter = 2usize;
    loop {
        let candidate = format!("{base}-{counter}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        counter += 1;
    }
}

fn sanitize_cite_key(raw: &str, fallback_index: usize) -> String {
    let mut key: String = raw
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '-'
            }
        })
        .collect();

    while key.starts_with('-') || key.starts_with('_') {
        key.remove(0);
    }
    while key.ends_with('-') || key.ends_with('_') {
        key.pop();
    }
    if key.is_empty() {
        key = format!("ref-{fallback_index}");
    }
    if key
        .chars()
        .next()
        .is_some_and(|character| character.is_ascii_digit())
    {
        key.insert_str(0, "ref-");
    }
    key
}

fn find_top_level_byte(input: &str, target: char) -> Option<usize> {
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;
    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if in_quote {
            if character == '"' {
                in_quote = false;
            }
            continue;
        }
        match character {
            '"' => in_quote = true,
            '{' => depth += 1,
            '}' => depth -= 1,
            _ if depth == 0 && character == target => return Some(index),
            _ => {}
        }
    }
    None
}

fn split_top_level(input: &str, separator: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut in_quote = false;
    let mut escaped = false;

    for (index, character) in input.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if in_quote {
            if character == '"' {
                in_quote = false;
            }
            continue;
        }
        match character {
            '"' => in_quote = true,
            '{' => depth += 1,
            '}' => depth -= 1,
            _ if depth == 0 && character == separator => {
                parts.push(&input[start..index]);
                start = index + separator.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn find_matching_close(characters: &[char], open_index: usize, open: char) -> Option<usize> {
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut in_quote = false;
    let mut index = open_index;

    while index < characters.len() {
        let character = characters[index];
        if character == '\\' {
            index += 2;
            continue;
        }
        if in_quote {
            if character == '"' {
                in_quote = false;
            }
        } else if open == '{' {
            match character {
                '"' => in_quote = true,
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        return None;
                    }
                    if brace_depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        } else {
            match character {
                '"' => in_quote = true,
                '{' => brace_depth += 1,
                '}' => {
                    brace_depth -= 1;
                    if brace_depth < 0 {
                        return None;
                    }
                }
                '(' => paren_depth += 1,
                ')' => {
                    paren_depth -= 1;
                    if paren_depth < 0 {
                        return None;
                    }
                    if paren_depth == 0 && brace_depth == 0 {
                        return Some(index);
                    }
                }
                _ => {}
            }
        }
        index += 1;
    }
    None
}

fn next_entry_start(characters: &[char], from: usize) -> Option<usize> {
    let mut only_whitespace = from == 0 || characters[from - 1] == '\n';
    for (offset, character) in characters[from..].iter().enumerate() {
        if *character == '@' && only_whitespace {
            return Some(from + offset);
        }
        if *character == '\n' {
            only_whitespace = true;
        } else if !character.is_whitespace() {
            only_whitespace = false;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::sanitize_bibtex_bundle;

    #[test]
    fn sanitizes_a_valid_entry() {
        let source = r"@article{smith2020,
            author = {Smith, John and Doe, Jane},
            title = {A {Nested} Title},
            journal = {Journal of Things},
            year = {2020}
        }";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("@article{smith2020,"));
        assert!(sanitized.bibtex.contains("title = {A {Nested} Title},"));
        assert!(sanitized
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != "error"));
    }

    #[test]
    fn deduplicates_and_normalizes_keys() {
        let source = r"@misc{dup, title = {One}}
            @misc{dup, title = {Two}}
            @misc{bad key!, title = {Three}}";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("@misc{dup,"));
        assert!(sanitized.bibtex.contains("@misc{dup-2,"));
        assert!(sanitized.bibtex.contains("@misc{bad-key,"));
        assert_eq!(
            sanitized.cite_key_map.get("dup").map(String::as_str),
            Some("dup-2")
        );
        assert_eq!(
            sanitized.cite_key_map.get("bad key!").map(String::as_str),
            Some("bad-key")
        );
    }

    #[test]
    fn recovers_after_unterminated_entry() {
        let source = r"@article{broken, title = {Unclosed
@misc{good, author = {Ghost, Gary}, title = {Recovered}, year = {2021}}";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("@misc{good,"));
        assert!(sanitized
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.severity == "error"));
    }

    #[test]
    fn drops_unbalanced_field_values() {
        let source = r#"@misc{ok, year = {2024}, title = "a { b"}"#;
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("year = {2024},"));
        assert!(!sanitized.bibtex.contains("title ="));
        assert!(sanitized
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unbalanced braces")));
    }

    #[test]
    fn swaps_quoted_values_into_braced_values() {
        let source = r#"@article{quoted, title = "A Quoted Title", year = 2022}"#;
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("title = {A Quoted Title},"));
        assert!(sanitized.bibtex.contains("year = {2022},"));
    }

    #[test]
    fn weird_values_and_keys_never_panic() {
        let source = "@misc{weird key!, title = {A # $ % @ & ~ _ ^ value}, note = {back\\slash {nested} 100%}}";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("@misc{weird-key,"));
        assert!(sanitized
            .bibtex
            .contains("title = {A # $ % @ & ~ _ ^ value},"));
    }

    #[test]
    fn parentheses_inside_braced_values_are_preserved() {
        let source = r"@misc{paren, title = {A ) ( B}, year = {2024}}";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("title = {A ) ( B},"));
        assert!(sanitized.bibtex.contains("year = {2024},"));
        assert!(sanitized
            .diagnostics
            .iter()
            .all(|diagnostic| diagnostic.severity != "error"));
    }

    #[test]
    fn empty_input_is_reported() {
        let sanitized = sanitize_bibtex_bundle("   \n\t ");

        assert!(sanitized.bibtex.is_empty());
        assert!(sanitized.cite_key_map.is_empty());
        assert_eq!(sanitized.diagnostics.len(), 1);
        assert_eq!(sanitized.diagnostics[0].severity, "info");
    }

    #[test]
    fn skips_meta_entries() {
        let source = r"@comment{ignore me}
            @string{jan = {January}}
            @misc{real, title = {Kept}}";
        let sanitized = sanitize_bibtex_bundle(source);

        assert!(sanitized.bibtex.contains("@misc{real,"));
        assert!(!sanitized.bibtex.contains("@comment"));
        assert!(!sanitized.bibtex.contains("@string"));
    }
}
