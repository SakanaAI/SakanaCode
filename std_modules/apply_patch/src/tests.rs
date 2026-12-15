use serde_json::{json, Value};

use super::*;

const TOOL: &str = "apply_patch";
const SIBLING: &str = "edit_file";

fn scratch(tag: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "{}_{tag}_{}",
        env!("CARGO_PKG_NAME"),
        std::process::id()
    ));
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).unwrap();
    dir.to_str().unwrap().to_owned()
}

/// Args as the host sends them: the model's arguments plus the injected
/// `_ctx` naming the cwd and the writable scope.
fn with_ctx(mut args: Value, cwd: &str, writable_roots: &[&str]) -> String {
    args["_ctx"] = json!({ "cwd": cwd, "writable_roots": writable_roots });
    args.to_string()
}

fn read(dir: &str, name: &str) -> String {
    std::fs::read_to_string(format!("{dir}/{name}")).unwrap()
}

fn lines(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn parse_boundaries() {
    assert_eq!(
        parse_patch("bad").unwrap_err(),
        "invalid patch: The first line of the patch must be '*** Begin Patch'"
    );
    assert_eq!(
        parse_patch("*** Begin Patch\nbad").unwrap_err(),
        "invalid patch: The last line of the patch must be '*** End Patch'"
    );
    assert_eq!(
        parse_patch("*** Begin Patch\n*** End Patch").unwrap(),
        vec![]
    );
    // Heredoc wrapping (gpt-4.1) is stripped.
    assert_eq!(
        parse_patch("<<'EOF'\n*** Begin Patch\n*** Add File: a\n+x\n*** End Patch\nEOF").unwrap(),
        vec![Hunk::Add {
            path: "a".into(),
            contents: "x\n".into()
        }]
    );
}

#[test]
fn parse_all_operations() {
    let hunks = parse_patch(
        "*** Begin Patch\n\
         *** Add File: path/add.py\n\
         +abc\n\
         +def\n\
         *** Delete File: path/delete.py\n\
         *** Update File: path/update.py\n\
         *** Move to: path/update2.py\n\
         @@ def f():\n\
         -    pass\n\
         +    return 123\n\
         *** End Patch",
    )
    .unwrap();
    assert_eq!(
        hunks,
        vec![
            Hunk::Add {
                path: "path/add.py".into(),
                contents: "abc\ndef\n".into()
            },
            Hunk::Delete {
                path: "path/delete.py".into()
            },
            Hunk::Update {
                path: "path/update.py".into(),
                move_path: Some("path/update2.py".into()),
                chunks: vec![UpdateFileChunk {
                    change_context: Some("def f():".into()),
                    old_lines: vec!["    pass".into()],
                    new_lines: vec!["    return 123".into()],
                    is_end_of_file: false,
                }]
            }
        ]
    );
}

#[test]
fn parse_errors_carry_codex_wording() {
    assert_eq!(
        parse_patch("*** Begin Patch\n*** Update File: test.py\n*** End Patch").unwrap_err(),
        "invalid hunk at line 2, Update file hunk for path 'test.py' is empty"
    );
    assert_eq!(
        parse_patch("*** Begin Patch\n*** Frobnicate: x\n*** End Patch").unwrap_err(),
        "invalid hunk at line 2, '*** Frobnicate: x' is not a valid hunk header. Valid hunk headers: '*** Add File: {path}', '*** Delete File: {path}', '*** Update File: {path}'"
    );
    assert_eq!(
        parse_patch("*** Begin Patch\n*** Update File: a\n@@\nx\n*** End Patch").unwrap_err(),
        "invalid hunk at line 4, Unexpected line found in update hunk: 'x'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
    );
}

#[test]
fn seek_sequence_tiers() {
    let file = lines(&["fn a() {", "    let x = 1;  ", "}"]);
    assert_eq!(
        seek_sequence(&file, &lines(&["fn a() {"]), 0, false),
        Some(0)
    );
    // trailing whitespace
    assert_eq!(
        seek_sequence(&file, &lines(&["    let x = 1;"]), 0, false),
        Some(1)
    );
    // leading whitespace
    assert_eq!(
        seek_sequence(&file, &lines(&["let x = 1;"]), 0, false),
        Some(1)
    );
    // unicode punctuation
    let uni = lines(&["import asyncio  # local import \u{2013} avoids top\u{2011}level dep"]);
    assert_eq!(
        seek_sequence(
            &uni,
            &lines(&["import asyncio  # local import - avoids top-level dep"]),
            0,
            false
        ),
        Some(0)
    );
    // forward-only from start; eof pins to the end
    assert_eq!(seek_sequence(&file, &lines(&["fn a() {"]), 1, false), None);
    assert_eq!(seek_sequence(&file, &lines(&["}"]), 0, true), Some(2));
    assert_eq!(seek_sequence(&file, &lines(&["fn a() {"]), 0, true), None);
}

#[test]
fn derive_contents_multiple_chunks_and_errors() {
    let chunks = vec![
        UpdateFileChunk {
            old_lines: lines(&["bar"]),
            new_lines: lines(&["BAR"]),
            ..Default::default()
        },
        UpdateFileChunk {
            old_lines: lines(&["qux"]),
            new_lines: lines(&["QUX"]),
            ..Default::default()
        },
    ];
    assert_eq!(
        derive_new_contents("foo\nbar\nbaz\nqux\n", "p", &chunks).unwrap(),
        "foo\nBAR\nbaz\nQUX\n"
    );
    let chunks = vec![UpdateFileChunk {
        change_context: Some("nope".into()),
        old_lines: lines(&["a"]),
        new_lines: lines(&["b"]),
        ..Default::default()
    }];
    assert_eq!(
        derive_new_contents("a\n", "f.txt", &chunks).unwrap_err(),
        "Failed to find context 'nope' in f.txt"
    );
    let chunks = vec![UpdateFileChunk {
        old_lines: lines(&["x", "y"]),
        new_lines: lines(&["z"]),
        ..Default::default()
    }];
    assert_eq!(
        derive_new_contents("a\n", "f.txt", &chunks).unwrap_err(),
        "Failed to find expected lines in f.txt:\nx\ny"
    );
}

#[test]
fn lone_empty_old_line_does_not_become_an_insertion() {
    let chunks = vec![UpdateFileChunk {
        old_lines: lines(&[""]),
        new_lines: lines(&["inserted"]),
        ..Default::default()
    }];
    assert!(derive_new_contents("foo\nbar\n", "foo.txt", &chunks).is_err());
}

#[test]
fn add_update_move_delete_in_one_patch() {
    let dir = scratch("all");
    std::fs::write(format!("{dir}/app.py"), "def greet():\n    print(\"Hi\")\n").unwrap();
    std::fs::write(format!("{dir}/obsolete.txt"), "bye\n").unwrap();
    let out = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** Add File: hello.txt\n+Hello world\n*** Update File: app.py\n*** Move to: main.py\n@@ def greet():\n-    print(\"Hi\")\n+    print(\"Hello, world!\")\n*** Delete File: obsolete.txt\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap();
    assert_eq!(
        out,
        "Success. Updated the following files:\nA hello.txt\nM main.py\nD obsolete.txt\n"
    );
    assert_eq!(read(&dir, "hello.txt"), "Hello world\n");
    assert_eq!(
        read(&dir, "main.py"),
        "def greet():\n    print(\"Hello, world!\")\n"
    );
    assert!(!std::path::Path::new(&format!("{dir}/app.py")).exists());
    assert!(!std::path::Path::new(&format!("{dir}/obsolete.txt")).exists());
}

#[test]
fn verification_failure_writes_nothing() {
    let dir = scratch("verify");
    std::fs::write(format!("{dir}/a.txt"), "one\n").unwrap();
    let err = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** Add File: new.txt\n+x\n*** Update File: a.txt\n@@\n-missing\n+y\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap_err();
    assert_eq!(
        err,
        format!("apply_patch verification failed: Failed to find expected lines in {dir}/a.txt:\nmissing")
    );
    assert!(!std::path::Path::new(&format!("{dir}/new.txt")).exists());
    assert_eq!(read(&dir, "a.txt"), "one\n");
}

#[test]
fn empty_and_duplicate_patches() {
    let dir = scratch("dupes");
    let err = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap_err();
    assert_eq!(err, "No files were modified.");
    std::fs::write(format!("{dir}/d.txt"), "a\n").unwrap();
    let err = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** Update File: d.txt\n@@\n-a\n+b\n*** Delete File: d.txt\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap_err();
    assert_eq!(
        err,
        format!("apply_patch verification failed: invalid patch: multiple operations target {dir}/d.txt")
    );
}

/// Move destinations join the collision check: a move onto its own source,
/// and two operations landing on one destination, are both refused.
#[test]
fn move_destinations_collide_like_any_other_target() {
    let dir = scratch("move_collide");
    std::fs::write(format!("{dir}/a.txt"), "a\n").unwrap();
    let err = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: a.txt\n@@\n-a\n+A\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap_err();
    assert_eq!(
        err,
        format!("apply_patch verification failed: invalid patch: multiple operations target {dir}/a.txt")
    );
    assert_eq!(read(&dir, "a.txt"), "a\n");

    std::fs::write(format!("{dir}/b.txt"), "b\n").unwrap();
    let err = run(&with_ctx(
        json!({"input": "*** Begin Patch\n*** Add File: dest.txt\n+x\n*** Update File: b.txt\n*** Move to: dest.txt\n@@\n-b\n+B\n*** End Patch"}),
        &dir,
        &[&dir],
    ))
    .unwrap_err();
    assert_eq!(
        err,
        format!("apply_patch verification failed: invalid patch: multiple operations target {dir}/dest.txt")
    );
    assert!(!std::path::Path::new(&format!("{dir}/dest.txt")).exists());

    // A symlink to the source is the source under another spelling.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("a.txt", format!("{dir}/alias.txt")).unwrap();
        let err = run(&with_ctx(
            json!({"input": "*** Begin Patch\n*** Update File: a.txt\n*** Move to: alias.txt\n@@\n-a\n+A\n*** End Patch"}),
            &dir,
            &[&dir],
        ))
        .unwrap_err();
        assert!(err.starts_with("multiple operations target "), "{err}");
        assert_eq!(read(&dir, "a.txt"), "a\n");
    }
}

#[test]
fn out_of_scope_and_protected_writes_are_denied_with_the_policy_wording() {
    let ws = scratch("scope_ws");
    let outside = scratch("scope_out");
    std::fs::write(format!("{outside}/o.txt"), "x\n").unwrap();
    let patch =
        format!("*** Begin Patch\n*** Update File: {outside}/o.txt\n@@\n-x\n+y\n*** End Patch");
    let err = run(&with_ctx(json!({"input": patch}), &ws, &[&ws])).unwrap_err();
    assert!(err.starts_with("denied: writing "), "{err}");
    assert_eq!(read(&outside, "o.txt"), "x\n");
    // The delayed-escape traps stay unwritable in workspace mode.
    let trap = "*** Begin Patch\n*** Add File: .cargo/config.toml\n+[build]\n*** End Patch";
    let err = run(&with_ctx(json!({"input": trap}), &ws, &[&ws])).unwrap_err();
    assert!(err.starts_with("denied: writing "), "{err}");
    // A writable root of `/` is full access: the outside edit goes through.
    let out = run(&with_ctx(json!({"input": patch}), &ws, &["/"])).unwrap();
    assert!(
        out.starts_with("Success. Updated the following files:\n"),
        "{out}"
    );
    assert_eq!(read(&outside, "o.txt"), "y\n");
}

/// Failures carry `exit_code: 1` and an `error: `-prefixed output —
/// byte-identical to how the native builtins surfaced them.
#[test]
fn invoke_envelope_matches_the_native_error_convention() {
    let raw = <Component as Guest>::invoke("nope".into(), "{}".into());
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["plugin_api"], "sakanacode.tool.v0");
    assert_eq!(v["exit_code"], 1);
    assert_eq!(v["output"], "error: unknown tool: nope");

    let dir = scratch("envelope");
    std::fs::write(format!("{dir}/a.txt"), "x\n").unwrap();
    let raw = <Component as Guest>::invoke(
        "apply_patch".into(),
        with_ctx(
            json!({"input": "*** Begin Patch\n*** Update File: a.txt\n@@\n-x\n+y\n*** End Patch"}),
            &dir,
            &[&dir],
        ),
    );
    let v: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["exit_code"], 0, "{v}");
    assert!(v["output"]
        .as_str()
        .unwrap()
        .starts_with("Success. Updated the following files:\n"));
}

/// The description opens with this module's own choosing-a-tool block. It
/// never names the sibling dialect — the two ship as separate modules so a
/// deployment can enable exactly one — and speaks of "another in-place
/// editing tool" instead, which is true in every configuration.
#[test]
fn manifest_description_is_self_contained() {
    let manifest: toml::Value = toml::from_str(include_str!("../manifest.toml")).unwrap();
    // The settings row shows this, not the raw module id.
    assert_eq!(manifest["display_name"].as_str(), Some("Apply Patch"));
    let tools = manifest["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    let tool = &tools[0];
    assert_eq!(tool["name"].as_str(), Some(TOOL));
    let d = tool["description"].as_str().unwrap();
    assert!(
        d.starts_with(&format!("Choosing among the file tools: use `{TOOL}`")),
        "{d}"
    );
    assert!(d.contains(
        "If another in-place editing tool is offered beside this one, they are equivalent — use whichever you prefer."
    ));
    assert!(d.contains("normally does not require a registered `read_file` call."));
    assert!(
        !d.contains(&format!("`{SIBLING}`")),
        "must not name the sibling dialect"
    );
}
