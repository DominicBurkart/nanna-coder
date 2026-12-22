use super::merge::{
    path_of, ConflictError, ConflictFile, ConflictKind, Merge, MergeState, Tree, LINK_MODE,
    MEMORY_PRIORITY,
};
use super::oracle::{normalise, parse_check, preservation_outside, Contributor, LostChange};
use super::parse::{looks_like_marker, HunkId};
use super::syntax::Language;
use super::take::{keeps_fixed_text, locate, taken_definitions, taken_text, Resolved};
use super::verdict::{
    blocked, flags, summarise, Collector, ConflictSummary, HunkChange, Level, LevelReport, Origin,
    ResultKind, Status, Take, Verdict, MAX_CHANGE_LINES, VERDICT_VERSION,
};
use super::MAX_FILE_BYTES;
use git2::{ObjectType, Oid, Repository, Status as GitStatus, StatusOptions, TreeWalkResult};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultSource {
    WorkTree,
    Commit(String),
}

const ASSUME_UNCHANGED: u16 = 0x8000;
const SKIP_WORKTREE: u16 = 0x4000;

enum Content {
    Absent,
    Bytes(Vec<u8>),
    Unreadable,
}

struct Snapshot {
    entries: Tree,
    unmerged: BTreeSet<String>,
    drift: BTreeMap<String, &'static str>,
    hidden: BTreeMap<String, Oid>,
    worktree: Option<PathBuf>,
}

fn commit_snapshot(repo: &Repository, revision: &str) -> Result<(Snapshot, Oid), ConflictError> {
    let commit = repo.revparse_single(revision)?.peel_to_commit()?;
    let mut entries = Tree::new();
    let mut invalid = None;
    commit
        .tree()?
        .walk(git2::TreeWalkMode::PreOrder, |directory, entry| {
            if entry.kind() == Some(ObjectType::Tree) {
                return TreeWalkResult::Ok;
            }
            match path_of(&[directory.as_bytes(), entry.name_bytes()].concat()) {
                Ok(path) => {
                    entries.insert(path, (entry.id(), entry.filemode() as u32));
                    TreeWalkResult::Ok
                }
                Err(error) => {
                    invalid = Some(error);
                    TreeWalkResult::Abort
                }
            }
        })
        .map_err(|error| invalid.take().unwrap_or_else(|| error.into()))?;
    let snapshot = Snapshot {
        entries,
        unmerged: BTreeSet::new(),
        drift: BTreeMap::new(),
        hidden: BTreeMap::new(),
        worktree: None,
    };
    Ok((snapshot, commit.id()))
}

fn worktree_snapshot(repo: &Repository) -> Result<Snapshot, ConflictError> {
    let root = repo
        .workdir()
        .ok_or_else(|| ConflictError::Unsupported("a repository without a worktree".to_string()))?
        .to_path_buf();
    let index = repo.index()?;
    let mut entries = Tree::new();
    let mut unmerged = BTreeSet::new();
    let mut hidden = BTreeMap::new();
    for entry in index.iter() {
        let path = path_of(&entry.path)?;
        if entry.flags & ASSUME_UNCHANGED != 0 || entry.flags_extended & SKIP_WORKTREE != 0 {
            hidden.insert(path.clone(), entry.id);
        }
        if (entry.flags >> 12) & 0x3 == 0 {
            entries.insert(path, (entry.id, entry.mode));
        } else {
            unmerged.insert(path);
        }
    }
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .exclude_submodules(true);
    let mut drift = BTreeMap::new();
    for status in repo.statuses(Some(&mut options))?.iter() {
        let flags = status.status();
        let reason = if flags.contains(GitStatus::WT_NEW) {
            "untracked file"
        } else if flags.contains(GitStatus::WT_DELETED) {
            "deleted in the worktree but not staged"
        } else if flags
            .intersects(GitStatus::WT_MODIFIED | GitStatus::WT_TYPECHANGE | GitStatus::WT_RENAMED)
        {
            "worktree differs from the index"
        } else {
            continue;
        };
        drift.insert(path_of(status.path_bytes())?, reason);
    }
    Ok(Snapshot {
        entries,
        unmerged,
        drift,
        hidden,
        worktree: Some(root),
    })
}

fn read_worktree(root: &Path, path: &str) -> Content {
    let relative = Path::new(path);
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Content::Unreadable;
    }
    let mut current = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        current.push(part);
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Content::Absent,
            Err(_) => return Content::Unreadable,
        };
        if parts.peek().is_some() {
            if !metadata.is_dir() {
                return Content::Unreadable;
            }
        } else if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Content::Unreadable;
        }
    }
    let mut bytes = Vec::new();
    match std::fs::File::open(&current)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes))
    {
        Ok(_) => Content::Bytes(bytes),
        Err(_) => Content::Unreadable,
    }
}

impl Snapshot {
    fn content(&self, repo: &Repository, path: &str) -> Result<Content, ConflictError> {
        if let Some(root) = &self.worktree {
            if !self.entries.contains_key(path)
                && !self.unmerged.contains(path)
                && !self.drift.contains_key(path)
            {
                return Ok(Content::Absent);
            }
            return Ok(read_worktree(root, path));
        }
        let Some((id, mode)) = self.entries.get(path) else {
            return Ok(Content::Absent);
        };
        if *mode == LINK_MODE {
            return Ok(Content::Unreadable);
        }
        let Ok((size, ObjectType::Blob)) = repo.odb()?.read_header(*id) else {
            return Ok(Content::Unreadable);
        };
        if size as u64 > MAX_FILE_BYTES {
            return Ok(Content::Unreadable);
        }
        Ok(Content::Bytes(repo.find_blob(*id)?.content().to_vec()))
    }
}

fn texts(file: &ConflictFile) -> impl Iterator<Item = &str> {
    [&file.base, &file.ours, &file.theirs]
        .into_iter()
        .flatten()
        .filter_map(|blob| blob.text.as_deref())
}

struct Attribution {
    lines: HashMap<String, Vec<HunkId>>,
    open: Vec<HunkId>,
}

impl Attribution {
    fn of(file: &ConflictFile, resolved: &[Resolved<'_>]) -> Self {
        let taken: BTreeSet<&HunkId> = resolved
            .iter()
            .filter(|entry| entry.taken.is_some())
            .map(|entry| &entry.hunk.id)
            .collect();
        let mut lines: HashMap<String, Vec<HunkId>> = HashMap::new();
        for hunk in file
            .marked
            .iter()
            .flat_map(|marked| marked.hunks())
            .filter(|hunk| !taken.contains(&hunk.id))
        {
            let sides = [Some(&hunk.ours), hunk.base.as_ref(), Some(&hunk.theirs)];
            for line in sides
                .into_iter()
                .flatten()
                .flat_map(|side| side.lines())
                .filter_map(normalise)
            {
                let holders = lines.entry(line.to_string()).or_default();
                if holders.last() != Some(&hunk.id) {
                    holders.push(hunk.id.clone());
                }
            }
        }
        let mut open = file.hunk_ids();
        if open.iter().any(|id| !taken.contains(id)) {
            open.retain(|id| !taken.contains(id));
        }
        Self { lines, open }
    }

    fn open(&self) -> &[HunkId] {
        &self.open
    }

    fn owners(&self, line: &str) -> Option<&[HunkId]> {
        self.lines.get(line).map(Vec::as_slice)
    }

    fn of_line(&self, line: &str) -> &[HunkId] {
        self.owners(line).unwrap_or(&self.open)
    }

    fn at(&self, lines: &[&str], number: usize) -> &[HunkId] {
        lines
            .get(number.saturating_sub(1))
            .and_then(|line| normalise(line))
            .map_or(&self.open, |line| self.of_line(line))
    }
}

fn leftover_markers<'a, 'r>(
    result: &'r str,
    sides: impl Iterator<Item = &'a str>,
) -> Vec<(usize, &'r str)> {
    let known: BTreeSet<&str> = sides.flat_map(str::lines).collect();
    result
        .lines()
        .enumerate()
        .filter(|(_, line)| looks_like_marker(line) && !known.contains(line))
        .map(|(index, line)| (index + 1, line))
        .collect()
}

fn hides_a_difference(
    repo: &Repository,
    result: &Snapshot,
    path: &str,
) -> Result<bool, ConflictError> {
    let Some(indexed) = result.hidden.get(path) else {
        return Ok(false);
    };
    Ok(match result.content(repo, path)? {
        Content::Bytes(bytes) => Oid::hash_object(ObjectType::Blob, &bytes)? != *indexed,
        Content::Absent | Content::Unreadable => true,
    })
}

fn unresolved(
    repo: &Repository,
    merge: &Merge,
    result: &Snapshot,
) -> Result<LevelReport, ConflictError> {
    let mut report = Collector::default();
    let ids = |path: &str| -> Vec<HunkId> {
        merge
            .files
            .iter()
            .filter(|file| file.path == path || file.other_paths.iter().any(|other| other == path))
            .flat_map(ConflictFile::hunk_ids)
            .collect()
    };
    for path in &result.unmerged {
        report.find(path, &ids(path), None, "still unmerged in the index");
    }
    for file in &merge.files {
        for path in std::iter::once(&file.path).chain(&file.other_paths) {
            if hides_a_difference(repo, result, path)? {
                let reason = "the index entry is hidden from status and differs from the worktree";
                report.find(path, &file.hunk_ids(), None, reason);
            }
            if let Some(reason) = result.drift.get(path) {
                if !result.unmerged.contains(path) {
                    report.find(path, &file.hunk_ids(), None, reason);
                }
            }
        }
        match result.content(repo, &file.path)? {
            Content::Bytes(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let lines: Vec<Option<usize>> = leftover_markers(&text, texts(file))
                    .into_iter()
                    .map(|(number, _)| Some(number))
                    .collect();
                let reason = "conflict marker left in the result";
                report.find_each(&file.path, &file.hunk_ids(), &lines, reason);
            }
            Content::Unreadable if is_text_conflict(file) || is_modify_delete_text(file) => {
                report.find(
                    &file.path,
                    &file.hunk_ids(),
                    None,
                    "result could not be read for conflict markers",
                );
            }
            Content::Unreadable => report.unchecked(&file.path, &file.hunk_ids()),
            Content::Absent => {}
        }
    }
    let conflicted = conflicted_paths(merge);
    let changed: BTreeSet<&String> = result
        .entries
        .iter()
        .filter(|(path, entry)| merge.automatic.get(*path) != Some(*entry))
        .map(|(path, _)| path)
        .chain(result.drift.keys())
        .filter(|path| !conflicted.contains(path.as_str()))
        .collect();
    for path in changed {
        if let Content::Bytes(bytes) = result.content(repo, path)? {
            let expected = merge
                .automatic
                .get(path)
                .and_then(|(id, _)| repo.find_blob(*id).ok())
                .map(|blob| String::from_utf8_lossy(blob.content()).into_owned());
            let text = String::from_utf8_lossy(&bytes);
            let opened = |line: &str| line.starts_with(['<', '>']) && line.contains(' ');
            let lines: Vec<Option<usize>> =
                leftover_markers(&text, expected.as_deref().into_iter())
                    .into_iter()
                    .filter(|(_, line)| opened(line))
                    .map(|(number, _)| Some(number))
                    .collect();
            report.find_each(path, &[], &lines, "conflict marker left in the result");
        }
    }
    Ok(report.finish(Level::Unresolved, false))
}

fn is_text_conflict(file: &ConflictFile) -> bool {
    matches!(file.kind, ConflictKind::Content | ConflictKind::AddAdd)
}

fn parse(
    repo: &Repository,
    merge: &Merge,
    result: &Snapshot,
) -> Result<LevelReport, ConflictError> {
    let mut report = Collector::default();
    for file in &merge.files {
        let ids = file.hunk_ids();
        let bytes = match result.content(repo, &file.path)? {
            Content::Absent if file.kind != ConflictKind::Structural => {
                report.unchecked(&file.path, &ids);
                continue;
            }
            Content::Bytes(bytes) if is_text_conflict(file) || is_modify_delete_text(file) => bytes,
            _ => {
                report.unchecked(&file.path, &ids);
                continue;
            }
        };
        let side = |blob: &Option<super::merge::Blob>| blob.as_ref().and_then(|b| b.text.clone());
        let (ours, theirs) = (side(&file.ours), side(&file.theirs));
        let Ok(text) = String::from_utf8(bytes) else {
            report.find(&file.path, &ids, None, "result is not UTF-8 text");
            continue;
        };
        let check = parse_check(
            Language::from_path(&file.path),
            ours.as_deref(),
            theirs.as_deref(),
            &text,
        );
        if !check.checked {
            report.unchecked(&file.path, &ids);
        }
        let attribution = Attribution::of(file, &[]);
        let lines: Vec<&str> = text.lines().collect();
        for error in check.new_errors {
            let reason = format!("new syntax error: {}", error.detail);
            let hunks = attribution.at(&lines, error.line);
            report.find(&file.path, hunks, Some(error.line), &reason);
        }
        for definition in check.duplicates {
            let reason = format!(
                "duplicate definition: {} {}",
                definition.kind, definition.path
            );
            let hunks = attribution.at(&lines, definition.line);
            report.find(&file.path, hunks, Some(definition.line), &reason);
        }
    }
    Ok(report.finish(Level::Parse, merge.files.is_empty()))
}

fn is_modify_delete_text(file: &ConflictFile) -> bool {
    file.kind == ConflictKind::ModifyDelete
        && [&file.ours, &file.theirs]
            .into_iter()
            .flatten()
            .all(|blob| blob.text.is_some())
}

enum Chosen {
    Side(Take),
    Neither,
    Unreadable,
}

fn chosen_side(
    repo: &Repository,
    file: &ConflictFile,
    result: &Snapshot,
) -> Result<Chosen, ConflictError> {
    let actual = if result.unmerged.contains(&file.path) {
        match result.content(repo, &file.path)? {
            Content::Bytes(bytes) => Some(Oid::hash_object(ObjectType::Blob, &bytes)?.to_string()),
            Content::Absent => None,
            Content::Unreadable => return Ok(Chosen::Unreadable),
        }
    } else {
        result.entries.get(&file.path).map(|(id, _)| id.to_string())
    };
    let ours = file.ours.as_ref().map(|blob| blob.oid.clone());
    let theirs = file.theirs.as_ref().map(|blob| blob.oid.clone());
    Ok(if actual == ours {
        Chosen::Side(Take::Ours)
    } else if actual == theirs {
        Chosen::Side(Take::Theirs)
    } else {
        Chosen::Neither
    })
}

fn describe(side: Contributor, change: LostChange, text: &str) -> String {
    let side = match side {
        Contributor::Ours => "ours",
        Contributor::Theirs => "theirs",
        Contributor::Both => "both sides",
    };
    let change = match change {
        LostChange::AddedDefinition => "added definition is missing",
        LostChange::RemovedDefinition => "removed definition is back",
        LostChange::KeptDefinition => "kept definition is missing",
        LostChange::AddedLine => "added line is missing",
        LostChange::RemovedLine => "removed line is back",
        LostChange::KeptLine => "kept line is missing",
    };
    format!("{side}: {change}: {text}")
}

fn preservation(
    repo: &Repository,
    merge: &Merge,
    result: &Snapshot,
) -> Result<LevelReport, ConflictError> {
    let mut report = Collector::default();
    for file in &merge.files {
        let ids = file.hunk_ids();
        if matches!(file.kind, ConflictKind::Structural | ConflictKind::TooLarge) {
            report.unchecked(&file.path, &ids);
            continue;
        }
        if !is_text_conflict(file) {
            match chosen_side(repo, file, result)? {
                Chosen::Side(take) => {
                    for id in ids {
                        report.change(HunkChange::new(
                            &file.path,
                            id,
                            Some(take),
                            Vec::new(),
                            Vec::new(),
                        ));
                    }
                }
                Chosen::Neither => {
                    report.find(
                        &file.path,
                        &ids,
                        None,
                        "result is neither side's version; both changes need review",
                    );
                }
                Chosen::Unreadable => {
                    report.find(&file.path, &ids, None, "result could not be read");
                }
            }
            continue;
        }
        let text = match result.content(repo, &file.path)? {
            Content::Bytes(bytes) => String::from_utf8(bytes).ok(),
            Content::Absent => {
                report.find(&file.path, &ids, None, "result removes the file");
                continue;
            }
            Content::Unreadable => None,
        };
        let Some(text) = text else {
            report.find(&file.path, &ids, None, "result is not readable text");
            continue;
        };
        if let Some((_, mode)) = result.entries.get(&file.path) {
            if ![&file.ours, &file.theirs]
                .into_iter()
                .flatten()
                .any(|blob| blob.mode == *mode)
            {
                report.find(&file.path, &ids, None, "file mode differs from both sides");
            }
        }
        text_preservation(&mut report, file, &text);
    }
    Ok(report.finish(Level::Preservation, merge.files.is_empty()))
}

#[derive(Default)]
struct Missing<'a> {
    first: Vec<(usize, &'a str)>,
    total: usize,
}

impl<'a> Missing<'a> {
    fn add(&mut self, order: usize, line: &'a str) {
        self.total += 1;
        if self.first.len() < MAX_CHANGE_LINES {
            self.first.push((order, line));
        }
    }

    fn joined(&self, other: &Self) -> (Vec<String>, usize) {
        let mut lines = [self.first.as_slice(), other.first.as_slice()].concat();
        lines.sort_unstable_by_key(|&(order, _)| order);
        lines.truncate(MAX_CHANGE_LINES);
        let omitted = self.total + other.total - lines.len();
        let lines = lines.into_iter().map(|(_, line)| line.to_string());
        (lines.collect(), omitted)
    }
}

fn text_preservation(report: &mut Collector, file: &ConflictFile, text: &str) {
    let Some(marked) = &file.marked else {
        return;
    };
    let language = Language::from_path(&file.path);
    let resolved = locate(marked, text);
    let side = |blob: &Option<super::merge::Blob>| {
        blob.as_ref()
            .and_then(|b| b.text.as_deref())
            .map(str::to_string)
    };
    let dropped = preservation_outside(
        language,
        side(&file.base).as_deref(),
        &side(&file.ours).unwrap_or_default(),
        &side(&file.theirs).unwrap_or_default(),
        text,
        taken_text(&resolved),
    );
    let explained = taken_definitions(language, marked, &resolved);
    let attribution = Attribution::of(file, &resolved);
    let mut missing: HashMap<&HunkId, Missing<'_>> = HashMap::new();
    let mut shared = Missing::default();
    let mut open_flagged = false;
    for (order, lost) in dropped.iter().enumerate() {
        let definition = matches!(
            lost.change,
            LostChange::AddedDefinition
                | LostChange::RemovedDefinition
                | LostChange::KeptDefinition
        );
        if definition && explained.contains(&lost.text) {
            continue;
        }
        let owners = attribution.owners(&lost.text).filter(|_| !definition);
        if matches!(lost.change, LostChange::AddedLine | LostChange::KeptLine) {
            match owners {
                Some(ids) => {
                    for id in ids {
                        missing.entry(id).or_default().add(order, &lost.text);
                    }
                }
                None => shared.add(order, &lost.text),
            }
        }
        let mut hunks = owners.unwrap_or_else(|| attribution.open());
        if owners.is_none() {
            if open_flagged && report.is_full() {
                hunks = &[];
            }
            open_flagged = true;
        }
        report.find(
            &file.path,
            hunks,
            None,
            &describe(lost.side, lost.change, &lost.text),
        );
    }
    for entry in resolved {
        let id = entry.hunk.id.clone();
        let (dropped, omitted) = match entry.taken {
            Some(_) => (Vec::new(), 0),
            None => missing.remove(&id).unwrap_or_default().joined(&shared),
        };
        let added = entry.novel_lines();
        if entry.taken.is_some() || !dropped.is_empty() || !added.is_empty() {
            let mut change = HunkChange::new(&file.path, id, entry.taken, dropped, added);
            change.omitted_lines += omitted;
            report.change(change);
        }
    }
}

fn conflicted_paths(merge: &Merge) -> BTreeSet<&str> {
    merge
        .files
        .iter()
        .flat_map(|file| std::iter::once(&file.path).chain(&file.other_paths))
        .map(String::as_str)
        .collect()
}

fn outside_regions(
    repo: &Repository,
    merge: &Merge,
    result: &Snapshot,
    report: &mut Collector,
) -> Result<(), ConflictError> {
    for file in &merge.files {
        let ids = file.hunk_ids();
        match result.content(repo, &file.path)? {
            Content::Absent if file.ours.is_some() && file.theirs.is_some() => {
                let reason = "deleted although neither side removed it";
                report.find(&file.path, &ids, None, reason);
            }
            Content::Bytes(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                if file
                    .marked
                    .as_ref()
                    .is_some_and(|marked| !keeps_fixed_text(marked, &text))
                {
                    let reason = "changed outside every conflict region";
                    report.find(&file.path, &ids, None, reason);
                }
            }
            Content::Absent | Content::Unreadable => {}
        }
        let left_behind = file.other_paths.iter().filter(|old| {
            file.marked.is_some()
                && !merge.automatic.contains_key(*old)
                && (result.entries.contains_key(*old) || result.drift.contains_key(*old))
        });
        for old in left_behind {
            report.find(old, &ids, None, "renamed file is still present");
        }
    }
    Ok(())
}

fn scope(
    repo: &Repository,
    merge: &Merge,
    result: &Snapshot,
) -> Result<LevelReport, ConflictError> {
    let mut report = Collector::default();
    outside_regions(repo, merge, result, &mut report)?;
    let conflicted = conflicted_paths(merge);
    let paths: BTreeSet<&String> = merge
        .automatic
        .keys()
        .chain(result.entries.keys())
        .chain(result.drift.keys())
        .chain(&result.unmerged)
        .filter(|path| !conflicted.contains(path.as_str()))
        .collect();
    for path in paths {
        let expected = merge.automatic.get(path);
        let actual = result.entries.get(path);
        let reason = if result.unmerged.contains(path) {
            "unmerged although the pinned commits merge it cleanly"
        } else if expected != actual {
            match (expected, actual) {
                (None, _) => "added outside the conflict",
                (_, None) => "removed outside the conflict",
                _ => "changed outside the conflict",
            }
        } else if let Some(reason) = result.drift.get(path) {
            reason
        } else {
            continue;
        };
        report.find(path, &[], None, reason);
    }
    Ok(report.finish(Level::Scope, false))
}

fn oracles() -> LevelReport {
    LevelReport {
        level: Level::Oracles,
        status: Status::NotRun,
        blocking: false,
        hunks: Vec::new(),
        findings: Vec::new(),
        omitted_findings: 0,
        changes: Vec::new(),
        omitted_changes: 0,
        reason: Some("repository oracles are not implemented".to_string()),
    }
}

pub fn verify(
    repo: &Path,
    state: &MergeState,
    source: &ResultSource,
    origin: Origin,
) -> Result<Verdict, ConflictError> {
    let repo = Repository::open(repo)?;
    let odb = repo.odb()?;
    let _discarded_writes = odb.add_new_mempack_backend(MEMORY_PRIORITY)?;
    let merge = Merge::compute(&repo, state)?;
    let (snapshot, kind) = match source {
        ResultSource::WorkTree => (worktree_snapshot(&repo)?, ResultKind::WorkTree),
        ResultSource::Commit(revision) => {
            let (snapshot, id) = commit_snapshot(&repo, revision)?;
            (snapshot, ResultKind::Commit(id.to_string()))
        }
    };
    let mut levels = vec![
        unresolved(&repo, &merge, &snapshot)?,
        parse(&repo, &merge, &snapshot)?,
        preservation(&repo, &merge, &snapshot)?,
        scope(&repo, &merge, &snapshot)?,
        oracles(),
    ];
    for report in &mut levels {
        report.blocking = match report.level {
            Level::Unresolved | Level::Parse => true,
            Level::Scope => origin == Origin::Resolver,
            Level::Preservation | Level::Oracles => false,
        };
    }
    let highest_level_run = levels
        .iter()
        .filter(|report| report.status != Status::NotRun)
        .map(|report| report.level.number())
        .max();
    Ok(Verdict {
        version: VERDICT_VERSION,
        operation: state.operation,
        ours: state.ours.clone(),
        theirs: state.theirs.clone(),
        base: state.base.clone(),
        result: kind,
        conflicts: merge
            .files
            .iter()
            .map(|file| ConflictSummary {
                path: file.path.clone(),
                kind: file.kind,
                hunks: file.hunk_ids(),
            })
            .collect(),
        origin,
        highest_level_run,
        blocked: blocked(&levels),
        flags: flags(&levels),
        summary: summarise(&levels, highest_level_run),
        levels,
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::{read_worktree, Content};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_path_that_cannot_be_followed_or_opened_is_unreadable() {
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        std::fs::write(&locked, "x").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let long = "n".repeat(300);
        for path in ["../up", &long, "locked/child", "locked"] {
            let found = read_worktree(root.path(), path);
            assert!(matches!(found, Content::Unreadable), "{path}");
        }
    }
}
