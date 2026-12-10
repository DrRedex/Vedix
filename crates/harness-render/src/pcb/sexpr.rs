//! Zero-copy KiCad S-expression tokenizer and minimal AST parser.

use std::borrow::Cow;

use crate::RenderError;

/// A node in a KiCad S-expression tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SExpr<'a> {
    Atom(&'a str),
    Quoted(Cow<'a, str>),
    List(Vec<SExpr<'a>>),
}

impl<'a> SExpr<'a> {
    /// Returns the head symbol if this is a non-empty list whose first element is an atom.
    #[must_use]
    pub fn head(&self) -> Option<&str> {
        match self {
            Self::List(items) => match items.first()? {
                Self::Atom(sym) => Some(sym),
                _ => None,
            },
            _ => None,
        }
    }

    /// Returns child slice if this is a list, or empty slice otherwise.
    #[must_use]
    pub fn items(&self) -> &[Self] {
        match self {
            Self::List(items) => items.as_slice(),
            _ => &[],
        }
    }

    /// Returns string content if this is an atom or quoted string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Atom(s) => Some(s),
            Self::Quoted(s) => Some(s.as_ref()),
            Self::List(_) => None,
        }
    }

    /// Parses this node as `f32` if it is an atom or quoted number.
    #[must_use]
    pub fn as_f32(&self) -> Option<f32> {
        self.as_str()?.parse::<f32>().ok()
    }

    /// Parses this node as `u32` if it is an atom or quoted integer.
    #[must_use]
    pub fn as_u32(&self) -> Option<u32> {
        self.as_str()?.parse::<u32>().ok()
    }

    /// Finds the first child list whose head symbol equals `tag`.
    #[must_use]
    pub fn find_child(&self, tag: &str) -> Option<&Self> {
        self.items().iter().find(|child| child.head() == Some(tag))
    }
}

/// Parses a KiCad S-expression document into an AST.
pub fn parse_sexpr(src: &str) -> Result<SExpr<'_>, RenderError> {
    let bytes = src.as_bytes();
    let mut idx = 0usize;
    skip_ws_and_comments(bytes, &mut idx);
    let expr = parse_node(src, bytes, &mut idx)?;
    skip_ws_and_comments(bytes, &mut idx);
    if idx < bytes.len() {
        return Err(RenderError::PcbParse(format!(
            "unexpected trailing token at byte {idx}"
        )));
    }
    Ok(expr)
}

fn skip_ws_and_comments(bytes: &[u8], idx: &mut usize) {
    while *idx < bytes.len() {
        let b = bytes[*idx];
        if b.is_ascii_whitespace() {
            *idx += 1;
        } else if b == b'#' {
            while *idx < bytes.len() && bytes[*idx] != b'\n' {
                *idx += 1;
            }
        } else {
            break;
        }
    }
}

fn parse_node<'a>(src: &'a str, bytes: &[u8], idx: &mut usize) -> Result<SExpr<'a>, RenderError> {
    skip_ws_and_comments(bytes, idx);
    if *idx >= bytes.len() {
        return Err(RenderError::PcbParse("unexpected EOF in S-expression".to_owned()));
    }

    match bytes[*idx] {
        b'(' => {
            *idx += 1;
            let mut items = Vec::new();
            loop {
                skip_ws_and_comments(bytes, idx);
                if *idx >= bytes.len() {
                    return Err(RenderError::PcbParse("unterminated '(' in S-expression".to_owned()));
                }
                if bytes[*idx] == b')' {
                    *idx += 1;
                    return Ok(SExpr::List(items));
                }
                items.push(parse_node(src, bytes, idx)?);
            }
        }
        b')' => Err(RenderError::PcbParse(format!(
            "unexpected ')' at byte {}",
            *idx
        ))),
        b'"' => parse_quoted(src, bytes, idx),
        _ => {
            let start = *idx;
            while *idx < bytes.len() {
                let b = bytes[*idx];
                if b.is_ascii_whitespace() || b == b'(' || b == b')' || b == b'"' {
                    break;
                }
                *idx += 1;
            }
            Ok(SExpr::Atom(&src[start..*idx]))
        }
    }
}

fn parse_quoted<'a>(src: &'a str, bytes: &[u8], idx: &mut usize) -> Result<SExpr<'a>, RenderError> {
    *idx += 1; // skip opening '"'
    let start = *idx;
    let mut has_escapes = false;

    while *idx < bytes.len() {
        match bytes[*idx] {
            b'\\' => {
                has_escapes = true;
                *idx += 2;
            }
            b'"' => {
                let raw = &src[start..*idx];
                *idx += 1;
                if !has_escapes {
                    return Ok(SExpr::Quoted(Cow::Borrowed(raw)));
                }
                let mut unescaped = String::with_capacity(raw.len());
                let mut chars = raw.chars();
                while let Some(ch) = chars.next() {
                    if ch == '\\' {
                        match chars.next() {
                            Some('n') => unescaped.push('\n'),
                            Some('r') => unescaped.push('\r'),
                            Some('t') => unescaped.push('\t'),
                            Some(other) => unescaped.push(other),
                            None => break,
                        }
                    } else {
                        unescaped.push(ch);
                    }
                }
                return Ok(SExpr::Quoted(Cow::Owned(unescaped)));
            }
            _ => *idx += 1,
        }
    }

    Err(RenderError::PcbParse(
        "unterminated quoted string in S-expression".to_owned(),
    ))
}
