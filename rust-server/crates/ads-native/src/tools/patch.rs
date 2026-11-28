use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::{Cancellation, NativeError, NativeResult};

const MAX_PATCH_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    pub kind: String,
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatchAction {
    Update,
    Add,
    Delete,
}

#[derive(Debug, Clone)]
struct PatchOperation {
    action: PatchAction,
    file_path: String,
    lines: Vec<String>,
}

pub(crate) fn apply_patch(
    workspace_root: &Path,
    patch: &str,
    cancellation: &Cancellation,
) -> NativeResult<Vec<ChangedFile>> {
    cancellation.check()?;
    let operations = parse_patch_operations(patch)?;
    let mut staged: Vec<(PathBuf, Option<String>)> = Vec::new();
    let mut originals: Vec<(PathBuf, Option<String>, Option<u32>)> = Vec::new();
    let mut changed_files = Vec::with_capacity(operations.len());

    for operation in operations {
        cancellation.check()?;
        let target = super::resolve_path(
            workspace_root,
            &operation.file_path,
            operation.action == PatchAction::Add,
        )?;
        let existing = if let Some((_, content)) = staged.iter().find(|(path, _)| path == &target) {
            content.clone()
        } else if target.exists() {
            Some(read_utf8(&target)?)
        } else {
            None
        };
        if !originals.iter().any(|(path, _, _)| path == &target) {
            let mode = file_mode(&target);
            originals.push((target.clone(), existing.clone(), mode));
        }
        let updated = apply_operation(existing, &operation)?;
        if let Some((_, content)) = staged.iter_mut().find(|(path, _)| path == &target) {
            *content = updated;
        } else {
            staged.push((target, updated));
        }
        changed_files.push(ChangedFile {
            kind: match operation.action {
                PatchAction::Add => "add",
                PatchAction::Delete => "delete",
                PatchAction::Update => "modify",
            }
            .to_string(),
            path: operation.file_path,
        });
    }

    let mut written = Vec::new();
    for (target, content) in &staged {
        cancellation.check()?;
        let result = write_file(target, content.as_deref());
        if let Err(error) = result {
            rollback(&written, &originals);
            return Err(error);
        }
        written.push(target.clone());
    }
    Ok(changed_files)
}

fn read_utf8(path: &Path) -> NativeResult<String> {
    fs::read_to_string(path)
        .map_err(|error| NativeError::Tool(format!("failed to read {}: {error}", path.display())))
}

fn write_file(path: &Path, content: Option<&str>) -> NativeResult<()> {
    match content {
        None => fs::remove_file(path).map_err(|error| {
            NativeError::Tool(format!("failed to delete {}: {error}", path.display()))
        }),
        Some(content) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    NativeError::Tool(format!("failed to create {}: {error}", parent.display()))
                })?;
            }
            fs::write(path, content).map_err(|error| {
                NativeError::Tool(format!("failed to write {}: {error}", path.display()))
            })
        }
    }
}

fn rollback(written: &[PathBuf], originals: &[(PathBuf, Option<String>, Option<u32>)]) {
    let originals = originals
        .iter()
        .map(|(path, content, mode)| (path.clone(), (content.clone(), *mode)))
        .collect::<HashMap<_, _>>();
    for path in written.iter().rev() {
        let Some((content, mode)) = originals.get(path) else {
            continue;
        };
        match content {
            None => {
                let _ = fs::remove_file(path);
            }
            Some(content) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(path, content);
                set_file_mode(path, *mode);
            }
        }
    }
}

fn file_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .ok()
            .map(|metadata| metadata.permissions().mode())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn set_file_mode(path: &Path, mode: Option<u32>) {
    #[cfg(unix)]
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

fn parse_patch_operations(patch: &str) -> NativeResult<Vec<PatchOperation>> {
    if patch.len() > MAX_PATCH_BYTES {
        return Err(NativeError::Tool("Patch is too large".to_string()));
    }
    let normalized = patch.replace("\r\n", "\n");
    let mut operations = Vec::new();
    let mut current: Option<PatchOperation> = None;
    let mut unified_header: Option<(String, String)> = None;
    for line in normalized.lines() {
        if line == "*** Begin Patch" {
            continue;
        }
        if line == "*** End Patch" {
            flush_operation(&mut operations, &mut current)?;
            unified_header = None;
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Update File: ") {
            flush_operation(&mut operations, &mut current)?;
            unified_header = None;
            current = Some(PatchOperation {
                action: PatchAction::Update,
                file_path: normalize_patch_path(path),
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Add File: ") {
            flush_operation(&mut operations, &mut current)?;
            unified_header = None;
            current = Some(PatchOperation {
                action: PatchAction::Add,
                file_path: normalize_patch_path(path),
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(path) = line.strip_prefix("*** Delete File: ") {
            flush_operation(&mut operations, &mut current)?;
            unified_header = None;
            current = Some(PatchOperation {
                action: PatchAction::Delete,
                file_path: normalize_patch_path(path),
                lines: Vec::new(),
            });
            continue;
        }
        if line.starts_with("diff --git ") {
            flush_operation(&mut operations, &mut current)?;
            unified_header = None;
            continue;
        }
        if let Some(path) = line.strip_prefix("--- ") {
            flush_operation(&mut operations, &mut current)?;
            unified_header = Some((normalize_patch_path(path), String::new()));
            continue;
        }
        if let Some(path) = line.strip_prefix("+++ ") {
            if let Some((old_path, _)) = unified_header.as_mut() {
                let new_path = normalize_patch_path(path);
                let action = if old_path.is_empty() {
                    PatchAction::Add
                } else if new_path.is_empty() {
                    PatchAction::Delete
                } else {
                    PatchAction::Update
                };
                let file_path = if new_path.is_empty() {
                    old_path.clone()
                } else {
                    new_path
                };
                current = Some(PatchOperation {
                    action,
                    file_path,
                    lines: Vec::new(),
                });
                unified_header = None;
            }
            continue;
        }
        if let Some(operation) = current.as_mut() {
            operation.lines.push(line.to_string());
        }
    }
    flush_operation(&mut operations, &mut current)?;
    if operations.is_empty() {
        return Err(NativeError::Tool(
            "Patch contains no file operations".to_string(),
        ));
    }
    if operations.len() > 32 {
        return Err(NativeError::Tool(
            "Patch touches too many files".to_string(),
        ));
    }
    if operations
        .iter()
        .any(|operation| operation.file_path.is_empty())
    {
        return Err(NativeError::Tool(
            "Patch contains an invalid file path".to_string(),
        ));
    }
    Ok(operations)
}

fn flush_operation(
    operations: &mut Vec<PatchOperation>,
    current: &mut Option<PatchOperation>,
) -> NativeResult<()> {
    let Some(operation) = current.take() else {
        return Ok(());
    };
    if operation.action == PatchAction::Update
        && !operation.lines.iter().any(|line| line.starts_with("@@"))
    {
        return Err(NativeError::Tool(format!(
            "Patch for {} has no hunks",
            operation.file_path
        )));
    }
    operations.push(operation);
    Ok(())
}

fn normalize_patch_path(value: &str) -> String {
    let normalized = value.trim();
    let normalized = normalized.strip_prefix("a/").unwrap_or(normalized);
    let normalized = normalized.strip_prefix("b/").unwrap_or(normalized);
    if normalized.is_empty() || normalized == "/dev/null" {
        String::new()
    } else {
        normalized.to_string()
    }
}

fn apply_operation(
    original: Option<String>,
    operation: &PatchOperation,
) -> NativeResult<Option<String>> {
    match operation.action {
        PatchAction::Delete => {
            if original.is_none() {
                return Err(NativeError::Tool(format!(
                    "Cannot delete missing file {}",
                    operation.file_path
                )));
            }
            Ok(None)
        }
        PatchAction::Add => {
            if original.is_some() {
                return Err(NativeError::Tool(format!(
                    "Cannot add existing file {}",
                    operation.file_path
                )));
            }
            let lines = operation
                .lines
                .iter()
                .filter(|line| line.starts_with('+') || line.is_empty())
                .map(|line| line.strip_prefix('+').unwrap_or(line))
                .collect::<Vec<_>>();
            Ok(Some(format!("{}\n", lines.join("\n"))))
        }
        PatchAction::Update => {
            let Some(original) = original else {
                return Err(NativeError::Tool(format!(
                    "Cannot update missing file {}",
                    operation.file_path
                )));
            };
            apply_update_hunks(&original, &operation.lines, &operation.file_path).map(Some)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HunkLine {
    Context(String),
    Addition(String),
    Deletion(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnifiedHunkCoords {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
}

#[derive(Debug, Clone)]
struct PatchHunk {
    coords: Option<UnifiedHunkCoords>,
    anchor: Option<String>,
    lines: Vec<HunkLine>,
}

fn parse_unified_range(token: &str, prefix: char) -> Option<(usize, usize)> {
    let body = token.strip_prefix(prefix)?;
    if let Some((start, count)) = body.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((body.parse().ok()?, 1))
    }
}

fn parse_hunk_header(header: &str) -> (Option<UnifiedHunkCoords>, Option<String>) {
    let Some(rest) = header.strip_prefix("@@") else {
        return (None, None);
    };
    if let Some((coord_section, after_closing)) = rest.split_once("@@") {
        let mut parts = coord_section.split_whitespace();
        let coords = match (parts.next(), parts.next(), parts.next()) {
            (Some(old_part), Some(new_part), None) => {
                match (
                    parse_unified_range(old_part, '-'),
                    parse_unified_range(new_part, '+'),
                ) {
                    (Some((old_start, old_count)), Some((new_start, new_count))) => {
                        Some(UnifiedHunkCoords {
                            old_start,
                            old_count,
                            new_start,
                            new_count,
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let anchor = after_closing.trim();
        let anchor = (!anchor.is_empty()).then(|| anchor.to_string());
        return (coords, anchor);
    }
    let anchor = rest.trim();
    let anchor = (!anchor.is_empty()).then(|| anchor.to_string());
    (None, anchor)
}

fn parse_hunk_line(line: &str) -> Option<HunkLine> {
    if line == "\\ No newline at end of file" || line == "*** End of File" {
        return None;
    }
    if line.is_empty() {
        return Some(HunkLine::Context(String::new()));
    }
    if let Some(rest) = line.strip_prefix(' ') {
        return Some(HunkLine::Context(rest.to_string()));
    }
    if let Some(rest) = line.strip_prefix('+') {
        return Some(HunkLine::Addition(rest.to_string()));
    }
    if let Some(rest) = line.strip_prefix('-') {
        return Some(HunkLine::Deletion(rest.to_string()));
    }
    None
}

fn matches_old_lines_at(lines: &[String], index: usize, old_lines: &[&str]) -> bool {
    index + old_lines.len() <= lines.len()
        && old_lines
            .iter()
            .enumerate()
            .all(|(offset, expected)| lines[index + offset].trim_end() == expected.trim_end())
}

fn split_file(text: &str) -> (Vec<String>, bool) {
    let normalized = text.replace("\r\n", "\n");
    if normalized.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_newline = normalized.ends_with('\n');
    let body = if trailing_newline {
        &normalized[..normalized.len() - 1]
    } else {
        normalized.as_str()
    };
    (
        body.split('\n').map(str::to_string).collect(),
        trailing_newline,
    )
}

fn apply_update_hunks(
    original: &str,
    patch_lines: &[String],
    file_path: &str,
) -> NativeResult<String> {
    let (mut lines, trailing_newline) = split_file(original);
    let mut hunks: Vec<PatchHunk> = Vec::new();
    let mut current: Option<PatchHunk> = None;
    for line in patch_lines {
        if line.starts_with("@@") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            let (coords, anchor) = parse_hunk_header(line);
            current = Some(PatchHunk {
                coords,
                anchor,
                lines: Vec::new(),
            });
            continue;
        }
        if let Some(hunk) = current.as_mut()
            && let Some(parsed) = parse_hunk_line(line)
        {
            hunk.lines.push(parsed);
        }
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }
    if hunks.is_empty() {
        return Err(NativeError::Tool(format!(
            "Patch for {file_path} has no hunks"
        )));
    }

    let mut search_from = 0usize;
    let mut line_delta: isize = 0;
    for hunk in hunks {
        if hunk.lines.is_empty() {
            continue;
        }
        let old_lines: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|line| match line {
                HunkLine::Context(text) | HunkLine::Deletion(text) => Some(text.as_str()),
                HunkLine::Addition(_) => None,
            })
            .collect();
        let has_additions = hunk
            .lines
            .iter()
            .any(|line| matches!(line, HunkLine::Addition(_)));
        if old_lines.is_empty() && !has_additions {
            continue;
        }

        let match_at = if old_lines.is_empty() {
            resolve_insertion_only_position(&hunk, &lines, search_from, line_delta, file_path)?
        } else {
            let mut found = None;
            if let Some(coords) = hunk.coords
                && coords.old_start >= 1
            {
                let hint = (coords.old_start - 1) as isize + line_delta;
                if hint >= search_from as isize
                    && matches_old_lines_at(&lines, hint as usize, &old_lines)
                {
                    found = Some(hint as usize);
                }
            }
            if found.is_none() && old_lines.len() <= lines.len() {
                for index in search_from..=lines.len() - old_lines.len() {
                    if matches_old_lines_at(&lines, index, &old_lines) {
                        found = Some(index);
                        break;
                    }
                }
            }
            found.ok_or_else(|| {
                NativeError::Tool(format!("Patch context did not match {file_path}"))
            })?
        };

        let mut replacement = Vec::new();
        let mut old_offset = 0usize;
        for line in &hunk.lines {
            match line {
                HunkLine::Context(text) => {
                    replacement.push(
                        lines
                            .get(match_at + old_offset)
                            .cloned()
                            .unwrap_or_else(|| text.clone()),
                    );
                    old_offset += 1;
                }
                HunkLine::Deletion(_) => {
                    old_offset += 1;
                }
                HunkLine::Addition(text) => {
                    replacement.push(text.clone());
                }
            }
        }
        let old_len = old_lines.len();
        let new_len = replacement.len();
        let suffix = lines.split_off(match_at + old_len);
        lines.truncate(match_at);
        search_from = lines.len() + new_len;
        lines.extend(replacement);
        lines.extend(suffix);
        line_delta += (new_len as isize) - (old_len as isize);
    }
    let output = lines.join("\n");
    Ok(if trailing_newline {
        format!("{output}\n")
    } else {
        output
    })
}

fn resolve_insertion_only_position(
    hunk: &PatchHunk,
    lines: &[String],
    search_from: usize,
    line_delta: isize,
    file_path: &str,
) -> NativeResult<usize> {
    if let Some(coords) = hunk.coords {
        if coords.old_count != 0 {
            return Err(NativeError::Tool(format!(
                "Insertion-only patch hunk in {file_path} has non-zero old line count ({})",
                coords.old_count
            )));
        }
        let adjusted = (coords.old_start as isize) + line_delta;
        if adjusted < search_from as isize {
            return Err(NativeError::Tool(format!(
                "Insertion-only patch hunk coordinate in {file_path} precedes prior hunk"
            )));
        }
        let target = adjusted as usize;
        if target > lines.len() {
            return Err(NativeError::Tool(format!(
                "Insertion-only patch hunk coordinate in {file_path} is out of bounds"
            )));
        }
        let _ = (coords.new_start, coords.new_count);
        return Ok(target);
    }

    if let Some(anchor) = hunk.anchor.as_deref() {
        let trimmed_anchor = anchor.trim();
        let matches: Vec<usize> = lines
            .iter()
            .enumerate()
            .skip(search_from)
            .filter(|(_, line)| line.trim() == trimmed_anchor)
            .map(|(idx, _)| idx)
            .collect();
        return match matches.as_slice() {
            [idx] => Ok(idx + 1),
            [] => Err(NativeError::Tool(format!(
                "Insertion-only patch anchor did not match {file_path}"
            ))),
            _ => Err(NativeError::Tool(format!(
                "Insertion-only patch anchor was ambiguous in {file_path}"
            ))),
        };
    }

    Err(NativeError::Tool(format!(
        "Insertion-only patch hunk in {file_path} requires hunk coordinates or an unambiguous context anchor"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_context_hunks_and_preserves_matched_whitespace() {
        let patch = [
            "*** Begin Patch",
            "*** Update File: src/file.txt",
            "@@",
            " before",
            "-keep",
            "+after",
            "*** End Patch",
        ]
        .join("\n");
        let operations = parse_patch_operations(&patch).expect("operations");
        let result =
            apply_operation(Some("before  \nkeep\n".to_string()), &operations[0]).expect("patched");
        assert_eq!(result.as_deref(), Some("before  \nafter\n"));
    }

    #[test]
    fn fails_before_returning_any_staged_content_when_a_hunk_does_not_match() {
        let operations = parse_patch_operations(
            "*** Begin Patch\n*** Update File: two.txt\n@@\n-missing\n+changed\n*** End Patch",
        )
        .expect("operations");
        assert!(apply_operation(Some("two\n".to_string()), &operations[0]).is_err());
    }

    #[test]
    fn preserves_bare_empty_context_line_over_blank_line_file() {
        let patch = [
            "*** Begin Patch",
            "*** Update File: blank.txt",
            "@@",
            " alpha",
            "",
            "-omega",
            "+beta",
            "*** End Patch",
            "",
        ]
        .join("\n");
        let operations = parse_patch_operations(&patch).expect("operations");
        let result =
            apply_operation(Some("alpha\n\nomega\n".to_string()), &operations[0]).expect("patched");
        assert_eq!(result.as_deref(), Some("alpha\n\nbeta\n"));
    }

    #[test]
    fn preserves_single_leading_space_empty_context_line() {
        let patch = [
            "*** Begin Patch",
            "*** Update File: blank.txt",
            "@@",
            " alpha",
            " ",
            "-omega",
            "+beta",
            "*** End Patch",
        ]
        .join("\n");
        let operations = parse_patch_operations(&patch).expect("operations");
        let result =
            apply_operation(Some("alpha\n\nomega\n".to_string()), &operations[0]).expect("patched");
        assert_eq!(result.as_deref(), Some("alpha\n\nbeta\n"));
    }

    #[test]
    fn inserts_pure_insertion_hunk_at_declared_unified_diff_coordinate() {
        let patch = [
            "--- a/lines.txt",
            "+++ b/lines.txt",
            "@@ -2,0 +3,1 @@",
            "+inserted",
            "",
        ]
        .join("\n");
        let operations = parse_patch_operations(&patch).expect("operations");
        let result = apply_operation(
            Some("one\ntwo\nthree\n".to_string()),
            &operations[0],
        )
        .expect("patched");
        assert_eq!(result.as_deref(), Some("one\ntwo\ninserted\nthree\n"));
    }

    #[test]
    fn inserts_pure_insertion_hunk_at_start_and_end_coordinates_and_unambiguous_anchor() {
        // Start of file: @@ -0,0 +1,1 @@
        let start_patch = "--- a/lines.txt\n+++ b/lines.txt\n@@ -0,0 +1,1 @@\n+zero\n";
        let start_ops = parse_patch_operations(start_patch).expect("start ops");
        let start_res =
            apply_operation(Some("one\ntwo\n".to_string()), &start_ops[0]).expect("start");
        assert_eq!(start_res.as_deref(), Some("zero\none\ntwo\n"));

        // End of file: @@ -2,0 +3,1 @@
        let end_patch = "--- a/lines.txt\n+++ b/lines.txt\n@@ -2,0 +3,1 @@\n+three\n";
        let end_ops = parse_patch_operations(end_patch).expect("end ops");
        let end_res = apply_operation(Some("one\ntwo\n".to_string()), &end_ops[0]).expect("end");
        assert_eq!(end_res.as_deref(), Some("one\ntwo\nthree\n"));

        // Unambiguous context anchor header: @@ fn target()
        let anchor_patch = [
            "*** Begin Patch",
            "*** Update File: code.rs",
            "@@ fn target()",
            "+    let inserted = true;",
            "*** End Patch",
        ]
        .join("\n");
        let anchor_ops = parse_patch_operations(&anchor_patch).expect("anchor ops");
        let anchor_res = apply_operation(
            Some("fn other() {}\nfn target()\n{\n}\n".to_string()),
            &anchor_ops[0],
        )
        .expect("anchor");
        assert_eq!(
            anchor_res.as_deref(),
            Some("fn other() {}\nfn target()\n    let inserted = true;\n{\n}\n")
        );
    }

    #[test]
    fn rejects_unanchored_ambiguous_and_out_of_bounds_insertion_only_hunks_without_modifying_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("target.txt");
        let original = "dup\none\ndup\n";
        fs::write(&file, original).expect("write original");
        let cancel = Cancellation::new();

        // 1. Bare @@ insertion-only hunk (no coordinate, no anchor)
        let unanchored = "*** Begin Patch\n*** Update File: target.txt\n@@\n+injected\n*** End Patch";
        assert!(apply_patch(dir.path(), unanchored, &cancel).is_err());
        assert_eq!(fs::read_to_string(&file).expect("read"), original);

        // 2. Ambiguous anchor insertion-only hunk
        let ambiguous = "*** Begin Patch\n*** Update File: target.txt\n@@ dup\n+injected\n*** End Patch";
        assert!(apply_patch(dir.path(), ambiguous, &cancel).is_err());
        assert_eq!(fs::read_to_string(&file).expect("read"), original);

        // 3. Out-of-bounds coordinate insertion-only hunk
        let oob = "--- a/target.txt\n+++ b/target.txt\n@@ -10,0 +11,1 @@\n+injected\n";
        assert!(apply_patch(dir.path(), oob, &cancel).is_err());
        assert_eq!(fs::read_to_string(&file).expect("read"), original);
    }

    #[test]
    fn preserves_multi_hunk_forward_ordering_and_atomic_failure_on_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("multi.txt");
        let original = "a\nb\nc\nd\n";
        fs::write(&file, original).expect("write original");
        let cancel = Cancellation::new();

        // Valid multi-hunk with forward ordering + cumulative line delta into insertion-only hunk.
        let valid_multi = [
            "--- a/multi.txt",
            "+++ b/multi.txt",
            "@@ -1,2 +1,3 @@",
            " a",
            "+a2",
            " b",
            "@@ -3,0 +5,1 @@",
            "+after_c",
        ]
        .join("\n");
        let changed = apply_patch(dir.path(), &valid_multi, &cancel).expect("multi patch");
        assert_eq!(changed.len(), 1);
        assert_eq!(
            fs::read_to_string(&file).expect("read"),
            "a\na2\nb\nc\nafter_c\nd\n"
        );

        // Atomic failure: hunk 1 matches, hunk 2 fails -> file remains unchanged.
        let before_fail = fs::read_to_string(&file).expect("read");
        let failing_multi = [
            "*** Begin Patch",
            "*** Update File: multi.txt",
            "@@",
            " a",
            "-a2",
            "+a3",
            "@@",
            "-does_not_exist",
            "+nope",
            "*** End Patch",
        ]
        .join("\n");
        assert!(apply_patch(dir.path(), &failing_multi, &cancel).is_err());
        assert_eq!(fs::read_to_string(&file).expect("read"), before_fail);
    }
}
