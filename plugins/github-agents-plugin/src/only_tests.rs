//! Telling a change to tests from one to the product.
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::{ops::Range, path::Path};

/// Whether two versions of a Rust file differ only in what is compiled for tests alone. The rest has
/// to be the same text, except for blank lines. False for a file that cannot be read as Rust.
pub fn only_tests_differ(before: &str, after: &str) -> bool {
    product(before)
        .zip(product(after))
        .is_some_and(|(before, after)| before == after)
}

/// The text without the parts for tests.
fn product(text: &str) -> Option<String> {
    let mut rest = String::new();
    let mut end = 0;
    for part in test_parts(text)? {
        rest.push_str(text.get(end..part.range.start)?);
        end = part.range.end;
    }
    rest.push_str(text.get(end..)?);
    Some(
        rest.lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .flat_map(|line| [line, "\n"])
            .collect(),
    )
}

/// Whether this file, by its path in the package, holds a module that another file of the package
/// declares for tests alone, or a module within such a one.
pub fn is_test_module(package: &Path, file: &str) -> bool {
    let mut found = Vec::new();
    modules(&package.join("src"), &mut found);
    let file = package.join(file);
    found.iter().any(|module| {
        file == *module
            || file.starts_with(module.with_extension(""))
            || (module.ends_with("mod.rs")
                && module
                    .parent()
                    .is_some_and(|parent| file.starts_with(parent)))
    })
}

/// Collects the files where the modules for tests that are declared below this directory can be.
fn modules(directory: &Path, found: &mut Vec<std::path::PathBuf>) {
    for path in std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
    {
        if path.is_dir() {
            modules(&path, found);
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let Some(parts) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| test_parts(&text))
        else {
            continue;
        };
        // Modules of these are beside them, those of others in a directory of their name.
        let beside = ["lib.rs", "main.rs", "mod.rs"]
            .iter()
            .any(|name| path.ends_with(name));
        let home = if beside {
            directory.to_owned()
        } else {
            path.with_extension("")
        };
        for part in parts {
            match (part.module, part.path) {
                (Some(_), Some(place)) => found.push(directory.join(place)),
                (Some(name), None) => {
                    found.push(home.join(format!("{name}.rs")));
                    found.push(home.join(name).join("mod.rs"));
                }
                (None, _) => {}
            }
        }
    }
}

/// Something in a file that is compiled for tests alone.
struct TestPart {
    /// Where it is, with all of its attributes.
    range: Range<usize>,
    /// Its name, if it is a module in a file of its own.
    module: Option<String>,
    /// The file that its `path` attribute names.
    path: Option<String>,
}

/// The parts of a file for tests, in order. None if it cannot be read as Rust.
fn test_parts(text: &str) -> Option<Vec<TestPart>> {
    let mut found = Vec::new();
    collect(text.parse().ok()?, &mut found);
    Some(found)
}

fn collect(tokens: TokenStream, found: &mut Vec<TestPart>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        // `#![cfg(test)]` is about everything around it.
        if is(token, '#')
            && tokens.get(index + 1).is_some_and(|next| is(next, '!'))
            && tokens.get(index + 2).is_some_and(is_for_tests)
            && let Some(last) = tokens.last()
        {
            found.push(TestPart {
                range: token.span().byte_range().start..last.span().byte_range().end,
                module: None,
                path: None,
            });
            return;
        }
        let begin = index;
        while is_attribute(&tokens[index..]) {
            index += 2;
        }
        let attributes = &tokens[begin..index];
        if attributes.iter().any(is_for_tests) {
            // The item ends with its body or a semicolon. In a list, such as that of a structure's
            // fields, it ends with a comma. A generic type can have one too: what follows it then
            // counts as product, which refuses a change that would be right, but accepts none that
            // is wrong.
            while tokens.get(index).is_some_and(|token| !ends(token)) {
                index += 1;
            }
            if tokens.get(index).is_some_and(is_body)
                && tokens.get(index + 1).is_some_and(|next| is(next, ';'))
            {
                index += 1;
            }
            let last = index.min(tokens.len() - 1);
            let item = &tokens[begin + attributes.len()..=last];
            found.push(TestPart {
                range: token.span().byte_range().start..tokens[last].span().byte_range().end,
                module: module(item),
                path: attributes.iter().find_map(place),
            });
            index = last + 1;
        } else if index == begin {
            if let TokenTree::Group(group) = token {
                collect(group.stream(), found);
            }
            index += 1;
        }
    }
}

fn is(token: &TokenTree, sign: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == sign)
}

fn is_word(token: &TokenTree, word: &str) -> bool {
    matches!(token, TokenTree::Ident(ident) if ident == word)
}

fn is_body(token: &TokenTree) -> bool {
    matches!(token, TokenTree::Group(group) if group.delimiter() == Delimiter::Brace)
}

fn ends(token: &TokenTree) -> bool {
    is_body(token) || is(token, ';') || is(token, ',')
}

fn is_attribute(tokens: &[TokenTree]) -> bool {
    matches!(tokens, [sign, TokenTree::Group(group), ..]
        if is(sign, '#') && group.delimiter() == Delimiter::Bracket)
}

/// Whether this is the `[cfg(test)]` or `[cfg(all(test, …))]` of an attribute.
fn is_for_tests(token: &TokenTree) -> bool {
    fn needs_test(condition: TokenStream) -> bool {
        let tokens: Vec<_> = condition.into_iter().collect();
        match tokens.as_slice() {
            [word] => is_word(word, "test"),
            [word, TokenTree::Group(all)] if is_word(word, "all") => {
                let all: Vec<_> = all.stream().into_iter().collect();
                all.split(|token| is(token, ','))
                    .any(|condition| needs_test(condition.iter().cloned().collect()))
            }
            _ => false,
        }
    }
    let TokenTree::Group(attribute) = token else {
        return false;
    };
    let tokens: Vec<_> = attribute.stream().into_iter().collect();
    matches!(tokens.as_slice(), [word, TokenTree::Group(condition)]
        if is_word(word, "cfg") && needs_test(condition.stream()))
}

/// The name of the module, if this is `mod name;`.
fn module(item: &[TokenTree]) -> Option<String> {
    match item {
        [.., word, TokenTree::Ident(name), end] if is_word(word, "mod") && is(end, ';') => {
            Some(name.to_string())
        }
        _ => None,
    }
}

/// The file that a `[path = "…"]` names.
fn place(attribute: &TokenTree) -> Option<String> {
    let TokenTree::Group(attribute) = attribute else {
        return None;
    };
    let tokens: Vec<_> = attribute.stream().into_iter().collect();
    match tokens.as_slice() {
        [word, _, TokenTree::Literal(file)] if is_word(word, "path") => {
            Some(file.to_string().trim_matches('"').to_owned())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: &str = "//! Größe.\nuse a::B;\n\n// Why.\nfn a() -> u8 {\n    1\n}\n";

    #[test]
    fn tests_can_be_added_and_changed() {
        let one =
            format!("{BEFORE}\n#[cfg(test)]\nmod tests {{\n    #[test]\n    fn a() {{}}\n}}\n");
        assert!(only_tests_differ(BEFORE, &one));
        assert!(only_tests_differ(
            &one,
            &one.replace("fn a() {}", "fn b() { let _ = \"}\"; }")
        ));
        for item in [
            "#[cfg(test)]\nuse c::{D, E};\n",
            "#[path = \"x.rs\"]\n#[cfg(all(test, unix))]\nmod tests;\n",
            "/// Helps.\n#[cfg(test)]\n#[allow(dead_code)]\nimpl B {\n    fn c() {}\n}\n",
        ] {
            assert!(
                only_tests_differ(BEFORE, &format!("{item}{BEFORE}")),
                "{item}"
            );
        }
        assert!(only_tests_differ("", "#![cfg(test)]\nfn a() {}\n"));
    }

    #[test]
    fn the_product_must_stay() {
        let tested = "#[cfg(test)]\nmod tests {}\n";
        for after in [
            BEFORE.replace("    1", "    2"),
            BEFORE.replace("Why", "How"),
            format!("{BEFORE}fn b() {{}}\n"),
            format!("{BEFORE}#[cfg(any(test, unix))]\nfn b() {{}}\n"),
            format!("{BEFORE}#[cfg(not(test))]\nfn b() {{}}\n"),
            format!("{BEFORE}#[cfg(test)]\nmod t {{}}\nfn b() {{}}\n"),
        ] {
            assert!(
                !only_tests_differ(BEFORE, &format!("{after}{tested}")),
                "{after}"
            );
        }
        let fields = "struct S {\n    #[cfg(test)]\n    a: u8,\n    b: u8,\n}\n";
        assert!(only_tests_differ(
            fields,
            &fields.replace("a: u8", "a: u16")
        ));
        assert!(!only_tests_differ(
            fields,
            &fields.replace("b: u8", "b: u16")
        ));
        assert!(!only_tests_differ(BEFORE, "fn ("), "not Rust");
    }

    #[test]
    fn a_module_for_tests_can_have_its_own_file() {
        let package = tempfile::tempdir().expect("package");
        let write = |path: &str, text: &str| {
            let path = package.path().join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, text).expect("file");
        };
        write(
            "src/lib.rs",
            "mod run;\nmod test;\n#[cfg(test)]\nmod tests;\n",
        );
        write("src/run.rs", "#[cfg(test)]\nmod cases;\n");
        write(
            "src/deep/mod.rs",
            "#[cfg(test)]\n#[path = \"deep_tests.rs\"]\nmod tests;\n",
        );
        for file in [
            "src/tests.rs",
            "src/tests/mod.rs",
            "src/tests/more.rs",
            "src/run/cases.rs",
            "src/deep/deep_tests.rs",
        ] {
            assert!(is_test_module(package.path(), file), "{file}");
        }
        for file in [
            "src/lib.rs",
            "src/run.rs",
            "src/test.rs",
            "src/cases.rs",
            "src/bin/a.rs",
        ] {
            assert!(!is_test_module(package.path(), file), "{file}");
        }
    }
}
