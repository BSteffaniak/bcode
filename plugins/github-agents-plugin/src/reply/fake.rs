//! A simulated GitHub: what the stages ask it for, kept in memory, and a repository beside it.
use super::{
    Here,
    github::{GitHub, Refusal},
};
use crate::{agent::Agents, git::git};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

pub const REPOSITORY: &str = "o/r";
pub const BOT: &str = "github-actions[bot]";
/// The time that the simulated GitHub has.
pub const NOW: &str = "2026-12-27T12:00:00Z";
/// Before that, when everything was written that a test does not say otherwise about.
pub const BEFORE: &str = "2026-12-27T11:00:00Z";

#[derive(Default)]
pub struct Fake {
    pub roles: BTreeMap<String, &'static str>,
    pub users: Vec<&'static str>,
    pub issues: RefCell<BTreeMap<u64, Value>>,
    pub pulls: RefCell<BTreeMap<u64, Value>>,
    pub files: RefCell<BTreeMap<u64, Vec<Value>>>,
    /// Comments of conversations, with the number of their issue.
    pub comments: RefCell<Vec<(u64, Value)>>,
    /// Comments at lines, with the number of their pull request.
    pub at_lines: RefCell<Vec<(u64, Value)>>,
    pub reviews: RefCell<Vec<(u64, Value)>>,
    pub runs: RefCell<BTreeMap<u64, Value>>,
    pub artifacts: RefCell<Vec<Value>>,
    /// Whether a review with comments at lines is refused.
    pub refuses_lines: Cell<bool>,
    /// Whether everything that changes something is refused.
    pub is_down: Cell<bool>,
    /// Where the branches are.
    pub origin: PathBuf,
    next: Cell<u64>,
    /// How often it was asked.
    pub asked: Cell<usize>,
}

fn number(text: &str) -> u64 {
    text.parse().expect("number")
}

fn one(list: &RefCell<BTreeMap<u64, Value>>, text: &str) -> Result<Value, Refusal> {
    let list = list.borrow();
    list.get(&number(text))
        .map_or_else(|| refuse(404, "Not Found"), |it| Ok(it.clone()))
}

fn refuse<T>(status: u16, message: &str) -> Result<T, Refusal> {
    Err(Refusal {
        status,
        message: format!("{message} (HTTP {status})"),
    })
}

fn find(list: &[(u64, Value)], id: u64) -> Result<Value, Refusal> {
    list.iter()
        .find(|(_, it)| it["id"] == id)
        .map_or_else(|| refuse(404, "Not Found"), |(_, it)| Ok(it.clone()))
}

fn of(list: &[(u64, Value)], number: u64) -> Value {
    let found = list.iter().filter(|(thread, _)| *thread == number);
    found.map(|(_, it)| it.clone()).collect()
}

impl Fake {
    fn id(&self) -> u64 {
        self.next.set(self.next.get() + 1);
        1000 + self.next.get()
    }

    /// Adds a comment to a conversation.
    pub fn comment(&self, number: u64, login: &str, body: &str) -> u64 {
        let id = self.id();
        let comment = json!({
            "id": id, "body": body, "user": { "login": login, "type": "User" },
            "created_at": BEFORE, "updated_at": BEFORE,
            "issue_url": format!("https://api.github.com/repos/o/r/issues/{number}"),
            "html_url": format!("https://github.com/o/r/issues/{number}#issuecomment-{id}"),
        });
        self.comments.borrow_mut().push((number, comment));
        id
    }

    /// Adds a comment at a line.
    pub fn at_line(&self, number: u64, login: &str, body: &str, root: Option<u64>) -> u64 {
        let id = self.id();
        let mut comment = json!({
            "id": id, "body": body, "user": { "login": login, "type": "User" },
            "created_at": BEFORE, "updated_at": BEFORE, "path": "a.rs", "line": 2,
            "diff_hunk": "@@ -1 +1,2 @@",
            "pull_request_url": format!("https://api.github.com/repos/o/r/pulls/{number}"),
            "html_url": format!("https://github.com/o/r/pull/{number}#discussion_r{id}"),
        });
        if let Some(root) = root {
            comment["in_reply_to_id"] = json!(root);
        }
        self.at_lines.borrow_mut().push((number, comment));
        id
    }

    /// What the bot says in this conversation.
    pub fn said(&self, number: u64) -> Vec<String> {
        bodies(&self.comments.borrow(), number)
    }

    /// What the bot says at the lines of this pull request.
    pub fn said_at_lines(&self, number: u64) -> Vec<String> {
        bodies(&self.at_lines.borrow(), number)
    }

    pub fn remove(&self, id: u64) {
        self.comments.borrow_mut().retain(|(_, it)| it["id"] != id);
        self.at_lines.borrow_mut().retain(|(_, it)| it["id"] != id);
    }

    fn change(list: &RefCell<Vec<(u64, Value)>>, id: u64, body: &Value) -> Result<Value, Refusal> {
        let mut list = list.borrow_mut();
        let found = list.iter_mut().find(|(_, it)| it["id"] == id);
        found.map_or_else(
            || refuse(404, "Not Found"),
            |(_, it)| {
                it["body"] = body["body"].clone();
                it["updated_at"] = json!(NOW);
                Ok(it.clone())
            },
        )
    }

    fn about_pulls(
        &self,
        method: &str,
        parts: &[&str],
        query: &str,
        body: &Value,
    ) -> Result<Value, Refusal> {
        match (method, parts) {
            ("PATCH", ["pulls", "comments", id]) => Self::change(&self.at_lines, number(id), body),
            ("GET", ["pulls", "comments", comment]) => {
                find(&self.at_lines.borrow(), number(comment))
            }
            ("GET", ["pulls", pull]) => one(&self.pulls, pull),
            ("GET", ["pulls", pull, "comments"]) => Ok(of(&self.at_lines.borrow(), number(pull))),
            ("POST", ["pulls", pull, "comments", root, "replies"]) => {
                let words = body["body"].as_str().expect("body");
                let id = self.at_line(number(pull), BOT, words, Some(number(root)));
                find(&self.at_lines.borrow(), id)
            }
            ("GET", ["pulls", pull, "files"]) => {
                Ok(self.files.borrow().get(&number(pull)).cloned().into())
            }
            ("GET", ["pulls", pull, "reviews"]) => Ok(of(&self.reviews.borrow(), number(pull))),
            ("GET", ["pulls", pull, "reviews", id]) => {
                let _ = number(pull);
                find(&self.reviews.borrow(), number(id))
            }
            ("POST", ["pulls", pull, "reviews"]) => {
                let comments = body["comments"].as_array().expect("comments");
                if self.refuses_lines.get() && !comments.is_empty() {
                    return refuse(422, "Line could not be resolved");
                }
                for comment in comments {
                    let words = comment["body"].as_str().expect("body");
                    let id = self.at_line(number(pull), BOT, words, None);
                    let mut all = self.at_lines.borrow_mut();
                    let (_, last) = all.last_mut().expect("comment");
                    assert_eq!(last["id"], id);
                    last["path"] = comment["path"].clone();
                    last["line"] = comment["line"].clone();
                }
                let mut review = body.clone();
                review["id"] = json!(self.id());
                review["user"] = json!({ "login": BOT });
                review["submitted_at"] = json!(NOW);
                self.reviews.borrow_mut().push((number(pull), review));
                Ok(Value::Null)
            }
            ("GET", ["pulls"]) => {
                let field = |name| query.split('&').find_map(|it| it.strip_prefix(name));
                let head = field("head=o:");
                let state = field("state=");
                let per_page = field("per_page=")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(100);
                let page = field("page=")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(1);
                let pulls = self.pulls.borrow();
                let found = pulls
                    .values()
                    .filter(|pull| {
                        head.is_none_or(|head| pull["head"]["ref"] == head)
                            && state.is_none_or(|state| state == "all" || pull["state"] == state)
                    })
                    .skip(page.saturating_sub(1) * per_page)
                    .take(per_page);
                Ok(found.cloned().collect())
            }
            ("POST", ["pulls"]) => {
                let id = self.id();
                let head = body["head"].as_str().expect("head");
                let mut pull = body.clone();
                pull["number"] = json!(id);
                pull["state"] = json!("open");
                pull["head"] = json!({
                    "ref": head, "sha": self.branch(head).expect("branch"),
                    "repo": { "full_name": REPOSITORY },
                });
                self.pulls.borrow_mut().insert(id, pull.clone());
                Ok(pull)
            }
            other => panic!("the simulated GitHub does not know {other:?}"),
        }
    }

    fn branch(&self, name: &str) -> Option<String> {
        git(
            &self.origin,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ],
        )
        .ok()
        .map(|commit| commit.trim().to_owned())
    }
}

fn bodies(list: &[(u64, Value)], number: u64) -> Vec<String> {
    list.iter()
        .filter(|(thread, it)| *thread == number && it["user"]["login"] == BOT)
        .map(|(_, it)| it["body"].as_str().unwrap_or_default().to_owned())
        .collect()
}

impl GitHub for Fake {
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Refusal> {
        self.asked.set(self.asked.get() + 1);
        if method != "GET" && self.is_down.get() {
            return refuse(503, "Unavailable");
        }
        let (path, query) = path.split_once('?').unwrap_or((path, ""));
        let parts: Vec<_> = path.split('/').collect();
        if let ["users", login] = parts[..] {
            return if self.users.contains(&login) {
                Ok(json!({ "login": login }))
            } else {
                refuse(404, "Not Found")
            };
        }
        assert_eq!(parts[..3], ["repos", "o", "r"], "{path}");
        let none = Value::Null;
        let body = body.unwrap_or(&none);
        match (method, &parts[3..]) {
            ("GET", []) => Ok(json!({ "default_branch": "main" })),
            ("GET", ["collaborators", login, "permission"]) => match self.roles.get(*login) {
                Some(&"broken") => refuse(500, "Server Error"),
                role => Ok(json!({
                    "permission": role.copied().unwrap_or("read"),
                    "role_name": role.copied().unwrap_or("read"),
                })),
            },
            ("GET", ["issues", issue]) => one(&self.issues, issue),
            ("GET", ["issues", "comments", comment]) => {
                find(&self.comments.borrow(), number(comment))
            }
            ("GET", ["issues", issue, "comments"]) => {
                Ok(of(&self.comments.borrow(), number(issue)))
            }
            ("POST", ["issues", issue, "comments"]) => {
                let id = self.comment(number(issue), BOT, body["body"].as_str().expect("body"));
                find(&self.comments.borrow(), id)
            }
            ("PATCH", ["issues", "comments", id]) => Self::change(&self.comments, number(id), body),
            ("DELETE", [_, "comments", id]) => {
                self.remove(number(id));
                Ok(Value::Null)
            }
            ("GET", ["git", "matching-refs", "heads", rest @ ..]) => {
                let prefix = format!("refs/heads/{}*", rest.join("/"));
                let format = "--format=%(refname) %(objectname)";
                let refs = git(&self.origin, &["for-each-ref", format, &prefix]).expect("refs");
                Ok(refs
                    .lines()
                    .filter_map(|line| line.split_once(' '))
                    .map(|(name, commit)| json!({ "ref": name, "object": { "sha": commit } }))
                    .collect())
            }
            ("GET", ["git", "ref", "heads", name]) => {
                Ok(json!({ "object": { "sha": self.branch(name) } }))
            }
            ("GET", ["actions", "runs", run]) => one(&self.runs, run),
            ("GET", ["actions", "artifacts"]) => {
                let field = |name| query.split('&').find_map(|it| it.strip_prefix(name));
                let page = number(field("page=").expect("page"));
                let list = self.artifacts.borrow();
                let found = list
                    .iter()
                    .rev()
                    .filter(|it| it["name"] == field("name=").expect("name"))
                    .skip((usize::try_from(page).expect("page") - 1) * 100)
                    .take(100);
                Ok(json!({ "artifacts": found.cloned().collect::<Vec<_>>() }))
            }
            (_, ["pulls", ..]) => self.about_pulls(method, &parts[3..], query, body),
            other => panic!("the simulated GitHub does not know {other:?}"),
        }
    }
}

/// GitHub, a checkout of its repository, and an agent.
pub struct World {
    pub github: Fake,
    pub root: PathBuf,
    pub place: tempfile::TempDir,
}

/// A repository with one commit, in which `ann` may write, `max` maintain, and `eve` nothing.
pub fn world() -> World {
    let place = tempfile::tempdir().expect("place");
    let origin = place.path().join("origin");
    let root = place.path().join("root");
    std::fs::create_dir(&origin).expect("origin");
    for arguments in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "t"],
        &["config", "user.email", "t@example.invalid"],
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
        &["config", "receive.denyCurrentBranch", "ignore"],
    ] {
        git(&origin, arguments).expect("git");
    }
    let world = World {
        github: Fake {
            roles: [("ann", "write"), ("max", "maintain"), ("tri", "triage")]
                .map(|(login, role)| (login.to_owned(), role))
                .into(),
            users: vec!["octocat"],
            origin,
            ..Fake::default()
        },
        root,
        place,
    };
    world.commit("main", &[("a.rs", "fn a() {}\n"), ("b.rs", "fn b() {}\n")]);
    let to = world.root.display().to_string();
    git(&world.github.origin, &["clone", "-q", ".", &to]).expect("clone");
    for run in 1..=9 {
        world.run(run, "in_progress", 7);
    }
    world
}

impl World {
    /// Commits files to a branch of the origin, which begins at `main` when it is new.
    pub fn commit(&self, branch: &str, files: &[(&str, &str)]) -> String {
        let origin = &self.github.origin;
        if self.github.branch(branch).is_some() {
            git(origin, &["checkout", "-q", "-f", branch]).expect("checkout");
        } else if branch != "main" {
            git(origin, &["checkout", "-q", "-f", "-b", branch, "main"]).expect("branch");
        }
        for (name, text) in files {
            let path = origin.join(name);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("directory");
            std::fs::write(path, text).expect("file");
        }
        git(origin, &["add", "-A"]).expect("add");
        git(origin, &["commit", "-q", "-m", "c"]).expect("commit");
        self.github.branch(branch).expect("commit")
    }

    /// Opens a pull request from a branch, or tells GitHub of its newest commit.
    pub fn pull(&self, number: u64, login: &str, from: &str, branch: &str) -> String {
        let head = self.github.branch(branch).expect("branch");
        let names = self.origin(&["diff", "--name-only", &format!("main...{branch}")]);
        let files = names.lines().map(|name| {
            let patch = self.origin(&["diff", &format!("main...{branch}"), "--", name]);
            let from = patch.find("@@").unwrap_or_default();
            json!({ "filename": name, "changes": 2, "patch": &patch[from..] })
        });
        let files: Vec<_> = files.collect();
        let pull = json!({
            "number": number, "state": "open", "draft": false, "title": "T", "body": "B",
            "html_url": format!("https://github.com/o/r/pull/{number}"),
            "user": { "login": login }, "changed_files": files.len(), "created_at": BEFORE,
            "head": { "sha": head, "ref": branch, "repo": { "full_name": from } },
            "base": { "sha": self.github.branch("main"), "ref": "main" },
        });
        self.github.files.borrow_mut().insert(number, files);
        self.github.pulls.borrow_mut().insert(number, pull);
        head
    }

    pub fn issue(&self, number: u64, login: &str, body: &str) {
        let issue = json!({
            "number": number, "title": "I", "body": body, "created_at": BEFORE,
            "user": { "login": login, "type": "User" },
        });
        self.github.issues.borrow_mut().insert(number, issue);
    }

    pub fn run(&self, run: u64, status: &str, workflow: u64) {
        let run_ = json!({
            "id": run, "status": status, "workflow_id": workflow, "event": "issue_comment",
            "head_repository": { "full_name": REPOSITORY },
        });
        self.github.runs.borrow_mut().insert(run, run_);
    }

    /// Remembers that a run began at this time.
    pub fn began(&self, name: &str, run: u64, at: &str) {
        self.github.artifacts.borrow_mut().push(json!({
            "name": name, "created_at": at, "workflow_run": { "id": run },
        }));
    }

    pub fn origin(&self, arguments: &[&str]) -> String {
        git(&self.github.origin, arguments).expect("git")
    }

    pub fn here(&self, run: u64) -> Here<'_> {
        Here {
            github: &self.github,
            runs: &self.github,
            repository: REPOSITORY.to_owned(),
            bot: BOT.to_owned(),
            run,
            page: format!("https://github.com/o/r/actions/runs/{run}"),
            now: super::moment(NOW).expect("time"),
        }
    }

    /// An agent that runs this shell script, with the request in `$request`. What it says goes
    /// through `say`.
    pub fn agents(&self, script: &str) -> Agents {
        let program = self.place.path().join("agent");
        let text = format!(
            "#!/bin/bash\nrequest=$(cat)\nsay() {{ python3 -c 'import json, sys; \
             print(json.dumps({{\"is_error\": False, \"result\": \"<result>\" + sys.argv[1] + \
             \"</result>\", \"total_cost_usd\": 0.5}}))' \"$1\"; }}\nrefuse() {{ printf \
             '{{\"is_error\":true,\"result\":\"%s\"}}' \"$1\"; }}\n{script}\n"
        );
        std::fs::write(&program, text).expect("agent");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).expect("mode");
        Agents {
            program,
            model: None,
            time: Duration::from_secs(60),
            writes: true,
        }
    }

    pub fn fresh(&self, name: &str) -> PathBuf {
        let place = self.place.path().join(name);
        assert!(!Path::new(&place).exists());
        place
    }
}

/// The event of a new comment in a conversation.
pub fn comment_event(world: &World, number: u64, comment: u64, is_pull: bool) -> Value {
    let comment = find(&world.github.comments.borrow(), comment).expect("comment");
    let mut issue = if is_pull {
        json!({
            "number": number, "title": "T", "body": "B", "created_at": BEFORE, "user": { "login": "eve" },
        })
    } else {
        world.github.issues.borrow()[&number].clone()
    };
    if is_pull {
        issue["pull_request"] = json!({});
    }
    json!({ "action": "created", "sender": comment["user"], "comment": comment, "issue": issue })
}
