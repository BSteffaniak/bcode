//! Labelled report pairs of realistic agent friction: an existing item's report, and a later
//! report that either duplicates it or is a distinct problem.

/// Whether a pair describes one problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Label {
    /// The same problem.
    Duplicate,
    /// Different problems.
    Distinct,
}

/// A report as an agent files it.
#[derive(Debug, Clone, Copy)]
pub struct FixtureReport {
    pub title: &'static str,
    pub what: &'static str,
    pub evidence: Option<&'static str>,
    pub area: Option<&'static str>,
    pub hint: Option<&'static str>,
}

/// A labelled pair.
#[derive(Debug, Clone, Copy)]
pub struct Pair {
    pub name: &'static str,
    pub label: Label,
    /// The app of the later report; the existing item is always `bcode`.
    pub app: &'static str,
    pub existing: FixtureReport,
    pub incoming: FixtureReport,
}

const fn report(
    title: &'static str,
    what: &'static str,
    evidence: Option<&'static str>,
    area: Option<&'static str>,
    hint: Option<&'static str>,
) -> FixtureReport {
    FixtureReport {
        title,
        what,
        evidence,
        area,
        hint,
    }
}

const fn pair(
    name: &'static str,
    label: Label,
    existing: FixtureReport,
    incoming: FixtureReport,
) -> Pair {
    Pair {
        name,
        label,
        app: "bcode",
        existing,
        incoming,
    }
}

const fn pair_for_app(
    name: &'static str,
    app: &'static str,
    label: Label,
    existing: FixtureReport,
    incoming: FixtureReport,
) -> Pair {
    Pair {
        name,
        label,
        app,
        existing,
        incoming,
    }
}

use Label::{Distinct, Duplicate};

/// Every labelled pair.
pub const PAIRS: &[Pair] = &[
    // Duplicates sharing an exact fingerprint.
    pair(
        "page_create missing, hint spellings differ",
        Duplicate,
        report(
            "page_create tool not offered in build profile",
            "The instructions told me to publish the plan with page_create, but the tool was not in my tool list.",
            None,
            Some("tools"),
            Some("missing_tool: page_create"),
        ),
        report(
            "Cannot create a page: tool missing",
            "Tried to make a page as the system prompt suggests; there is no `page_create` tool offered to this agent.",
            None,
            Some("Tools"),
            Some("tool_unavailable:page_create"),
        ),
    ),
    pair(
        "shell.run panic from detector",
        Duplicate,
        report(
            "shell.run panicked",
            "The shell tool crashed while running cargo test.",
            Some(
                "thread 'tool-worker' panicked at packages/shell/src/run.rs:212:9: called `Option::unwrap()` on a `None` value",
            ),
            Some("tools"),
            Some("tool_error:shell.run:panic"),
        ),
        report(
            "shell.run panicked again",
            "Running a long command made the shell tool panic.",
            Some(
                "thread 'tool-worker' panicked at /home/ci/bcode/packages/shell/src/run.rs:212:9: called `Option::unwrap()` on a `None` value",
            ),
            None,
            Some("tool_error:shell.run:panic"),
        ),
    ),
    pair(
        "page_update schema, synonym hint",
        Duplicate,
        report(
            "page_update rejects a valid body",
            "page_update rejected my arguments even though they match the documented schema.",
            Some(
                "error: invalid arguments for page_update: missing field `blocks` at line 1 column 52",
            ),
            Some("tools"),
            Some("schema_rejected:page_update"),
        ),
        report(
            "Schema error calling page_update",
            "Passing a markdown body to page_update fails schema validation.",
            Some(
                "error: invalid arguments for page_update: missing field `blocks` at line 1 column 88",
            ),
            Some("tools"),
            Some("invalid_args page_update"),
        ),
    ),
    pair(
        "bcode.page plugin load failure, separator variants",
        Duplicate,
        report(
            "bcode.page plugin fails to load",
            "On startup the page plugin did not load, so no page tools were available.",
            Some("failed to load plugin bcode.page: undefined symbol: bcode_plugin_entry_v3"),
            Some("plugins"),
            Some("plugin_load_failed:bcode.page"),
        ),
        report(
            "Page plugin not loaded",
            "The bcode.page plugin failed during startup after upgrading.",
            Some("failed to load plugin bcode.page: undefined symbol: bcode_plugin_entry_v4"),
            None,
            Some("Plugin-Load-Failed / bcode.page"),
        ),
    ),
    pair(
        "web_fetch missing, inferred from text",
        Duplicate,
        report(
            "web_fetch wasn't in the tool list",
            "I needed to read the release notes but `web_fetch` wasn't in the tool list for this profile.",
            None,
            None,
            None,
        ),
        report(
            "Could not fetch docs",
            "Tried to call the web_fetch tool to read a URL but it is not offered here.",
            None,
            None,
            None,
        ),
    ),
    pair(
        "feedback.note missing, hint vs inference",
        Duplicate,
        report(
            "feedback.note not available",
            "Wanted to add a note to an item; feedback.note is not available in plan mode.",
            None,
            Some("feedback"),
            Some("tool-unavailable: `feedback.note`"),
        ),
        report(
            "Unknown tool feedback.note",
            "The model called feedback.note and got unknown tool back.",
            Some("error: unknown tool `feedback.note`"),
            None,
            None,
        ),
    ),
    pair(
        "filesystem.read timeout from detector",
        Duplicate,
        report(
            "filesystem.read timed out",
            "Reading a large log file timed out.",
            Some("error: tool filesystem.read timed out after 30000 ms"),
            None,
            Some("tool_error:filesystem.read:timeout"),
        ),
        report(
            "filesystem.read timeout on big file",
            "filesystem.read hit its timeout on a 40 MB file.",
            Some("error: tool filesystem.read timed out after 30000 ms"),
            None,
            Some("tool_error:filesystem.read:timeout"),
        ),
    ),
    pair(
        "shell.run schema, upper case hint",
        Duplicate,
        report(
            "shell.run rejects timeout argument",
            "shell.run rejected `timeout_ms` although the tool description lists it.",
            Some("error: unknown field `timeout_ms`, expected one of `command`, `cwd`"),
            None,
            Some("schema:shell.run"),
        ),
        report(
            "timeout_ms not accepted by shell.run",
            "Passing timeout_ms to the shell.run tool fails validation.",
            Some("error: unknown field `timeout_ms`, expected one of `command`, `cwd`"),
            None,
            Some("SCHEMA_REJECTED shell.run"),
        ),
    ),
    // Duplicates without an exact fingerprint.
    pair(
        "shell.run timeouts on cargo test",
        Duplicate,
        report(
            "shell.run times out on cargo test",
            "Running cargo test through shell.run always stops after two minutes, before the suite finishes.",
            Some("Error: command timed out after 120 seconds"),
            Some("tools"),
            Some("workaround"),
        ),
        report(
            "cargo test killed by shell.run timeout",
            "The shell.run tool kills cargo test before it completes; had to split the suite.",
            Some("Error: command timed out after 120 seconds"),
            Some("tools"),
            Some("workaround"),
        ),
    ),
    pair(
        "filesystem.read truncation",
        Duplicate,
        report(
            "filesystem.read truncates large files",
            "filesystem.read cut the file off after 2000 lines without saying so.",
            Some("output truncated at 2000 lines"),
            Some("tools"),
            Some("truncated: filesystem.read"),
        ),
        report(
            "Silent truncation in filesystem.read",
            "Reading packages/session/src/store.rs with filesystem.read stopped at 2000 lines and gave no hint more existed.",
            Some("output truncated at 2000 lines"),
            Some("tools"),
            Some("output_truncated:filesystem.read"),
        ),
    ),
    pair(
        "feedback.note permission prompts",
        Duplicate,
        report(
            "Permission prompt for every feedback.note",
            "Each call to feedback.note asks for permission, interrupting the turn.",
            None,
            Some("permissions"),
            Some("permission: feedback.note"),
        ),
        report(
            "feedback.note keeps prompting",
            "I get a permission prompt each time I call feedback.note even after allowing it once.",
            None,
            Some("permissions"),
            Some("permissions feedback.note"),
        ),
    ),
    pair(
        "docs mention --no-sandbox flag",
        Duplicate,
        report(
            "Docs mention a --no-sandbox flag that does not exist",
            "docs/agents.md tells agents to pass --no-sandbox to bcode run, but the flag is rejected.",
            Some("error: unexpected argument '--no-sandbox' found"),
            Some("docs"),
            Some("docs: --no-sandbox"),
        ),
        report(
            "--no-sandbox flag in docs is not real",
            "Following docs/agents.md, bcode run --no-sandbox fails because the flag is unknown.",
            Some("error: unexpected argument '--no-sandbox' found"),
            Some("docs"),
            Some("doc_mismatch --no-sandbox"),
        ),
    ),
    pair(
        "E0277 from cargo check via shell.run",
        Duplicate,
        report(
            "Generated code fails with E0277",
            "After page_update rewrote the example, cargo check fails with E0277 in packages/page/src/render.rs.",
            Some(
                "error[E0277]: the trait bound `Block: Serialize` is not satisfied --> packages/page/src/render.rs:41:5",
            ),
            None,
            None,
        ),
        report(
            "E0277 in render.rs after page_update",
            "cargo check reports E0277 in /Users/dev/bcode/packages/page/src/render.rs:44:5 once page_update has run.",
            Some(
                "error[E0277]: the trait bound `Block: Serialize` is not satisfied --> /Users/dev/bcode/packages/page/src/render.rs:44:5",
            ),
            None,
            None,
        ),
    ),
    pair(
        "docs/tui-rendering.md stale with different checkouts",
        Duplicate,
        report(
            "tui-rendering doc references a removed helper",
            "docs/tui-rendering.md says to use wrap_lines, which no longer exists.",
            None,
            Some("docs"),
            Some("docs_mismatch:docs/tui-rendering.md"),
        ),
        report(
            "Stale helper in TUI rendering doc",
            "/home/braden/GitHub/bcode/docs/tui-rendering.md:12 still recommends wrap_lines; that helper was removed.",
            None,
            Some("docs"),
            Some("docs_mismatch:docs/tui-rendering.md"),
        ),
    ),
    pair(
        "web_fetch HTTP 429",
        Duplicate,
        report(
            "web_fetch rate limited",
            "web_fetch returned status 429 for every docs.rs page after a few requests.",
            Some("request failed with status 429: Too Many Requests"),
            Some("tools"),
            None,
        ),
        report(
            "Too many requests from web_fetch",
            "After three lookups web_fetch got status 429 and I could not read more crate docs.",
            Some("request failed with status 429: Too Many Requests"),
            Some("tools"),
            None,
        ),
    ),
    pair(
        "provider invalid_request on long tool results",
        Duplicate,
        report(
            "Provider rejects turn with invalid_request",
            "After a large filesystem.read result the provider returned invalid_request and the turn ended.",
            Some(
                "provider error: invalid_request: prompt is too long: 213004 tokens > 200000 maximum",
            ),
            Some("provider"),
            None,
        ),
        report(
            "Turn aborted: invalid_request prompt too long",
            "The provider answered invalid_request once filesystem.read output pushed the prompt over the limit.",
            Some(
                "provider error: invalid_request: prompt is too long: 208311 tokens > 200000 maximum",
            ),
            Some("provider"),
            None,
        ),
    ),
    pair(
        "bcode.feedback plugin failure without hint",
        Duplicate,
        report(
            "Feedback plugin failed at startup",
            "bcode.feedback did not load, so feedback tools were missing.",
            Some("failed to load plugin bcode.feedback: database is locked (code 5)"),
            None,
            None,
        ),
        report(
            "bcode.feedback load failure",
            "The bcode.feedback plugin failed to start with a locked database.",
            Some("failed to load plugin bcode.feedback: database is locked (code 5)"),
            None,
            None,
        ),
    ),
    pair(
        "shell.run output truncated",
        Duplicate,
        report(
            "shell.run output cut at 30000 bytes",
            "Long cargo test output from shell.run is truncated in the middle of the failure list.",
            Some("[output truncated: 30000 of 182311 bytes shown]"),
            Some("tools"),
            Some("truncated shell.run"),
        ),
        report(
            "Truncated test failures from shell.run",
            "shell.run truncated the cargo test output so the failing test names were missing.",
            Some("[output truncated: 30000 of 96112 bytes shown]"),
            Some("tools"),
            Some("output-truncated: shell.run"),
        ),
    ),
    pair(
        "filesystem.write permission denied on target",
        Duplicate,
        report(
            "filesystem.write denied in target dir",
            "filesystem.write could not write target/tmp/out.json.",
            Some("error: permission denied (os error 13): target/tmp/out.json"),
            Some("permissions"),
            None,
        ),
        report(
            "Cannot write target/tmp/out.json",
            "Writing ./target/tmp/out.json with filesystem.write is denied.",
            Some("error: permission denied (os error 13): ./target/tmp/out.json"),
            Some("permissions"),
            None,
        ),
    ),
    pair(
        "agent_defaults.build_tools misses page tools",
        Duplicate,
        report(
            "build_tools config lacks page tools",
            "The agent_defaults.build_tools config key does not include page_create, so build agents cannot publish.",
            None,
            Some("config"),
            Some("docs_mismatch: agent_defaults.build_tools"),
        ),
        report(
            "page_create absent from agent_defaults.build_tools",
            "Docs say build agents can publish pages, but the agent_defaults.build_tools setting leaves out page_create.",
            None,
            Some("config"),
            Some("docs mismatch agent_defaults.build_tools"),
        ),
    ),
    pair(
        "confusing page_list ordering, paraphrased",
        Duplicate,
        report(
            "page_list order is confusing",
            "page_list returns pages in an order that is neither by title nor by date.",
            None,
            Some("tools"),
            Some("confusing: page_list"),
        ),
        report(
            "Unclear sort order in page_list",
            "The page_list tool output looks randomly ordered, I expected newest first.",
            None,
            Some("tools"),
            Some("confusing_output:page_list"),
        ),
    ),
    pair(
        "repeated cargo fmt workaround, paraphrased",
        Duplicate,
        report(
            "Must run cargo fmt after every page_update",
            "page_update leaves Rust snippets unformatted, so I run cargo fmt through shell.run each time.",
            None,
            None,
            Some("workaround: cargo fmt after page_update"),
        ),
        report(
            "Formatting workaround after page_update",
            "Every page_update needs a follow-up cargo fmt via shell.run because the code blocks come back unformatted.",
            None,
            None,
            Some("workaround"),
        ),
    ),
    // Distinct pairs that share vocabulary.
    pair(
        "page_create vs page_update missing",
        Distinct,
        report(
            "page_create tool not offered",
            "The prompt says to publish with page_create but the tool is not in my tool list.",
            None,
            Some("tools"),
            Some("tool_unavailable:page_create"),
        ),
        report(
            "page_update tool not offered",
            "The prompt says to edit pages with page_update but the tool is not in my tool list.",
            None,
            Some("tools"),
            Some("tool_unavailable:page_update"),
        ),
    ),
    pair(
        "page_create vs page_update missing, inferred",
        Distinct,
        report(
            "page_create wasn't in the tool list",
            "Instructions mention `page_create` but it wasn't in the tool list.",
            None,
            None,
            None,
        ),
        report(
            "page_update wasn't in the tool list",
            "Instructions mention `page_update` but it wasn't in the tool list.",
            None,
            None,
            None,
        ),
    ),
    pair(
        "shell.run timeout vs panic",
        Distinct,
        report(
            "shell.run times out on cargo test",
            "Running cargo test through shell.run stops after two minutes.",
            Some("Error: command timed out after 120 seconds"),
            Some("tools"),
            None,
        ),
        report(
            "shell.run panicked",
            "shell.run crashed while running cargo test.",
            Some(
                "thread 'tool-worker' panicked at packages/shell/src/run.rs:212:9: called `Option::unwrap()` on a `None` value",
            ),
            Some("tools"),
            Some("tool_error:shell.run:panic"),
        ),
    ),
    pair(
        "truncation in filesystem.read vs shell.run",
        Distinct,
        report(
            "filesystem.read truncates large files",
            "filesystem.read cut the file off after 2000 lines without saying so.",
            Some("output truncated at 2000 lines"),
            Some("tools"),
            Some("truncated: filesystem.read"),
        ),
        report(
            "shell.run truncates large output",
            "shell.run cut the output off after 2000 lines without saying so.",
            Some("output truncated at 2000 lines"),
            Some("tools"),
            Some("truncated: shell.run"),
        ),
    ),
    pair(
        "plugin load failure of different plugins",
        Distinct,
        report(
            "bcode.page plugin fails to load",
            "On startup the plugin did not load.",
            Some("failed to load plugin bcode.page: undefined symbol: bcode_plugin_entry_v3"),
            Some("plugins"),
            Some("plugin_load_failed:bcode.page"),
        ),
        report(
            "bcode.feedback plugin fails to load",
            "On startup the plugin did not load.",
            Some("failed to load plugin bcode.feedback: undefined symbol: bcode_plugin_entry_v3"),
            Some("plugins"),
            Some("plugin_load_failed:bcode.feedback"),
        ),
    ),
    pair(
        "plugin load failure of different plugins, no hints",
        Distinct,
        report(
            "Plugin fails to load",
            "bcode.page did not load at startup.",
            Some("failed to load plugin bcode.page: undefined symbol: bcode_plugin_entry_v3"),
            None,
            None,
        ),
        report(
            "Plugin fails to load",
            "bcode.feedback did not load at startup.",
            Some("failed to load plugin bcode.feedback: undefined symbol: bcode_plugin_entry_v3"),
            None,
            None,
        ),
    ),
    pair(
        "permission prompts for different tools",
        Distinct,
        report(
            "Permission prompt for every feedback.note",
            "Each call to feedback.note asks for permission, interrupting the turn.",
            None,
            Some("permissions"),
            Some("permission: feedback.note"),
        ),
        report(
            "Permission prompt for every shell.run",
            "Each call to shell.run asks for permission, interrupting the turn.",
            None,
            Some("permissions"),
            Some("permission: shell.run"),
        ),
    ),
    pair(
        "docs mention different missing flags",
        Distinct,
        report(
            "Docs mention a --no-sandbox flag that does not exist",
            "The agent guide tells agents to pass --no-sandbox to bcode run, but the flag is rejected.",
            Some("error: unexpected argument '--no-sandbox' found"),
            Some("docs"),
            Some("docs: --no-sandbox"),
        ),
        report(
            "Docs mention a --profile-dir flag that does not exist",
            "The agent guide tells agents to pass --profile-dir to bcode run, but the flag is rejected.",
            Some("error: unexpected argument '--profile-dir' found"),
            Some("docs"),
            Some("docs: --profile-dir"),
        ),
    ),
    pair(
        "different rustc error codes",
        Distinct,
        report(
            "Generated code fails with E0277",
            "After page_update rewrote the example, cargo check fails in packages/page/src/render.rs.",
            Some(
                "error[E0277]: the trait bound `Block: Serialize` is not satisfied --> packages/page/src/render.rs:41:5",
            ),
            None,
            None,
        ),
        report(
            "Generated code fails with E0308",
            "After page_update rewrote the example, cargo check fails in packages/page/src/render.rs.",
            Some("error[E0308]: mismatched types --> packages/page/src/render.rs:41:5"),
            None,
            None,
        ),
    ),
    pair(
        "confusing output in different files",
        Distinct,
        report(
            "Confusing diff output for lib.rs",
            "The edit tool showed a confusing diff for packages/feedback/src/lib.rs with duplicated hunks.",
            None,
            Some("tools"),
            Some("confusing_output"),
        ),
        report(
            "Confusing diff output for lib.rs",
            "The edit tool showed a confusing diff for packages/session/src/lib.rs with duplicated hunks.",
            None,
            Some("tools"),
            Some("confusing_output"),
        ),
    ),
    pair(
        "same tool, schema vs unavailable",
        Distinct,
        report(
            "page_create rejects a title",
            "page_create rejected my title argument against its schema.",
            Some("error: invalid arguments for page_create: title: expected string"),
            Some("tools"),
            Some("schema_rejected:page_create"),
        ),
        report(
            "page_create not offered",
            "page_create was not offered to this agent at all.",
            None,
            Some("tools"),
            Some("tool_unavailable:page_create"),
        ),
    ),
    pair(
        "web_fetch 429 vs 404",
        Distinct,
        report(
            "web_fetch rate limited",
            "web_fetch returned status 429 for docs.rs pages.",
            Some("request failed with status 429: Too Many Requests"),
            Some("tools"),
            None,
        ),
        report(
            "web_fetch not found",
            "web_fetch returned status 404 for docs.rs pages that exist in a browser.",
            Some("request failed with status 404: Not Found"),
            Some("tools"),
            None,
        ),
    ),
    pair(
        "different config keys",
        Distinct,
        report(
            "build_tools config lacks page tools",
            "The agent_defaults.build_tools config key does not include page tools.",
            None,
            Some("config"),
            Some("docs_mismatch: agent_defaults.build_tools"),
        ),
        report(
            "plan_tools config lacks page tools",
            "The agent_defaults.plan_tools config key does not include page tools.",
            None,
            Some("config"),
            Some("docs_mismatch: agent_defaults.plan_tools"),
        ),
    ),
    pair(
        "filesystem.read truncated vs missing",
        Distinct,
        report(
            "filesystem.read truncates large files",
            "filesystem.read cut the file off after 2000 lines.",
            Some("output truncated at 2000 lines"),
            Some("tools"),
            Some("truncated: filesystem.read"),
        ),
        report(
            "filesystem.read missing in plan profile",
            "filesystem.read is not offered in the plan profile.",
            None,
            Some("tools"),
            None,
        ),
    ),
    pair_for_app(
        "same text, different app",
        "bmux",
        Distinct,
        report(
            "shell.run times out on cargo test",
            "Running cargo test through shell.run always stops after two minutes.",
            Some("Error: command timed out after 120 seconds"),
            Some("tools"),
            Some("tool_error:shell.run:timeout"),
        ),
        report(
            "shell.run times out on cargo test",
            "Running cargo test through shell.run always stops after two minutes.",
            Some("Error: command timed out after 120 seconds"),
            Some("tools"),
            Some("tool_error:shell.run:timeout"),
        ),
    ),
    pair(
        "timeouts in different tools share a template",
        Distinct,
        report(
            "shell.run timed out",
            "A long command timed out.",
            Some("error: tool shell.run timed out after 30000 ms"),
            None,
            None,
        ),
        report(
            "filesystem.read timed out",
            "Reading a long file timed out.",
            Some("error: tool filesystem.read timed out after 30000 ms"),
            None,
            None,
        ),
    ),
    pair(
        "permission friction feedback.note vs feedback.report",
        Distinct,
        report(
            "Permission prompt on feedback.note",
            "feedback.note asks for approval each time.",
            None,
            Some("permissions"),
            None,
        ),
        report(
            "Permission prompt on feedback.report",
            "feedback.report asks for approval each time.",
            None,
            Some("permissions"),
            None,
        ),
    ),
    pair(
        "plugin load failure vs a tool it provides",
        Distinct,
        report(
            "bcode.page plugin fails to load",
            "The page plugin did not load at startup.",
            Some("failed to load plugin bcode.page: undefined symbol: bcode_plugin_entry_v3"),
            Some("plugins"),
            Some("plugin_load_failed:bcode.page"),
        ),
        report(
            "page_create not offered",
            "The prompt mentions page tools but page_create is not offered in the plan profile.",
            None,
            Some("tools"),
            None,
        ),
    ),
    pair(
        "confusing output of page_list vs page_search",
        Distinct,
        report(
            "page_list order is confusing",
            "page_list returns pages in an order that is neither by title nor by date.",
            None,
            Some("tools"),
            Some("confusing: page_list"),
        ),
        report(
            "page_search order is confusing",
            "page_search returns pages in an order that is neither by relevance nor by date.",
            None,
            Some("tools"),
            Some("confusing: page_search"),
        ),
    ),
    pair(
        "different repeated workarounds",
        Distinct,
        report(
            "Must run cargo fmt after every page_update",
            "page_update leaves Rust snippets unformatted, so I run cargo fmt each time.",
            None,
            None,
            Some("workaround"),
        ),
        report(
            "Must restart the daemon after every plugin rebuild",
            "After rebuilding a plugin I have to restart the daemon each time for it to reload.",
            None,
            None,
            Some("workaround"),
        ),
    ),
    pair(
        "shell.run panic vs timeout, exact subjects",
        Distinct,
        report(
            "shell.run panicked",
            "The shell tool crashed.",
            Some("thread 'tool-worker' panicked at packages/shell/src/run.rs:212:9"),
            None,
            Some("tool_error:shell.run:panic"),
        ),
        report(
            "shell.run timed out",
            "The shell tool timed out.",
            Some("error: tool shell.run timed out after 30000 ms"),
            None,
            Some("tool_error:shell.run:timeout"),
        ),
    ),
    pair(
        "different stale docs",
        Distinct,
        report(
            "tui-rendering doc references a removed helper",
            "docs/tui-rendering.md says to use wrap_lines, which no longer exists.",
            None,
            Some("docs"),
            Some("docs_mismatch"),
        ),
        report(
            "bmux-development doc references a removed script",
            "docs/bmux-development.md says to use scripts/bmux-link.sh, which no longer exists.",
            None,
            Some("docs"),
            Some("docs_mismatch"),
        ),
    ),
    pair(
        "different provider error codes",
        Distinct,
        report(
            "Provider rejects turn with invalid_request",
            "The provider returned invalid_request and the turn ended.",
            Some("provider error: invalid_request: prompt is too long"),
            Some("provider"),
            None,
        ),
        report(
            "Provider rejects turn with rate_limit_exceeded",
            "The provider returned rate_limit_exceeded and the turn ended.",
            Some("provider error: rate_limit_exceeded: try again later"),
            Some("provider"),
            None,
        ),
    ),
    pair(
        "filesystem.write denied in different places",
        Distinct,
        report(
            "filesystem.write denied in target dir",
            "filesystem.write could not write target/tmp/out.json.",
            Some("error: permission denied (os error 13): target/tmp/out.json"),
            Some("permissions"),
            None,
        ),
        report(
            "filesystem.write denied in home config",
            "filesystem.write could not write ~/.config/bcode/config.toml.",
            Some("error: permission denied (os error 13): ~/.config/bcode/config.toml"),
            Some("permissions"),
            None,
        ),
    ),
];
