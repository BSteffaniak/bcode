//! Following lines: what moves, what changed, and what is not clear.

use super::*;

fn follow(old: &str, new: &str, range: (u32, u32)) -> Followed {
    let follower = Follower::new(&lines_of(old.as_bytes()), &lines_of(new.as_bytes()));
    follower.follow(&[range])[0]
}

/// One line per word.
fn file(words: &str) -> String {
    words
        .split_whitespace()
        .flat_map(|word| [word, "\n"])
        .collect()
}

fn words(old: &str, new: &str, range: (u32, u32)) -> Followed {
    follow(&file(old), &file(new), range)
}

#[test]
fn unchanged_lines_move_with_what_is_inserted_and_deleted_around_them() {
    assert_eq!(words("a b c d", "a b c d", (3, 3)), Followed::At(3));
    assert_eq!(words("a b c d", "x y a b c d", (3, 4)), Followed::At(5));
    assert_eq!(words("a b c d", "c d", (3, 3)), Followed::At(1));
    assert_eq!(words("a b c d", "a b x c y d", (3, 3)), Followed::At(4));
    // Changed neighbours leave a line where it is.
    assert_eq!(words("a b c d", "a B c D", (3, 3)), Followed::At(3));
}

#[test]
fn a_change_of_the_lines_is_told() {
    assert_eq!(words("a b c d", "a b C d", (3, 3)), Followed::Changed);
    assert_eq!(words("a b c d", "a b d", (3, 3)), Followed::Changed);
    assert_eq!(words("a b c d", "a b x c d", (2, 3)), Followed::Changed);
    assert_eq!(words("a b c d", "z a b X d", (2, 3)), Followed::Changed);
    assert_eq!(words("a b c d", "", (3, 3)), Followed::Changed);
    // Whitespace counts, a line ending does not.
    assert_eq!(follow("a\nb\nc\n", "a\n b\nc\n", (2, 2)), Followed::Changed);
    assert_eq!(
        follow("a\nb\nc", "x\r\na\r\nb\r\nc\r\n", (3, 3)),
        Followed::At(4)
    );
}

#[test]
fn repeated_lines_are_followed_only_when_their_place_is_certain() {
    // One more of the commented line right beside it: either could be it.
    assert_eq!(words("a x b", "a x x b", (2, 2)), Followed::Unclear);
    assert_eq!(words("a x x b", "a x b", (2, 2)), Followed::Unclear);
    assert_eq!(words("a x y x b", "a x b", (2, 2)), Followed::Unclear);
    // The same line elsewhere does not matter while the lines around it hold it in place.
    assert_eq!(words("a x b x c", "n a x b x c", (4, 4)), Followed::At(5));
    // One of two equal blocks removed: the comment may have been on either.
    let block = "p q r";
    assert_eq!(
        words(
            &format!("a {block} {block} b"),
            &format!("a {block} b"),
            (3, 3)
        ),
        Followed::Unclear
    );
    // A brace whose function got a new function after it stays with its function.
    assert_eq!(
        follow(
            "fn a {\n one\n}\n\nfn c {\n three\n}\n",
            "fn a {\n one\n}\n\nfn b {\n two\n}\n\nfn c {\n three\n}\n",
            (3, 3)
        ),
        Followed::At(3)
    );
    // A brace of a deleted function is not the next function's brace.
    assert_eq!(
        follow(
            "fn a {\n one\n}\nfn c {\n three\n}\n",
            "fn c {\n three\n}\n",
            (3, 3)
        ),
        Followed::Changed
    );
}

#[test]
fn a_short_range_needs_something_around_it_that_is_the_same() {
    // Another function in the place of the commented one, with an equal line in it.
    let one = "fn a() {\n x();\n return 1;\n}\n";
    let other = "fn b() {\n y();\n return 1;\n}\n";
    assert_eq!(follow(one, other, (3, 3)), Followed::Unclear);
    assert_eq!(
        follow(
            &format!("head\n\n\n\n{one}\n\n\ntail\n"),
            &format!("head\n\n\n\n{other}\n\n\ntail\n"),
            (7, 7)
        ),
        Followed::Unclear
    );
    // The same with the braces on lines of their own, which are the same but say nothing.
    assert_eq!(
        follow(
            "fn a()\n{\n return 1;\n}\n",
            "fn b()\n{\n return 1;\n}\n",
            (3, 3)
        ),
        Followed::Unclear
    );
    // A line nearby that is still there holds it, on either side.
    assert_eq!(words("k a x b", "k A x B", (3, 3)), Followed::At(3));
    assert_eq!(words("a x b k", "n A x B k", (2, 2)), Followed::At(3));
    // Three telling lines of its own are enough, and so is no change at all around it.
    assert_eq!(words("a x y z b", "A x y z B", (2, 4)), Followed::At(2));
    assert_eq!(follow("{\nx\n}\n", "{\nx\n}\n", (2, 2)), Followed::At(2));
}

#[test]
fn a_single_line_that_stays_first_or_last_in_the_file_is_the_same_one() {
    // A file of one line grows, after it and before it.
    assert_eq!(words("x", "x a b c", (1, 1)), Followed::At(1));
    assert_eq!(words("x", "a b c x", (1, 1)), Followed::At(4));
    assert_eq!(words("k l m x", "k l m a b c x", (4, 4)), Followed::At(7));
    // With lines on both sides of it, or a second one like it, the file's ends say nothing.
    assert_eq!(words("x", "a b c x d e f", (1, 1)), Followed::Unclear);
    assert_eq!(words("x", "x a b c x", (1, 1)), Followed::Unclear);
    // Nor do they for a line that says nothing itself.
    assert_eq!(follow("}\n", "}\na\nb\nc\n", (1, 1)), Followed::Unclear);
}

#[test]
fn a_block_moved_as_a_whole_takes_its_comments_along() {
    let old = "a b c m1 m2 m3 m4 d e f g h";
    let new = "a b c d e f g h m1 m2 m3 m4";
    for (range, at) in [((4, 7), 9), ((5, 5), 10), ((7, 7), 12)] {
        assert_eq!(words(old, new, range), Followed::At(at), "{range:?}");
    }
    // Moved twice: which one is not clear.
    assert_eq!(
        words(old, &format!("{new} i m1 m2 m3 m4"), (5, 5)),
        Followed::Unclear
    );
    // Written twice, one of them gone and the other moved: neither.
    assert_eq!(
        words(
            "a m1 m2 m3 b c d e f m1 m2 m3 g h i",
            "a b c d e f g h i m1 m2 m3",
            (3, 3)
        ),
        Followed::Unclear
    );
    // One line that turns up elsewhere says too little.
    assert_ne!(words("a b m c d", "a b c d m", (3, 3)), Followed::At(5));
}

#[test]
fn ranges_outside_the_file_and_empty_ones_have_no_place() {
    for range in [(0, 1), (3, 2), (4, 4), (2, 9)] {
        assert_eq!(
            words("a b c", "a b c", range),
            Followed::Unclear,
            "{range:?}"
        );
    }
    assert_eq!(words("", "a", (1, 1)), Followed::Unclear);
}

/// Every longest common subsequence of `old` and `new`, as the new line of each old line.
fn alignments(old: &[u8], new: &[u8]) -> Vec<Vec<Option<usize>>> {
    fn walk(
        old: &[u8],
        new: &[u8],
        from: usize,
        kept: &mut Vec<Option<usize>>,
        all: &mut Vec<Vec<Option<usize>>>,
    ) {
        if kept.len() == old.len() {
            all.push(kept.clone());
            return;
        }
        kept.push(None);
        walk(old, new, from, kept, all);
        kept.pop();
        let line = old[kept.len()];
        for at in (from..new.len()).filter(|at| new[*at] == line) {
            kept.push(Some(at));
            walk(old, new, at + 1, kept, all);
            kept.pop();
        }
    }
    let mut all = Vec::new();
    walk(old, new, 0, &mut Vec::new(), &mut all);
    let length = |kept: &Vec<Option<usize>>| kept.iter().flatten().count();
    let longest = all.iter().map(length).max().unwrap_or(0);
    all.retain(|kept| length(kept) == longest);
    all
}

#[test]
fn single_lines_are_certain_exactly_when_every_longest_alignment_agrees() {
    let mut seed = 7_u64;
    let mut next = |bound: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % bound
    };
    for round in 0..3_000 {
        let letters = 2 + round % 5;
        let mut random = |most: u64| -> Vec<u8> {
            (0..next(most))
                .map(|_| b'a' + u8::try_from(next(letters)).expect("letter"))
                .collect()
        };
        let (old, new) = (random(8), random(8));
        let split =
            |lines: &'_ [u8]| -> Vec<Vec<u8>> { lines.iter().map(|line| vec![*line]).collect() };
        let (old_lines, new_lines) = (split(&old), split(&new));
        let old_lines: Vec<&[u8]> = old_lines.iter().map(Vec::as_slice).collect();
        let new_lines: Vec<&[u8]> = new_lines.iter().map(Vec::as_slice).collect();
        let follower = Follower::new(&old_lines, &new_lines);
        let all = alignments(&old, &new);
        let middle = Middle::new(&follower);
        for line in 0..old.len() {
            let first = all[0][line];
            let certain = first.filter(|_| all.iter().all(|kept| kept[line] == first));
            let span = Span {
                start: line,
                end: line + 1,
            };
            let found = follower.settled(span).map_or_else(
                || Alignment::new(&middle, [(line, line + 1)].into_iter()).only_place(line),
                |answer| match answer {
                    Followed::At(at) => Some(at as usize - 1),
                    _ => None,
                },
            );
            assert_eq!(
                found,
                certain,
                "line {line} of {:?} in {:?}",
                String::from_utf8_lossy(&old),
                String::from_utf8_lossy(&new)
            );
        }
    }
}

/// `count` lines, each its number, with a closing brace every fourth.
fn numbered(prefix: &str, count: u32) -> Vec<String> {
    (0..count)
        .map(|line| {
            if line % 4 == 3 {
                "}".to_owned()
            } else {
                format!("{prefix}{line}")
            }
        })
        .collect()
}

#[test]
fn many_comments_in_a_large_rewritten_file_stay_within_the_bound() {
    // Every tenth line of a large file changed, and a hundred lines inserted at the top.
    let old = numbered("line ", 20_000);
    let mut new = numbered("top ", 100);
    new.extend(old.iter().enumerate().map(|(at, line)| {
        if at % 10 == 5 {
            format!("{line} changed")
        } else {
            line.clone()
        }
    }));
    let bytes = |lines: &[String]| lines.join("\n").into_bytes();
    let (old, new) = (bytes(&old), bytes(&new));
    let follower = Follower::new(&lines_of(&old), &lines_of(&new));
    assert!(Middle::new(&follower).work < MAX_WORK);
    let ranges: Vec<(u32, u32)> = (0..500).map(|at| (at * 40 + 1, at * 40 + 3)).collect();
    let answers = follower.follow(&ranges);
    for (range, answer) in ranges.iter().zip(answers) {
        assert_eq!(answer, Followed::At(range.0 + 100));
    }
}

#[test]
fn past_the_bound_only_blocks_without_a_rival_are_followed() {
    // Two versions of the same two lines over and over: every pair of lines is a candidate.
    let old = "x\ny\n".repeat(20_000);
    let new = format!("{}z\n", "x\ny\n".repeat(20_001));
    let follower = Follower::new(&lines_of(old.as_bytes()), &lines_of(new.as_bytes()));
    assert!(Middle::new(&follower).work > MAX_WORK);
    assert_eq!(follower.follow(&[(100, 100)]), [Followed::Unclear]);

    // A block that both versions have once is told by its text alone.
    let block = "fn one() {\n    two();\n    three();\n}\n";
    let old = format!("a\n{old}{block}{old}b\n");
    let new = format!("c\n{new}{block}{new}d\n");
    let follower = Follower::new(&lines_of(old.as_bytes()), &lines_of(new.as_bytes()));
    assert!(Middle::new(&follower).work > MAX_WORK);
    assert_eq!(
        follower.follow(&[(40_003, 40_003), (100, 100)]),
        [Followed::At(40_006), Followed::Unclear]
    );
}

/// Numbers for the documentation: `cargo nextest run -p bcode_code_review --release
/// --run-ignored only follow_benchmark --no-capture`.
#[test]
#[ignore = "benchmark"]
fn follow_benchmark() {
    for (count, comments) in [
        (2_000, 100),
        (20_000, 500),
        (100_000, 500),
        (100_000, 2_000),
    ] {
        for every in [0, 1_000, 10] {
            let old = numbered("line ", count);
            let mut new = numbered("top ", 100);
            new.extend(old.iter().enumerate().map(|(at, line)| {
                if every > 0 && at % every == 5 {
                    format!("{line} changed")
                } else {
                    line.clone()
                }
            }));
            let (old, new) = (old.join("\n"), new.join("\n"));
            let ranges: Vec<(u32, u32)> = (0..comments)
                .map(|at| at * (count / comments) + 1)
                .map(|line| (line, line + 2))
                .collect();
            let started = std::time::Instant::now();
            let follower = Follower::new(&lines_of(old.as_bytes()), &lines_of(new.as_bytes()));
            let answers = follower.follow(&ranges);
            let placed = answers
                .iter()
                .filter(|answer| matches!(answer, Followed::At(_)))
                .count();
            println!(
                "{count} lines, change every {every}: {comments} comments, {placed} placed, {:?} ({} steps a pass)",
                started.elapsed(),
                Middle::new(&follower).work
            );
        }
    }
}
