//! Edits through a real Neovim write exactly the bytes that the keys ask for.

use bcode_vim_edit::{
    VimEditError, VimEditFrame, VimEditMode, VimEditMultiFileEditResult, VimEditMultiFileEntry,
    VimEditMultiFileRequest, VimEditRequest, VimEditResult, VimEditSandbox, VimEditStep,
    run_vim_edit, run_vim_edit_observed, run_vim_multi_file_edit, run_vim_multi_file_edit_observed,
    start_vim_edit_session,
};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::TempDir;

/// Whether `nvim` runs. If not, the report bypasses the capture of test output,
/// so that a skipped test does not look like a passed one.
fn nvim_available() -> bool {
    let available = Command::new("nvim")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        let thread = std::thread::current();
        let test = thread.name().unwrap_or("test");
        let _ = writeln!(std::io::stderr(), "SKIPPED {test}: `nvim` is not available");
    }
    available
}

fn keys(input: &str) -> VimEditStep {
    VimEditStep::Keys {
        input: input.to_owned(),
    }
}

fn insert(text: &str) -> VimEditStep {
    VimEditStep::Insert {
        text: text.to_owned(),
    }
}

fn ex(command: &str) -> VimEditStep {
    VimEditStep::Ex {
        command: command.to_owned(),
    }
}

fn request(path: &Path, steps: &[VimEditStep], mode: VimEditMode) -> VimEditRequest {
    VimEditRequest {
        path: path.to_path_buf(),
        nvim_executable: None,
        steps: steps.to_vec(),
        mode,
        sandbox: VimEditSandbox::Default,
        timeout: Duration::from_secs(20),
    }
}

fn multi_request(
    entries: &[(PathBuf, Vec<VimEditStep>)],
    mode: VimEditMode,
) -> VimEditMultiFileRequest {
    VimEditMultiFileRequest {
        files: entries
            .iter()
            .map(|(path, steps)| VimEditMultiFileEntry {
                path: path.clone(),
                steps: steps.clone(),
            })
            .collect(),
        nvim_executable: None,
        mode,
        sandbox: VimEditSandbox::Default,
        timeout: Duration::from_secs(20),
    }
}

fn file(directory: &TempDir, name: &str, contents: &str) -> PathBuf {
    let path = directory.path().join(name);
    fs::write(&path, contents).expect("write fixture");
    path
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).expect("read edited file")
}

/// Apply steps with and without an observer, check that both agree with a preview,
/// and return the written content.
fn apply(contents: &str, steps: &[VimEditStep]) -> (String, VimEditResult) {
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "file.txt", contents);

    let preview = run_vim_edit(request(&path, steps, VimEditMode::Preview)).expect("preview");
    assert_eq!(read(&path), contents, "a preview must not write");

    let mut frames = Vec::<VimEditFrame>::new();
    let mut observer = |frame| frames.push(frame);
    let observed = run_vim_edit_observed(
        request(&path, steps, VimEditMode::Apply),
        Some(&mut observer),
    )
    .expect("observed apply");
    let observed_text = read(&path);
    assert_eq!(frames.len(), steps.len(), "one frame for each step");
    for (frame, event) in frames.iter().zip(&observed.events) {
        assert_eq!(frame.after_cursor, event.after_cursor);
        assert_eq!(frame.context, event.context);
        assert_eq!(frame.changed, event.changed);
    }

    fs::write(&path, contents).expect("restore fixture");
    let applied = run_vim_edit(request(&path, steps, VimEditMode::Apply)).expect("apply");
    assert_eq!(read(&path), observed_text, "an observer changed the result");
    assert_eq!(applied, observed);
    assert_eq!(applied, preview);
    assert_eq!(applied.changed, observed_text != contents);
    (observed_text, applied)
}

fn assert_applies(cases: &[(&str, &[VimEditStep], &str)]) {
    for (contents, steps, expected) in cases {
        let (text, _) = apply(contents, steps);
        assert_eq!(&text, expected, "{steps:?} on {contents:?}");
    }
}

#[test]
fn key_steps_run_as_a_whole() {
    if !nvim_available() {
        return;
    }
    assert_applies(&[
        ("bar\n", &[keys("ifoo<Esc>")], "foobar\n"),
        ("a\n", &[keys("obee<CR>sea<Esc>")], "a\nbee\nsea\n"),
        ("a foo b\n", &[keys("/foo<CR>x")], "a oo b\n"),
        ("foo a foo b\n", &[keys("$?foo<CR>x")], "foo a oo b\n"),
        ("a\n", &[keys(">>")], "\ta\n"),
        ("\ta\n", &[keys("<<")], "a\n"),
        ("a\nb\n", &[keys(">j")], "\ta\n\tb\n"),
        ("one two\n", &[keys("dw")], "two\n"),
        ("one two\n", &[keys("wciwsix<Esc>")], "one six\n"),
        ("f(a, b)\n", &[keys("fact)c<Esc>")], "f(c)\n"),
        ("a b c d\n", &[keys("2dwx")], " d\n"),
        ("a\nb\nc\n", &[keys("2ddp")], "c\na\nb\n"),
        ("a\n", &[keys("3ix<Esc>")], "xxxa\n"),
        ("abc\n", &[keys("vly$p")], "abcab\n"),
        ("ab\ncd\n", &[keys("<C-v>jI-<Esc>")], "-ab\n-cd\n"),
        ("a\n", &[keys("ix<Esc>u")], "a\n"),
        ("foo\nfoo\n", &[keys(":%s/foo/a/<CR>x")], "a\n\n"),
    ]);
}

/// Apply steps of which the last must fail, check that nothing was written, and
/// return the failure message.
fn apply_failing(contents: &str, steps: &[VimEditStep]) -> String {
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "file.txt", contents);
    let Err(error) = run_vim_edit(request(&path, steps, VimEditMode::Apply)) else {
        panic!("{steps:?} on {contents:?} should fail");
    };
    assert_eq!(read(&path), contents);
    let VimEditError::StepFailed { state, message } = error else {
        panic!("expected a step failure, got {error}");
    };
    assert_eq!(state.step_index, steps.len() - 1, "{steps:?}: {message}");
    message
}

#[test]
fn failed_command_fails_the_step() {
    if !nvim_available() {
        return;
    }
    for input in [
        "fzciwnew<Esc>",
        "dt)iX<Esc>",
        "xfz",
        "xkx",
        "xGjx",
        "x$lx",
        "vfzd",
        "di)x",
        "xf",
        "xr",
        "ix<C-v>",
    ] {
        let message = apply_failing("foo bar\nbaz\n", &[keys(input)]);
        assert!(
            message.contains("failed or was left incomplete"),
            "{input}: {message}"
        );
    }
    let message = apply_failing("foo bar\n", &[keys("/zzz<CR>x")]);
    assert!(message.contains("search pattern"), "{message}");
}

#[test]
fn step_may_end_in_any_mode() {
    if !nvim_available() {
        return;
    }
    assert_applies(&[
        ("  foo\n", &[keys("ob")], "  foo\n  b\n"),
        ("  foo\n", &[keys("o")], "  foo\n\n"),
        ("foo\n", &[keys("3ix")], "xxxfoo\n"),
        ("foo\n", &[keys("Rab")], "abo\n"),
        ("foo\n", &[keys("v"), keys("ld")], "o\n"),
        ("foo\nb\n", &[keys("<C-v>j"), keys("d")], "oo\n\n"),
        ("foo\n", &[keys("V"), keys("d")], ""),
        ("foo\n", &[keys("x<Esc>"), keys("<Esc>x")], "o\n"),
        ("foo\n", &[keys("xi<C-o>")], "oo\n"),
        ("foo\n", &[keys("x/zzz")], "oo\n"),
        ("foo\n", &[keys("x3")], "oo\n"),
    ]);
    for operator in ["d", "c", ">", "y", "g~", "gU", "="] {
        assert_applies(&[("foo\n", &[keys(operator), keys("x")], "oo\n")]);
    }
}

#[test]
fn macros_record_and_repeat() {
    if !nvim_available() {
        return;
    }
    assert_applies(&[
        (
            "a\nb\nc\nd\n",
            &[keys("qqA;<Esc>jq"), keys("@q"), keys("@@")],
            "a;\nb;\nc;\nd\n",
        ),
        (
            "a\nb\nc\nd\n",
            &[keys("qqA;<Esc>jq"), keys("2@q")],
            "a;\nb;\nc;\nd\n",
        ),
        (
            "a\nb\nc\n",
            &[keys("qaA<lt>é–<Up><Esc>q"), keys("qAjq"), keys("@a")],
            "a<é–\nb<é–\nc\n",
        ),
        ("abcd\n", &[keys("qqq"), keys("qqxq"), keys("p@q")], "bcd\n"),
        ("abc\n", &[keys("qqvq"), keys("ld")], "c\n"),
    ]);
    // A count that runs past the last line ends in a failed motion.
    apply_failing("a\nb\nc\n", &[keys("qqA;<Esc>jq"), keys("9@q")]);
}

#[test]
fn recording_that_is_not_its_own_step_is_refused() {
    if !nvim_available() {
        return;
    }
    for input in [
        "qq",
        "qqA;<Esc>jq2@q",
        "qqihello q",
        "qqxqihello q",
        "xqqxq",
        "qqdq",
    ] {
        let message = apply_failing("a\nb\nc\n", &[keys(input)]);
        assert!(message.contains("step of its own"), "{input}: {message}");
    }
}

#[test]
fn session_continues_after_a_failed_recording() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "a.txt", "a\n");
    let mut session =
        start_vim_edit_session(request(&path, &[], VimEditMode::Preview)).expect("start session");
    session.input(keys("qq")).expect_err("unfinished recording");
    session
        .input(keys("qqi<Esc>i q"))
        .expect_err("recording that ends in Insert mode");
    session.input(keys("qqjq")).expect_err("failed motion");
    session.input(keys("u")).expect("undo typed text");
    session.input(keys("qqAb<Esc>q")).expect("record");
    session.input(keys("@q")).expect("repeat");
    assert!(session.finish(true).expect("finish").applied);
    assert_eq!(read(&path), "abb\n");
}

#[test]
fn undo_stops_at_the_loaded_content() {
    if !nvim_available() {
        return;
    }
    // Neovim would drop the Ctrl-Z, so this file is loaded a second time.
    let contents = "a\r\n\u{1a}";
    let (text, result) = apply(contents, &[keys("xu")]);
    assert_eq!(text, contents);
    assert!(!result.changed);
    for input in ["u", "uuG", "xuu"] {
        apply_failing(contents, &[keys(input)]);
    }

    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "file.txt", contents);
    let undo = ex("silent! undo");
    let mut request = request(&path, &[undo.clone(), undo], VimEditMode::Apply);
    request.sandbox = VimEditSandbox::DangerouslyDisabled;
    assert!(!run_vim_edit(request).expect("undo").changed);
    assert_eq!(read(&path), contents);
}

#[test]
fn literal_angle_brackets_and_multibyte_keys_are_typed() {
    if !nvim_available() {
        return;
    }
    assert_applies(&[
        ("\n", &[keys("ia < b<Esc>")], "a < b\n"),
        ("\n", &[keys("ia <lt> b<Esc>")], "a < b\n"),
        ("\n", &[keys("ia<")], "a<\n"),
        ("\n", &[keys("ia<C-")], "a<C-\n"),
        ("\n", &[keys("iVec<u8>é–日🦀<Esc>")], "Vec<u8>é–日🦀\n"),
        ("ab\n", &[keys("ix<End>y<Home>z<Esc>")], "zxaby\n"),
    ]);
}

#[test]
fn line_endings_bom_and_last_line_break_survive() {
    if !nvim_available() {
        return;
    }
    let substitute: &[VimEditStep] = &[ex("%s/foo/bar/")];
    assert_applies(&[
        ("foo\r\nb\r\n", substitute, "bar\r\nb\r\n"),
        ("foo\r\nb", substitute, "bar\r\nb"),
        ("foo\r\nb\nc\r\n", substitute, "bar\r\nb\nc\r\n"),
        ("a\nfoo\r\n", substitute, "a\nbar\r\n"),
        ("foo\rb\r", substitute, "bar\rb\r"),
        ("\u{feff}foo\n", substitute, "\u{feff}bar\n"),
        ("\u{feff}foo\r\nb", substitute, "\u{feff}bar\r\nb"),
        ("foo\r\n\u{1a}", substitute, "bar\r\n\u{1a}"),
        ("foo\0é\n", substitute, "bar\0é\n"),
        ("foo", substitute, "bar"),
        ("a\r\n", &[keys("ob<Esc>")], "a\r\nb\r\n"),
        ("a\r\n", &[insert("b\r\nc\nd")], "ab\r\nc\r\nd\r\n"),
        ("a\n", &[insert("b\nc")], "ab\nc\n"),
        ("a", &[keys("ob<Esc>")], "a\nb"),
        ("", &[keys("ia<Esc>")], "a\n"),
        ("a\nb\n", &[keys("dG")], ""),
        ("\u{feff}a\n", &[keys("dd")], "\u{feff}"),
    ]);
}

#[test]
fn untouched_content_is_not_changed() {
    if !nvim_available() {
        return;
    }
    for contents in [
        "",
        "\n",
        "\r\n",
        "\r",
        "\n\n",
        "\u{feff}",
        "\u{feff}\n",
        "a\r\nb",
        "a\r\nb\r",
        "a\nb\r\n",
        "a\r\n\u{1a}",
        "\u{1a}",
        "é\u{2028}\0\n",
    ] {
        for steps in [&[][..], &[keys("G")], &[keys("ix<Esc>u")]] {
            let (text, result) = apply(contents, steps);
            assert_eq!(text, contents, "{steps:?}");
            assert!(!result.changed, "{steps:?} on {contents:?}");
        }
    }
}

#[test]
fn unchanged_file_is_not_written() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let edited = file(&directory, "edited.txt", "a\r\n");
    let untouched = file(&directory, "untouched.txt", "b\r\n");
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
    fs::File::options()
        .write(true)
        .open(&untouched)
        .and_then(|file| file.set_modified(old))
        .expect("set modification time");

    run_vim_multi_file_edit(&multi_request(
        &[
            (edited.clone(), vec![keys("x")]),
            (untouched.clone(), vec![keys("xu")]),
        ],
        VimEditMode::Apply,
    ))
    .expect("apply");

    assert_eq!(read(&edited), "\r\n");
    let modified = fs::metadata(&untouched).and_then(|metadata| metadata.modified());
    assert_eq!(modified.expect("modification time"), old);
}

/// Run entries as preview, observed apply, and plain apply, which must all agree.
fn apply_entries(
    entries: &[(PathBuf, Vec<VimEditStep>)],
    originals: &[(&Path, &str)],
) -> VimEditMultiFileEditResult {
    let preview =
        run_vim_multi_file_edit(&multi_request(entries, VimEditMode::Preview)).expect("preview");
    for (path, contents) in originals {
        assert_eq!(&read(path), contents, "a preview must not write");
    }
    let mut observer = |_| {};
    let request = multi_request(entries, VimEditMode::Apply);
    let observed =
        run_vim_multi_file_edit_observed(&request, Some(&mut observer)).expect("observed apply");
    let texts = originals.iter().map(|(path, _)| read(path));
    let texts = texts.collect::<Vec<_>>();
    for (path, contents) in originals {
        fs::write(path, contents).expect("restore fixture");
    }
    let applied = run_vim_multi_file_edit(&request).expect("apply");
    for ((path, _), text) in originals.iter().zip(texts) {
        assert_eq!(read(path), text, "an observer changed the result");
    }
    assert_eq!(preview, applied);
    assert_eq!(observed, applied);
    applied
}

#[test]
fn consecutive_entries_for_one_file_build_on_each_other() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "a.txt", "one\r\ntwo\r\n");
    let result = apply_entries(
        &[
            (path.clone(), vec![keys("A 1<Esc>")]),
            (path.clone(), vec![keys("jA 2<Esc>")]),
        ],
        &[(&path, "one\r\ntwo\r\n")],
    );

    assert_eq!(read(&path), "one 1\r\ntwo 2\r\n");
    let [file] = result.files.as_slice() else {
        panic!("expected one file");
    };
    assert_eq!(file.final_context.lines, ["one 1", "two 2"]);
    assert_eq!((file.cursor.line, file.cursor.column), (2, 5));
    assert_eq!(file.events.len(), 2);
    assert!(file.events.iter().all(|event| event.changed));
    assert!(file.diff.contains("+one 1") && file.diff.contains("+two 2"));
}

#[test]
fn returning_to_a_file_keeps_its_edits_and_cursor() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let first = file(&directory, "a.txt", "one\ntwo\n");
    let second = file(&directory, "b.txt", "bee\n");
    let result = apply_entries(
        &[
            (first.clone(), vec![keys("jA 2<Esc>yiw")]),
            (second.clone(), vec![keys("P")]),
            (first.clone(), vec![keys("ix<Esc>")]),
        ],
        &[(&first, "one\ntwo\n"), (&second, "bee\n")],
    );

    assert_eq!(read(&first), "one\ntwo x2\n");
    assert_eq!(read(&second), "2bee\n");
    assert_eq!(result.files[0].final_context.lines, ["one", "two x2"]);
    assert_eq!(result.files[0].cursor.line, 2);
    assert_eq!(result.files[0].cursor.column, 5);
    assert_eq!(result.files[1].final_context.lines, ["2bee"]);
}

#[test]
fn different_spellings_of_a_path_are_one_file() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "a.txt", "a\n");
    fs::create_dir(directory.path().join("sub")).expect("create directory");
    let mut spellings = vec![directory.path().join("sub/../a.txt")];
    #[cfg(unix)]
    {
        let link = directory.path().join("link.txt");
        std::os::unix::fs::symlink(&path, &link).expect("create link");
        spellings.push(link);
    }
    for spelling in spellings {
        fs::write(&path, "a\n").expect("restore fixture");
        let result = apply_entries(
            &[
                (path.clone(), vec![keys("A1<Esc>")]),
                (spelling.clone(), vec![keys("A2<Esc>")]),
            ],
            &[(&path, "a\n")],
        );
        assert_eq!(read(&path), "a12\n", "{spelling:?}");
        assert_eq!(result.files.len(), 1);
        assert_eq!(result.files[0].path, path);
    }
}

#[test]
fn failing_second_entry_writes_nothing() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let first = file(&directory, "a.txt", "a\r\n");
    let second = file(&directory, "b.txt", "b\n");
    for path in [&first, &second] {
        let error = run_vim_multi_file_edit(&multi_request(
            &[
                (first.clone(), vec![keys("x")]),
                (path.clone(), vec![keys("/missing<CR>")]),
            ],
            VimEditMode::Apply,
        ))
        .expect_err("missing pattern");
        let VimEditError::StepFailed { state, .. } = error else {
            panic!("expected a step failure, got {error}");
        };
        assert_eq!(state.step_index, 1);
        assert_eq!(read(&first), "a\r\n");
        assert_eq!(read(&second), "b\n");
    }
}

#[test]
fn keys_that_jump_to_another_file_edit_that_file() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let first = file(&directory, "a.txt", "one\n");
    let second = file(&directory, "b.txt", "two\n");
    let result = apply_entries(
        &[
            (first.clone(), vec![]),
            (second.clone(), vec![keys("<C-^>x")]),
        ],
        &[(&first, "one\n"), (&second, "two\n")],
    );
    assert_eq!(read(&first), "ne\n");
    assert_eq!(read(&second), "two\n");
    assert_eq!(result.files[1].final_context.lines, ["two"]);
}

#[test]
fn interactive_session_keeps_line_endings() {
    if !nvim_available() {
        return;
    }
    let directory = TempDir::new().expect("temp directory");
    let path = file(&directory, "a.txt", "\u{feff}a\r\nb\r\n");
    let mut session =
        start_vim_edit_session(request(&path, &[], VimEditMode::Preview)).expect("start session");
    assert!(!session.snapshot().expect("snapshot").changed);
    let input = session.input(keys("ix<Esc>")).expect("input");
    assert!(input.event.changed);
    let finish = session.finish(true).expect("finish");
    assert!(finish.applied);
    assert_eq!(finish.final_context.lines, ["xa", "b"]);
    assert_eq!(read(&path), "\u{feff}xa\r\nb\r\n");
}
