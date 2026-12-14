use super::parse::{marker_of, HunkId, MarkedFile, ParseError, DEFAULT_MARKER_SIZE};
use super::MAX_FILE_BYTES;
use git2::{
    Delta, DiffFile, DiffFindOptions, IndexEntry, MergeFileOptions, MergeOptions, Oid, Repository,
    RepositoryState,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) const MEMORY_PRIORITY: i32 = 1000;
pub(crate) const LINK_MODE: u32 = 0o120_000;
const SUBMODULE_MODE: u32 = 0o160_000;

#[derive(Debug, thiserror::Error)]
pub enum ConflictError {
    #[error("git: {0}")]
    Git(#[from] git2::Error),
    #[error("no merge, rebase or cherry-pick is in progress")]
    NoMergeInProgress,
    #[error("unsupported merge state: {0}")]
    Unsupported(String),
    #[error("conflict markers: {0}")]
    Parse(#[from] ParseError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    Merge,
    CherryPick,
    Rebase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeState {
    pub operation: Operation,
    pub ours: String,
    pub theirs: String,
    pub base: Option<String>,
}

fn commit_id(repo: &Repository, revision: &str) -> Result<Oid, git2::Error> {
    Ok(repo.revparse_single(revision)?.peel_to_commit()?.id())
}

impl MergeState {
    pub fn from_revs(
        repo: &Path,
        operation: Operation,
        ours: &str,
        theirs: &str,
    ) -> Result<Self, ConflictError> {
        let repo = Repository::open(repo)?;
        Self::resolve(&repo, operation, ours, theirs)
    }

    fn resolve(
        repo: &Repository,
        operation: Operation,
        ours: &str,
        theirs: &str,
    ) -> Result<Self, ConflictError> {
        let ours = commit_id(repo, ours)?;
        let theirs = repo.find_commit(commit_id(repo, theirs)?)?;
        let base = match operation {
            Operation::Merge => None,
            Operation::CherryPick | Operation::Rebase => {
                if theirs.parent_count() > 1 {
                    return Err(ConflictError::Unsupported(
                        "picking a merge commit".to_string(),
                    ));
                }
                theirs.parent_ids().next().map(|id| id.to_string())
            }
        };
        Ok(Self {
            operation,
            ours: ours.to_string(),
            theirs: theirs.id().to_string(),
            base,
        })
    }

    pub fn detect(repo: &Path) -> Result<Self, ConflictError> {
        let repo = Repository::open(repo)?;
        let merge_heads = std::fs::read_to_string(repo.path().join("MERGE_HEAD")).ok();
        if let Some(heads) = merge_heads {
            let mut heads = heads.lines();
            return match (heads.next(), heads.next()) {
                (Some(head), None) => Self::resolve(&repo, Operation::Merge, "HEAD", head),
                _ => Err(ConflictError::Unsupported("octopus merge".to_string())),
            };
        }
        let (operation, head) = match repo.state() {
            RepositoryState::Rebase
            | RepositoryState::RebaseInteractive
            | RepositoryState::RebaseMerge
            | RepositoryState::ApplyMailboxOrRebase => (Operation::Rebase, "REBASE_HEAD"),
            RepositoryState::CherryPick | RepositoryState::CherryPickSequence => {
                (Operation::CherryPick, "CHERRY_PICK_HEAD")
            }
            _ => return Err(ConflictError::NoMergeInProgress),
        };
        if repo.revparse_single(head).is_err() {
            return Err(ConflictError::NoMergeInProgress);
        }
        Self::resolve(&repo, operation, "HEAD", head)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    Content,
    AddAdd,
    ModifyDelete,
    Binary,
    Special,
    Structural,
    TooLarge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    pub oid: String,
    pub mode: u32,
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictFile {
    pub path: String,
    pub other_paths: Vec<String>,
    pub kind: ConflictKind,
    pub base: Option<Blob>,
    pub ours: Option<Blob>,
    pub theirs: Option<Blob>,
    pub marked: Option<MarkedFile>,
    pub marker_size: usize,
}

impl ConflictFile {
    pub fn hunk_ids(&self) -> Vec<HunkId> {
        match &self.marked {
            Some(marked) => marked.hunks().map(|hunk| hunk.id.clone()).collect(),
            None => {
                let oid = |blob: &Option<Blob>| {
                    blob.as_ref()
                        .map_or_else(String::new, |blob| format!("{} {}", blob.oid, blob.mode))
                };
                vec![HunkId::derive(&[
                    &self.path,
                    &oid(&self.base),
                    &oid(&self.ours),
                    &oid(&self.theirs),
                ])]
            }
        }
    }
}

pub(crate) type Tree = BTreeMap<String, (Oid, u32)>;

#[derive(Debug, Clone)]
pub struct Merge {
    pub state: MergeState,
    pub files: Vec<ConflictFile>,
    pub(crate) automatic: Tree,
}

pub(crate) fn path_of(bytes: &[u8]) -> Result<String, ConflictError> {
    String::from_utf8(bytes.to_vec())
        .map_err(|_| ConflictError::Unsupported("a path that is not UTF-8".to_string()))
}

fn blob(repo: &Repository, entry: &IndexEntry) -> Result<(Blob, bool), ConflictError> {
    let mut result = Blob {
        oid: entry.id.to_string(),
        mode: entry.mode,
        text: None,
    };
    if entry.mode == SUBMODULE_MODE {
        return Ok((result, false));
    }
    let (size, _) = repo.odb()?.read_header(entry.id)?;
    if size as u64 > MAX_FILE_BYTES {
        return Ok((result, true));
    }
    let found = repo.find_blob(entry.id)?;
    if !found.is_binary() && !found.content().contains(&0) {
        result.text = String::from_utf8(found.content().to_vec()).ok();
    }
    Ok((result, false))
}

fn marker_size(texts: [&str; 3]) -> usize {
    let longest = texts
        .iter()
        .flat_map(|text| text.lines())
        .filter_map(|line| {
            let first = line.bytes().next()?;
            let run = line.bytes().take_while(|byte| *byte == first).count();
            marker_of(line, run).map(|_| run)
        })
        .max()
        .unwrap_or(0);
    if longest < DEFAULT_MARKER_SIZE {
        DEFAULT_MARKER_SIZE
    } else {
        longest + 1
    }
}

type Sides = [Option<IndexEntry>; 3];

fn renames(
    repo: &Repository,
    base: &git2::Tree<'_>,
    side: &git2::Tree<'_>,
) -> Result<Vec<(String, String)>, ConflictError> {
    let mut diff = repo.diff_tree_to_tree(Some(base), Some(side), None)?;
    diff.find_similar(Some(DiffFindOptions::new().renames(true)))?;
    let name = |file: DiffFile<'_>| path_of(file.path_bytes().unwrap_or_default());
    diff.deltas()
        .filter(|delta| delta.status() == Delta::Renamed)
        .map(|delta| Ok((name(delta.old_file())?, name(delta.new_file())?)))
        .collect()
}

fn at(entry: &Option<IndexEntry>, path: &str) -> bool {
    entry
        .as_ref()
        .is_some_and(|entry| entry.path == path.as_bytes())
}

fn pair(conflicts: &mut Vec<Sides>, side: usize, renames: &[(String, String)]) {
    let other = 3 - side;
    for (old, new) in renames {
        let modified = conflicts.iter().position(|entries| {
            at(&entries[0], old) && at(&entries[other], old) && entries[side].is_none()
        });
        let moved = conflicts.iter().position(|entries| {
            at(&entries[side], new) && entries[0].is_none() && entries[other].is_none()
        });
        if let (Some(modified), Some(moved)) = (modified, moved) {
            conflicts[modified][side] = conflicts[moved][side].take();
            conflicts.remove(moved);
        }
    }
}

fn conflict_file(
    repo: &Repository,
    [ancestor, ours, theirs]: [Option<IndexEntry>; 3],
) -> Result<ConflictFile, ConflictError> {
    let name =
        |entry: &Option<IndexEntry>| entry.as_ref().map(|entry| path_of(&entry.path)).transpose();
    let (a, o, t) = (name(&ancestor)?, name(&ours)?, name(&theirs)?);
    let paths: Vec<String> = [&o, &t, &a].into_iter().flatten().cloned().collect();
    let renamed = [&o, &t]
        .into_iter()
        .flatten()
        .find(|side| a.as_ref().is_some_and(|a| a != *side));
    let path = renamed.or(paths.first()).cloned().unwrap_or_default();
    let mut other_paths: Vec<String> = paths.into_iter().filter(|other| *other != path).collect();
    other_paths.sort();
    other_paths.dedup();

    let load = |entry: &Option<IndexEntry>| entry.as_ref().map(|e| blob(repo, e)).transpose();
    let loaded = [load(&ancestor)?, load(&ours)?, load(&theirs)?];
    let too_large = loaded.iter().flatten().any(|(_, large)| *large);
    let [base, our_blob, their_blob] = loaded.map(|side| side.map(|(blob, _)| blob));
    let present = || [&base, &our_blob, &their_blob].into_iter().flatten();
    let both = our_blob.is_some() && their_blob.is_some();
    let mut kind = if present().any(|blob| matches!(blob.mode, LINK_MODE | SUBMODULE_MODE)) {
        ConflictKind::Special
    } else if too_large {
        ConflictKind::TooLarge
    } else if !both {
        match (&base, our_blob.is_some() || their_blob.is_some()) {
            (Some(_), true) => ConflictKind::ModifyDelete,
            _ => ConflictKind::Structural,
        }
    } else if present().any(|blob| blob.text.is_none()) {
        ConflictKind::Binary
    } else if base.is_none() {
        ConflictKind::AddAdd
    } else {
        ConflictKind::Content
    };

    let mut marked = None;
    let mut size = DEFAULT_MARKER_SIZE;
    if matches!(kind, ConflictKind::Content | ConflictKind::AddAdd) {
        if let (Some(ours), Some(theirs)) = (&ours, &theirs) {
            let ancestor = match ancestor {
                Some(entry) => entry,
                None => IndexEntry {
                    id: repo.blob(b"")?,
                    ..blob_entry(ours)
                },
            };
            let text = |blob: &Option<Blob>| {
                blob.as_ref()
                    .and_then(|blob| blob.text.clone())
                    .unwrap_or_default()
            };
            size = marker_size([&text(&base), &text(&our_blob), &text(&their_blob)]);
            let mut options = MergeFileOptions::new();
            options
                .style_diff3(true)
                .marker_size(u16::try_from(size).map_err(|_| {
                    ConflictError::Unsupported("a marker run that is too long".to_string())
                })?)
                .ancestor_label("base")
                .our_label("ours")
                .their_label("theirs");
            let merged = repo.merge_file_from_index(&ancestor, ours, theirs, Some(&mut options))?;
            let content = String::from_utf8_lossy(merged.content());
            let parsed = MarkedFile::parse_with_marker_size(&path, &content, size)?;
            marked = Some(parsed).filter(|parsed| parsed.hunks().next().is_some());
            kind = marked.as_ref().map_or(ConflictKind::Special, |_| kind);
        }
    }
    Ok(ConflictFile {
        path,
        other_paths,
        kind,
        base,
        ours: our_blob,
        theirs: their_blob,
        marked,
        marker_size: size,
    })
}

fn blob_entry(entry: &IndexEntry) -> IndexEntry {
    IndexEntry {
        ctime: entry.ctime,
        mtime: entry.mtime,
        dev: entry.dev,
        ino: entry.ino,
        mode: entry.mode,
        uid: entry.uid,
        gid: entry.gid,
        file_size: 0,
        id: entry.id,
        flags: entry.flags,
        flags_extended: entry.flags_extended,
        path: entry.path.clone(),
    }
}

impl Merge {
    pub fn load(repo: &Path, state: &MergeState) -> Result<Self, ConflictError> {
        let repo = Repository::open(repo)?;
        let odb = repo.odb()?;
        let _discarded_writes = odb.add_new_mempack_backend(MEMORY_PRIORITY)?;
        Self::compute(&repo, state)
    }

    pub(crate) fn compute(repo: &Repository, state: &MergeState) -> Result<Self, ConflictError> {
        let commit = |id: &str| repo.find_commit(Oid::from_str(id)?);
        let (ours, theirs) = (commit(&state.ours)?, commit(&state.theirs)?);
        let mut options = MergeOptions::new();
        options.find_renames(true);
        let index = match (&state.base, state.operation) {
            (None, Operation::Merge) => repo.merge_commits(&ours, &theirs, Some(&options))?,
            (base, _) => {
                let base = match base {
                    Some(id) => commit(id)?.tree()?,
                    None => {
                        let empty = repo.treebuilder(None)?.write()?;
                        repo.find_tree(empty)?
                    }
                };
                repo.merge_trees(&base, &ours.tree()?, &theirs.tree()?, Some(&options))?
            }
        };
        let mut automatic = Tree::new();
        for entry in index.iter() {
            if (entry.flags >> 12) & 0x3 == 0 {
                automatic.insert(path_of(&entry.path)?, (entry.id, entry.mode));
            }
        }
        let mut conflicts = Vec::new();
        if index.has_conflicts() {
            for conflict in index.conflicts()? {
                let conflict = conflict?;
                conflicts.push([conflict.ancestor, conflict.our, conflict.their]);
            }
        }
        let ancestor = match &state.base {
            Some(id) => Some(Oid::from_str(id)?),
            None => repo.merge_base(ours.id(), theirs.id()).ok(),
        };
        if let Some(ancestor) = ancestor {
            let base = repo.find_commit(ancestor)?.tree()?;
            for (side, commit) in [(1, &ours), (2, &theirs)] {
                let renamed = renames(repo, &base, &commit.tree()?)?;
                pair(&mut conflicts, side, &renamed);
            }
        }
        let mut files = conflicts
            .into_iter()
            .map(|sides| conflict_file(repo, sides))
            .collect::<Result<Vec<_>, _>>()?;
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Self {
            state: state.clone(),
            files,
            automatic,
        })
    }
}
