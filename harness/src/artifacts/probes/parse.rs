#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hunk {
    pub start: usize,
    pub end: usize,
    pub first_line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub kind: ChangeKind,
    pub old_path: String,
    pub new_path: String,
    pub old_mode: Option<String>,
    pub new_mode: Option<String>,
    pub binary: bool,
    pub binary_bytes: u64,
    pub hunks: Vec<Hunk>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPatch<'a> {
    pub bytes: &'a [u8],
    pub files: Vec<FileChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError(pub &'static str);

impl FileChange {
    pub fn added_lines<'a>(&'a self, bytes: &'a [u8]) -> impl Iterator<Item = (u32, &'a [u8])> {
        self.hunks.iter().flat_map(move |hunk| {
            let mut number = hunk.first_line;
            lines_of(&bytes[hunk.start..hunk.end]).filter_map(move |line| match line.first() {
                Some(b'+') => {
                    let at = number;
                    number += 1;
                    Some((at, &line[1..]))
                }
                Some(b' ') => {
                    number += 1;
                    None
                }
                _ => None,
            })
        })
    }

    pub fn paths(&self) -> [&str; 2] {
        [&self.old_path, &self.new_path]
    }
}

fn lines_of(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = bytes;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
        let line = &rest[..end];
        rest = &rest[(end + 1).min(rest.len())..];
        Some(line)
    })
}

struct Line<'a> {
    text: &'a [u8],
    end: usize,
}

fn split_lines(bytes: &[u8]) -> Vec<Line<'_>> {
    let mut lines = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let end = bytes[start..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(bytes.len(), |at| start + at);
        lines.push(Line {
            text: &bytes[start..end],
            end: (end + 1).min(bytes.len()),
        });
        start = end + 1;
    }
    lines
}

fn unquote(input: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let mut out = Vec::new();
    let mut i = 1;
    while i < input.len() {
        match input[i] {
            b'"' => return Some((out, &input[i + 1..])),
            b'\\' => {
                i += 1;
                let escaped = *input.get(i)?;
                match escaped {
                    b'a' => out.push(7),
                    b'b' => out.push(8),
                    b'f' => out.push(12),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(11),
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'0'..=b'3' => {
                        let digits = input.get(i..i + 3)?;
                        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
                            return None;
                        }
                        let value = digits
                            .iter()
                            .fold(0u32, |acc, digit| acc * 8 + u32::from(digit - b'0'));
                        out.push(u8::try_from(value).ok()?);
                        i += 2;
                    }
                    _ => return None,
                }
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    None
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

fn whole_path(input: &[u8]) -> Option<String> {
    if input.first() == Some(&b'"') {
        let (decoded, rest) = unquote(input)?;
        return rest.is_empty().then(|| text(decoded));
    }
    Some(text(input.to_vec()))
}

fn strip_prefix(path: String, prefix: &str) -> Option<String> {
    path.strip_prefix(prefix).map(str::to_string)
}

fn header_paths(rest: &[u8]) -> Option<(String, String)> {
    if rest.first() == Some(&b'"') {
        let (old, after) = unquote(rest)?;
        let after = after.strip_prefix(b" ")?;
        let new = whole_path(after)?;
        return Some((strip_prefix(text(old), "a/")?, strip_prefix(new, "b/")?));
    }
    let (first, tail) = rest.split_at(rest.iter().position(|b| *b == b' ')?);
    if tail.get(1) == Some(&b'"') {
        let new = whole_path(&tail[1..])?;
        return Some((
            strip_prefix(text(first.to_vec()), "a/")?,
            strip_prefix(new, "b/")?,
        ));
    }
    if rest.len() < 5 || !(rest.len() - 5).is_multiple_of(2) {
        return None;
    }
    let path_len = (rest.len() - 5) / 2;
    let old = rest.strip_prefix(b"a/")?;
    let (old_path, new_part) = old.split_at(path_len);
    let new_path = new_part.strip_prefix(b" b/")?;
    if old_path != new_path {
        return None;
    }
    Some((text(old_path.to_vec()), text(new_path.to_vec())))
}

fn mode_of(rest: &[u8]) -> String {
    text(rest.to_vec())
}

struct Header {
    kind: ChangeKind,
    old_mode: Option<String>,
    new_mode: Option<String>,
    rename_from: Option<String>,
    rename_to: Option<String>,
    minus: Option<String>,
    plus: Option<String>,
    index_mode: Option<String>,
}

fn side_path(rest: &[u8], prefix: &str) -> Result<Option<String>, ParseError> {
    let rest = match rest.iter().position(|b| *b == b'\t') {
        Some(at) if rest.first() != Some(&b'"') => &rest[..at],
        _ => rest,
    };
    if rest == b"/dev/null" {
        return Ok(None);
    }
    let path = whole_path(rest).ok_or(ParseError("bad_path_line"))?;
    strip_prefix(path, prefix)
        .map(Some)
        .ok_or(ParseError("bad_path_prefix"))
}

fn parse_hunk_header(line: &[u8]) -> Option<(u32, u32, u32)> {
    let body = std::str::from_utf8(line).ok()?.strip_prefix("@@ -")?;
    let (old, rest) = body.split_once(" +")?;
    let (new, _) = rest.split_once(" @@")?;
    let counts = |spec: &str| -> Option<(u32, u32)> {
        match spec.split_once(',') {
            Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
            None => Some((spec.parse().ok()?, 1)),
        }
    };
    let (_, old_count) = counts(old)?;
    let (new_start, new_count) = counts(new)?;
    Some((old_count, new_count, new_start.max(1)))
}

pub fn parse(bytes: &[u8]) -> Result<ParsedPatch<'_>, ParseError> {
    if bytes.is_empty() {
        return Err(ParseError("empty"));
    }
    let lines = split_lines(bytes);
    let mut files = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = &lines[index];
        let rest = line
            .text
            .strip_prefix(b"diff --git ")
            .ok_or(ParseError("unexpected_line"))?;
        let from_header = header_paths(rest);
        index += 1;
        let mut header = Header {
            kind: ChangeKind::Modified,
            old_mode: None,
            new_mode: None,
            rename_from: None,
            rename_to: None,
            minus: None,
            plus: None,
            index_mode: None,
        };
        let mut minus_null = false;
        let mut plus_null = false;
        let mut binary = false;
        let mut binary_bytes = 0u64;
        let mut hunks = Vec::new();
        while index < lines.len() {
            let text = lines[index].text;
            if text.starts_with(b"diff --git ") {
                break;
            }
            if let Some(rest) = text.strip_prefix(b"old mode ") {
                header.old_mode = Some(mode_of(rest));
            } else if let Some(rest) = text.strip_prefix(b"new mode ") {
                header.new_mode = Some(mode_of(rest));
            } else if let Some(rest) = text.strip_prefix(b"deleted file mode ") {
                header.kind = ChangeKind::Deleted;
                header.old_mode = Some(mode_of(rest));
            } else if let Some(rest) = text.strip_prefix(b"new file mode ") {
                header.kind = ChangeKind::Added;
                header.new_mode = Some(mode_of(rest));
            } else if let Some(rest) = text.strip_prefix(b"rename from ") {
                header.kind = ChangeKind::Renamed;
                header.rename_from = whole_path(rest);
            } else if let Some(rest) = text.strip_prefix(b"rename to ") {
                header.rename_to = whole_path(rest);
            } else if let Some(rest) = text.strip_prefix(b"copy from ") {
                header.kind = ChangeKind::Copied;
                header.rename_from = whole_path(rest);
            } else if let Some(rest) = text.strip_prefix(b"copy to ") {
                header.rename_to = whole_path(rest);
            } else if text.starts_with(b"similarity index ")
                || text.starts_with(b"dissimilarity index ")
            {
            } else if let Some(rest) = text.strip_prefix(b"index ") {
                let mode = rest.split(|b| *b == b' ').nth(1);
                header.index_mode = mode.map(mode_of);
            } else if let Some(rest) = text.strip_prefix(b"--- ") {
                header.minus = side_path(rest, "a/")?;
                minus_null = header.minus.is_none();
            } else if let Some(rest) = text.strip_prefix(b"+++ ") {
                header.plus = side_path(rest, "b/")?;
                plus_null = header.plus.is_none();
            } else if text.starts_with(b"Binary files ") {
                binary = true;
            } else if text == b"GIT binary patch" {
                binary = true;
                index += 1;
                let mut blocks = 0;
                while index < lines.len() {
                    let block = lines[index].text;
                    let size = block
                        .strip_prefix(b"literal ")
                        .or_else(|| block.strip_prefix(b"delta "))
                        .and_then(|digits| std::str::from_utf8(digits).ok())
                        .and_then(|digits| digits.parse::<u64>().ok());
                    let Some(size) = size else { break };
                    if blocks == 0 {
                        binary_bytes = size;
                    }
                    blocks += 1;
                    index += 1;
                    while index < lines.len() && !lines[index].text.is_empty() {
                        index += 1;
                    }
                    index += 1;
                }
                if blocks == 0 {
                    return Err(ParseError("bad_binary_block"));
                }
                continue;
            } else if text.starts_with(b"@@ ") {
                let (mut old_left, mut new_left, first_line) =
                    parse_hunk_header(text).ok_or(ParseError("bad_hunk_header"))?;
                let start = lines[index].end;
                index += 1;
                let mut end = start;
                while (old_left > 0 || new_left > 0) && index < lines.len() {
                    let body = &lines[index];
                    match body.text.first() {
                        Some(b' ') | None if old_left > 0 && new_left > 0 => {
                            old_left -= 1;
                            new_left -= 1;
                        }
                        Some(b'\\') => {}
                        Some(b'-') if old_left > 0 => old_left -= 1,
                        Some(b'+') if new_left > 0 => new_left -= 1,
                        _ => return Err(ParseError("bad_hunk_body")),
                    }
                    end = body.end;
                    index += 1;
                }
                if old_left > 0 || new_left > 0 {
                    return Err(ParseError("short_hunk"));
                }
                while index < lines.len() && lines[index].text.first() == Some(&b'\\') {
                    end = lines[index].end;
                    index += 1;
                }
                hunks.push(Hunk {
                    start,
                    end,
                    first_line,
                });
                continue;
            } else if !text.is_empty() {
                return Err(ParseError("unknown_header"));
            }
            index += 1;
        }
        let (old_path, new_path) = resolve_paths(&header, from_header, minus_null, plus_null)?;
        let mode = |explicit: &Option<String>| explicit.clone().or(header.index_mode.clone());
        let (old_mode, new_mode) = match header.kind {
            ChangeKind::Added => (None, header.new_mode.clone()),
            ChangeKind::Deleted => (header.old_mode.clone(), None),
            _ => (mode(&header.old_mode), mode(&header.new_mode)),
        };
        files.push(FileChange {
            kind: header.kind,
            old_path,
            new_path,
            old_mode,
            new_mode,
            binary,
            binary_bytes,
            hunks,
        });
    }
    Ok(ParsedPatch { bytes, files })
}

fn resolve_paths(
    header: &Header,
    from_header: Option<(String, String)>,
    minus_null: bool,
    plus_null: bool,
) -> Result<(String, String), ParseError> {
    if matches!(header.kind, ChangeKind::Renamed | ChangeKind::Copied) {
        return match (&header.rename_from, &header.rename_to) {
            (Some(from), Some(to)) => Ok((from.clone(), to.clone())),
            _ => Err(ParseError("rename_without_paths")),
        };
    }
    let from_lines = match (&header.minus, &header.plus) {
        (Some(minus), Some(plus)) => Some((minus.clone(), plus.clone())),
        (None, Some(plus)) if minus_null => Some((plus.clone(), plus.clone())),
        (Some(minus), None) if plus_null => Some((minus.clone(), minus.clone())),
        _ => None,
    };
    match (from_header, from_lines) {
        (Some(header_pair), Some(line_pair)) if header_pair != line_pair => {
            Err(ParseError("header_mismatch"))
        }
        (Some(pair), _) | (None, Some(pair)) => Ok(pair),
        (None, None) => Err(ParseError("no_paths")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn added_file(path: &str, mode: &str, body: &str) -> String {
        let count = body.lines().count();
        let lines: String = body.lines().map(|line| format!("+{line}\n")).collect();
        format!(
            "diff --git a/{path} b/{path}\nnew file mode {mode}\nindex 0000000000000000000000000000000000000000..1111111111111111111111111111111111111111\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{count} @@\n{lines}"
        )
    }

    pub(crate) fn modified_file(path: &str, old: &str, new: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{old}\n+{new}\n"
        )
    }

    #[test]
    fn an_added_text_file_yields_its_added_lines_with_numbers() {
        let patch = added_file("src/a.rs", "100644", "one\ntwo");
        let parsed = parse(patch.as_bytes()).unwrap();
        assert_eq!(parsed.files.len(), 1);
        let file = &parsed.files[0];
        assert_eq!(file.kind, ChangeKind::Added);
        assert_eq!(file.new_path, "src/a.rs");
        assert_eq!(file.new_mode.as_deref(), Some("100644"));
        assert_eq!(file.old_mode, None);
        let added: Vec<_> = file.added_lines(patch.as_bytes()).collect();
        assert_eq!(added, [(1, &b"one"[..]), (2, &b"two"[..])]);
        assert_eq!(file.paths(), ["src/a.rs", "src/a.rs"]);
    }

    #[test]
    fn context_removed_and_no_newline_lines_keep_the_numbering_exact() {
        let patch = "diff --git a/f b/f\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n--- a/f\n+++ b/f\n@@ -3,3 +3,4 @@\n keep\n-old\n+new\n+newer\n\\ No newline at end of file\n tail\n@@ -20 +21 @@\n-x\n+y\n";
        let parsed = parse(patch.as_bytes()).unwrap();
        let added: Vec<_> = parsed.files[0].added_lines(patch.as_bytes()).collect();
        assert_eq!(
            added,
            [(4, &b"new"[..]), (5, &b"newer"[..]), (21, &b"y"[..])]
        );
        assert_eq!(parsed.files[0].old_mode.as_deref(), Some("100644"));
        assert_eq!(parsed.files[0].kind, ChangeKind::Modified);
    }

    #[test]
    fn deleted_renamed_copied_and_mode_only_changes_resolve_their_paths() {
        let deleted = "diff --git a/gone b/gone\ndeleted file mode 100644\nindex 1111111111111111111111111111111111111111..0000000000000000000000000000000000000000\n--- a/gone\n+++ /dev/null\n@@ -1 +0,0 @@\n-bye\n";
        let parsed = parse(deleted.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].kind, ChangeKind::Deleted);
        assert_eq!(parsed.files[0].old_mode.as_deref(), Some("100644"));
        assert_eq!(parsed.files[0].new_mode, None);
        assert_eq!(parsed.files[0].old_path, "gone");

        let renamed = "diff --git a/old name b/new name\nsimilarity index 90%\nrename from old name\nrename to new name\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\n--- a/old name\n+++ b/new name\n@@ -1 +1 @@\n-a\n+b\n";
        let parsed = parse(renamed.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].kind, ChangeKind::Renamed);
        assert_eq!(parsed.files[0].paths(), ["old name", "new name"]);

        let copied = "diff --git a/s b/t\nsimilarity index 100%\ncopy from s\ncopy to t\n";
        let parsed = parse(copied.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].kind, ChangeKind::Copied);
        assert_eq!(parsed.files[0].paths(), ["s", "t"]);

        let mode_only = "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\n";
        let parsed = parse(mode_only.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].old_mode.as_deref(), Some("100644"));
        assert_eq!(parsed.files[0].new_mode.as_deref(), Some("100755"));
        assert_eq!(parsed.files[0].paths(), ["run.sh", "run.sh"]);
    }

    #[test]
    fn quoted_paths_decode_escapes_and_octal_bytes() {
        let patch = "diff --git \"a/caf\\303\\251 \\\"x\\\".txt\" \"b/caf\\303\\251 \\\"x\\\".txt\"\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..1111111111111111111111111111111111111111\n--- /dev/null\n+++ \"b/caf\\303\\251 \\\"x\\\".txt\"\n@@ -0,0 +1 @@\n+hi\n";
        let parsed = parse(patch.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].new_path, "caf\u{e9} \"x\".txt");
        let tabs = "diff --git \"a/t\\tb\" \"b/t\\tb\"\nold mode 100644\nnew mode 100755\n";
        assert_eq!(parse(tabs.as_bytes()).unwrap().files[0].new_path, "t\tb");
        let mixed = "diff --git a/plain \"b/plain\"\nold mode 100644\nnew mode 100755\n";
        assert_eq!(parse(mixed.as_bytes()).unwrap().files[0].new_path, "plain");
    }

    #[test]
    fn a_binary_patch_reports_its_forward_size_once() {
        let patch = "diff --git a/x.bin b/x.bin\nnew file mode 100644\nindex 0000000000000000000000000000000000000000..1111111111111111111111111111111111111111\nGIT binary patch\nliteral 4096\nzcmV;\n\nliteral 0\nHcmV?d00001\n\n";
        let parsed = parse(patch.as_bytes()).unwrap();
        assert!(parsed.files[0].binary);
        assert_eq!(parsed.files[0].binary_bytes, 4096);
        let delta = "diff --git a/x.bin b/x.bin\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\nGIT binary patch\ndelta 12\nzcmV;\n\nliteral 3\nzcmV;\n\n";
        assert_eq!(parse(delta.as_bytes()).unwrap().files[0].binary_bytes, 12);
        let plain = "diff --git a/x.bin b/x.bin\nindex 1111111111111111111111111111111111111111..2222222222222222222222222222222222222222 100644\nBinary files a/x.bin and b/x.bin differ\n";
        assert!(parse(plain.as_bytes()).unwrap().files[0].binary);
    }

    #[test]
    fn several_files_and_a_tab_after_the_path_parse_in_order() {
        let patch = format!(
            "{}{}",
            added_file("a", "100644", "x"),
            modified_file("b", "1", "2")
        )
        .replace("+++ b/a\n", "+++ b/a\t\n");
        let parsed = parse(patch.as_bytes()).unwrap();
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[1].new_path, "b");
    }

    #[test]
    fn malformed_patches_are_refused_with_a_fixed_code() {
        let cases: [(&str, &str); 14] = [
            ("", "empty"),
            ("\n", "unexpected_line"),
            ("hello\n", "unexpected_line"),
            ("diff --git a/a b/a\nsurprise\n", "unknown_header"),
            (
                "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ nonsense @@\n",
                "bad_hunk_header",
            ),
            (
                "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n",
                "short_hunk",
            ),
            (
                "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\nx\n",
                "bad_hunk_body",
            ),
            (
                "diff --git a/a b/a\nGIT binary patch\nnope\n",
                "bad_binary_block",
            ),
            ("diff --git a/a b/a\n--- x/a\n+++ b/a\n", "bad_path_prefix"),
            ("diff --git a/a b/b\nnew file mode 100644\n", "no_paths"),
            (
                "diff --git a/a b/a\n--- a/z\n+++ b/z\n@@ -1 +1 @@\n-x\n+y\n",
                "header_mismatch",
            ),
            (
                "diff --git a/a b/b\nrename from a\n",
                "rename_without_paths",
            ),
            ("diff --git \"a/a b/a\n", "no_paths"),
            ("diff --git a/a b/a\n--- \"a/a\n", "bad_path_line"),
        ];
        for (patch, code) in cases {
            assert_eq!(parse(patch.as_bytes()), Err(ParseError(code)), "{patch:?}");
        }
        assert_eq!(
            parse(b"diff --git a/a b/a\n").unwrap().files[0].new_path,
            "a"
        );
    }

    #[test]
    fn a_header_line_inside_added_content_is_data_not_a_new_file() {
        let patch = added_file("a", "100644", "diff --git a/etc/passwd b/etc/passwd");
        let parsed = parse(patch.as_bytes()).unwrap();
        assert_eq!(parsed.files.len(), 1);
    }

    #[test]
    fn every_quoted_escape_decodes() {
        let patch = "diff --git \"a/\\a\\b\\f\\n\\r\\v\\\\\" \"b/\\a\\b\\f\\n\\r\\v\\\\\"\nold mode 100644\nnew mode 100755\n";
        let parsed = parse(patch.as_bytes()).unwrap();
        assert_eq!(parsed.files[0].new_path, "\u{7}\u{8}\u{c}\n\r\u{b}\\");
    }

    #[test]
    fn headers_without_a_consistent_symmetric_split_have_no_paths() {
        for header in [
            "diff --git a b\n",
            "diff --git a/x b/yy\n",
            "diff --git a/xx b/x\n",
        ] {
            assert_eq!(
                parse(header.as_bytes()),
                Err(ParseError("no_paths")),
                "{header}"
            );
        }
    }

    #[test]
    fn bad_quoted_escapes_are_refused() {
        for bad in ["\"a/\\q\"", "\"a/\\19\"", "\"a/\\3\"", "\"a/\\400\""] {
            let patch = format!("diff --git {bad} {bad}\nold mode 100644\nnew mode 100755\n");
            assert!(parse(patch.as_bytes()).is_err(), "{bad}");
        }
    }
}
