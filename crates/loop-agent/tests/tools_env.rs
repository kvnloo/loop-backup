//! HostExecutionEnv + built-in tools tests.

use std::sync::Arc;

use loop_agent::harness::{
    create_bash_tool, create_edit_tool, create_read_tool, create_write_tool, HostExecutionEnv,
};
use serde_json::json;

#[tokio::test]
async fn write_read_edit_bash() {
    let dir = tempfile::tempdir().unwrap();
    let env =
        Arc::new(HostExecutionEnv::new(dir.path())) as Arc<dyn loop_agent::harness::ExecutionEnv>;

    let write = create_write_tool(Arc::clone(&env));
    (write.execute)(
        "1".into(),
        json!({"path": "f.txt", "content": "hello world"}),
        None,
        None,
    )
    .await
    .unwrap();

    let read = create_read_tool(Arc::clone(&env));
    let r = (read.execute)("2".into(), json!({"path": "f.txt"}), None, None)
        .await
        .unwrap();
    assert!(
        matches!(&r.content[0], loop_ai::ToolResultContent::Text(t) if t.text.contains("hello"))
    );

    let edit = create_edit_tool(Arc::clone(&env));
    (edit.execute)(
        "3".into(),
        json!({"path": "f.txt", "oldText": "hello", "newText": "hi"}),
        None,
        None,
    )
    .await
    .unwrap();

    let bash = create_bash_tool(Arc::clone(&env));
    let out = (bash.execute)("4".into(), json!({"command": "echo ok"}), None, None)
        .await
        .unwrap();
    assert!(
        matches!(&out.content[0], loop_ai::ToolResultContent::Text(t) if t.text.contains("ok"))
    );
}

fn text(result: &loop_agent::AgentToolResult) -> &str {
    match &result.content[0] {
        loop_ai::ToolResultContent::Text(t) => &t.text,
        other => panic!("expected text, got {other:?}"),
    }
}

/// This test binary parses documents in process; the `loop` binary uses a
/// child (see loop-cli's `document_reader` test).
fn in_process_reader() {
    loop_agent::harness::set_document_reader(loop_agent::harness::DocumentReader::InProcess);
}

#[tokio::test]
async fn documents_are_written_from_text_and_read_back_as_text() {
    in_process_reader();
    let dir = tempfile::tempdir().unwrap();
    let env =
        Arc::new(HostExecutionEnv::new(dir.path())) as Arc<dyn loop_agent::harness::ExecutionEnv>;
    let write = create_write_tool(Arc::clone(&env));
    let read = create_read_tool(Arc::clone(&env));
    let edit = create_edit_tool(Arc::clone(&env));

    let sheet = "## Sheet: Totals\n\n| | A | B |\n|---|---|---|\n| 1 | Apples | 3 |\n| 2 | Pears | 4 |\n| 3 | Sum | =SUM(B1:B2) |";
    let written = (write.execute)(
        "1".into(),
        json!({"path": "t.xlsx", "content": sheet}),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(written.details["created"], true);
    let bytes = std::fs::read(dir.path().join("t.xlsx")).unwrap();
    assert!(bytes.starts_with(b"PK"), "an xlsx is a zip");
    let r = (read.execute)("2".into(), json!({"path": "t.xlsx"}), None, None)
        .await
        .unwrap();
    assert_eq!(text(&r), sheet);

    // Overwriting keeps the original bytes for revert and diffs the text.
    let rewritten = (write.execute)(
        "3".into(),
        json!({"path": "t.xlsx", "content": sheet.replace("| 4 |", "| 5 |")}),
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(rewritten.details["created"], false);
    let snapshot = rewritten.details["previousPath"].as_str().unwrap();
    assert_eq!(std::fs::read(snapshot).unwrap(), bytes);
    let diff = rewritten.details["diff"].as_str().unwrap();
    assert!(
        diff.contains("-| 2 | Pears | 4 |") && diff.contains("+| 2 | Pears | 5 |"),
        "{diff}"
    );

    let err = (edit.execute)(
        "4".into(),
        json!({"path": "t.xlsx", "oldText": "Pears", "newText": "Plums"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("write the whole document"), "{err}");

    let err = (write.execute)(
        "5".into(),
        json!({"path": "bad.ods", "content": "| A | B |"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("column letters"), "{err}");

    (write.execute)(
        "6".into(),
        json!({"path": "r.docx", "content": "# Hi\n\n- a\n- b"}),
        None,
        None,
    )
    .await
    .unwrap();
    let r = (read.execute)("7".into(), json!({"path": "r.docx"}), None, None)
        .await
        .unwrap();
    assert_eq!(text(&r), "# Hi\n\n- a\n- b");
    assert_eq!(r.details["format"], "Word");
}

#[tokio::test]
async fn overwriting_a_document_warns_that_it_is_rebuilt_from_text() {
    in_process_reader();
    let dir = tempfile::tempdir().unwrap();
    let env =
        Arc::new(HostExecutionEnv::new(dir.path())) as Arc<dyn loop_agent::harness::ExecutionEnv>;
    let write = create_write_tool(Arc::clone(&env));
    let first = (write.execute)(
        "1".into(),
        json!({"path": "a.docx", "content": "# One"}),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        !text(&first).contains("rebuilt"),
        "a new file loses nothing"
    );
    let second = (write.execute)(
        "2".into(),
        json!({"path": "a.docx", "content": "# Two"}),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        text(&second).contains("formatting, images, comments"),
        "{}",
        text(&second)
    );
    let diff = second.details["diff"].as_str().unwrap();
    assert!(
        diff.starts_with("# The document was rebuilt from this text"),
        "{diff}"
    );
    assert!(diff.contains("-# One") && diff.contains("+# Two"), "{diff}");

    // A previous file the reader cannot read is not rebuilt from text the
    // model never saw.
    std::fs::write(dir.path().join("broken.docx"), b"not a zip").unwrap();
    let err = (write.execute)(
        "3".into(),
        json!({"path": "broken.docx", "content": "# New"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("could not be read") && err.contains("another path"),
        "{err}"
    );
    assert_eq!(
        std::fs::read(dir.path().join("broken.docx")).unwrap(),
        b"not a zip"
    );
    // A valid zip whose document part is not well-formed XML is damaged,
    // not empty: the write is refused and the bytes stay (Linux check D1).
    let damaged = {
        use std::io::Write as _;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(b"<w:document xmlns:w='x'><w:body><w:p><w:r><w:t>unclosed")
            .unwrap();
        zip.finish().unwrap().into_inner()
    };
    std::fs::write(dir.path().join("badxml.docx"), &damaged).unwrap();
    let read = create_read_tool(Arc::clone(&env));
    let err = (read.execute)("3a".into(), json!({"path": "badxml.docx"}), None, None)
        .await
        .map(|r| text(&r).to_owned())
        .unwrap_or_else(|e| e);
    assert!(err.contains("malformed XML"), "{err}");
    let err = (write.execute)(
        "3c".into(),
        json!({"path": "badxml.docx", "content": "# New"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(
        err.contains("could not be read") && err.contains("malformed XML"),
        "{err}"
    );
    assert_eq!(
        std::fs::read(dir.path().join("badxml.docx")).unwrap(),
        damaged
    );
    // A valid document with no text is empty, not damaged: it stays writable.
    (write.execute)(
        "3d".into(),
        json!({"path": "blank.docx", "content": ""}),
        None,
        None,
    )
    .await
    .unwrap();
    let blank = (read.execute)("3e".into(), json!({"path": "blank.docx"}), None, None)
        .await
        .unwrap();
    assert_eq!(text(&blank).trim(), "");
    (write.execute)(
        "3f".into(),
        json!({"path": "blank.docx", "content": "# Filled"}),
        None,
        None,
    )
    .await
    .unwrap();

    // An empty file has nothing to lose.
    std::fs::write(dir.path().join("empty.docx"), b"").unwrap();
    (write.execute)(
        "3b".into(),
        json!({"path": "empty.docx", "content": "# New"}),
        None,
        None,
    )
    .await
    .unwrap();

    // A document with more text than read shows is not overwritten.
    let long = (0..3000)
        .map(|i| format!("Paragraph {i} with some words in it."))
        .collect::<Vec<_>>()
        .join("\n\n");
    (write.execute)(
        "4".into(),
        json!({"path": "long.docx", "content": long}),
        None,
        None,
    )
    .await
    .unwrap();
    let read = create_read_tool(Arc::clone(&env));
    let shown = (read.execute)("5".into(), json!({"path": "long.docx"}), None, None)
        .await
        .unwrap();
    assert_eq!(shown.details["truncated"], true);
    assert!(text(&shown).contains("Do not overwrite it"));
    let before = std::fs::read(dir.path().join("long.docx")).unwrap();
    let err = (write.execute)(
        "6".into(),
        json!({"path": "long.docx", "content": "# Short"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("more text than read can show"), "{err}");
    assert_eq!(std::fs::read(dir.path().join("long.docx")).unwrap(), before);
}

fn scanned_pdf_bytes(page_count: usize) -> Vec<u8> {
    use std::io::Write as _;

    let kids: Vec<String> = (0..page_count)
        .map(|i| format!("{} 0 R", 3 + 2 * i))
        .collect();
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {page_count} >>",
            kids.join(" ")
        )
        .into_bytes(),
    ];
    for i in 0..page_count {
        let content_id = 3 + 2 * i + 1;
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        );
        objects.push(b"<< /Length 3 >>\nstream\nq Q\nendstream".to_vec());
    }
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        writeln!(out, "{} 0 obj", i + 1).unwrap();
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref = out.len();
    write!(out, "xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).unwrap();
    for offset in offsets {
        writeln!(out, "{offset:010} 00000 n ").unwrap();
    }
    write!(
        out,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    )
    .unwrap();
    out
}

#[tokio::test]
async fn overwriting_a_scanned_pdf_is_refused() {
    in_process_reader();
    let dir = tempfile::tempdir().unwrap();
    let env =
        Arc::new(HostExecutionEnv::new(dir.path())) as Arc<dyn loop_agent::harness::ExecutionEnv>;

    let read = create_read_tool(Arc::clone(&env));
    let write = create_write_tool(Arc::clone(&env));
    let ocr_configured = std::env::var("LOOP_PDF_OCR_API_KEY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());

    for (name, pages) in [("scan-one.pdf", 1), ("scan-two.pdf", 2)] {
        let scanned = scanned_pdf_bytes(pages);
        let pdf_path = dir.path().join(name);
        std::fs::write(&pdf_path, &scanned).unwrap();

        if !ocr_configured {
            let read_err = (read.execute)("1".into(), json!({"path": name}), None, None)
                .await
                .unwrap_err();
            assert!(read_err.contains("no text layer"), "{name}: {read_err}");
        }

        let err = (write.execute)(
            "2".into(),
            json!({"path": name, "content": "# Replacement"}),
            None,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.contains("could not be read")
                && err.contains("no text layer")
                && err.contains("another path"),
            "{name}: {err}"
        );
        assert_eq!(std::fs::read(&pdf_path).unwrap(), scanned);
    }

    // A short PDF that does have extracted text remains overwritable.
    (write.execute)(
        "3".into(),
        json!({"path": "short.pdf", "content": "One"}),
        None,
        None,
    )
    .await
    .unwrap();
    let updated = (write.execute)(
        "4".into(),
        json!({"path": "short.pdf", "content": "Two"}),
        None,
        None,
    )
    .await
    .unwrap();
    let diff = updated.details["diff"].as_str().unwrap();
    assert!(diff.contains("-One") && diff.contains("+Two"), "{diff}");
}

/// A read-only file in the working directory: the tool errors say how to
/// make it writable, so the agent does not edit a copy elsewhere.
#[cfg(unix)]
#[tokio::test]
async fn permission_denied_errors_hint_at_chmod() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ro.txt");
    std::fs::write(&file, "hello").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().append(true).open(&file).is_ok() {
        // Root writes read-only files: nothing to test.
        return;
    }
    let env =
        Arc::new(HostExecutionEnv::new(dir.path())) as Arc<dyn loop_agent::harness::ExecutionEnv>;

    let write = create_write_tool(Arc::clone(&env));
    let err = (write.execute)(
        "1".into(),
        json!({"path": "ro.txt", "content": "x"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("chmod u+w"), "{err}");

    let edit = create_edit_tool(Arc::clone(&env));
    let err = (edit.execute)(
        "2".into(),
        json!({"path": "ro.txt", "oldText": "hello", "newText": "hi"}),
        None,
        None,
    )
    .await
    .unwrap_err();
    assert!(err.contains("chmod u+w"), "{err}");

    let bash = create_bash_tool(env);
    let out = (bash.execute)(
        "3".into(),
        json!({"command": "echo x > ro.txt"}),
        None,
        None,
    )
    .await
    .unwrap();
    assert!(
        matches!(&out.content[0], loop_ai::ToolResultContent::Text(t) if t.text.contains("chmod u+w")),
        "{:?}",
        out.content
    );
}
