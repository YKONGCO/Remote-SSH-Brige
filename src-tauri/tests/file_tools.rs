use remote_ssh_brige_lib::{
    files::{self, cursor, edit_text, read_page, read_page_from_byte, MAX_BYTES},
    model::{FileEdit, FileRequest, Operation, RuntimeSettings},
    security,
};
use serde_json::json;
use std::io::{BufReader, Cursor};

fn edits(pairs: &[(&str, &str)]) -> Vec<FileEdit> {
    pairs
        .iter()
        .map(|(old, new)| FileEdit {
            old_text: (*old).into(),
            new_text: (*new).into(),
        })
        .collect()
}
fn code(error: anyhow::Error) -> &'static str {
    error.downcast_ref::<files::FileError>().unwrap().code
}

#[test]
fn desktop_preview_supports_twenty_mib_and_bounded_utf8_prefixes() {
    use files::{read_preview, PREVIEW_BYTES};
    let text = "x".repeat(3 * 1024 * 1024);
    let full = read_preview(Cursor::new(&text), text.len() as u64, PREVIEW_BYTES).unwrap();
    assert_eq!(full["content"], text);
    assert_eq!(full["truncated"], false);
    assert_eq!(full["preview_limit_bytes"], 20 * 1024 * 1024);
    let mut source = Cursor::new("abc中文后续内容");
    let prefix = read_preview(&mut source, 100, 7).unwrap();
    assert_eq!(prefix["content"], "abc中");
    assert_eq!(prefix["truncated"], true);
    assert_eq!(source.position(), 8);
    assert_eq!(
        read_preview(Cursor::new("exact"), 5, 5).unwrap()["truncated"],
        false
    );
    assert_eq!(
        read_preview(Cursor::new(""), 0, PREVIEW_BYTES).unwrap()["content"],
        ""
    );
    assert_eq!(
        code(read_preview(Cursor::new(b"a\0b"), 3, 3).unwrap_err()),
        "UNSUPPORTED_TEXT"
    );
    assert_eq!(
        code(read_preview(Cursor::new([0xff]), 1, 1).unwrap_err()),
        "UNSUPPORTED_TEXT"
    );
    assert_eq!(
        code(read_preview(Cursor::new([0xe4]), 1, 1).unwrap_err()),
        "UNSUPPORTED_TEXT"
    );
    assert_eq!(
        code(read_preview(Cursor::new(""), 0, PREVIEW_BYTES + 1).unwrap_err()),
        "INVALID_ARGUMENT"
    );
    let mut op = Operation {
        kind: "read_file".into(),
        file_request: Some(FileRequest::Preview),
        ..Default::default()
    };
    files::validate(&op, &RuntimeSettings::default()).unwrap();
    op.kind = "write_file".into();
    assert_eq!(
        code(files::validate(&op, &RuntimeSettings::default()).unwrap_err()),
        "INVALID_ARGUMENT"
    );
}

#[test]
fn read_preserves_original_text_and_paginates_by_one_based_lines() {
    let bytes = "第一行\r\n\r\nthird\nlast";
    let first = read_page(Cursor::new(bytes), 1, 2, 1000).unwrap();
    assert_eq!(first["content"], "第一行\r\n\r\n");
    assert_eq!(first["next_offset"], 3);
    assert_eq!(first["total_lines"], json!(null));
    let last = read_page(Cursor::new(bytes), 3, 2, 1000).unwrap();
    assert_eq!(last["content"], "third\nlast");
    assert_eq!(last["has_more"], false);
    assert_eq!(last["total_lines"], 4);
}

#[test]
fn read_handles_empty_files_eof_and_invalid_parameters() {
    let empty = read_page(Cursor::new(""), 1, 10, 1000).unwrap();
    assert_eq!(empty["returned_lines"], 0);
    assert_eq!(empty["start_line"], json!(null));
    assert_eq!(empty["total_lines"], 0);
    assert_eq!(
        read_page(Cursor::new("a\n"), 1, 10, 1000).unwrap()["total_lines"],
        1
    );
    for bytes in ["a", "a\n", ""] {
        assert_eq!(
            code(read_page(Cursor::new(bytes), 2, 10, 1000).unwrap_err()),
            "OFFSET_OUT_OF_RANGE"
        );
    }
    assert_eq!(
        code(read_page(Cursor::new("a"), 0, 10, 1000).unwrap_err()),
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        code(read_page(Cursor::new("a"), 1, 2001, 1000).unwrap_err()),
        "INVALID_ARGUMENT"
    );
}

#[test]
fn read_caps_lines_and_bytes_without_cutting_utf8_or_partial_lines() {
    let bytes = "中文\n".repeat(10000);
    let result = read_page(Cursor::new(&bytes), 1, 2000, 100000).unwrap();
    assert_eq!(result["returned_lines"], 2000);
    assert_eq!(result["next_offset"], 2001);
    let line = format!("{}\n", "中".repeat(5000));
    let bytes = line.repeat(10);
    let result = read_page(Cursor::new(bytes), 1, 2000, 1000000).unwrap();
    assert_eq!(result["returned_lines"], 3);
    assert_eq!(result["next_offset"], 4);
    assert_eq!(result["truncated_by"], "output_bytes");
    assert!(result["content"].as_str().unwrap().len() <= MAX_BYTES);
    let long = read_page(Cursor::new("x".repeat(MAX_BYTES + 1)), 1, 2000, 100000).unwrap();
    assert_eq!(long["first_line_exceeds_limit"], true);
    assert_eq!(long["next_offset"], json!(null));
    assert_eq!(long["content"], "");
}

#[test]
fn read_streams_and_enforces_scan_budget_without_partial_results() {
    struct FailsAfterPrefix {
        prefix: Cursor<Vec<u8>>,
    }
    impl std::io::Read for FailsAfterPrefix {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.prefix.position() as usize == self.prefix.get_ref().len() {
                return Err(std::io::Error::other("must not scan entire file"));
            }
            std::io::Read::read(&mut self.prefix, out)
        }
    }
    let reader = FailsAfterPrefix {
        prefix: Cursor::new(b"a\nb\nc\n".to_vec()),
    };
    assert_eq!(
        read_page(BufReader::with_capacity(2, reader), 1, 1, 100).unwrap()["content"],
        "a\n"
    );
    assert_eq!(
        code(read_page(Cursor::new("abcdef\n"), 1, 10, 3).unwrap_err()),
        "READ_SCAN_LIMIT"
    );
    assert_eq!(
        code(read_page(Cursor::new("a\nb\nc\n"), 3, 10, 2).unwrap_err()),
        "READ_SCAN_LIMIT"
    );
}

#[test]
fn read_continues_at_an_unterminated_final_line_that_did_not_fit() {
    let first = "x".repeat(MAX_BYTES - 1) + "\n";
    let bytes = first.clone() + "last";
    let page = read_page(Cursor::new(&bytes), 1, 2000, MAX_BYTES as u64 + 4).unwrap();
    assert_eq!(page["content"], first);
    assert_eq!(page["has_more"], true);
    assert_eq!(page["next_offset"], 2);
    let last = read_page(Cursor::new(bytes), 2, 2000, MAX_BYTES as u64 + 4).unwrap();
    assert_eq!(last["content"], "last");
    assert_eq!(last["has_more"], false);
}

#[test]
fn read_stops_without_a_cursor_when_the_next_line_cannot_be_read() {
    let bytes = format!("prefix\n{}", "a".repeat(MAX_BYTES + 1));
    for (budget, reason) in [(12, "scan_bytes"), (MAX_BYTES as u64 + 20, "long_line")] {
        let page = read_page(Cursor::new(&bytes), 1, 2000, budget).unwrap();
        assert_eq!(page["content"], "prefix\n");
        assert_eq!(page["has_more"], true);
        assert_eq!(page["truncated_by"], reason);
        assert!(page["next_offset"].is_null());
    }
}

#[test]
fn read_rejects_binary_and_invalid_utf8() {
    for bytes in [vec![0, 1], vec![0xff]] {
        assert_eq!(
            code(read_page(Cursor::new(bytes), 1, 10, 100).unwrap_err()),
            "UNSUPPORTED_TEXT"
        );
    }
}

#[test]
fn edits_match_original_and_commit_multiple_disjoint_changes() {
    let result = edit_text(
        "port=80\ndebug=true\n",
        &edits(&[("port=80", "port=90"), ("debug=true", "debug=false")]),
        1000,
    )
    .unwrap();
    assert_eq!(result.content, "port=90\ndebug=false\n");
    assert_eq!(result.response["applied_edits"], 2);
    assert!(result.response["diff"]
        .as_str()
        .unwrap()
        .contains("+port=90"));
    assert_eq!(
        code(
            edit_text("a b", &edits(&[("a", "c"), ("c", "d")]), 100)
                .err()
                .unwrap()
        ),
        "EDIT_NOT_FOUND"
    );
}

#[test]
fn edits_reject_missing_ambiguous_overlapping_empty_and_unchanged_input() {
    for (text, pairs, expected) in [
        ("abc", vec![("xyz", "x")], "EDIT_NOT_FOUND"),
        ("abc abc", vec![("abc", "x")], "EDIT_AMBIGUOUS"),
        ("abc", vec![("ab", "x"), ("bc", "y")], "EDIT_OVERLAP"),
        ("abc", vec![("", "x")], "INVALID_ARGUMENT"),
        ("abc", vec![("abc", "abc")], "EDIT_NO_CHANGE"),
        ("a  \na\n", vec![("a  ", "b")], "EDIT_AMBIGUOUS"),
    ] {
        assert_eq!(
            code(edit_text(text, &edits(&pairs), 1000).err().unwrap()),
            expected
        );
    }
}

#[test]
fn edits_handle_bom_crlf_and_fuzzy_matches_without_rewriting_unchanged_lines() {
    let result = edit_text(
        "\u{feff}keep “quotes”  \r\nvalue = “old”;\r\n",
        &edits(&[("value = \"old\";", "value = \"new\";")]),
        1000,
    )
    .unwrap();
    assert_eq!(
        result.content,
        "\u{feff}keep “quotes”  \r\nvalue = \"new\";\r\n"
    );
    assert_eq!(result.response["used_fuzzy_match"], true);
    let result = edit_text("a\r\nb\r\n", &edits(&[("a\nb", "x\ny")]), 100).unwrap();
    assert_eq!(result.content, "x\r\ny\r\n");
    assert_eq!(
        edit_text("delete me\nkeep", &edits(&[("delete me\n", "")]), 100)
            .unwrap()
            .content,
        "keep"
    );
}

#[test]
fn edits_enforce_final_size_and_bound_diff_output() {
    assert_eq!(
        code(edit_text("a", &edits(&[("a", "large")]), 2).err().unwrap()),
        "PAYLOAD_TOO_LARGE"
    );
    let result = edit_text("a", &edits(&[("a", &"中\n".repeat(20000))]), 100000).unwrap();
    assert!(result.response["diff"].as_str().unwrap().len() <= MAX_BYTES);
    assert_eq!(result.response["diff_truncated"], true);
}

#[test]
fn list_pages_are_bounded_and_cursors_advance() {
    let entries: Vec<_> = (0..10).map(|n| json!({"name":n.to_string()})).collect();
    let page = files::list_page(&entries, 0, 3).unwrap();
    assert_eq!(page["next_offset"], 3);
    assert_eq!(files::list_page(&entries, 9, 3).unwrap()["has_more"], false);
    assert_eq!(
        files::list_page(&entries, u64::MAX, 3).unwrap()["entries"],
        json!([])
    );
    let oversized = vec![json!({"name":"x".repeat(MAX_BYTES)})];
    assert_eq!(
        code(files::list_page(&oversized, 0, 1).unwrap_err()),
        "ENTRY_TOO_LARGE"
    );
}

#[test]
fn edits_are_sensitive_and_payload_validation_happens_before_io() {
    let mut op = Operation {
        kind: "edit_file".into(),
        file_request: Some(FileRequest::Edit {
            edits: edits(&[("a", "b")]),
        }),
        ..Default::default()
    };
    let mut settings = RuntimeSettings::default();
    assert!(security::sensitive(&op, "mcp"));
    settings.remote_read_only = true;
    assert!(security::check(&settings, &op, "mcp").is_err());
    op.file_request = Some(FileRequest::Edit { edits: vec![] });
    assert!(files::validate(&op, &settings).is_err());
}

#[test]
fn permission_diagnostics_name_missing_dependency_and_preserve_short_message() {
    use remote_ssh_brige_lib::model::Server;
    let server = Server {
        mcp_permissions: Some(vec!["edit_file".into()]),
        ..Default::default()
    };
    let error = files::with_stage(
        files::require_mcp_permissions(&server, &["edit_file", "read_file"]).unwrap_err(),
        "authorization",
    );
    let response = files::error_response(
        &error,
        &Operation {
            kind: "edit_file".into(),
            server_id: "s".into(),
            path: "/app/file".into(),
            ..Default::default()
        },
    );
    assert_eq!(response["code"], "PERMISSION_DENIED");
    assert_eq!(response["stage"], "authorization");
    assert_eq!(
        response["details"]["missing_permissions"],
        json!(["read_file"])
    );
    assert_eq!(response["details"]["path"], "/app/file");
    assert!(error.to_string().contains("not authorized"));
}

#[test]
fn remote_errors_preserve_native_code_and_are_execution_failures() {
    let error = anyhow::Error::from(ssh2::Error::from_errno(ssh2::ErrorCode::SFTP(3)))
        .context("cannot open remote file");
    let response = files::error_response(
        &error,
        &Operation {
            kind: "read_file".into(),
            path: "/app/private".into(),
            ..Default::default()
        },
    );
    assert_eq!(response["stage"], "execution");
    assert_eq!(response["code"], "PERMISSION_DENIED");
    assert_eq!(response["details"]["ssh_code"], "SFTP(3)");
    assert!(response["message"]
        .as_str()
        .unwrap()
        .contains("cannot open remote file"));
}

#[test]
fn byte_cursor_continues_without_rescanning_and_tracks_line_numbers() {
    let scope = cursor::Scope {
        server_id: "s1",
        connection: "conn-1",
    };
    let text = "l1\nl2\nl3\nl4\nl5\n";
    let size = text.len() as u64;
    let token = |byte: u64, line: u64| {
        let mut reader = Cursor::new(text.as_bytes());
        let boundary = cursor::fingerprint(&mut reader, byte, size).unwrap();
        cursor::encode(&scope, "/f", size, Some(11), byte, line, boundary)
    };

    let first = read_page_from_byte(
        &mut Cursor::new(text.as_bytes()),
        &scope,
        0,
        1,
        2,
        1000,
        size,
        Some(11),
        "/f",
    )
    .unwrap();
    assert_eq!(first["content"], "l1\nl2\n");
    assert_eq!(first["start_line"], 1);
    assert_eq!(first["end_line"], 2);
    let next = first["next_cursor"].as_str().unwrap().to_owned();

    let position = cursor::decode(&next, &scope, "/f", size, Some(11)).unwrap();
    let second = read_page_from_byte(
        &mut Cursor::new(text.as_bytes()),
        &scope,
        position.byte,
        position.line,
        2,
        1000,
        size,
        Some(11),
        "/f",
    )
    .unwrap();
    assert_eq!(second["content"], "l3\nl4\n");
    assert_eq!(second["start_line"], 3);
    assert_eq!(second["end_line"], 4);

    assert!(cursor::decode(&token(3, 2), &scope, "/f", size - 1, Some(11)).is_err());
    assert!(cursor::decode(&token(3, 2), &scope, "/f", size, Some(12)).is_err());
}

#[test]
fn output_byte_truncation_never_skips_the_next_line() {
    let first_line = format!("{}\n", "a".repeat(MAX_BYTES - 10));
    let next_line = format!("{}\n", "b".repeat(98));
    let tail_line = "c\n";
    let bytes = format!("{first_line}{next_line}{tail_line}");
    let scan_limit = bytes.len() as u64 + 16;
    let first = read_page(Cursor::new(&bytes), 1, 10, scan_limit).unwrap();
    assert_eq!(first["content"], first_line);
    assert_eq!(first["truncated_by"], "output_bytes");
    assert_eq!(first["next_offset"], 2);
    assert_eq!(first["next_byte"], first_line.len() as u64);
    let next_byte = first["next_byte"].as_u64().unwrap();
    let next_line_number = first["next_offset"].as_u64().unwrap();

    let scope = cursor::Scope {
        server_id: "s1",
        connection: "conn-1",
    };
    let size = bytes.len() as u64;
    let mut file = Cursor::new(bytes.as_bytes());
    let boundary = cursor::fingerprint(&mut file, next_byte, size).unwrap();
    let token = cursor::encode(
        &scope,
        "/f",
        size,
        Some(1),
        next_byte,
        next_line_number,
        boundary,
    );
    let position = cursor::decode(&token, &scope, "/f", size, Some(1)).unwrap();
    let cursor_page = read_page_from_byte(
        &mut Cursor::new(bytes.as_bytes()),
        &scope,
        position.byte,
        position.line,
        10,
        scan_limit,
        size,
        Some(1),
        "/f",
    )
    .unwrap();
    assert_eq!(
        cursor_page["content"].as_str().unwrap(),
        format!("{next_line}{tail_line}")
    );
    assert_eq!(cursor_page["start_line"], 2);

    let mut big_line = "x".repeat(MAX_BYTES + 1);
    big_line.push('\n');
    let page = read_page_from_byte(
        &mut Cursor::new(big_line.as_bytes()),
        &scope,
        0,
        1,
        10,
        big_line.len() as u64 + 8,
        big_line.len() as u64,
        Some(1),
        "/f",
    )
    .unwrap();
    assert_eq!(page["first_line_exceeds_limit"], true);
    assert_eq!(page["truncated_by"], "long_line");
    assert!(page["next_cursor"].is_null());
}

#[test]
fn first_page_exposes_byte_and_cursor_for_continuation() {
    let page = read_page(Cursor::new("a\nb\nc\n"), 1, 2, 1000).unwrap();
    assert_eq!(page["next_byte"], 4);
    assert_eq!(page["next_offset"], 3);
}
