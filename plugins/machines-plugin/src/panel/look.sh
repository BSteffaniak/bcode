# Tells what the panel needs beside a look, one fact on each line that begins with "@look ". $talks are
# the sessions whose conversations it wants.
say() { printf '@look %s\n' "$*"; }
quiet() { "$@" 2>/dev/null </dev/null; }

say time "$(date +%s)"
say home "$HOME"
if command -v bcode >/dev/null 2>&1; then
    say permissions "$(quiet bcode permission list --json | tr -d '\n')"
    say interactions "$(quiet bcode interaction list --json | tr -d '\n')"
    for id in $talks; do
        say history "$id" "$(quiet bcode session history "$id" --json --limit 60 --before 9223372036854775807 | tr -d '\n')"
    done
fi
