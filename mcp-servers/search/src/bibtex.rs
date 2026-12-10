//! Deterministic BibTeX key generation, LaTeX escaping, and entry rendering for
//! web pages, academic papers (arXiv & Semantic Scholar), and patents.

use harness_core::{CitationSourceKind, NormalizedCitation};

const STOP_WORDS: &[&str] = &[
    "a", "an", "and", "as", "at", "by", "for", "from", "in", "into", "of", "on", "or", "the",
    "to", "using", "via", "with",
];

/// Generates a deterministic, ASCII-safe BibTeX citation key (`<author><year><keyword>`).
#[must_use]
pub fn generate_cite_key(
    authors: &[String],
    year: Option<u16>,
    title: &str,
    identifier: Option<&str>,
    source_kind: CitationSourceKind,
) -> String {
    if source_kind == CitationSourceKind::Patent {
        if let Some(id) = identifier {
            let cleaned: String = id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect();
            if !cleaned.is_empty() {
                return format!("patent_{cleaned}");
            }
        }
    }

    let author_part = authors
        .first()
        .and_then(|a| extract_surname(a))
        .unwrap_or_else(|| match source_kind {
            CitationSourceKind::Arxiv => "arxiv".to_owned(),
            CitationSourceKind::SemanticScholar => "paper".to_owned(),
            CitationSourceKind::Patent => "patent".to_owned(),
            CitationSourceKind::OpenSource => "oss".to_owned(),
            CitationSourceKind::Standard => "std".to_owned(),
            CitationSourceKind::Web => "web".to_owned(),
        });

    let year_part = year.map_or_else(|| "nd".to_owned(), |y| y.to_string());
    let title_word = extract_title_keyword(title).unwrap_or_else(|| "ref".to_owned());

    format!("{author_part}{year_part}{title_word}")
}

/// Renders a valid BibTeX entry for a [`NormalizedCitation`] (ignoring any pre-existing `bibtex` field).
#[must_use]
pub fn format_bibtex(citation: &NormalizedCitation) -> String {
    let entry_type = match citation.source_kind {
        CitationSourceKind::Arxiv => "misc",
        CitationSourceKind::SemanticScholar => {
            if citation
                .venue_or_publisher
                .as_deref()
                .is_some_and(|v| v.to_ascii_lowercase().contains("proc") || v.to_ascii_lowercase().contains("conf"))
            {
                "inproceedings"
            } else {
                "article"
            }
        }
        CitationSourceKind::Patent => "patent",
        CitationSourceKind::Web | CitationSourceKind::Standard | CitationSourceKind::OpenSource => {
            "misc"
        }
    };

    let mut fields: Vec<(&str, String)> = Vec::new();
    fields.push(("title", escape_bibtex(&citation.title)));

    if !citation.authors.is_empty() {
        let joined = citation
            .authors
            .iter()
            .map(|a| escape_bibtex(a))
            .collect::<Vec<_>>()
            .join(" and ");
        fields.push(("author", joined));
    }

    if let Some(year) = citation.year {
        fields.push(("year", year.to_string()));
    }

    match citation.source_kind {
        CitationSourceKind::Arxiv => {
            if let Some(id) = &citation.identifier {
                let bare = id.strip_prefix("arXiv:").unwrap_or(id);
                fields.push(("eprint", escape_bibtex(bare)));
                fields.push(("archivePrefix", "arXiv".to_owned()));
            }
            if let Some(venue) = &citation.venue_or_publisher {
                if !venue.trim().is_empty() {
                    fields.push(("primaryClass", escape_bibtex(venue)));
                }
            }
        }
        CitationSourceKind::SemanticScholar => {
            if let Some(venue) = &citation.venue_or_publisher {
                if !venue.trim().is_empty() {
                    let key = if entry_type == "inproceedings" {
                        "booktitle"
                    } else {
                        "journal"
                    };
                    fields.push((key, escape_bibtex(venue)));
                }
            }
            if let Some(id) = &citation.identifier {
                if id.contains('/') {
                    fields.push(("doi", escape_bibtex(id)));
                } else {
                    fields.push(("note", escape_bibtex(id)));
                }
            }
        }
        CitationSourceKind::Patent => {
            if let Some(id) = &citation.identifier {
                fields.push(("number", escape_bibtex(id)));
            }
            if let Some(assignee) = &citation.venue_or_publisher {
                if !assignee.trim().is_empty() {
                    fields.push(("holder", escape_bibtex(assignee)));
                }
            }
        }
        CitationSourceKind::Web | CitationSourceKind::Standard | CitationSourceKind::OpenSource => {
            if let Some(pub_name) = &citation.venue_or_publisher {
                if !pub_name.trim().is_empty() {
                    fields.push(("howpublished", escape_bibtex(pub_name)));
                }
            }
        }
    }

    if !citation.url.trim().is_empty() {
        fields.push(("url", escape_bibtex(&citation.url)));
    }

    let mut out = format!("@{entry_type}{{{},\n", citation.cite_key);
    for (idx, (k, v)) in fields.iter().enumerate() {
        let comma = if idx + 1 < fields.len() { "," } else { "" };
        out.push_str(&format!("  {k} = {{{v}}}{comma}\n"));
    }
    out.push('}');
    out
}

/// Concatenates a slice of [`NormalizedCitation`] entries into a single `.bib` bundle.
#[must_use]
pub fn bundle_bibtex(citations: &[NormalizedCitation]) -> String {
    citations
        .iter()
        .map(|c| c.bibtex.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Escapes BibTeX special characters cleanly.
#[must_use]
pub fn escape_bibtex(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str(r"\&"),
            '%' => out.push_str(r"\%"),
            '_' => out.push_str(r"\_"),
            '#' => out.push_str(r"\#"),
            '$' => out.push_str(r"\$"),
            '{' => out.push_str(r"\{"),
            '}' => out.push_str(r"\}"),
            '\n' | '\r' | '\t' => out.push(' '),
            other => out.push(other),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn extract_surname(author: &str) -> Option<String> {
    let trimmed = author.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw_surname = if let Some((before_comma, _)) = trimmed.split_once(',') {
        before_comma.trim()
    } else {
        trimmed.split_whitespace().last().unwrap_or(trimmed)
    };
    let clean: String = raw_surname
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn extract_title_keyword(title: &str) -> Option<String> {
    for token in title.split(|c: char| !c.is_ascii_alphanumeric()) {
        let lower = token.to_ascii_lowercase();
        if lower.len() >= 3 && !STOP_WORDS.contains(&lower.as_str()) {
            return Some(lower);
        }
    }
    None
}
