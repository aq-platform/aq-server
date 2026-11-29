#!/bin/bash
set -euo pipefail
umask 077
stty -echo
printf '%s\n' "$*" >> "$HOME/argv.log"
printf '%s\n' "$$" > "$HOME/pid"
if [[ -f "$PWD/fail-resume" && ( " $* " == *" --resume "* || " $* " == *" resume "* ) ]]; then
    exit 24
fi
# Codex owns its CLI UUID; mimic its transcript metadata for crash recovery.
if [[ " $* " != *" --session-id "* && " $* " != *" --resume "* ]]; then
    mkdir -p "$HOME/sessions"
    id=""
    previous=""
    for arg in "$@"; do
        if [[ "$previous" == resume ]]; then id="$arg"; break; fi
        previous="$arg"
    done
    if [[ -z "$id" ]]; then id=$(cat /proc/sys/kernel/random/uuid); fi
    printf '{"type":"session_meta","payload":{"id":"%s"}}\n' "$id" > "$HOME/sessions/current.jsonl"
fi
# The supervisor container has no `aq`; its one tool entry point is below.
command_form="^echo '(\{[^']*\})' \| /usr/local/bin/aq-supervisor-host tool ([a-z][a-z._-]*)$"
# A controller line must name a command in that exact form. With the built
# binary linked as ./broker (a live server), the command also has to succeed.
run_named_command() {
    if [[ ! "$1" =~ (Read it|Run):\ (.*)$ || ! "${BASH_REMATCH[2]}" =~ $command_form ]]; then
        printf '%s\n' "$1" >> "$HOME/refused.log"
        return
    fi
    local request="${BASH_REMATCH[1]}" name="${BASH_REMATCH[2]}"
    if [[ -x "$PWD/broker" ]] && ! printf '%s' "$request" | "$PWD/broker" tool "$name" > "$HOME/$name.json"; then
        printf '%s\n' "$1" >> "$HOME/refused.log"
    fi
}
while IFS= read -r line; do
    # Refusals are recorded before the input, so a test that sees the input sees them.
    case "$line" in
        Mail\ *|Start:\ *|Renewed\ *|*\ new\ messages\ *) run_named_command "$line" ;;
    esac
    printf '%s\n' "$line" >> "$HOME/inputs.log"
    case "$line" in
        /exit) exit 0 ;;
        CRASH) exit 23 ;;
        PRINT\ *) printf '%s\n' "${line#PRINT }" ;;
        Mail\ *)
            if [[ -f "$PWD/respond-to-mail" ]]; then
                printf '{"params":{"body":"Fixture reply to the owner."}}' |
                    "$PWD/broker" tool supervisor.post > "$HOME/post.json"
            fi
            ;;
    esac
    if [[ ! -f "$PWD/no-idle" ]]; then
        printf '{"hook_event_name":"Stop","last_assistant_message":"ready"}\n' > "$AQ_SUPERVISOR_STOP_FILE.tmp"
        mv "$AQ_SUPERVISOR_STOP_FILE.tmp" "$AQ_SUPERVISOR_STOP_FILE"
    fi
done
