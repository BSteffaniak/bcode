# Choosing Claude Code sign-ins

For a managed Claude Code instance, the person running the daemon can authorize
a list of named subscription tokens and, optionally, API keys. The list applies
on that computer. A machine can have a different list. **Including an API key
in the list authorizes spending** when it is selected. Services have terms about
using multiple accounts. You are responsible for complying with them.

## Set up an instance

Use a trusted, dedicated [native Claude Code instance](../plugins/claude-code-plugin/README.md)
with environment sign-in enabled and verified native status support. The executable
must report the method `oauth_token` for subscription tokens. Set
`BCODE_CLAUDE_SIGN_INS` in the daemon's environment to JSON like this, matching
the instance ID, executable, configuration namespace and native auth profile exactly.

```json
[
  {
    "instance": "work",
    "executable": "/opt/claude",
    "config_namespace": "/home/example/.claude-work",
    "profile": "native",
    "plan": {
      "accounts": [
        {"subscription": "TEAM"},
        {"subscription": "PERSONAL"},
        {"api_credit": "EXTRA"}
      ],
      "switching": "automatic",
      "disable_api_credit": false,
      "return_delay_seconds": 0
    }
  }
]
```

Supply the corresponding secrets through the daemon's trusted environment. For
this example the names are `BCODE_CLAUDE_SUBSCRIPTION_TEAM`,
`BCODE_CLAUDE_SUBSCRIPTION_PERSONAL` and `BCODE_CLAUDE_API_CREDIT_EXTRA`.
Keep secrets out of the JSON, project files and command lines. Only use machines
and daemon environments you trust with all of these credentials. Anyone with
access to the daemon's environment can read them. Names appear in session
history. Use public labels of 1–48 uppercase ASCII letters, digits or underscores,
unique across the list of up to 32 entries. The same label and type across
instances refers to the same environment variable and cooldown.

Choose a configured harness instance for a task as usual. To select just one
subscription or API key, give that instance a single entry. Instances absent
from the list, instances with environment sign-in disabled, and vault-managed
instances keep their original behavior. Setting the environment requires a new
daemon. There is no automatic distribution through `machine claude-token`
or the broker. Configure the daemon on each machine separately.

## What happens at a limit

* By default (`automatic`), each new launch, including an authorized resume,
  chooses the first available entry. Put API keys last to spend only after
  subscriptions reach their limits. The session notice names the choice and
  reason, and calls out paid API credit.
* `switching = never` keeps the first choice. `new_sessions` keeps the choice
  made for each session. A missing session record in that mode prevents resume.
  The plugin keeps up to 4,096 such records in memory.
* `disable_api_credit = true` blocks all API entries in this plan, including
  an API key listed first. It cannot disable provider-side subscription overage.
* Only a native usage-limit result puts an account on cooldown. A missing
  credential or failed login stops launch. A reset up to 35 days away is honored,
  otherwise the wait is five minutes. Add `return_delay_seconds` to wait longer.
  When all choices are limited, automatic selection stops. Restarting the plugin
  clears its cooldowns and session records.
* Claude receives only the selected sign-in variable. User, project and local
  settings sources are disabled on this route to prevent overriding the choice.
  Managed policy still applies.

An already running process keeps its credentials. A limit still ends its turn
and the host's normal wait and cancellation rules apply. The plugin never
resubmits a prompt or forces a process restart. Selection changes when the host
next authorizes a launch. There is no interactive approval prompt for a switch.
Use a single-entry instance for manual control. [OpenAI pools](openai-subscription-failover.md)
continue to use their own subscription membership and cooldowns.
