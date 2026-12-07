//! A read-only tree over a YAML document that remembers where every scalar sits in the source.
//!
//! Rewriting `deployments.yaml` through serde would drop every comment and reformat the file, and
//! the author reviews that diff. Splicing new text into the exact byte ranges a YAML 1.2 parser
//! reports keeps everything else byte for byte. See D-042.

use std::ops::Range;

use saphyr_parser::{Event, Parser, ScalarStyle, Span};
use thiserror::Error;

#[derive(Debug, Error, PartialEq)]
pub enum YamlError {
    #[error("not valid YAML: {0}")]
    Syntax(String),
    #[error("line {line}: anchors and aliases are not supported in a file promptfs rewrites")]
    Alias { line: usize },
}

#[derive(Debug)]
pub enum Node {
    Scalar(Scalar),
    Map(Collection<(Scalar, Node)>),
    Seq(Collection<Node>),
}

#[derive(Debug)]
pub struct Scalar {
    pub value: String,
    pub style: ScalarStyle,
    /// Byte range in the source, quotes included.
    pub bytes: Range<usize>,
    pub line: usize,
}

#[derive(Debug)]
pub struct Collection<T> {
    pub items: Vec<T>,
    /// `{…}` or `[…]` rather than indentation.
    pub flow: bool,
    /// 1-indexed line of the first character.
    pub line: usize,
}

impl Node {
    /// The value under `key`, when this is a mapping holding it.
    pub fn get(&self, key: &str) -> Option<&Node> {
        match self {
            Node::Map(map) => map
                .items
                .iter()
                .find(|(k, _)| k.value == key)
                .map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_scalar(&self) -> Option<&Scalar> {
        match self {
            Node::Scalar(scalar) => Some(scalar),
            _ => None,
        }
    }

    /// The last line any part of this node occupies.
    pub fn last_line(&self) -> usize {
        match self {
            Node::Scalar(s) => s.line,
            Node::Map(m) => m.items.last().map_or(m.line, |(_, v)| v.last_line()),
            Node::Seq(s) => s.items.last().map_or(s.line, Node::last_line),
        }
    }

    pub fn first_line(&self) -> usize {
        match self {
            Node::Scalar(s) => s.line,
            Node::Map(c) => c.line,
            Node::Seq(c) => c.line,
        }
    }
}

/// Parses the first document of `src`. An empty document is an empty block mapping.
pub fn parse(src: &str) -> Result<Node, YamlError> {
    let events = Parser::new_from_str(src)
        .map(|item| item.map_err(|e| YamlError::Syntax(e.to_string())))
        .collect::<Result<Vec<_>, _>>()?;
    let offsets = CharOffsets::new(src);
    let mut events = events.into_iter().peekable();
    while let Some((event, span)) = events.next() {
        match event {
            Event::StreamStart | Event::DocumentStart(_) => continue,
            Event::StreamEnd | Event::DocumentEnd => break,
            _ => return build(event, span, &mut events, &offsets, src),
        }
    }
    Ok(Node::Map(Collection {
        items: Vec::new(),
        flow: false,
        line: 1,
    }))
}

type Events<'a> = std::iter::Peekable<std::vec::IntoIter<(Event<'a>, Span)>>;

fn build(
    event: Event<'_>,
    span: Span,
    rest: &mut Events<'_>,
    at: &CharOffsets,
    src: &str,
) -> Result<Node, YamlError> {
    let line = span.start.line();
    // A flow collection's start event spans its opening bracket; a block one spans nothing.
    let flow = span.end.index() > span.start.index();
    match event {
        Event::Scalar(value, style, _, _) => {
            let start = at.byte(span.start.index());
            let end = closing_quote(src, start, style).unwrap_or(at.byte(span.end.index()));
            Ok(Node::Scalar(Scalar {
                value: value.into_owned(),
                style,
                bytes: start..end,
                line,
            }))
        }
        Event::Alias(_) => Err(YamlError::Alias { line }),
        Event::MappingStart(..) => {
            let mut items = Vec::new();
            loop {
                let (event, span) = next(rest)?;
                if matches!(event, Event::MappingEnd) {
                    break;
                }
                let key = match build(event, span, rest, at, src)? {
                    Node::Scalar(key) => key,
                    _ => {
                        return Err(YamlError::Syntax(format!(
                            "line {line}: a key must be a scalar"
                        )));
                    }
                };
                let (event, span) = next(rest)?;
                items.push((key, build(event, span, rest, at, src)?));
            }
            Ok(Node::Map(Collection { items, flow, line }))
        }
        Event::SequenceStart(..) => {
            let mut items = Vec::new();
            loop {
                let (event, span) = next(rest)?;
                if matches!(event, Event::SequenceEnd) {
                    break;
                }
                items.push(build(event, span, rest, at, src)?);
            }
            Ok(Node::Seq(Collection { items, flow, line }))
        }
        _ => Err(YamlError::Syntax(format!("line {line}: unexpected event"))),
    }
}

/// One past the closing quote of a quoted scalar starting at `start`. saphyr-parser 0.4 ends a
/// quoted scalar's span after any trailing comment on its line, and splicing that span would
/// delete the comment.
fn closing_quote(src: &str, start: usize, style: ScalarStyle) -> Option<usize> {
    let body = src.get(start + 1..)?;
    let mut chars = body.char_indices();
    while let Some((at, c)) = chars.next() {
        match (style, c) {
            (ScalarStyle::DoubleQuoted, '\\') => {
                chars.next();
            }
            (ScalarStyle::DoubleQuoted, '"') => return Some(start + 1 + at + 1),
            (ScalarStyle::SingleQuoted, '\'') => {
                if body[at + 1..].starts_with('\'') {
                    chars.next();
                } else {
                    return Some(start + 1 + at + 1);
                }
            }
            (ScalarStyle::DoubleQuoted | ScalarStyle::SingleQuoted, _) => {}
            _ => return None,
        }
    }
    None
}

fn next<'a>(rest: &mut Events<'a>) -> Result<(Event<'a>, Span), YamlError> {
    rest.next()
        .ok_or_else(|| YamlError::Syntax("unexpected end of document".into()))
}

/// The parser counts characters; splicing a `&str` needs bytes.
struct CharOffsets(Vec<usize>);

impl CharOffsets {
    fn new(src: &str) -> Self {
        let mut offsets: Vec<usize> = src.char_indices().map(|(byte, _)| byte).collect();
        offsets.push(src.len());
        Self(offsets)
    }

    fn byte(&self, char_index: usize) -> usize {
        self.0[char_index.min(self.0.len() - 1)]
    }
}

/// `value` written the way the scalar it replaces was written, so a quoted ref stays quoted.
pub fn render_like(style: ScalarStyle, value: &str) -> String {
    match style {
        ScalarStyle::SingleQuoted => format!("'{}'", value.replace('\'', "''")),
        ScalarStyle::DoubleQuoted => {
            format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
        }
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_ranges_are_bytes_even_after_multibyte_text() {
        let src = "# café ☕\nkey: \"valor\"\n";
        let doc = parse(src).unwrap();
        let value = doc.get("key").and_then(Node::as_scalar).unwrap();
        assert_eq!(&src[value.bytes.clone()], "\"valor\"");
        assert_eq!(value.value, "valor");
    }

    #[test]
    fn a_quoted_scalar_ends_at_its_quote_not_at_the_comment_after_it() {
        let src = "a: \"x\\\"y\"   # keep\nb: 'it''s'  # keep too\n";
        let doc = parse(src).unwrap();
        let a = doc.get("a").and_then(Node::as_scalar).unwrap();
        let b = doc.get("b").and_then(Node::as_scalar).unwrap();
        assert_eq!(&src[a.bytes.clone()], "\"x\\\"y\"");
        assert_eq!(&src[b.bytes.clone()], "'it''s'");
    }

    #[test]
    fn an_alias_is_refused_rather_than_followed() {
        let err = parse("a: &x 1\nb: *x\n").unwrap_err();
        assert_eq!(err, YamlError::Alias { line: 2 });
    }

    #[test]
    fn rendering_keeps_the_quoting_style() {
        assert_eq!(render_like(ScalarStyle::SingleQuoted, "it's"), "'it''s'");
        assert_eq!(render_like(ScalarStyle::DoubleQuoted, "a\"b"), "\"a\\\"b\"");
        assert_eq!(render_like(ScalarStyle::Plain, "tags/v2"), "tags/v2");
    }
}
