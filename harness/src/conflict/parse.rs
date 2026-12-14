use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;

pub const DEFAULT_MARKER_SIZE: usize = 7;
const ID_CHARS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Ours,
    Base,
    Theirs,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HunkId(String);

impl HunkId {
    pub(crate) fn derive(fields: &[&str]) -> Self {
        let mut bytes = Vec::new();
        for field in fields {
            bytes.extend_from_slice(&(field.len() as u64).to_le_bytes());
            bytes.extend_from_slice(field.as_bytes());
        }
        let digest = git2::Oid::hash_object(git2::ObjectType::Blob, &bytes)
            .expect("hashing a buffer cannot fail")
            .to_string();
        Self(format!("h{}", &digest[..ID_CHARS]))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for HunkId {
    fn from(id: &str) -> Self {
        Self(id.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub id: HunkId,
    pub ours: String,
    pub base: Option<String>,
    pub theirs: String,
    pub start_line: usize,
    open: String,
    base_marker: Option<String>,
    separator: String,
    close: String,
}

impl Hunk {
    pub fn side(&self, side: Side) -> Option<&str> {
        match side {
            Side::Ours => Some(&self.ours),
            Side::Base => self.base.as_deref(),
            Side::Theirs => Some(&self.theirs),
        }
    }

    fn write_marked(&self, out: &mut String) {
        out.push_str(&self.open);
        out.push_str(&self.ours);
        if let (Some(marker), Some(base)) = (&self.base_marker, &self.base) {
            out.push_str(marker);
            out.push_str(base);
        }
        out.push_str(&self.separator);
        out.push_str(&self.theirs);
        out.push_str(&self.close);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Text(String),
    Hunk(Hunk),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("conflict region opened at line {line} is never closed")]
    Unterminated { line: usize },
    #[error("unexpected conflict marker at line {line}")]
    Unexpected { line: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedFile {
    pub path: String,
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Marker {
    Open,
    Base,
    Separator,
    Close,
}

pub(crate) fn marker_of(line: &str, size: usize) -> Option<Marker> {
    let line = line.trim_end_matches(['\n', '\r']);
    let first = line.bytes().next()?;
    let marker = match first {
        b'<' => Marker::Open,
        b'|' => Marker::Base,
        b'=' => Marker::Separator,
        b'>' => Marker::Close,
        _ => return None,
    };
    let run = line.bytes().take_while(|byte| *byte == first).count();
    let rest = &line[run..];
    let labelled = marker != Marker::Separator && rest.starts_with(' ');
    (run == size && (rest.is_empty() || labelled)).then_some(marker)
}

pub(crate) fn looks_like_marker(line: &str) -> bool {
    let first = line.bytes().next();
    let run = line.bytes().take_while(|byte| Some(*byte) == first).count();
    run >= DEFAULT_MARKER_SIZE && marker_of(line, run).is_some()
}

struct Open {
    line: usize,
    open: String,
    ours: String,
    base: Option<(String, String)>,
    separator: Option<String>,
    theirs: String,
}

impl MarkedFile {
    pub fn parse(path: &str, text: &str) -> Result<Self, ParseError> {
        Self::parse_with_marker_size(path, text, DEFAULT_MARKER_SIZE)
    }

    pub fn parse_with_marker_size(path: &str, text: &str, size: usize) -> Result<Self, ParseError> {
        let mut segments = Vec::new();
        let mut plain = String::new();
        let mut open: Option<Open> = None;
        let mut seen: HashMap<(String, String), usize> = HashMap::new();
        for (index, line) in text.split_inclusive('\n').enumerate() {
            let number = index + 1;
            let marker = marker_of(line, size);
            let Some(mut region) = open.take() else {
                if marker == Some(Marker::Open) {
                    if !plain.is_empty() {
                        segments.push(Segment::Text(std::mem::take(&mut plain)));
                    }
                    open = Some(Open {
                        line: number,
                        open: line.to_string(),
                        ours: String::new(),
                        base: None,
                        separator: None,
                        theirs: String::new(),
                    });
                } else {
                    plain.push_str(line);
                }
                continue;
            };
            let in_theirs = region.separator.is_some();
            match marker {
                Some(Marker::Open) => return Err(ParseError::Unexpected { line: number }),
                Some(Marker::Close) if in_theirs => {
                    let occurrence = seen
                        .entry((region.ours.clone(), region.theirs.clone()))
                        .or_default();
                    let id = HunkId::derive(&[
                        path,
                        &region.ours,
                        &region.theirs,
                        &occurrence.to_string(),
                    ]);
                    *occurrence += 1;
                    let (base_marker, base) = region.base.unzip();
                    segments.push(Segment::Hunk(Hunk {
                        id,
                        ours: region.ours,
                        base,
                        theirs: region.theirs,
                        start_line: region.line,
                        open: region.open,
                        base_marker,
                        separator: region.separator.unwrap_or_default(),
                        close: line.to_string(),
                    }));
                    continue;
                }
                _ if in_theirs => region.theirs.push_str(line),
                Some(Marker::Close) => return Err(ParseError::Unexpected { line: number }),
                Some(Marker::Separator) => region.separator = Some(line.to_string()),
                Some(Marker::Base) if region.base.is_none() => {
                    region.base = Some((line.to_string(), String::new()));
                }
                Some(Marker::Base) => return Err(ParseError::Unexpected { line: number }),
                None => match &mut region.base {
                    Some((_, base)) => base.push_str(line),
                    None => region.ours.push_str(line),
                },
            }
            open = Some(region);
        }
        if let Some(region) = open {
            return Err(ParseError::Unterminated { line: region.line });
        }
        if !plain.is_empty() {
            segments.push(Segment::Text(plain));
        }
        Ok(Self {
            path: path.to_string(),
            segments,
        })
    }

    pub fn hunks(&self) -> impl Iterator<Item = &Hunk> {
        self.segments.iter().filter_map(|segment| match segment {
            Segment::Hunk(hunk) => Some(hunk),
            Segment::Text(_) => None,
        })
    }

    pub fn hunk(&self, id: &HunkId) -> Option<&Hunk> {
        self.hunks().find(|hunk| &hunk.id == id)
    }

    pub fn render(&self, mut resolve: impl FnMut(&Hunk) -> Option<String>) -> String {
        let mut out = String::new();
        let mut segments = self.segments.iter().peekable();
        while let Some(segment) = segments.next() {
            match segment {
                Segment::Text(text) => out.push_str(text),
                Segment::Hunk(hunk) => match resolve(hunk) {
                    Some(text) => {
                        out.push_str(&text);
                        let more = segments.peek().is_some();
                        if more && !text.is_empty() && !text.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    None => hunk.write_marked(&mut out),
                },
            }
        }
        out
    }

    pub fn compose(&self, side: Side) -> Option<String> {
        if self.hunks().any(|hunk| hunk.side(side).is_none()) {
            return None;
        }
        Some(self.render(|hunk| hunk.side(side).map(str::to_string)))
    }

    pub fn side_lines(&self, id: &HunkId, side: Side) -> Option<Range<usize>> {
        let mut line = 0;
        for segment in &self.segments {
            match segment {
                Segment::Text(text) => line += count_lines(text),
                Segment::Hunk(hunk) => {
                    let length = count_lines(hunk.side(side)?);
                    if &hunk.id == id {
                        return Some(line..line + length);
                    }
                    line += length;
                }
            }
        }
        None
    }
}

pub(crate) fn count_lines(text: &str) -> usize {
    text.split_inclusive('\n').count()
}
