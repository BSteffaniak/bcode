//! The marks by which the bot knows its own comments, and the requests to it.
use super::{github, harmless};
use serde_json::Value;
use std::fmt;

/// What a comment of the bot is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The status of a pull request's reviews.
    Review,
    /// One finding, at a line.
    Finding,
    /// The answer to a request.
    Mention,
}

/// How far it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// A run works on it or waits for its turn. A finding is unsolved.
    Began,
    /// It is done. A finding is solved.
    Done,
    /// It failed.
    Failed,
    /// The sign-in had no usage left.
    Spent,
    /// Its run ended before its turn came. A newer one that waited already may answer it.
    Dropped,
    /// The runs of the day are used up.
    Limit,
    /// The pull request is too large to be reviewed without being asked.
    Large,
}

const KINDS: [(Kind, &str); 3] = [
    (Kind::Review, "review"),
    (Kind::Finding, "finding"),
    (Kind::Mention, "mention"),
];
const STATES: [(State, &str); 7] = [
    (State::Began, "began"),
    (State::Done, "done"),
    (State::Failed, "failed"),
    (State::Spent, "spent"),
    (State::Dropped, "dropped"),
    (State::Limit, "limit"),
    (State::Large, "large"),
];
const BEGIN: &str = "<!-- bcode-agents ";

/// The hidden first line of a comment. It is a hint and no proof: others who post with the same
/// account could write one, so whatever it says is checked before it is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    /// What the comment is.
    pub kind: Kind,
    /// How far it is.
    pub state: State,
    /// The run that it belongs to. No other one changes it.
    pub run: u64,
    /// The commit up to which a review is done, also while the next one runs.
    pub done: Option<String>,
    /// The commit that a review is about.
    pub head: Option<String>,
    /// The request that is answered.
    pub request: Option<Place>,
}

impl Mark {
    /// The mark of a comment, if the bot made it.
    pub fn of(comment: &Value, bot: &str) -> Option<Self> {
        (github::author(comment) == bot)
            .then(|| Self::parse(github::text(comment, "body")))
            .flatten()
    }

    fn parse(body: &str) -> Option<Self> {
        let line = body.lines().next()?;
        let fields = line.trim().strip_prefix(BEGIN)?.strip_suffix(" -->")?;
        let field = |name: &str| {
            fields
                .split(' ')
                .filter_map(|field| field.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        let commit = |name| {
            field(name)
                .filter(|text| is_commit(text))
                .map(str::to_owned)
        };
        Some(Self {
            kind: named(&KINDS, field("kind")?)?,
            state: named(&STATES, field("state")?)?,
            run: field("run")?.parse().ok()?,
            done: commit("done"),
            head: commit("head"),
            request: field("request").and_then(Place::parse),
        })
    }
}

impl fmt::Display for Mark {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{BEGIN}kind={} state={} run={}",
            name(&KINDS, self.kind),
            name(&STATES, self.state),
            self.run
        )?;
        for (key, commit) in [("done", &self.done), ("head", &self.head)] {
            if let Some(commit) = commit {
                write!(formatter, " {key}={commit}")?;
            }
        }
        if let Some(request) = &self.request {
            write!(formatter, " request={request}")?;
        }
        formatter.write_str(" -->")
    }
}

fn named<T: Copy>(names: &[(T, &str)], text: &str) -> Option<T> {
    names
        .iter()
        .find(|(_, name)| *name == text)
        .map(|(value, _)| *value)
}

fn name<T: Copy + PartialEq>(names: &[(T, &'static str)], value: T) -> &'static str {
    names
        .iter()
        .find(|(known, _)| *known == value)
        .map_or("", |(_, name)| name)
}

/// Whether this is the full name of a commit.
pub fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Where a request stands.
#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub enum Place {
    /// In the text of the issue with this number.
    Issue(u64),
    /// In this comment of a conversation.
    Comment(u64),
    /// In this comment at a line.
    Line(u64),
    /// In the text of this review.
    Review(u64),
}

impl Place {
    fn parse(text: &str) -> Option<Self> {
        let (kind, number) = text.split_once(':')?;
        let number = number.parse().ok()?;
        match kind {
            "issue" => Some(Self::Issue(number)),
            "comment" => Some(Self::Comment(number)),
            "line" => Some(Self::Line(number)),
            "review" => Some(Self::Review(number)),
            _ => None,
        }
    }
}

impl fmt::Display for Place {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issue(number) => write!(formatter, "issue:{number}"),
            Self::Comment(number) => write!(formatter, "comment:{number}"),
            Self::Line(number) => write!(formatter, "line:{number}"),
            Self::Review(number) => write!(formatter, "review:{number}"),
        }
    }
}

/// What stands behind the bot's name on the first line that begins with it. Quotes and blocks of code
/// are not addressed to anybody.
pub fn request<'body>(body: &'body str, name: &str) -> Option<&'body str> {
    let mut open: Option<String> = None;
    for line in body.lines() {
        let within = open.is_some();
        open = harmless::fence(open.as_deref(), line);
        // Four spaces or a tab make a line code.
        if within || open.is_some() || line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        let line = line.trim();
        let Some((start, rest)) = line.split_at_checked(name.len()) else {
            continue;
        };
        if start.eq_ignore_ascii_case(name)
            && !rest.starts_with(|next: char| next.is_alphanumeric() || "-_/".contains(next))
        {
            return Some(rest.trim_start_matches([':', ',']).trim());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_mark_counts_only_in_a_comment_of_the_bot() {
        let mark = Mark {
            kind: Kind::Mention,
            state: State::Limit,
            run: 7,
            done: Some("a".repeat(40)),
            head: None,
            request: Some(Place::Line(5)),
        };
        let comment =
            |login: &str| json!({ "user": { "login": login }, "body": format!("{mark}\nText") });
        assert_eq!(Mark::of(&comment("bot"), "bot"), Some(mark.clone()));
        assert_eq!(Mark::of(&comment("mallory"), "bot"), None);
        let odd = json!({
            "user": { "login": "bot" },
            "body": "<!-- bcode-agents kind=review state=done run=1 done=main;x -->",
        });
        assert_eq!(Mark::of(&odd, "bot").expect("mark").done, None);
    }

    #[test]
    fn only_a_line_that_begins_with_the_name_is_a_request() {
        for (body, expected) in [
            ("/bcode review", Some("review")),
            ("Hi.\n/bcode, fix this\nThanks", Some("fix this")),
            ("/BCODE", Some("")),
            ("Try /bcode review", None),
            ("> /bcode review", None),
            ("```\n/bcode review\n```", None),
            ("    /bcode review", None),
            ("```\nx\n```\n/bcode go", Some("go")),
            ("/bcodex go", None),
            ("/bcode-other go", None),
            ("/bcöde", None),
        ] {
            assert_eq!(request(body, "/bcode"), expected, "{body:?}");
        }
        assert_eq!(request("@my-bot please", "@my-bot"), Some("please"));
    }
}
