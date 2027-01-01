use super::*;
use serde_json::{Value, json};

struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        Self(crate::tests::temp_dir(&format!("text-search-{name}")))
    }

    fn file(&self, path: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        path
    }

    /// A request for this directory, or for `path` in it.
    fn request(&self, mut arguments: Value) -> GrepRequest {
        let path = arguments["path"]
            .as_str()
            .map_or_else(|| self.0.clone(), |path| self.0.join(path));
        arguments["path"] = json!(path);
        serde_json::from_value(arguments).unwrap()
    }

    /// Search, and give paths relative to this directory.
    fn search(&self, arguments: &Value) -> Result<Value, String> {
        run(&self.request(arguments.clone())).map(|response| self.value(&response))
    }

    fn value(&self, response: &GrepResponse) -> Value {
        let mut value = serde_json::to_value(response).unwrap();
        self.relative(&mut value);
        value
    }

    /// The cursor behind a line of a file, or behind the file, for this search.
    fn cursor(&self, arguments: &Value, path: &str, line: Option<u64>) -> Value {
        let position = Position {
            path: path.into(),
            line,
        };
        json!(position.encode(&self.request(arguments.clone())))
    }

    fn relative(&self, value: &mut Value) {
        match value {
            Value::String(text) => {
                if let Ok(path) = Path::new(text.as_str()).strip_prefix(&self.0) {
                    *text = path
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/");
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|value| self.relative(value)),
            Value::Object(values) => values.values_mut().for_each(|value| self.relative(value)),
            _ => {}
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Search with a host that answers at once.
fn search_text(
    request: &GrepRequest,
    readable: impl Fn(&[PathBuf]) -> Result<Vec<bool>, Error> + Sync,
    cancellation: &ServiceCancellation,
) -> Result<GrepResponse, Error> {
    let readable = crate::tests::Answers(readable);
    crate::tests::settled(super::search_text(request, &readable, cancellation, None))
}

/// Every file may be read.
// The signature is that of `Readable`.
#[allow(clippy::unnecessary_wraps)]
fn all(paths: &[PathBuf]) -> Result<Vec<bool>, Error> {
    Ok(vec![true; paths.len()])
}

fn run(request: &GrepRequest) -> Result<GrepResponse, String> {
    search_text(request, all, &ServiceCancellation::default()).map_err(|error| error.to_string())
}

/// The results as `path:line`, `path`, or `path=count`.
fn found(response: &Value) -> Vec<String> {
    let text = |value: &Value| value.as_str().unwrap().to_owned();
    let list = |key: &str| response[key].as_array().into_iter().flatten();
    let matches =
        list("matches").map(|found| format!("{}:{}", text(&found["path"]), found["line_number"]));
    let counts = list("counts").map(|file| format!("{}={}", text(&file["path"]), file["count"]));
    matches
        .chain(list("files").map(text))
        .chain(counts)
        .collect()
}

/// A repository with every kind of entry that a search treats in its own way.
fn repository(name: &str) -> Root {
    let root = Root::new(name);
    std::fs::create_dir_all(root.0.join(".git")).unwrap();
    root.file(".git/config", "needle in git\n");
    root.file(".gitignore", "target/\n*.log\n!kept.log\n");
    root.file(".ignore", "ignored-by-dotignore.txt\n");
    root.file(".rgignore", "ignored-by-rgignore.txt\n");
    root.file(".hidden/file.rs", "needle\n");
    root.file("a-b/z.rs", "needle\n");
    root.file(
        "a/b.rs",
        "fn needle() {}\nlet Needle = 1;\nlet needles = 2;\n",
    );
    root.file("a/b/c.md", "# Needle\n");
    root.file("a.rs", "no match\n");
    root.file("binary.bin", b"needle\n\0needle\n");
    root.file("build.log", "needle\n");
    root.file("crlf.txt", "first needle\r\nsecond\r\n");
    root.file("ignored-by-dotignore.txt", "needle\n");
    root.file("ignored-by-rgignore.txt", "needle\n");
    root.file("kept.log", "needle\n");
    root.file("latin1.txt", b"caf\xe9 needle\n");
    root.file("no-newline.py", "x = 'NEEDLE'");
    root.file("target/out.rs", "needle\n");
    root.file("utf16.txt", {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend("needle\n".encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    });
    root.file("utf8-bom.txt", "\u{feff}needle\n");
    root.file("weird -name.txt", "-2.5 (needle) ÄÖ\n");
    root
}

#[test]
// One table of cases.
#[allow(clippy::too_many_lines)]
fn a_search_finds_what_its_arguments_ask_for() {
    const LITERAL: [&str; 9] = [
        "a/b.rs:1",
        "a/b.rs:3",
        "a-b/z.rs:1",
        "crlf.txt:1",
        "kept.log:1",
        "latin1.txt:1",
        "utf16.txt:1",
        "utf8-bom.txt:1",
        "weird -name.txt:1",
    ];
    let root = repository("table");
    let cases: &[(Value, &[&str])] = &[
        (json!({"pattern": "needle"}), &LITERAL),
        (json!({"pattern": "n.edle"}), &[]),
        (json!({"pattern": "(needle)"}), &["weird -name.txt:1"]),
        (json!({"pattern": "-2.5"}), &["weird -name.txt:1"]),
        (
            json!({"pattern": "äö", "ignore_case": true}),
            &["weird -name.txt:1"],
        ),
        (json!({"pattern": "äö"}), &[]),
        // Case.
        (
            json!({"pattern": "needle", "ignore_case": true, "mode": "files"}),
            &[
                "a/b/c.md",
                "a/b.rs",
                "a-b/z.rs",
                "crlf.txt",
                "kept.log",
                "latin1.txt",
                "no-newline.py",
                "utf16.txt",
                "utf8-bom.txt",
                "weird -name.txt",
            ],
        ),
        (
            json!({"pattern": "needle", "smart_case": true, "glob": "*.{md,py}"}),
            &["a/b/c.md:1", "no-newline.py:1"],
        ),
        (
            json!({"pattern": "Needle", "smart_case": true}),
            &["a/b/c.md:1", "a/b.rs:2"],
        ),
        (
            json!({"pattern": r"\W\p{Lu}*needle", "regex": true, "smart_case": true, "glob": "*.md"}),
            &["a/b/c.md:1"],
        ),
        (
            json!({"pattern": r"[^A]", "regex": true, "ignore_case": true, "path": "a.rs"}),
            &["a.rs:1"],
        ),
        // Regular expressions.
        (
            json!({"pattern": r"fn\s+\w+\(", "regex": true}),
            &["a/b.rs:1"],
        ),
        (
            json!({"pattern": r"^needle$", "regex": true}),
            &["a-b/z.rs:1", "kept.log:1", "utf16.txt:1", "utf8-bom.txt:1"],
        ),
        (
            json!({"pattern": r"needle$", "regex": true, "glob": "crlf.txt"}),
            &["crlf.txt:1"],
        ),
        (
            json!({"pattern": r"needle\r$", "regex": true}),
            &["crlf.txt:1"],
        ),
        (
            json!({"pattern": r"match|second", "regex": true}),
            &["a.rs:1", "crlf.txt:2"],
        ),
        // Whole words.
        (
            json!({"pattern": "needle", "whole_word": true, "path": "a"}),
            &["a/b.rs:1"],
        ),
        (
            json!({"pattern": "Needle|needles", "regex": true, "whole_word": true, "mode": "count"}),
            &["a/b/c.md=1", "a/b.rs=2"],
        ),
        (
            json!({"pattern": "(needle)", "whole_word": true}),
            &["weird -name.txt:1"],
        ),
        // Modes.
        (
            json!({"pattern": "needle", "mode": "count", "types": ["rust"]}),
            // As in `rg`, a file type includes hidden files, but not hidden directories.
            &["a/b.rs=2", "a-b/z.rs=1"],
        ),
        // Filters.
        (
            json!({"pattern": "needle", "types": ["rust", "md"]}),
            &["a/b.rs:1", "a/b.rs:3", "a-b/z.rs:1"],
        ),
        (
            json!({"pattern": "needle", "glob": "a/*.rs"}),
            &["a/b.rs:1", "a/b.rs:3"],
        ),
        (
            json!({"pattern": "needle", "glob": "**/z.rs"}),
            &["a-b/z.rs:1"],
        ),
        (
            json!({"pattern": "needle", "glob": "*.log"}),
            &["build.log:1", "kept.log:1"],
        ),
        (
            json!({"pattern": "needle", "glob": "!*.txt"}),
            &["a/b.rs:1", "a/b.rs:3", "a-b/z.rs:1", "kept.log:1"],
        ),
        (
            json!({"pattern": "needle", "exclude": ["*.txt", "a", "*.log"]}),
            &["a-b/z.rs:1"],
        ),
        (
            json!({"pattern": "needle", "glob": "*.rs", "exclude": ["a-b"]}),
            &["a/b.rs:1", "a/b.rs:3"],
        ),
        // What is left out.
        (
            json!({"pattern": "needle", "include_hidden": true, "mode": "files", "types": ["rust"]}),
            &[".hidden/file.rs", "a/b.rs", "a-b/z.rs"],
        ),
        (
            json!({"pattern": "needle", "include_ignored": true, "mode": "files", "exclude": ["a*", "*.txt"]}),
            &["build.log", "kept.log", "target/out.rs"],
        ),
        (
            json!({"pattern": "needle in git", "include_ignored": true, "include_hidden": true}),
            &[".git/config:1"],
        ),
        (
            json!({"pattern": "needle in git", "include_hidden": true}),
            &[],
        ),
        // A search path is searched whatever it is.
        (
            json!({"pattern": "needle", "path": "target"}),
            &["target/out.rs:1"],
        ),
        (
            json!({"pattern": "needle", "path": "build.log", "glob": "*.rs"}),
            &["build.log:1"],
        ),
        (
            json!({"pattern": "needle", "path": ".hidden/file.rs"}),
            &[".hidden/file.rs:1"],
        ),
        (json!({"pattern": "needle", "path": "binary.bin"}), &[]),
        // Multiple patterns.
        (
            json!({"patterns": ["(needle)", "-2.5"]}),
            // A line matching both patterns is reported once.
            &["weird -name.txt:1"],
        ),
        (
            json!({"patterns": ["(needle)", "no match"]}),
            &["a.rs:1", "weird -name.txt:1"],
        ),
        (
            json!({"patterns": ["^fn\\s+\\w+", "second$"], "regex": true}),
            &["a/b.rs:1", "crlf.txt:2"],
        ),
        (
            json!({"patterns": [r"needle\z", "second$"], "regex": true, "path": "crlf.txt"}),
            &["crlf.txt:1", "crlf.txt:2"],
        ),
        (
            json!({"patterns": [r"needle\z", "second$"], "regex": true, "mode": "count", "path": "crlf.txt"}),
            &["crlf.txt=2"],
        ),
        (
            json!({"patterns": [r"needle\r$", r"second\r\z"], "regex": true, "path": "crlf.txt"}),
            &["crlf.txt:1", "crlf.txt:2"],
        ),
        (
            json!({"patterns": [r"needle\r$", r"second\r\z"], "regex": true, "mode": "count", "path": "crlf.txt"}),
            &["crlf.txt=2"],
        ),
        (
            json!({"patterns": ["fn", "needles"], "whole_word": true, "mode": "count", "path": "a"}),
            &["a/b.rs=2"],
        ),
        (
            json!({"patterns": ["needle", "second"], "smart_case": true, "include": ["a/b/c.md", "crlf.txt"]}),
            &["a/b/c.md:1", "crlf.txt:1", "crlf.txt:2"],
        ),
        (
            json!({"patterns": ["needle", "Second"], "smart_case": true, "include": ["a/b/c.md", "crlf.txt"]}),
            // One uppercase pattern makes smart_case case-sensitive for all patterns.
            &["crlf.txt:1"],
        ),
        (
            json!({"patterns": ["needle", "second"], "mode": "files", "include": ["a/*.rs", "crlf.txt"]}),
            &["a/b.rs", "crlf.txt"],
        ),
        // Multiple include globs.
        (
            json!({"pattern": "needle", "include": ["a/*.rs", "crlf.txt"]}),
            &["a/b.rs:1", "a/b.rs:3", "crlf.txt:1"],
        ),
        (
            json!({"pattern": "needle", "include": ["*.rs", "*.log"], "exclude": ["a-b", "build.log"]}),
            &["a/b.rs:1", "a/b.rs:3", "kept.log:1"],
        ),
        (
            json!({"patterns": ["needle", "target/"], "include": ["build.log", ".gitignore"]}),
            // Include globs select ignored and hidden files just like `glob`.
            &[".gitignore:1", "build.log:1"],
        ),
        // An empty pattern matches every line.
        (
            json!({"pattern": "", "path": "a"}),
            &["a/b/c.md:1", "a/b.rs:1", "a/b.rs:2", "a/b.rs:3"],
        ),
    ];
    for (arguments, expected) in cases {
        let response = root.search(arguments).unwrap();
        let mut expected = expected.iter().map(ToString::to_string).collect::<Vec<_>>();
        // The order of paths is by component: `a/…` before `a-b/…`.
        expected.sort_by_key(|entry| {
            let end = entry.rfind([':', '=']).unwrap_or(entry.len());
            (PathBuf::from(&entry[..end]), entry[end..].to_owned())
        });
        assert_eq!(found(&response), expected, "{arguments}");
        assert_eq!(response["partial"], false, "{arguments}");
        assert_eq!(response.get("next"), None, "{arguments}");
    }
}

#[test]
fn a_result_tells_what_was_not_searched() {
    let root = repository("skipped");
    let large = std::fs::File::create(root.0.join("large.txt")).unwrap();
    large.set_len(files::MAX_FILE_BYTES + 1).unwrap();
    let mut expected = json!({
        "binary": 1, "too_large": 1,
        // target/, build.log and the two named by the other ignore files.
        "ignored": 4,
        // .git/, .hidden/ and the three ignore files.
        "hidden": 5,
    });
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.0.join("a"), root.0.join("link")).unwrap();
        expected["symlinks"] = json!(1);
    }
    for mode in ["matches", "files", "count"] {
        let response = root
            .search(&json!({"pattern": "needle", "mode": mode}))
            .unwrap();
        assert_eq!(response["skipped"], expected, "{mode}");
        assert_eq!(response["partial"], true, "{mode}");
        let message = response["message"].as_str().unwrap();
        for name in ["binary.bin", "large.txt", "build.log", ".git/"] {
            assert!(message.contains(name), "{message}");
        }
    }
    // Named by the search path, a large file is read.
    let response = root
        .search(&json!({"pattern": "needle", "path": "large.txt"}))
        .unwrap();
    assert_eq!(response["skipped"], json!({"binary": 1}));
    // A search that leaves out nothing says so too.
    let response = root.search(&json!({"pattern": "x", "path": "a"})).unwrap();
    assert_eq!(response["skipped"], json!({}));
    assert_eq!(response["message"], Value::Null);
}

#[test]
#[cfg(unix)]
fn unreadable_places_make_a_result_partial() {
    use std::os::unix::fs::PermissionsExt;
    let root = Root::new("unreadable");
    let close = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    root.file("a.txt", "needle\n");
    root.file("z.txt", "needle\n");
    let file = root.file("closed.txt", "needle\n");
    root.file("directory/b.txt", "needle\n");
    let directory = root.0.join("directory");
    close(&file, 0o000);
    close(&directory, 0o000);
    if std::fs::File::open(&file).is_ok() {
        return; // The superuser can read everything.
    }
    let request = root.request(json!({"pattern": "needle"}));
    let response = run(&request).unwrap();
    assert_eq!(response.matches.unwrap().len(), 2);
    assert_eq!(response.skipped, BTreeMap::from([("unreadable", 2)]));
    assert!(response.partial);
    assert_eq!(response.next, None);
    assert!(response.message.unwrap().contains("closed.txt"));
    close(&directory, 0o700);
}

#[test]
fn context_lines_are_given_once() {
    let root = Root::new("context");
    let lines = "1\n2 x\n3\n4\n5 x\n6\n7\n8\n9\n10 x\n11 x\n12\n";
    root.file("lines.txt", lines);
    root.file("other.txt", "0\nx\n");
    let shape = |arguments: Value| {
        root.search(&arguments).unwrap()["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|found| {
                let side = |name| {
                    let lines = found.get(name).and_then(Value::as_array);
                    lines.map_or_else(String::new, |lines| {
                        let lines = lines.iter().map(|line| line.as_str().unwrap());
                        lines.collect::<Vec<_>>().join(",")
                    })
                };
                format!(
                    "{}[{}]{}",
                    side("before"),
                    found["line_number"],
                    side("after")
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shape(json!({"pattern": "x", "context": 2})),
        ["1[2]3,4", "[5]6,7", "8,9[10]", "[11]12", "0[2]"]
    );
    assert_eq!(
        shape(json!({"pattern": "x", "context": 1, "after_context": 0, "path": "lines.txt"})),
        ["1[2]", "4[5]", "9[10]", "[11]"]
    );
    assert_eq!(
        shape(
            json!({"pattern": "x", "before_context": 2, "after_context": 1, "path": "lines.txt"})
        ),
        ["1[2]3", "4[5]6", "8,9[10]", "[11]12"]
    );
    // Behind a cursor, the lines before a match include those already shown.
    let mut arguments = json!({"pattern": "x", "context": 1, "path": "lines.txt"});
    arguments["cursor"] = root.cursor(&arguments, "lines.txt", Some(10));
    assert_eq!(shape(arguments), ["10 x[11]12"]);
}

/// Follow `next` to the end and join the results.
fn pages(root: &Root, arguments: &Value) -> (Vec<String>, usize) {
    let mut arguments = arguments.clone();
    let mut all = Vec::new();
    for page in 1.. {
        let response = root.search(&arguments).unwrap();
        let results = found(&response);
        assert_eq!(response["partial"], response.get("next").is_some());
        if let Some(limit) = arguments["max_matches"].as_u64() {
            assert!(results.len() <= usize::try_from(limit).unwrap());
        }
        all.extend(results);
        match response.get("next") {
            Some(next) => arguments["cursor"] = next.clone(),
            None => return (all, page),
        }
        assert!(page < 100, "the cursor does not advance: {arguments}");
    }
    unreachable!()
}

#[test]
fn pages_join_to_the_complete_result() {
    let root = repository("pages");
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let name = std::ffi::OsStr::from_bytes(b"50%\xff:\n.txt");
        std::fs::write(root.0.join(name), "needle\nneedle\n").unwrap();
    }
    for mode in ["matches", "files", "count"] {
        let arguments = json!({"pattern": "needle", "ignore_case": true, "mode": mode});
        let (all, page_count) = pages(&root, &arguments);
        assert_eq!(page_count, 1);
        for limit in 1..=all.len() {
            let mut limited = arguments.clone();
            limited["max_matches"] = json!(limit);
            // A limit that is just enough does not make a result partial.
            assert_eq!(
                pages(&root, &limited),
                (all.clone(), all.len().div_ceil(limit)),
                "{limited}"
            );
        }
        let mut limited = arguments;
        limited["max_bytes"] = json!(1);
        assert_eq!(pages(&root, &limited), (all.clone(), all.len()));
        limited["max_bytes"] = json!(400);
        let (joined, page_count) = pages(&root, &limited);
        assert_eq!(joined, all);
        assert!((2..all.len()).contains(&page_count), "{mode}: {page_count}");
    }
}

#[test]
fn a_default_result_fits_into_the_context_of_the_model() {
    let root = Root::new("bytes");
    let line = format!("needle {}\n", "\"quoted\" ".repeat(20));
    for file in 0..20 {
        root.file(&format!("file-{file}.txt"), line.repeat(200));
    }
    let request = root.request(json!({"pattern": "needle", "context": 3, "max_matches": 1000}));
    let response = run(&request).unwrap();
    assert!(response.partial && response.next.is_some());
    assert!(response.message.as_ref().unwrap().contains("12000 bytes"));
    let len = serde_json::to_string(&response).unwrap().len();
    assert!((10_000..16_000).contains(&len), "{len}");
}

#[test]
fn a_match_with_much_context_stays_within_the_limit_and_says_so() {
    let root = Root::new("context-bytes");
    let line = |number: usize| format!("{number:03} {}\n", "x".repeat(990));
    let lines = (1..=101).map(|number| match number {
        51 => "needle\n".to_owned(),
        number => line(number),
    });
    root.file("long.txt", lines.collect::<String>());
    root.file("z.txt", "needle\n");
    for (max_bytes, max_line_bytes) in [
        (None, None),
        (Some(5_000), None),
        (Some(5_000), Some(MAX_MAX_BYTES)),
        // Lines that are longer than all results together.
        (Some(500), Some(MAX_MAX_BYTES)),
    ] {
        let mut arguments = json!({"pattern": "needle", "context": 50});
        arguments["max_bytes"] = json!(max_bytes);
        arguments["max_line_bytes"] = json!(max_line_bytes);
        let response = root.search(&arguments).unwrap();
        let limit = max_bytes.unwrap_or(DEFAULT_MAX_BYTES);
        let first = &response["matches"][0];
        assert!(json_len(first) <= limit, "{arguments}");
        assert_eq!(first["line"], "needle");
        assert_eq!(first["context_cut"], true, "{arguments}");
        assert!(
            response["message"]
                .as_str()
                .unwrap()
                .contains("`context_cut`"),
            "{response}"
        );
        if limit > 1_000 {
            // The nearest lines are kept, on both sides.
            let side = |name: &str| first[name].as_array().unwrap().clone();
            let (before, after) = (side("before"), side("after"));
            assert!(before.len().abs_diff(after.len()) <= 1);
            let last = before.last().unwrap().as_str().unwrap();
            assert!(last.starts_with("050") && after[0].as_str().unwrap().starts_with("052"));
        }
    }
    // Enough room for all of it.
    let response = root
        .search(&json!({"pattern": "needle", "context": 50, "max_bytes": 200_000}))
        .unwrap();
    assert_eq!(
        response["matches"][0]["before"].as_array().unwrap().len(),
        50
    );
    assert_eq!(
        response["matches"][0]["after"].as_array().unwrap().len(),
        50
    );
    assert_eq!(response["matches"][0].get("context_cut"), None);
    assert_eq!(response["message"], Value::Null);
}

#[test]
fn a_matching_line_that_grows_when_quoted_stays_within_the_limit() {
    let root = Root::new("quoted");
    root.file("a.txt", format!("needle{}\n", "\u{1}".repeat(50_000)));
    let response = root
        .search(&json!({"pattern": "needle", "max_line_bytes": 40_000}))
        .unwrap();
    let found = &response["matches"][0];
    assert!(json_len(&found["line"]) <= DEFAULT_MAX_BYTES);
    assert!(found["line"].as_str().unwrap().starts_with("needle"));
    assert_eq!(found["excerpt"]["line_bytes"], 50_006);
}

#[test]
fn long_lines_are_cut_around_the_match() {
    let root = Root::new("long");
    let line = format!("{}needle{}", "ä".repeat(3_000), "ö".repeat(3_000));
    root.file("long.txt", format!("{line}\nneedle\n{line}\n"));
    let response = root
        .search(&json!({"pattern": "needle", "max_line_bytes": 100, "context": 1}))
        .unwrap();
    let first = &response["matches"][0];
    let shown = first["line"].as_str().unwrap();
    assert!(shown.contains("needle") && shown.len() <= 100, "{shown}");
    let offset = usize::try_from(first["excerpt"]["line_offset_bytes"].as_u64().unwrap()).unwrap();
    assert!(line[offset..].starts_with(shown));
    assert_eq!(first["excerpt"]["line_bytes"], line.len());
    assert_eq!(first.get("invalid_utf8"), None);
    // Context that is cut says so in its text.
    let middle = &response["matches"][1];
    assert_eq!(middle.get("excerpt"), None);
    let latin1 = Root::new("latin1");
    latin1.file("latin1.txt", b"\xe9 needle\n");
    let response = latin1.search(&json!({"pattern": "needle"})).unwrap();
    assert_eq!(response["matches"][0]["line"], "\u{fffd} needle");
    assert_eq!(response["matches"][0]["invalid_utf8"], true);
}

#[test]
fn a_line_beyond_the_memory_limit_is_too_large() {
    let root = Root::new("huge-line");
    let mut text = vec![b'x'; lines::MAX_SEARCHED_LINE_BYTES + 1];
    text.extend(b"needle\n");
    root.file("a.json", text);
    root.file("b.txt", "needle\n");
    let response = root.search(&json!({"pattern": "needle"})).unwrap();
    assert_eq!(found(&response), ["b.txt:1"]);
    assert_eq!(response["skipped"], json!({"too_large": 1}));
    assert_eq!(response["partial"], true);
}

#[test]
fn mistakes_are_explained() {
    let root = Root::new("mistakes");
    root.file("a.txt", "a\n");
    for (arguments, expected) in [
        (json!({"pattern": "fn (", "regex": true}), "unclosed group"),
        (
            json!({"pattern": "fn (", "regex": true}),
            "leave out `regex`",
        ),
        (json!({"pattern": "a(?=b)", "regex": true}), "look-around"),
        (
            json!({"pattern": "(a)\\1", "regex": true}),
            "backreferences",
        ),
        (json!({"pattern": "a\nb"}), "within one line"),
        (
            json!({"pattern": "a\\nb", "regex": true}),
            "within one line",
        ),
        (json!({"pattern": "a", "glob": "{a"}), "invalid grep glob"),
        (
            json!({"pattern": "a", "exclude": ["!a"]}),
            "leave out the `!`",
        ),
        (
            json!({"pattern": "a", "types": ["rustt"]}),
            "unrecognized file type: rustt",
        ),
        (
            json!({"pattern": "a", "cursor": "a.txt"}),
            "`next` of an earlier result",
        ),
        (json!({"pattern": "a", "path": "missing"}), "missing"),
        (json!({"pattern": "a", "context": 51}), "at most 50 lines"),
        (
            json!({"pattern": "a", "before_context": 1_000}),
            "at most 50 lines",
        ),
        (
            json!({}),
            "provide `pattern` or a non-empty `patterns` list",
        ),
        (
            json!({"patterns": []}),
            "provide `pattern` or a non-empty `patterns` list",
        ),
        (json!({"pattern": "a", "patterns": ["b"]}), "not both"),
        (
            json!({"patterns": ["good", "bad("], "regex": true}),
            "\"bad(\"",
        ),
        (
            // Malformed patterns must not combine across `build_many`'s alternation separator into a valid regex.
            json!({"patterns": ["[a", "b]"], "regex": true}),
            "\"[a\"",
        ),
        (
            json!({"patterns": ["needle$", r"second\r$"], "regex": true}),
            "cannot mix regex patterns",
        ),
        (
            json!({"patterns": [r"needle\z", r"second\r$"], "regex": true, "mode": "count"}),
            "cannot mix regex patterns",
        ),
        (
            json!({"pattern": "a", "include": ["!*.rs"]}),
            "use `exclude`",
        ),
        (
            json!({"pattern": "a", "max_matches_per_file": 0}),
            "at least 1",
        ),
        (
            json!({"pattern": "a", "mode": "files", "max_matches_per_file": 2}),
            "mode `matches`",
        ),
        (
            json!({"pattern": "a", "mode": "count", "max_matches_per_file": 2}),
            "mode `matches`",
        ),
    ] {
        let error = root.search(&arguments).unwrap_err();
        assert!(error.contains(expected), "{arguments}: {error}");
    }
}

#[test]
fn a_cursor_of_another_search_is_refused() {
    let root = repository("cursor");
    let first = json!({"pattern": "needle", "types": ["rust"], "max_matches": 1});
    let next = root.search(&first).unwrap()["next"].clone();
    let with = |name: &str, value: Value| {
        let mut arguments = first.clone();
        arguments["cursor"] = next.clone();
        arguments[name] = value;
        root.search(&arguments)
    };
    for (name, value) in [
        ("path", json!("a")),
        ("pattern", json!("Needle")),
        ("regex", json!(true)),
        ("ignore_case", json!(true)),
        ("smart_case", json!(true)),
        ("whole_word", json!(true)),
        ("mode", json!("count")),
        ("types", json!(["md"])),
        ("glob", json!("*.rs")),
        ("include", json!(["*.rs"])),
        ("exclude", json!(["a"])),
        ("include_hidden", json!(true)),
        ("include_ignored", json!(true)),
        ("max_matches_per_file", json!(1)),
    ] {
        let error = with(name, value).unwrap_err();
        assert!(
            error.contains("belongs to another search"),
            "{name}: {error}"
        );
    }
    // The amount of results is no part of the question.
    for (name, value) in [
        ("max_matches", json!(5)),
        ("max_bytes", json!(5_000)),
        ("context", json!(2)),
        ("timeout_ms", json!(20_000)),
    ] {
        assert_eq!(found(&with(name, value).unwrap())[0], "a/b.rs:3", "{name}");
    }
}

#[test]
fn a_search_without_any_time_does_not_offer_to_go_on() {
    let root = repository("stop");
    let cancelled = ServiceCancellation::default();
    cancelled.cancel();
    let running = ServiceCancellation::default();
    for cursor in [None, Some("a")] {
        for (cancellation, timeout, message) in [
            (&cancelled, None, "grep was cancelled"),
            (&running, Some(0), "grep timed out after 0ms"),
        ] {
            let mut arguments = json!({"pattern": "needle"});
            if let Some(path) = cursor {
                arguments["cursor"] = root.cursor(&arguments, path, None);
            }
            let mut request = root.request(arguments);
            request.timeout_ms = timeout;
            let response = search_text(&request, all, cancellation).unwrap();
            assert!(response.timed_out && response.partial);
            let said = response.message.unwrap();
            assert!(said.contains(message), "{said}");
            assert_eq!(said.contains("longer `timeout_ms`"), timeout.is_some());
            assert_eq!(response.next, None);
        }
    }
}

#[test]
fn a_search_that_runs_out_of_time_keeps_its_results_and_goes_on_behind_them() {
    let root = Root::new("time");
    for file in 0..FIRST_BATCH_FILES * 3 {
        root.file(&format!("{file:03}.txt"), "needle\n");
    }
    let mut request = root.request(json!({"pattern": "needle", "mode": "files"}));
    request.timeout_ms = Some(2_000);
    // The time ends while the second batch is asked about.
    let batches = AtomicUsize::new(0);
    let slow = |paths: &[PathBuf]| {
        if batches.fetch_add(1, Ordering::Relaxed) == 1 {
            std::thread::sleep(Duration::from_millis(2_000));
        }
        all(paths)
    };
    let response = search_text(&request, slow, &ServiceCancellation::default()).unwrap();
    assert!(response.timed_out && response.partial);
    let mut files = response.files.unwrap();
    assert_eq!(files.len(), FIRST_BATCH_FILES);
    request.cursor = response.next;
    request.timeout_ms = None;
    let rest = run(&request).unwrap();
    assert!(!rest.partial);
    files.extend(rest.files.unwrap());
    assert_eq!(files.len(), FIRST_BATCH_FILES * 3);
    files.dedup();
    assert_eq!(files.len(), FIRST_BATCH_FILES * 3);
}

#[test]
fn collecting_files_ends_in_time_to_search_them_and_leaves_a_place_to_go_on() {
    let root = Root::new("walk");
    for file in 0..5 {
        root.file(&format!("{file}.md"), "needle\n");
    }
    root.file("5.txt", "needle\n");
    let arguments = json!({"pattern": "needle", "glob": "*.txt"});
    let request = root.request(arguments.clone());
    let cancellation = ServiceCancellation::default();
    let stop = |timeout| Stop {
        started: Instant::now(),
        timeout,
        cancellation: &cancellation,
    };
    // Half of the time is left for the search.
    assert!(stop(Duration::from_millis(100)).for_batch().timeout <= Duration::from_millis(50));
    assert_eq!(
        stop(Duration::from_mins(1)).for_batch().timeout,
        MAX_BATCH_TIME
    );
    // A batch that ends early is not the last one.
    let mut files = Files::new(&request, None).unwrap();
    let batch = files.next_batch(10, &stop(Duration::ZERO));
    assert!(batch.files.is_empty() && !batch.last);
    let batch = files.next_batch(10, &stop(Duration::from_mins(1)));
    assert!(batch.files.len() == 1 && batch.last);
    // The place in the walk is a cursor, although no file there was searched.
    let mut arguments = arguments;
    arguments["cursor"] = root.cursor(&arguments, "4.md", None);
    let response = root.search(&arguments).unwrap();
    assert_eq!(found(&response), ["5.txt:1"]);
    // Passing what lies before the cursor is no progress, and never leads back.
    let start = Position {
        path: "3.md".into(),
        line: None,
    };
    let mut report = Report::new(&request, Some(start));
    for (path, walked) in [("0.md", None), ("3.md", None), ("4.md", Some("4.md"))] {
        report.walked_up_to(Some(Path::new(path)));
        assert_eq!(report.walked.as_deref(), walked.map(Path::new));
    }
    // That a cursor names the directory the walk was in does not lose what is below it.
    let root = repository("walk-directory");
    let mut arguments = json!({"pattern": "needle"});
    arguments["cursor"] = root.cursor(&arguments, "a", None);
    assert_eq!(found(&root.search(&arguments).unwrap())[0], "a/b.rs:1");
}

/// A cancellation in the middle of a search, here while the rules are asked, ends it.
#[test]
fn cancellation_ends_a_running_search() {
    let root = repository("cancel");
    let cancellation = ServiceCancellation::default();
    for fails in [false, true] {
        let request = root.request(json!({"pattern": "needle"}));
        let cancelling = |paths: &[PathBuf]| {
            cancellation.cancel();
            if fails {
                Err(Error::other("cancelled"))
            } else {
                all(paths)
            }
        };
        let response = search_text(&request, cancelling, &cancellation).unwrap();
        assert!(response.partial && response.matches.unwrap().is_empty());
        assert!(response.message.unwrap().contains("grep was cancelled"));
    }
}

#[test]
fn files_that_may_not_be_read_are_counted_and_never_named() {
    let root = repository("denied");
    root.file("secret/a.txt", "needle\n");
    root.file("secret/b.bin", b"needle\0");
    root.file("secret/.hidden", "needle\n");
    root.file("secret/x.log", "needle\n");
    root.file("zz.txt", "needle\n");
    let large = std::fs::File::create(root.0.join("secret/large.txt")).unwrap();
    large.set_len(files::MAX_FILE_BYTES + 1).unwrap();
    let readable = |paths: &[PathBuf]| {
        let secret = root.0.join("secret");
        Ok(paths
            .iter()
            .map(|path| path == &secret || !path.starts_with(&secret))
            .collect())
    };
    let cancellation = ServiceCancellation::default();
    let search = |arguments: &Value| {
        let request = root.request(arguments.clone());
        root.value(&search_text(&request, readable, &cancellation).unwrap())
    };
    for mode in ["matches", "files", "count"] {
        for path in ["", "secret"] {
            let response = search(&json!({"pattern": "needle", "mode": mode, "path": path}));
            assert_eq!(response["skipped"]["denied"], 3, "{response}");
            assert_eq!(response["partial"], true);
            assert_eq!(found(&response).is_empty(), path == "secret");
            // Not among the hidden and ignored entries either.
            let text = response.to_string();
            for name in ["a.txt", "b.bin", ".hidden\"", "x.log", "large.txt"] {
                assert!(!text.contains(&format!("secret/{name}")), "{text}");
            }
            assert!(text.contains("3 that the permission rules do not let this call read"));
        }
    }
    // Nor is a cursor ever behind such a file: the pages still join.
    let mut arguments = json!({"pattern": "needle", "max_matches": 1, "mode": "files"});
    let mut all = Vec::new();
    loop {
        let response = search(&arguments);
        all.extend(found(&response));
        let Some(next) = response.get("next") else {
            break;
        };
        assert!(!next.as_str().unwrap().contains("secret"), "{next}");
        arguments["cursor"] = next.clone();
    }
    assert_eq!(
        all,
        found(&search(&json!({"pattern": "needle", "mode": "files"})))
    );
    assert_eq!(all.last().unwrap(), "zz.txt");
}

#[test]
fn without_an_answer_about_the_rules_a_directory_is_not_searched() {
    let root = repository("unanswered");
    let cancellation = ServiceCancellation::default();
    let silent = |_: &[PathBuf]| Err(Error::other("no answer"));
    let request = root.request(json!({"pattern": "needle"}));
    let error = search_text(&request, silent, &cancellation).unwrap_err();
    assert!(error.to_string().contains("no answer"));
    // The call itself was judged by a file that it names.
    let request = root.request(json!({"pattern": "needle", "path": "crlf.txt"}));
    let response = search_text(&request, silent, &cancellation).unwrap();
    assert_eq!(response.matches.unwrap().len(), 1);
}

#[test]
fn per_file_limit_caps_matches_marks_partial_and_paginates_consistently() {
    let root = Root::new("per-file");
    root.file(
        "a.txt",
        "1 needle\n2 needle\n3 needle\n4 needle\n5 needle\n",
    );
    root.file("b.txt", "1 needle\n2 needle\n");
    root.file("c.txt", "1 needle\n2 other\n3 needle\n4 needle\n");

    // Exact hit (2 matches with cap 2) on b.txt does not mark partial when searching b.txt alone.
    let exact = root
        .search(&json!({"path": "b.txt", "pattern": "needle", "max_matches_per_file": 2}))
        .unwrap();
    assert_eq!(found(&exact), ["b.txt:1", "b.txt:2"]);
    assert_eq!(exact["partial"], false);
    assert_eq!(exact["matches"][1].get("more_in_file"), None);

    // Across all three files, a.txt omits 3, b.txt omits 0, c.txt omits 1.
    let full = root
        .search(&json!({"pattern": "needle", "max_matches_per_file": 2}))
        .unwrap();
    assert_eq!(
        found(&full),
        [
            "a.txt:1", "a.txt:2", "b.txt:1", "b.txt:2", "c.txt:1", "c.txt:3"
        ]
    );
    assert_eq!(full["partial"], true);
    assert_eq!(full.get("next"), None);
    let matches = full["matches"].as_array().unwrap();
    assert_eq!(matches[0].get("more_in_file"), None);
    assert_eq!(matches[1]["more_in_file"], 3);
    assert_eq!(matches[3].get("more_in_file"), None);
    assert_eq!(matches[5]["more_in_file"], 1);
    let message = full["message"].as_str().unwrap();
    assert!(
        message.contains("capped at 2 per file: omitted 4 more matches in 2 files"),
        "{message}"
    );
    assert!(
        message.contains("a.txt") && message.contains("c.txt"),
        "{message}"
    );

    // Paginating with max_matches or tiny max_bytes yields the exact same matches and `more_in_file`.
    let extract = |response: &Value| {
        response["matches"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["path"].as_str().unwrap().to_owned(),
                    entry["line_number"].as_u64().unwrap(),
                    entry.get("more_in_file").and_then(Value::as_u64),
                )
            })
            .collect::<Vec<_>>()
    };
    let expected = extract(&full);
    for (limit_key, limit_value) in [
        ("max_matches", json!(1)),
        ("max_matches", json!(2)),
        ("max_matches", json!(3)),
        ("max_bytes", json!(1)),
        ("max_bytes", json!(200)),
    ] {
        let mut arguments = json!({"pattern": "needle", "max_matches_per_file": 2});
        arguments[limit_key] = limit_value;
        let mut collected = Vec::new();
        for page in 1.. {
            let response = root.search(&arguments).unwrap();
            collected.extend(extract(&response));
            match response.get("next") {
                Some(next) => arguments["cursor"] = next.clone(),
                None => break,
            }
            assert!(page < 30, "cursor failed to advance for {arguments}");
        }
        assert_eq!(collected, expected, "pagination mismatch for {limit_key}");
    }
}

#[test]
fn per_file_limit_preserves_after_context_and_respects_max_bytes() {
    let root = Root::new("per-file-context");
    root.file("a.txt", "before\nmatch1\nafter1\ngap\nmatch2\nafter2\n");
    let response = root
        .search(&json!({
            "pattern": "match",
            "max_matches_per_file": 1,
            "context": 1
        }))
        .unwrap();
    assert_eq!(found(&response), ["a.txt:2"]);
    let hit = &response["matches"][0];
    assert_eq!(hit["before"], json!(["before"]));
    assert_eq!(hit["after"], json!(["after1"]));
    assert_eq!(hit["more_in_file"], 1);
    assert_eq!(response["partial"], true);

    // Adjacent omitted match and following nonmatch within `after_context` stay in the retained
    // hit's context window, while lines beyond distance `after_context` do not bleed in.
    root.file("adjacent.txt", "match one\nmatch two\nimportant\nbeyond\n");
    let adjacent = root
        .search(&json!({
            "path": "adjacent.txt",
            "pattern": "match",
            "max_matches_per_file": 1,
            "after_context": 2
        }))
        .unwrap();
    assert_eq!(found(&adjacent), ["adjacent.txt:1"]);
    let hit = &adjacent["matches"][0];
    assert_eq!(hit["after"], json!(["match two", "important"]));
    assert_eq!(hit.get("context_cut"), None);
    assert_eq!(hit["more_in_file"], 1);
    assert_eq!(adjacent["partial"], true);
}

#[test]
fn explicit_cr_end_anchor_centers_long_line_excerpt_on_match() {
    let root = Root::new("cr-excerpt");
    let prefix = "x".repeat(100);
    root.file("crlf.txt", format!("{prefix}needle\r\nsecond\r\n"));
    let response = root
        .search(&json!({
            "path": "crlf.txt",
            "patterns": [r"needle\r\z", r"second\r$"],
            "regex": true,
            "max_line_bytes": 16
        }))
        .unwrap();
    assert_eq!(found(&response), ["crlf.txt:1", "crlf.txt:2"]);
    let first = &response["matches"][0];
    let shown = first["line"].as_str().unwrap();
    assert!(shown.contains("needle"), "{first}");
    assert!(shown.len() <= 16, "{first}");
    let offset = first["excerpt"]["line_offset_bytes"].as_u64().unwrap();
    assert!(offset > 0, "{first}");
    assert_eq!(first["excerpt"]["line_bytes"], 106);
}

#[test]
fn multi_pattern_cursor_rejects_pattern_changes() {
    let root = repository("multi-pattern-cursor");
    let first = json!({"patterns": ["needle", "second"], "max_matches": 1});
    let next = root.search(&first).unwrap()["next"].clone();
    let mut changed = json!({"patterns": ["needle", "match"], "max_matches": 1});
    changed["cursor"] = next.clone();
    let error = root.search(&changed).unwrap_err();
    assert!(error.contains("belongs to another search"), "{error}");

    let mut resumed = first;
    resumed["cursor"] = next;
    let page2 = root.search(&resumed).unwrap();
    assert_eq!(found(&page2), ["a/b.rs:3"]);
}

#[test]
fn cancelled_or_expired_search_stops_before_compiling_malformed_regex_tail() {
    let root = Root::new("stop-before-regex");
    root.file("a.txt", "tag0:abcdefghij\n");
    let mut patterns: Vec<String> = (0..64)
        .map(|index| format!(r"tag{index}:\w{{10}}"))
        .collect();
    patterns.push("(".to_owned());

    let cancelled = ServiceCancellation::default();
    cancelled.cancel();
    let running = ServiceCancellation::default();
    for (cancellation, timeout, expected_message) in [
        (&cancelled, None, "grep was cancelled"),
        (&running, Some(0), "grep timed out after 0ms"),
    ] {
        let mut request = root.request(json!({
            "patterns": patterns,
            "regex": true
        }));
        request.timeout_ms = timeout;
        let response = search_text(&request, all, cancellation).unwrap();
        assert!(response.timed_out && response.partial);
        assert_eq!(response.matches, Some(Vec::new()));
        assert_eq!(response.next, None);
        assert!(
            response.message.unwrap().contains(expected_message),
            "expected {expected_message}"
        );
    }

    // Active (non-cancelled, non-expired) search still reports the malformed tail.
    let err = root
        .search(&json!({"patterns": patterns, "regex": true}))
        .unwrap_err();
    assert!(err.contains("\"(\""), "{err}");
}

#[test]
fn previews_strip_only_one_line_terminator_and_preserve_payload_cr() {
    let root = Root::new("payload-cr");
    root.file("progress.log", "ctx\r\r\nprogress\r\r\nprogress\r");
    let response = root
        .search(&json!({
            "path": "progress.log",
            "pattern": "progress\r",
            "before_context": 1
        }))
        .unwrap();
    let matches = response["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["line_number"], 2);
    assert_eq!(matches[0]["line"], "progress\r");
    assert_eq!(matches[0]["before"], json!(["ctx\r"]));
    assert_eq!(matches[1]["line_number"], 3);
    assert_eq!(matches[1]["line"], "progress\r");
}

#[test]
fn escaped_backslash_r_is_not_misclassified_as_carriage_return() {
    let root = Root::new("escaped-backslash-r");
    root.file("escapes.txt", "\\r literal\r\n\\n literal\r\nneedle\r\n");
    let response = root
        .search(&json!({
            "path": "escapes.txt",
            "patterns": [r"\\r", r"\\n", "needle$"],
            "regex": true
        }))
        .unwrap();
    assert_eq!(
        found(&response),
        ["escapes.txt:1", "escapes.txt:2", "escapes.txt:3"]
    );
    assert_eq!(response["partial"], false);

    // An odd number of backslashes before `r` (e.g. `\\\r`) still names a carriage return.
    let err = root
        .search(&json!({
            "path": "escapes.txt",
            "patterns": [r"\\\r", "needle$"],
            "regex": true
        }))
        .unwrap_err();
    assert!(err.contains("cannot mix regex patterns"), "{err}");
}

#[test]
fn extended_mode_comments_do_not_affect_carriage_return_detection() {
    let root = Root::new("extended-comment-cr");
    root.file("crlf.txt", "needle\r\nother\r\n");

    // Single pattern with `\r` only inside an extended-mode comment keeps CRLF handling enabled.
    let single = root
        .search(&json!({
            "path": "crlf.txt",
            "pattern": "(?x)needle$ # optional \\r\n",
            "regex": true
        }))
        .unwrap();
    assert_eq!(found(&single), ["crlf.txt:1"]);
    assert_eq!(single["partial"], false);

    // Combined with an ordinary anchored pattern, both CRLF lines match.
    let both = root
        .search(&json!({
            "path": "crlf.txt",
            "patterns": ["(?x)needle$ # optional \\r\n", "other$"],
            "regex": true
        }))
        .unwrap();
    assert_eq!(found(&both), ["crlf.txt:1", "crlf.txt:2"]);
    assert_eq!(both["partial"], false);

    // Combined with a genuine CR pattern, mixed CRLF is explicitly rejected.
    let mixed = root
        .search(&json!({
            "path": "crlf.txt",
            "patterns": ["(?x)needle$ # optional \\r\n", r"other\r$"],
            "regex": true
        }))
        .unwrap_err();
    assert!(mixed.contains("cannot mix regex patterns"), "{mixed}");

    // `\Q` in a comment has no quoting semantics in Rust regex and cannot hide a subsequent `\r`.
    let comment_q_single = root
        .search(&json!({
            "path": "crlf.txt",
            "pattern": "(?x) # \\Q\nother\\r$",
            "regex": true
        }))
        .unwrap();
    assert_eq!(found(&comment_q_single), ["crlf.txt:2"]);

    let comment_q_mixed = root
        .search(&json!({
            "path": "crlf.txt",
            "patterns": ["(?x) # \\Q\nother\\r$", "needle$"],
            "regex": true
        }))
        .unwrap_err();
    assert!(
        comment_q_mixed.contains("cannot mix regex patterns"),
        "{comment_q_mixed}"
    );

    // Hex CR escapes (`\x0d`) are recognized by the AST visitor, and syntax errors win over mixed CRLF.
    let hex_cr = root
        .search(&json!({
            "path": "crlf.txt",
            "pattern": r"other\x0d$",
            "regex": true
        }))
        .unwrap();
    assert_eq!(found(&hex_cr), ["crlf.txt:2"]);

    let malformed = root
        .search(&json!({
            "path": "crlf.txt",
            "patterns": ["[a", r"other\r$"],
            "regex": true
        }))
        .unwrap_err();
    assert!(malformed.contains("\"[a\""), "{malformed}");
}

#[test]
fn smart_case_uses_parsed_regex_ast_and_ignores_comments() {
    let root = Root::new("smart-case-ast");
    root.file("mixed.txt", "NEEDLE\r\nOTHER\r\nOther\r\n\\S\r\n\\s\r\n");

    // Uppercase text inside an extended-mode comment does not disable case-insensitivity.
    let comment_only = root
        .search(&json!({
            "path": "mixed.txt",
            "patterns": ["(?x)needle$ # TODO\n", "other$"],
            "regex": true,
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(
        found(&comment_only),
        ["mixed.txt:1", "mixed.txt:2", "mixed.txt:3"]
    );
    assert_eq!(comment_only["partial"], false);

    // A genuine uppercase literal in any alternative makes the whole pattern list case-sensitive.
    let real_upper = root
        .search(&json!({
            "path": "mixed.txt",
            "patterns": ["(?x)needle$ # TODO\n", "Other$"],
            "regex": true,
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(found(&real_upper), ["mixed.txt:3"]);

    // Explicit `ignore_case: true` still overrides smart_case when an uppercase literal exists.
    let explicit_ignore = root
        .search(&json!({
            "path": "mixed.txt",
            "patterns": ["(?x)needle$ # TODO\n", "Other$"],
            "regex": true,
            "smart_case": true,
            "ignore_case": true
        }))
        .unwrap();
    assert_eq!(
        found(&explicit_ignore),
        ["mixed.txt:1", "mixed.txt:2", "mixed.txt:3"]
    );

    // Uppercase inside a character class makes smart_case case-sensitive, while named capture
    // group names do not.
    let class_upper = root
        .search(&json!({
            "path": "mixed.txt",
            "patterns": ["[O]ther$", "needle$"],
            "regex": true,
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(found(&class_upper), ["mixed.txt:3"]);

    let named_group = root
        .search(&json!({
            "path": "mixed.txt",
            "pattern": "(?P<UPPER>needle)$",
            "regex": true,
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(found(&named_group), ["mixed.txt:1"]);

    // Escaped backslash before an uppercase literal (`\\S`) is case-sensitive under smart_case.
    let escaped_upper = root
        .search(&json!({
            "path": "mixed.txt",
            "pattern": r"\\S",
            "regex": true,
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(found(&escaped_upper), ["mixed.txt:4"]);

    // Literal mode preserves smart_case on raw text (no comment syntax).
    let literal_upper = root
        .search(&json!({
            "path": "mixed.txt",
            "patterns": ["needle", "Other"],
            "smart_case": true
        }))
        .unwrap();
    assert_eq!(found(&literal_upper), ["mixed.txt:3"]);
}
