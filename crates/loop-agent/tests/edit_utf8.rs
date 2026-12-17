//! Editing a file that contains multibyte UTF-8.
//!
//! `fuzzy_replace` built its normalized-to-original offset map with one entry
//! per character, then looked into it with the byte offsets `str::find`
//! returns. The two agree only while every character is one byte, so a smart
//! quote or a CJK comment anywhere earlier in the file shifted the splice —
//! far enough, and the lookup fell off the end and the whole file was
//! replaced. Both still returned `Ok`, so nothing upstream noticed.

use std::sync::Arc;

use loop_agent::harness::{create_edit_tool, ExecutionEnv, HostExecutionEnv};
use serde_json::json;

async fn edit_file(contents: &str, old_text: &str, new_text: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("subject.rs");
    std::fs::write(&path, contents).unwrap();

    let env: Arc<dyn ExecutionEnv> = Arc::new(HostExecutionEnv::new(dir.path()));
    let edit = create_edit_tool(env);
    (edit.execute)(
        "test".into(),
        json!({ "path": "subject.rs", "oldText": old_text, "newText": new_text }),
        None,
        None,
    )
    .await
    .unwrap();

    std::fs::read_to_string(&path).unwrap()
}

#[tokio::test]
async fn smart_quotes_do_not_shift_the_edit() {
    let got = edit_file(
        "// Note: “important” step → check value\nlet x =  1;\nfn keep_this_function() {\n    println!(\"do not touch me\");\n}\n",
        "let x = 1;",
        "let x = 2;",
    )
    .await;
    assert_eq!(
        got,
        "// Note: “important” step → check value\nlet x = 2;\nfn keep_this_function() {\n    println!(\"do not touch me\");\n}\n"
    );
}

#[tokio::test]
async fn a_cjk_comment_earlier_in_the_file_does_not_wipe_it() {
    let got = edit_file(
        "// 日本語のコメント 日本語のコメント 日本語のコメント \nfn important_code() -> i32 {\n    42\n}\nlet x =  1;\n",
        "let x = 1;",
        "let x = 2;",
    )
    .await;
    assert_eq!(
        got,
        "// 日本語のコメント 日本語のコメント 日本語のコメント \nfn important_code() -> i32 {\n    42\n}\nlet x = 2;\n"
    );
}

#[tokio::test]
async fn accented_text_and_emoji_are_handled() {
    let got = edit_file(
        "// café ☕ naïve → test\nlet y =  3;\nfn other() {}\n",
        "let y = 3;",
        "let y = 4;",
    )
    .await;
    assert_eq!(got, "// café ☕ naïve → test\nlet y = 4;\nfn other() {}\n");
}

#[tokio::test]
async fn the_replacement_may_itself_be_multibyte() {
    let got = edit_file(
        "// 日本語\nlet msg =  \"hi\";\n",
        "let msg = \"hi\";",
        "let msg = \"こんにちは →\";",
    )
    .await;
    assert_eq!(got, "// 日本語\nlet msg = \"こんにちは →\";\n");
}

#[tokio::test]
async fn ascii_files_are_unaffected() {
    let got = edit_file("let x =  1;\nkeep();\n", "let x = 1;", "let x = 2;").await;
    assert_eq!(got, "let x = 2;\nkeep();\n");
}
