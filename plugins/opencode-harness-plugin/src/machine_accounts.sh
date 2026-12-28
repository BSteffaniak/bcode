# The saved accounts of OpenCode on this machine, one line for each: its integration, a tab, and its
# identifier or else its label. Connections from the environment are no accounts. It fails when
# OpenCode does not tell them, or tells something else than a list of integrations.
accounts() {
    opencode --standalone auth list --format json 2>/dev/null | awk '
        # A name or value at the current place.
        function value(text) {
            if (place[depth] ~ /^(data\/)?#$/ && key[depth] == "id") integration = text
            if (place[depth] ~ /^(data\/)?#\/(connections|credentials)\/#$/) {
                if (key[depth] == "id") id = text
                if (key[depth] == "label") label = text
                if (key[depth] == "type") type = text
            }
            named = 0
        }
        function open(kind, inner) {
            inner = depth ? place[depth] : ""
            if (depth) inner = inner (inner == "" ? "" : "/") (list[depth] ? "#" : key[depth])
            depth++
            place[depth] = inner
            list[depth] = kind
            if (kind && inner ~ /^(data)?$/) is_list = 1
            if (inner ~ /^(data\/)?#$/) { integration = ""; count = 0 }
            if (inner ~ /^(data\/)?#\/(connections|credentials)\/#$/) id = label = type = ""
            named = 0
        }
        function shut(i) {
            if (place[depth] ~ /^(data\/)?#\/(connections|credentials)\/#$/ && type != "environment")
                found[++count] = id == "" ? label : id
            if (place[depth] ~ /^(data\/)?#$/)
                for (i = 1; i <= count; i++) print integration "\t" found[i]
            depth--
            named = 0
        }
        { text = text $0 " " }
        END {
            while (length(text)) {
                if (match(text, /^[ \t\r,]+/)) { text = substr(text, RLENGTH + 1); continue }
                one = substr(text, 1, 1)
                if (one == "[" || one == "{") { open(one == "["); text = substr(text, 2); continue }
                if (one == "]" || one == "}") { shut(); text = substr(text, 2); continue }
                if (one == ":") { named = 1; text = substr(text, 2); continue }
                if (match(text, /^"([^"\\]|\\.)*"/)) {
                    word = substr(text, 2, RLENGTH - 2)
                    if (depth && !list[depth] && !named) key[depth] = word
                    else value(word)
                } else if (match(text, /^[^][{},: "]+/)) value(substr(text, 1, RLENGTH))
                else exit 1
                text = substr(text, RLENGTH + 1)
            }
            exit !(is_list && depth == 0)
        }'
}

# The identifiers of those of the integration $1 in the list $2.
of() {
    printf '%s\n' "$2" | while IFS='	' read -r name id; do
        [ "$name" != "$1" ] || printf '%s\n' "$id"
    done
}

# Import the accounts of the integration $1, unless the user has some of it there. What is added is
# noted, so that nothing else is signed out later.
import() {
    f="$SIGN_IN_DIRECTORY/$1"
    [ -e "$f.json" ] || return 0
    before=$(accounts) || {
        echo "OpenCode there did not tell its accounts" >&2
        return 1
    }
    if [ -n "$(of "$1" "$before")" ]; then
        echo "OpenCode there has its own account of $1, which stays as it is" >&2
        rm -f "$f.json"
        return 0
    fi
    : >"$f.placed"
    opencode --standalone auth import "$f.json" >/dev/null || return 1
    rm -f "$f.json"
    after=$(accounts) || return 1
    of "$1" "$after" >"$f.placed"
}

# Sign out the account $2 of the integration $1.
log_out() {
    opencode --standalone auth logout "$1" "$2" </dev/null >/dev/null 2>&1
}

# Sign out the accounts of the integration $1 that were imported. Where that was interrupted, nobody
# noted which: one alone is it.
sign_out() {
    f="$SIGN_IN_DIRECTORY/$1"
    [ -e "$f.placed" ] || return 0
    now=$(accounts) || return 1
    now=$(of "$1" "$now")
    ours=$(cat "$f.placed")
    if [ -z "$ours" ]; then
        case "$now" in *'
'*) return 1 ;; esac
        ours=$now
    fi
    printf '%s\n' "$ours" | {
        bad=0
        while IFS= read -r id; do
            [ -n "$id" ] && printf '%s\n' "$now" | grep -qxF -e "$id" || continue
            log_out "$1" "$id" || bad=1
        done
        exit $bad
    } && rm -f "$f.placed"
}

# Sign out the account of the integration $1 that OpenCode took over from the file that was placed. It
# is the one that still has a secret of that file, as the user may have connected another one since.
# With $2 its secrets may have changed, so that nobody can tell.
taken_over() {
    f="$SIGN_IN_DIRECTORY/$1.known"
    [ -e "$f" ] || return 0
    now=$(accounts) || return 1
    now=$(of "$1" "$now")
    [ -n "$now" ] || return 0
    unclear="OpenCode there has an account of $1, and nobody can tell whether it came from here. If it \
did, sign it out there with: opencode auth logout $1"
    case "$now" in *'
'*) echo "$unclear" >&2; return 1 ;; esac
    has=$(opencode --standalone auth export "$1" </dev/null 2>/dev/null) || return 1
    if printf '%s\n' "$has" | grep -qF -f "$f"; then
        log_out "$1" "$now"
    elif [ -n "$2" ]; then
        echo "$unclear" >&2
        return 1
    fi
}
