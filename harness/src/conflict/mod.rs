pub mod cli;
mod merge;
mod oracle;
mod parse;
mod prepass;
mod syntax;
mod take;
mod verdict;
mod verify;

pub use merge::{Blob, ConflictError, ConflictFile, ConflictKind, Merge, MergeState, Operation};
pub use oracle::{parse_check, preservation_check, Contributor, Dropped, LostChange, ParseCheck};
pub use parse::{Hunk, HunkId, MarkedFile, ParseError, Segment, Side, DEFAULT_MARKER_SIZE};
pub use prepass::{pre_resolve, PreResolution, Rule};
pub use syntax::{
    definitions, enclosing_unit, syntax_errors, widen, Definition, Language, SyntaxError, Unit,
};
pub use verdict::{
    ConflictSummary, Finding, HunkChange, Level, LevelReport, Origin, ResultKind, Status, Take,
    Verdict, MAX_CHANGES, MAX_CHANGE_LINES, MAX_FINDINGS, MAX_REASON_CHARS, VERDICT_VERSION,
};
pub use verify::{verify, ResultSource};

pub(crate) const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
