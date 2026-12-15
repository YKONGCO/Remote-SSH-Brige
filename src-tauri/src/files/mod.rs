pub mod cursor;
pub mod remove;
pub mod snapshot;

use crate::{
    model::{FileEdit, FileRequest, Operation, RuntimeSettings, Server, WriteMode},
    ssh::{connect_route, fingerprint, ConnectionRoute},
};
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use ssh2::{Session, Sftp};
use std::{
    fmt,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use unicode_normalization::UnicodeNormalization;

pub use crate::error::{
    error, error_code, error_message, error_response, error_with_details, with_stage, ErrorStage,
    OperationError as FileError,
};

pub const MAX_BYTES: usize = 50 * 1024;
pub const MAX_LINES: u64 = 2000;
pub const DIRECTORY_SCAN_LIMIT: usize = 10000;
pub const PREVIEW_BYTES: u64 = 20 * 1024 * 1024;

pub fn require_mcp_permissions(server: &crate::model::Server, required: &[&str]) -> Result<()> {
    let missing: Vec<_> = required
        .iter()
        .copied()
        .filter(|kind| {
            let explicitly_granted_edit = *kind == "edit_file"
                && server.enabled
                && server.mcp_enabled
                && server
                    .mcp_permissions
                    .as_ref()
                    .is_some_and(|permissions| permissions.iter().any(|p| p == "edit_file"));
            !server.permits_mcp(kind) && !explicitly_granted_edit
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(error_with_details(
        "PERMISSION_DENIED",
        "MCP operation is not authorized",
        json!({
            "required_permissions":required,"missing_permissions":missing,
            "granted_permissions":server.effective_mcp_permissions(),
            "mcp_enabled":server.mcp_enabled,"server_enabled":server.enabled,
        }),
    ))
}

pub fn mutates(kind: &str) -> bool {
    matches!(
        kind,
        "write_file" | "edit_file" | "upload" | "remove_path" | "rename" | "mkdir"
    )
}

pub fn validate(op: &Operation, settings: &RuntimeSettings) -> Result<()> {
    if let Some(request) = &op.file_request {
        let valid = match request {
            FileRequest::Remove { .. } => op.kind == "remove_path",
            FileRequest::Read { offset, limit, .. } => {
                op.kind == "read_file" && *offset >= 1 && (1..=MAX_LINES).contains(limit)
            }
            FileRequest::Preview => op.kind == "read_file",
            FileRequest::List { limit, .. } => {
                op.kind == "list_files" && (1..=1000).contains(limit)
            }
            FileRequest::Write { .. } => op.kind == "write_file",
            FileRequest::Edit { edits } => {
                if op.kind != "edit_file" || edits.is_empty() || edits.len() > 100 {
                    return Err(error(
                        "INVALID_ARGUMENT",
                        "edits must contain 1-100 replacements",
                    ));
                }
                let limit = settings.transfer_limit("upload");
                let mut bytes = 0u64;
                for edit in edits {
                    if edit.old_text.is_empty() {
                        return Err(error("INVALID_ARGUMENT", "old_text must not be empty"));
                    }
                    bytes = bytes
                        .saturating_add(edit.old_text.len() as u64)
                        .saturating_add(edit.new_text.len() as u64);
                    if bytes > limit {
                        return Err(error(
                            "PAYLOAD_TOO_LARGE",
                            "Edit payload exceeds upload limit",
                        ));
                    }
                }
                true
            }
        };
        if !valid {
            return Err(error(
                "INVALID_ARGUMENT",
                "Invalid file request or pagination range",
            ));
        }
    } else if matches!(op.kind.as_str(), "edit_file" | "remove_path") {
        return Err(error(
            "INVALID_ARGUMENT",
            "This operation requires a typed file request",
        ));
    }
    Ok(())
}

pub fn read_preview(reader: impl Read, size: u64, limit: u64) -> Result<Value> {
    if limit == 0 || limit > PREVIEW_BYTES {
        return Err(error("INVALID_ARGUMENT", "Invalid text preview size"));
    }
    let mut bytes = Vec::new();
    reader.take(limit + 1).read_to_end(&mut bytes)?;
    let truncated = bytes.len() as u64 > limit;
    let observed_size = bytes.len() as u64;
    bytes.truncate(limit as usize);
    if bytes.contains(&0) {
        return Err(error(
            "UNSUPPORTED_TEXT",
            "Not UTF-8 text; download the file to view it",
        ));
    }
    let content = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) if truncated && e.error_len().is_none() => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap()
        }
        Err(_) => {
            return Err(error(
                "UNSUPPORTED_TEXT",
                "Not UTF-8 text; download the file to view it",
            ))
        }
    };
    Ok(json!({
        "kind": "text", "content": content, "bytes": size.max(observed_size),
        "truncated": truncated, "preview_limit_bytes": limit,
    }))
}

struct PageData {
    content: String,
    returned: u64,
    page_start_line: u64,
    scanned: u64,
    next_byte: u64,
    next_line: u64,
    first_line_exceeds_limit: bool,
    truncated_by: Option<&'static str>,
}

fn read_scan_error() -> anyhow::Error {
    error(
        "READ_SCAN_LIMIT",
        "Scan budget exhausted before reading a complete line at this offset; use bounded exec inspection if permitted",
    )
}

fn offset_out_of_range() -> anyhow::Error {
    error(
        "OFFSET_OUT_OF_RANGE",
        "Offset is beyond EOF; read again from offset=1",
    )
}

fn read_page_core(
    reader: &mut impl BufRead,
    base_byte: u64,
    start_line: u64,
    skip_lines: u64,
    limit: u64,
    scan_limit: u64,
    offset_check: Option<u64>,
) -> Result<PageData> {
    let mut scanned = 0u64;
    let mut line_number = start_line;
    let mut eof = false;
    let mut skipped = 0u64;
    while skipped < skip_lines {
        if reader.fill_buf()?.is_empty() {
            eof = true;
            break;
        }
        if scanned >= scan_limit {
            return Err(read_scan_error());
        }
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                eof = true;
                skipped += 1;
                line_number += 1;
                break;
            }
            let remaining = (scan_limit - scanned) as usize;
            if remaining == 0 {
                return Err(read_scan_error());
            }
            let end = available
                .iter()
                .position(|b| *b == b'\n')
                .map(|n| n + 1)
                .unwrap_or(available.len())
                .min(remaining);
            let newline = available[end - 1] == b'\n';
            scanned += end as u64;
            reader.consume(end);
            if newline {
                skipped += 1;
                line_number += 1;
                break;
            }
        }
        if eof {
            break;
        }
    }
    let page_start_line = line_number;
    let mut content = String::new();
    let mut returned = 0u64;
    let mut next_byte = base_byte + scanned;
    let mut reason = None;
    let mut first_line_exceeds_limit = false;
    loop {
        if reader.fill_buf()?.is_empty() {
            eof = true;
            break;
        }
        if scanned >= scan_limit {
            reason = Some("scan_bytes");
            break;
        }
        if returned >= limit {
            reason = Some("requested_limit");
            break;
        }
        let line_start = base_byte + scanned;
        let mut line = Vec::new();
        let mut complete = false;
        let mut line_eof = false;
        let mut long_line = false;
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                complete = true;
                line_eof = true;
                break;
            }
            let remaining = (scan_limit - scanned) as usize;
            if remaining == 0 {
                break;
            }
            let end = available
                .iter()
                .position(|b| *b == b'\n')
                .map(|n| n + 1)
                .unwrap_or(available.len())
                .min(remaining);
            let segment = &available[..end];
            let newline = segment.last() == Some(&b'\n');
            let keep = end.min((MAX_BYTES + 1).saturating_sub(line.len()));
            line.extend_from_slice(&segment[..keep]);
            scanned += end as u64;
            reader.consume(end);
            if line.len() > MAX_BYTES {
                long_line = true;
                break;
            }
            if newline {
                complete = true;
                break;
            }
        }
        if long_line {
            reason = Some("long_line");
            first_line_exceeds_limit = returned == 0;
            break;
        }
        if !complete {
            reason = Some("scan_bytes");
            break;
        }
        if line.contains(&0) {
            return Err(error(
                "UNSUPPORTED_TEXT",
                "Not UTF-8 text; download the file or use exec if permitted",
            ));
        }
        let text = std::str::from_utf8(&line).map_err(|_| {
            error(
                "UNSUPPORTED_TEXT",
                "Not UTF-8 text; download the file or use exec if permitted",
            )
        })?;
        if content.len() + line.len() > MAX_BYTES {
            reason = Some("output_bytes");
            break;
        }
        content.push_str(text);
        returned += 1;
        line_number += 1;
        next_byte = line_start + line.len() as u64;
        if line_eof {
            eof = true;
            break;
        }
    }
    if returned == 0 && reason == Some("scan_bytes") {
        return Err(read_scan_error());
    }
    if returned == 0 && eof {
        if let Some(offset) = offset_check {
            if offset > 1 {
                return Err(offset_out_of_range());
            }
        }
    }
    Ok(PageData {
        content,
        returned,
        page_start_line,
        scanned,
        next_byte,
        next_line: line_number,
        first_line_exceeds_limit,
        truncated_by: reason,
    })
}

pub fn read_page(
    mut reader: impl BufRead,
    offset: u64,
    limit: u64,
    scan_limit: u64,
) -> Result<Value> {
    if offset == 0 || !(1..=MAX_LINES).contains(&limit) {
        return Err(error(
            "INVALID_ARGUMENT",
            "offset must be >=1; limit must be 1-2000",
        ));
    }
    let page = read_page_core(
        &mut reader,
        0,
        1,
        offset - 1,
        limit,
        scan_limit,
        Some(offset),
    )?;
    let has_more = page.truncated_by.is_some();
    let next = matches!(page.truncated_by, Some("requested_limit" | "output_bytes"))
        .then_some(offset + page.returned);
    Ok(json!({
        "content":page.content,
        "start_line":if page.returned > 0 {Some(offset)} else {None},
        "end_line":if page.returned > 0 {Some(offset + page.returned - 1)} else {None},
        "returned_lines":page.returned, "has_more":has_more, "next_offset":next,
        "total_lines":if !has_more {Some(page.next_line.saturating_sub(1))} else {None},
        "truncated":has_more, "truncated_by":page.truncated_by,
        "first_line_exceeds_limit":page.first_line_exceeds_limit, "scanned_bytes":page.scanned,
        "next_byte":page.next_byte
    }))
}

pub fn read_page_from_byte(
    reader: &mut (impl BufRead + Seek),
    scope: &cursor::Scope,
    byte: u64,
    start_line: u64,
    limit: u64,
    scan_limit: u64,
    file_size: u64,
    mtime: Option<u64>,
    path: &str,
) -> Result<Value> {
    if !(1..=MAX_LINES).contains(&limit) {
        return Err(error("INVALID_ARGUMENT", "limit must be 1-2000"));
    }
    reader.seek(SeekFrom::Start(byte))?;
    let page = read_page_core(reader, byte, start_line, 0, limit, scan_limit, None)?;
    let has_more = page.truncated_by.is_some();
    let can_continue =
        matches!(page.truncated_by, Some("requested_limit" | "output_bytes")) && has_more;
    let next_cursor = if can_continue {
        let boundary = cursor::fingerprint(reader, page.next_byte, file_size)?;
        Some(cursor::encode(
            scope,
            path,
            file_size,
            mtime,
            page.next_byte,
            page.next_line,
            boundary,
        ))
    } else {
        None
    };
    Ok(json!({
        "content":page.content,
        "start_line":if page.returned > 0 {Some(page.page_start_line)} else {None},
        "end_line":if page.returned > 0 {Some(page.page_start_line + page.returned - 1)} else {None},
        "returned_lines":page.returned, "has_more":has_more, "next_offset":Some(page.next_line),
        "next_cursor":next_cursor, "next_byte":page.next_byte,
        "truncated":has_more, "truncated_by":page.truncated_by,
        "first_line_exceeds_limit":page.first_line_exceeds_limit,
        "scanned_bytes":page.scanned
    }))
}

fn scan_directory(sftp: &Sftp, server: &Server, op: &Operation) -> Result<(String, Vec<Value>)> {
    let p = remote_path(sftp, server, &op.path, false)?;
    let mut directory = sftp.opendir(&p)?;
    let mut scanned = Vec::new();
    loop {
        match directory.readdir() {
            Ok((name, stat)) => {
                if name == Path::new(".") || name == Path::new("..") {
                    continue;
                }
                if scanned.len() >= DIRECTORY_SCAN_LIMIT {
                    return Err(error(
                        "DIRECTORY_SCAN_LIMIT",
                        "Directory exceeds 10000 entries; choose a smaller directory",
                    ));
                }
                scanned.push((p.join(name), stat));
            }
            Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
            Err(e) => return Err(e.into()),
        }
    }
    let mut entries = scanned
        .into_iter()
        .map(|(p, st)| {
            json!({"name":p.file_name().unwrap_or_default().to_string_lossy(), "path": p.to_string_lossy().replace('\\', "/"),
                "is_dir": st.is_dir(), "is_symlink": st.file_type().is_symlink(),
                "size":if op.file_request.is_some() {st.size} else {Some(st.size.unwrap_or(0))},
                "modified":st.mtime.unwrap_or(0), "permissions": format!("{:o}", st.perm.unwrap_or(0) & 0o777)})
        })
        .collect::<Vec<_>>();
    entries.sort_by(|a, b| {
        b["is_dir"]
            .as_bool()
            .cmp(&a["is_dir"].as_bool())
            .then(a["name"].as_str().cmp(&b["name"].as_str()))
    });
    Ok((p.to_string_lossy().replace('\\', "/"), entries))
}

pub fn list_page(entries: &[Value], offset: u64, limit: u64) -> Result<Value> {
    list_page_with_budget(entries, offset, limit, MAX_BYTES - 1024)
}

pub fn list_page_with_budget(
    entries: &[Value],
    offset: u64,
    limit: u64,
    budget: usize,
) -> Result<Value> {
    if !(1..=1000).contains(&limit) {
        return Err(error("INVALID_ARGUMENT", "Directory limit must be 1-1000"));
    }
    let mut selected = Vec::new();
    let mut bytes = 2usize;
    let mut reason = None;
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(entries.len());
    for entry in entries.iter().skip(start) {
        if selected.len() as u64 >= limit {
            reason = Some("requested_limit");
            break;
        }
        let size = serde_json::to_vec(entry)?.len() + 1;
        if bytes + size > budget {
            if selected.is_empty() {
                return Err(error(
                    "ENTRY_TOO_LARGE",
                    "Directory entry exceeds output budget",
                ));
            }
            reason = Some("output_bytes");
            break;
        }
        bytes += size;
        selected.push(entry.clone());
    }
    let end = start + selected.len();
    let more = end < entries.len();
    Ok(
        json!({"entries":selected,"has_more":more,"next_offset":if more {Some(end)} else {None},"truncated":more,"truncated_by":reason}),
    )
}

fn list_page_value(
    entries: &[Value],
    offset: u64,
    limit: u64,
    path: &str,
    snapshot_id: Option<&str>,
) -> Result<Value> {
    let mut envelope = json!({"path":path,"entries":[],"has_more":true,"next_offset":u64::MAX,"truncated":true,"truncated_by":"requested_limit"});
    if let Some(id) = snapshot_id {
        envelope["snapshot_id"] = json!(id);
    }
    let budget = MAX_BYTES.saturating_sub(serde_json::to_vec(&envelope)?.len());
    let mut page = list_page_with_budget(entries, offset, limit, budget)?;
    page["path"] = json!(path);
    if let Some(id) = snapshot_id {
        page["snapshot_id"] = json!(id);
    }
    Ok(page)
}

pub fn snapshot_continuation(op: &Operation) -> Option<(&str, u64, u64)> {
    match &op.file_request {
        Some(FileRequest::List {
            offset,
            limit,
            snapshot_id: Some(id),
        }) => Some((id.as_str(), *offset, *limit)),
        _ => None,
    }
}

pub fn list_snapshot_page(
    cache: &snapshot::DirSnapshotCache,
    id: &str,
    server_id: &str,
    path: &str,
    signature: &str,
    offset: u64,
    limit: u64,
) -> Result<Value> {
    let entries = cache.get(id, server_id, path, signature).ok_or_else(|| {
        error(
            "SNAPSHOT_EXPIRED",
            "Directory snapshot is invalid or expired; request a fresh listing",
        )
    })?;
    list_page_value(&entries, offset, limit, path, Some(id))
}

pub fn invalidate_snapshots(cache: &snapshot::DirSnapshotCache, server_id: &str, op: &Operation) {
    match op.kind.as_str() {
        "rename" => {
            cache.invalidate_ancestors(server_id, &op.path);
            cache.invalidate_subtree(server_id, &op.path);
            cache.invalidate_ancestors(server_id, &op.target);
            cache.invalidate_subtree(server_id, &op.target);
        }
        "remove_path" => {
            cache.invalidate_ancestors(server_id, &op.path);
            cache.invalidate_subtree(server_id, &op.path);
        }
        "write_file" | "edit_file" | "mkdir" => {
            cache.invalidate_ancestors(server_id, &op.path);
        }
        _ => {}
    }
}

fn lf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}
fn fuzzy(text: &str) -> String {
    let normalized: String = text
        .nfkc()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
            '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
            _ => c,
        })
        .collect();
    normalized
        .split('\n')
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

pub struct EditResult {
    pub content: String,
    pub response: Value,
}

pub fn edit_text(original: &str, edits: &[FileEdit], output_limit: u64) -> Result<EditResult> {
    if edits.is_empty() || edits.len() > 100 {
        return Err(error(
            "INVALID_ARGUMENT",
            "edits must contain 1-100 replacements",
        ));
    }
    if original.contains('\0') {
        return Err(error("UNSUPPORTED_TEXT", "Cannot edit binary files"));
    }
    let (bom, raw) = original
        .strip_prefix('\u{feff}')
        .map(|s| ("\u{feff}", s))
        .unwrap_or(("", original));
    let crlf = raw
        .find('\n')
        .map(|i| i > 0 && raw.as_bytes()[i - 1] == b'\r')
        .unwrap_or(false);
    let normalized = lf(raw);
    let pairs: Vec<_> = edits
        .iter()
        .map(|e| (lf(&e.old_text), lf(&e.new_text)))
        .collect();
    let use_fuzzy = pairs.iter().any(|(old, _)| !normalized.contains(old));
    let fuzzy_base = fuzzy(&normalized);
    let base = if use_fuzzy { &fuzzy_base } else { &normalized };
    let mut replacements = Vec::new();
    for (old, new) in &pairs {
        let fuzzy_old = fuzzy(old);
        if old.is_empty() || fuzzy_old.is_empty() {
            return Err(error(
                "INVALID_ARGUMENT",
                "old_text must not be empty after normalization",
            ));
        }
        let needle = if use_fuzzy { &fuzzy_old } else { old };
        let start = base.find(needle).ok_or_else(|| {
            error(
                "EDIT_NOT_FOUND",
                "Text not found; read again and provide matching context",
            )
        })?;
        if fuzzy_base.match_indices(&fuzzy_old).take(2).count() > 1 {
            return Err(error(
                "EDIT_AMBIGUOUS",
                "Text is not unique; include more surrounding context",
            ));
        }
        replacements.push((start, start + needle.len(), new.as_str()));
    }
    replacements.sort_by_key(|r| r.0);
    if replacements.windows(2).any(|r| r[0].1 > r[1].0) {
        return Err(error(
            "EDIT_OVERLAP",
            "Replacements overlap; merge nearby changes into one edit",
        ));
    }
    let final_size = replacements
        .iter()
        .try_fold(base.len() as u64, |n, (start, end, new)| {
            n.checked_sub((end - start) as u64)
                .and_then(|n| n.checked_add(new.len() as u64))
        })
        .ok_or_else(|| error("PAYLOAD_TOO_LARGE", "Edited file is too large"))?;
    if final_size > output_limit {
        return Err(error(
            "PAYLOAD_TOO_LARGE",
            "Edited file exceeds upload limit",
        ));
    }
    let mut changed = base.to_string();
    for (start, end, new) in replacements.iter().rev() {
        changed.replace_range(*start..*end, new);
    }
    if use_fuzzy {
        let original_lines: Vec<_> = normalized.split_inclusive('\n').collect();
        let diff = similar::TextDiff::configure()
            .timeout(Duration::from_millis(200))
            .diff_lines(base, &changed);
        let mut preserved = String::new();
        for change in diff.iter_all_changes() {
            match change.tag() {
                similar::ChangeTag::Equal => {
                    preserved.push_str(original_lines[change.old_index().unwrap()])
                }
                similar::ChangeTag::Insert => preserved.push_str(change.value()),
                similar::ChangeTag::Delete => {}
            }
        }
        changed = preserved;
    }
    if changed == normalized {
        return Err(error("EDIT_NO_CHANGE", "Replacement produced no changes"));
    }
    let common = normalized
        .bytes()
        .zip(changed.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let first_line = changed.as_bytes()[..common]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1;
    let final_content = format!(
        "{bom}{}",
        if crlf {
            changed.replace('\n', "\r\n")
        } else {
            changed.clone()
        }
    );
    if final_content.len() as u64 > output_limit {
        return Err(error(
            "PAYLOAD_TOO_LARGE",
            "Edited file exceeds upload limit",
        ));
    }
    let mut patch = BoundedText::default();
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(200))
        .diff_lines(&normalized, &changed);
    let _ = fmt::write(
        &mut patch,
        format_args!(
            "{}",
            diff.unified_diff()
                .context_radius(4)
                .header("before", "after")
        ),
    );
    Ok(EditResult {
        response: json!({"changed":true,"applied_edits":edits.len(),"first_changed_line":first_line,
        "written_bytes":final_content.len(),"diff":patch.text,"diff_truncated":patch.truncated,"used_fuzzy_match":use_fuzzy}),
        content: final_content,
    })
}

#[derive(Default)]
struct BoundedText {
    text: String,
    truncated: bool,
}
impl fmt::Write for BoundedText {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut end = s.len().min(MAX_BYTES.saturating_sub(self.text.len()));
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&s[..end]);
        if end < s.len() {
            self.truncated = true;
            return Err(fmt::Error);
        }
        Ok(())
    }
}

pub(crate) fn remote_path(
    sftp: &Sftp,
    server: &Server,
    value: &str,
    create: bool,
) -> Result<PathBuf> {
    if !value.starts_with('/')
        || value.contains('\0')
        || value.contains('\\')
        || value.split('/').any(|p| p == "..")
    {
        return Err(crate::error::error_with_details(
            "INVALID_ARGUMENT",
            "path must be an absolute POSIX path without NUL, .. or backslashes",
            json!({"field":"path","path":value}),
        ));
    }
    let root = sftp.realpath(Path::new(&server.root))?;

    let path = Path::new(value);
    let resolved = match sftp.realpath(path) {
        Ok(p) => p,
        Err(e) if create => {
            match sftp.lstat(path) {
                Ok(_) => return Err(e.into()),
                Err(missing) if missing.code() == ssh2::ErrorCode::SFTP(2) => {}
                Err(other) => return Err(other.into()),
            }
            sftp.realpath(path.parent().context("Invalid path")?)
                .map_err(|e| {
                    if e.code() == ssh2::ErrorCode::SFTP(2) {
                        crate::error::error(
                            "PARENT_NOT_FOUND",
                            "Parent directory does not exist; use write_file with create_parents=true or create it first",
                        )
                    } else {
                        e.into()
                    }
                })?
                .join(path.file_name().context("Invalid filename")?)
        }
        Err(e) => return Err(e.into()),
    };
    if resolved != root && !resolved.starts_with(&root) {
        return Err(crate::error::error_with_details(
            "PATH_OUTSIDE_ROOT",
            "Path is outside the allowed file root",
            json!({"field":"path","path":value,"resolved_path":resolved,"allowed_root":root}),
        ));
    }
    Ok(resolved)
}
pub(crate) fn create_parent_directories(sftp: &Sftp, server: &Server, value: &str) -> Result<()> {
    if !value.starts_with('/')
        || value.contains('\0')
        || value.contains('\\')
        || value.split('/').any(|p| p == "..")
        || value.ends_with('/')
    {
        return Err(crate::error::error_with_details(
            "INVALID_ARGUMENT",
            "path must be an absolute file path without .., NUL or backslashes",
            json!({"field":"path","path":value}),
        ));
    }
    let mut ancestor = Path::new(value)
        .parent()
        .context("INVALID_ARGUMENT: path has no parent")?;
    let mut missing = Vec::new();
    loop {
        match sftp.lstat(ancestor) {
            Ok(_) => break,
            Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => {
                missing.push(ancestor.to_path_buf());
                anyhow::ensure!(
                    missing.len() <= 128,
                    "INVALID_ARGUMENT: create_parents exceeds 128 directory levels"
                );
                ancestor = ancestor
                    .parent()
                    .context("INVALID_ARGUMENT: no existing parent directory")?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let resolved = remote_path(sftp, server, &ancestor.to_string_lossy(), false)?;
    if !sftp.stat(&resolved)?.is_dir() {
        return Err(crate::error::error_with_details(
            "NOT_A_DIRECTORY",
            "A parent path is not a directory",
            json!({"path":ancestor}),
        ));
    }
    for directory in missing.into_iter().rev() {
        let checked = remote_path(sftp, server, &directory.to_string_lossy(), true)?;
        match sftp.mkdir(&checked, 0o755) {
            Ok(()) => {}
            Err(e) => {
                let existing = remote_path(sftp, server, &directory.to_string_lossy(), false);
                if !existing.is_ok_and(|p| sftp.stat(&p).is_ok_and(|st| st.is_dir())) {
                    return Err(anyhow::Error::from(e).context(format!(
                        "create_parents: cannot create {}",
                        directory.display()
                    )));
                }
            }
        }
    }
    Ok(())
}
fn destructive_path(sftp: &Sftp, server: &Server, value: &str) -> Result<PathBuf> {
    let p = remote_path(sftp, server, value, false)?;
    if p == sftp.realpath(Path::new(&server.root))? {
        bail!("Cannot delete or rename the allowed file root")
    }

    let original = Path::new(value);
    Ok(sftp
        .realpath(original.parent().context("Invalid path")?)?
        .join(original.file_name().context("Invalid filename")?))
}
pub fn operate(server: &Server, op: &Operation) -> Result<Value> {
    operate_with_settings(server, op, &RuntimeSettings::default())
}
pub(crate) fn uses_session_pool(op: &Operation) -> bool {
    matches!(
        op.kind.as_str(),
        "read_file"
            | "write_file"
            | "edit_file"
            | "list_files"
            | "stat_file"
            | "remove_path"
            | "preview_file"
            | "download"
            | "upload"
            | "mkdir"
            | "rename"
    )
}

pub fn prepare_operation(op: &Operation, settings: &RuntimeSettings) -> Result<Option<Vec<u8>>> {
    anyhow::ensure!(
        op.kind != "exec",
        "Use state::execute for managed SSH execution"
    );
    settings.validate()?;
    validate_payload(op, settings)?;
    let limit = settings.transfer_limit(&op.kind);
    if op.kind == "upload" && op.content.len() as u64 > limit.div_ceil(3) * 4 {
        bail!(
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "write_file" && op.content.len() as u64 > limit {
        bail!(
            "File exceeds the {} MiB write limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "upload" {
        let bytes = STANDARD.decode(&op.content)?;
        if bytes.len() as u64 > limit {
            bail!(
                "File exceeds the {} MiB upload limit",
                settings.upload_limit_mib
            )
        }
        Ok(Some(bytes))
    } else {
        Ok(None)
    }
}

pub fn operate_with_settings(
    server: &Server,
    op: &Operation,
    settings: &RuntimeSettings,
) -> Result<Value> {
    anyhow::ensure!(
        server.jump_server_id.is_none(),
        "Server has a jump server configured; resolve a ConnectionRoute instead"
    );
    let route = ConnectionRoute::new(vec![server.clone()]);
    operate_with_route(&route, op, settings)
}

pub(crate) fn operate_with_route(
    route: &ConnectionRoute,
    op: &Operation,
    settings: &RuntimeSettings,
) -> Result<Value> {
    let upload_bytes = prepare_operation(op, settings)?;
    let connection_identity = crate::ssh::connection_identity(route);
    let (session, _) = connect_route(route, settings)?;
    operate_with_session(
        route.target(),
        op,
        settings,
        &session,
        &connection_identity,
        upload_bytes.as_deref(),
        None,
    )
}

pub fn operate_with_session(
    server: &Server,
    op: &Operation,
    settings: &RuntimeSettings,
    session: &Session,
    connection_identity: &str,
    upload_bytes: Option<&[u8]>,
    snapshots: Option<(&crate::files::snapshot::DirSnapshotCache, &str)>,
) -> Result<Value> {
    if op.kind == "test" {
        return Ok(json!({"connected": true, "fingerprint": fingerprint(session)?}));
    }
    if let (Some((cache, signature)), Some((id, offset, limit))) =
        (snapshots, snapshot_continuation(op))
    {
        return list_snapshot_page(cache, id, &server.id, &op.path, signature, offset, limit);
    }
    let limit = settings.transfer_limit(&op.kind);
    let sftp = session.sftp().map_err(|error| {
        crate::error::error(
            "SFTP_INIT_FAILED",
            "Cannot initialize SFTP channel before the operation started",
        )
        .context(error)
    })?;
    if let Some(FileRequest::Remove {
        recursive,
        missing_ok,
    }) = op.file_request
    {
        return crate::files::remove::remove(
            &SftpRemoval(&sftp),
            &server.root,
            &op.path,
            recursive,
            missing_ok,
        );
    }
    if let Some(FileRequest::Preview) = op.file_request {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        let stat = file.stat()?;
        if !stat.is_file() {
            return Err(crate::files::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        return crate::files::read_preview(
            &mut file,
            stat.size.unwrap_or(0),
            crate::files::PREVIEW_BYTES.min(settings.transfer_limit("read_file")),
        );
    }
    if let Some(FileRequest::Read {
        offset,
        limit,
        cursor: cursor_token,
    }) = &op.file_request
    {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        let stat = file.stat()?;
        if !stat.is_file() {
            return Err(crate::error::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        let scan_limit = settings.transfer_limit("read_file");
        let path = p.to_string_lossy().replace('\\', "/");
        let size = stat.size.unwrap_or(0);
        let mtime = stat.mtime;
        let scope = cursor::Scope {
            server_id: &server.id,
            connection: connection_identity,
        };
        let mut value = if let Some(token) = cursor_token {
            let position = cursor::decode(token, &scope, &path, size, mtime)?;
            cursor::verify(
                &mut file,
                position.byte,
                size,
                position.suffix,
                &position.fingerprint,
            )?;
            let mut reader = BufReader::new(&mut file);
            crate::files::read_page_from_byte(
                &mut reader,
                &scope,
                position.byte,
                position.line,
                *limit,
                scan_limit,
                size,
                mtime,
                &path,
            )?
        } else {
            let mut page = {
                let mut reader = BufReader::new(&mut file);
                crate::files::read_page(&mut reader, *offset, *limit, scan_limit)?
            };
            if let (Some(next_byte), Some(next_line)) =
                (page["next_byte"].as_u64(), page["next_offset"].as_u64())
            {
                let boundary = cursor::fingerprint(&mut file, next_byte, size)?;
                page["next_cursor"] = json!(cursor::encode(
                    &scope, &path, size, mtime, next_byte, next_line, boundary
                ));
            }
            page
        };
        value["path"] = json!(path);
        return Ok(value);
    }
    if let Some(FileRequest::Edit { edits }) = &op.file_request {
        let p = remote_path(&sftp, server, &op.path, false)?;
        let mut file = sftp.open(&p)?;
        if !file.stat()?.is_file() {
            return Err(crate::error::error(
                "UNSUPPORTED_TEXT",
                "Path is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        Read::by_ref(&mut file)
            .take(settings.transfer_limit("read_file") + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > settings.transfer_limit("read_file") {
            return Err(crate::error::error(
                "PAYLOAD_TOO_LARGE",
                "Original file exceeds download limit",
            ));
        }
        let original = std::str::from_utf8(&bytes)
            .map_err(|_| crate::error::error("UNSUPPORTED_TEXT", "Cannot edit non-UTF-8 text"))?;
        let mut edit =
            crate::files::edit_text(original, edits, settings.transfer_limit("write_file"))?;
        atomic_write(
            session,
            &sftp,
            &p,
            edit.content.as_bytes(),
            WriteMode::Overwrite,
        )?;
        edit.response["path"] = json!(p.to_string_lossy().replace('\\', "/"));
        return Ok(edit.response);
    }
    match op.kind.as_str() {
        "list_files" => {
            let requested = match &op.file_request {
                Some(FileRequest::List {
                    offset,
                    limit,
                    snapshot_id,
                }) => Some((*offset, *limit, snapshot_id.as_deref())),
                _ => None,
            };
            if let Some((offset, limit, _snapshot_id)) = requested {
                let (path, entries) = scan_directory(&sftp, server, &op)?;
                if let Some((cache, signature)) = snapshots {
                    let placeholder = "0".repeat(32);
                    let mut page =
                        list_page_value(&entries, offset, limit, &path, Some(&placeholder))?;
                    if page["has_more"].as_bool() == Some(true) {
                        if let Some(id) = cache.save(&server.id, &op.path, signature, entries) {
                            page["snapshot_id"] = json!(id);
                        } else {
                            page.as_object_mut().unwrap().remove("snapshot_id");
                        }
                    } else {
                        page.as_object_mut().unwrap().remove("snapshot_id");
                    }
                    Ok(page)
                } else {
                    list_page_value(&entries, offset, limit, &path, None)
                }
            } else {
                let (path, entries) = scan_directory(&sftp, server, &op)?;
                Ok(json!({"path":path, "entries": entries}))
            }
        }
        "stat_file" => {
            let p = remote_path(&sftp, server, &op.path, false)?;
            let stat = sftp
                .stat(&p)
                .context("stat_file: reading resolved path metadata")?;
            let original = sftp.lstat(Path::new(&op.path))?;
            Ok(json!({
                "path":p.to_string_lossy().replace('\\', "/"),
                "name":p.file_name().unwrap_or_default().to_string_lossy(),
                "kind":if stat.is_dir() {"directory"} else if stat.is_file() {"file"} else {"other"},
                "is_dir":stat.is_dir(), "is_symlink":original.file_type().is_symlink(),
                "size":stat.size,"modified":stat.mtime,"accessed":stat.atime,
                "permissions":stat.perm.map(|perm| format!("{:o}",perm & 0o7777)),
                "uid":stat.uid,"gid":stat.gid,
            }))
        }
        "read_file" | "download" => {
            let p = remote_path(&sftp, server, &op.path, false)?;
            let mut bytes = Vec::new();
            sftp.open(&p)?.take(limit + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > limit {
                bail!(
                    "File exceeds the {} MiB read/download limit",
                    settings.download_limit_mib
                )
            }
            if op.kind == "download" {
                Ok(json!({"base64": STANDARD.encode(bytes)}))
            } else {
                Ok(
                    json!({"content":String::from_utf8(bytes).context("File is not UTF-8 text; use download_file")?}),
                )
            }
        }
        "write_file" | "upload" => {
            let mode = match op.file_request {
                Some(FileRequest::Write { mode, .. }) => mode,
                _ => WriteMode::Overwrite,
            };
            if mode == WriteMode::Create {
                match sftp.lstat(Path::new(&op.path)) {
                    Ok(_) => {
                        return Err(crate::error::error(
                            "ALREADY_EXISTS",
                            "Create mode refuses existing targets, including symlinks",
                        ))
                    }
                    Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            if matches!(
                op.file_request,
                Some(FileRequest::Write {
                    create_parents: true,
                    ..
                })
            ) {
                create_parent_directories(&sftp, server, &op.path)?;
            }
            let p = remote_path(&sftp, server, &op.path, true)?;
            let bytes = if op.kind == "upload" {
                upload_bytes
                    .context("Upload content was not decoded")?
                    .to_vec()
            } else {
                op.content.as_bytes().to_vec()
            };
            if bytes.len() as u64 > limit {
                bail!(
                    "File exceeds the {} MiB upload/write limit",
                    settings.upload_limit_mib
                )
            }
            let created = atomic_write(session, &sftp, &p, &bytes, mode)?;
            Ok(
                json!({"path":p.to_string_lossy().replace('\\', "/"), "created":created,"written":bytes.len(),"written_bytes":bytes.len()}),
            )
        }
        "mkdir" => {
            let p = remote_path(&sftp, server, &op.path, true)?;
            mutation_result(sftp.mkdir(&p, 0o755))?;
            Ok(json!({"created":true}))
        }
        "rename" => {
            let p = destructive_path(&sftp, server, &op.path)?;
            let target = remote_path(&sftp, server, &op.target, true)?;
            if sftp.lstat(&target).is_ok() {
                return Err(crate::error::error(
                    "ALREADY_EXISTS",
                    "Rename target already exists",
                ));
            }

            mutation_result(sftp.rename(&p, &target, Some(ssh2::RenameFlags::empty())))?;
            Ok(json!({"path":op.path,"target":op.target,"renamed":true}))
        }
        _ => bail!("Unknown operation: {}", op.kind),
    }
}
struct SftpRemoval<'a>(&'a Sftp);
impl crate::files::remove::FileSystem for SftpRemoval<'_> {
    fn realpath(&self, path: &str) -> Result<String> {
        Ok(self
            .0
            .realpath(Path::new(path))?
            .to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"))
    }
    fn metadata(&self, path: &str) -> Result<crate::files::remove::Metadata> {
        let st = self.0.lstat(Path::new(path))?;
        let kind = if st.file_type().is_symlink() {
            crate::files::remove::Kind::Symlink
        } else if st.is_dir() {
            crate::files::remove::Kind::Directory
        } else if st.is_file() {
            crate::files::remove::Kind::File
        } else {
            return Err(crate::error::error(
                "UNSUPPORTED_FILE_TYPE",
                "Safe deletion supports regular files, directories, and symlinks only",
            ));
        };
        Ok(crate::files::remove::Metadata {
            kind,
            size: st.size,
            modified: st.mtime,
        })
    }
    fn entries(&self, path: &str, limit: usize, exhaustive: bool) -> Result<Vec<String>> {
        let mut dir = self.0.opendir(Path::new(path))?;
        let mut names = Vec::new();
        loop {
            match dir.readdir() {
                Ok((name, _)) => {
                    if name == Path::new(".") || name == Path::new("..") {
                        continue;
                    }
                    if names.len() >= limit {
                        return Err(crate::error::error(
                            "REMOVE_LIMIT",
                            "Directory exceeds the deletion entry budget; no entries were deleted",
                        ));
                    }
                    names.push(
                        name.to_str()
                            .context("Remote filename is not UTF-8")?
                            .to_string(),
                    );
                    if !exhaustive && names.len() >= limit {
                        break;
                    }
                }
                Err(e) if e.code() == ssh2::ErrorCode::Session(-16) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(names)
    }
    fn unlink(&self, path: &str) -> Result<()> {
        mutation_result(self.0.unlink(Path::new(path)))
    }
    fn rmdir(&self, path: &str) -> Result<()> {
        mutation_result(self.0.rmdir(Path::new(path)))
    }
}

fn mutation_result(result: std::result::Result<(), ssh2::Error>) -> Result<()> {
    result.map_err(|e| match e.code() {
        ssh2::ErrorCode::Session(_) | ssh2::ErrorCode::SFTP(6 | 7) => crate::error::error(
            "COMMIT_STATUS_UNKNOWN",
            "Connection failed during mutation; inspect the path before retrying",
        ),
        _ => e.into(),
    })
}

pub(crate) fn commit_extension(
    session: &Session,
    extension: &str,
    from: &Path,
    to: &Path,
) -> Result<()> {
    fn packet(channel: &mut ssh2::Channel, payload: &[u8]) -> Result<()> {
        channel.write_all(&(payload.len() as u32).to_be_bytes())?;
        channel.write_all(payload)?;
        Ok(())
    }
    fn receive(channel: &mut ssh2::Channel) -> Result<Vec<u8>> {
        let mut size = [0; 4];
        channel.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        anyhow::ensure!((5..=65536).contains(&size), "Invalid SFTP response size");
        let mut bytes = vec![0; size];
        channel.read_exact(&mut bytes)?;
        Ok(bytes)
    }
    fn string(payload: &mut Vec<u8>, value: &str) {
        payload.extend_from_slice(&(value.len() as u32).to_be_bytes());
        payload.extend_from_slice(value.as_bytes());
    }
    let mut channel = session.channel_session()?;
    channel.subsystem("sftp")?;
    packet(&mut channel, &[1, 0, 0, 0, 3])?;
    let version = receive(&mut channel)?;
    anyhow::ensure!(
        version[0] == 2 && version[1..5] == [0, 0, 0, 3],
        "Unsupported SFTP protocol version"
    );

    let mut payload = vec![200, 0, 0, 0, 1];
    string(&mut payload, extension);
    string(
        &mut payload,
        &from
            .to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"),
    );
    string(
        &mut payload,
        &to.to_str()
            .context("Remote path is not UTF-8")?
            .replace('\\', "/"),
    );
    let response = (|| -> Result<Vec<u8>> {
        packet(&mut channel, &payload)?;
        receive(&mut channel)
    })()
    .map_err(|_| {
        crate::error::error(
            "COMMIT_STATUS_UNKNOWN",
            "Connection failed during commit; read back before retrying",
        )
    })?;
    if response.len() < 9 || response[0] != 101 || response[1..5] != [0, 0, 0, 1] {
        return Err(crate::error::error(
            "COMMIT_STATUS_UNKNOWN",
            "Invalid commit response; read back before retrying",
        ));
    }
    let status = u32::from_be_bytes(response[5..9].try_into().unwrap());
    if status == 0 {
        return Ok(());
    }
    if status == 8 {
        return Err(crate::error::error(
            if extension.starts_with("hardlink") {
                "ATOMIC_CREATE_UNSUPPORTED"
            } else {
                "ATOMIC_WRITE_UNSUPPORTED"
            },
            "Required atomic SFTP extension is unsupported; destination was not replaced",
        ));
    }
    if status == 11 {
        return Err(crate::error::error(
            "ALREADY_EXISTS",
            "Destination already exists",
        ));
    }
    Err(crate::error::error(
        "COMMIT_FAILED",
        "SFTP server rejected atomic commit; destination was not replaced",
    ))
}

fn atomic_write(
    session: &Session,
    sftp: &Sftp,
    path: &Path,
    bytes: &[u8],
    mode: WriteMode,
) -> Result<bool> {
    atomic_write_using(
        session,
        sftp,
        path,
        mode,
        |file| {
            file.write_all(bytes)?;
            Ok(())
        },
        || Ok(()),
    )
}

fn atomic_write_using(
    session: &Session,
    sftp: &Sftp,
    path: &Path,
    mode: WriteMode,
    write: impl FnOnce(&mut ssh2::File) -> Result<()>,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let existing = match sftp.stat(path) {
        Ok(st) => {
            if !st.is_file() {
                return Err(crate::error::error(
                    "INVALID_ARGUMENT",
                    "Destination must be a regular file",
                ));
            }
            if mode == WriteMode::Create {
                return Err(crate::error::error(
                    "ALREADY_EXISTS",
                    "Destination already exists",
                ));
            }
            Some(st)
        }
        Err(e) if e.code() == ssh2::ErrorCode::SFTP(2) => None,
        Err(e) => return Err(e.into()),
    };
    let temp = path
        .parent()
        .context("Invalid remote path")?
        .join(format!(".remote-ssh-brige-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        let mut file = sftp.open_mode(
            &temp,
            ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
            0o600,
            ssh2::OpenType::File,
        )?;
        write(&mut file)?;
        file.close()?;
        if let Some(perm) = existing.as_ref().and_then(|st| st.perm) {
            sftp.setstat(
                &temp,
                ssh2::FileStat {
                    size: None,
                    uid: None,
                    gid: None,
                    perm: Some(perm & 0o777),
                    atime: None,
                    mtime: None,
                },
            )?;
        }
        before_commit()?;
        commit_extension(
            session,
            if mode == WriteMode::Create {
                "hardlink@openssh.com"
            } else {
                "posix-rename@openssh.com"
            },
            &temp,
            path,
        )
    })();

    let _ = sftp.unlink(&temp);
    if let Err(error) = result {
        if mode == WriteMode::Create
            && crate::error::error_code(&error) == "COMMIT_FAILED"
            && sftp.lstat(path).is_ok()
        {
            return Err(crate::error::error(
                "ALREADY_EXISTS",
                "Destination was concurrently created; it was not replaced",
            ));
        }
        return Err(error);
    }
    Ok(existing.is_none())
}

pub fn validate_payload(op: &Operation, settings: &RuntimeSettings) -> Result<()> {
    crate::files::validate(op, settings)?;
    let limit = settings.transfer_limit(&op.kind);
    if op.kind == "write_file" && op.content.len() as u64 > limit {
        bail!(
            "File exceeds the {} MiB write limit",
            settings.upload_limit_mib
        )
    }
    if op.kind == "upload" {
        anyhow::ensure!(
            op.content.len() as u64 <= limit.div_ceil(3) * 4,
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        );
        anyhow::ensure!(
            STANDARD.decode(&op.content)?.len() as u64 <= limit,
            "File exceeds the {} MiB upload limit",
            settings.upload_limit_mib
        );
    }
    if op.kind == "terminal_write" {
        anyhow::ensure!(op.content.len() <= 65536, "Terminal input exceeds 64 KiB");
    }
    Ok(())
}
