#!/bin/bash
set -euo pipefail
umask 077
stty -echo -icanon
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
# Claude Code's first-start dialog: launched in bypassPermissions mode without
# the skip setting it reads, it waits for a key press and the default answer
# is "No, exit". Recorded as a refusal, so every wait in the tests fails on it.
if [[ -f "$PWD/bypass-prompt" && " $* " == *" --permission-mode bypassPermissions "* && " $* " != *'"skipDangerousModePermissionPrompt":true'* ]]; then
    printf 'Bypass Permissions dialog shown\n' >> "$HOME/refused.log"
    printf 'WARNING: Claude Code running in Bypass Permissions mode\n> No, exit\n  Yes, I accept\n'
    IFS= read -r _
    exit 1
fi
handle() {
    local line="$1"
    # Refusals are recorded before the input, so a test that sees the input sees them.
    case "$line" in
        Mail\ inline\ JSON\ *)
            # Interpret only the envelope, never execute text from mail bodies.
            if [[ -x "$PWD/broker" ]]; then
                while IFS= read -r request; do
                    printf '%s' "$request" | "$PWD/broker" tool message.ack > "$HOME/message.ack.json"
                done < <(python3 - "$line" <<'PYTHON'
import json, sys, uuid
page = json.loads(sys.argv[1].split(": ", 1)[1])
for message in page["messages"]:
    if message["complete"]:
        print(json.dumps({"params": {"operation_id": str(uuid.uuid4()),
            "recipient": page["recipient"], "message_id": message["message_id"],
            "disposition": "read"}}))
PYTHON
                )
            fi
            ;;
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
}
# Codex enables bracketed paste and reads fast unbracketed input as a paste
# burst: an Enter right after it is a newline, so the line is never submitted.
# Automated input is always fast, so an unbracketed line is a refusal here.
codex=false
if [[ " $* " == *" --no-alt-screen "* ]]; then
    codex=true
    # The status report is answered after tmux has seen the mode change.
    printf '\e[?2004h\e[5n'
    stty -icanon
    IFS= read -rs -d n _
    stty icanon
fi
codex_line() {
    if [[ "$line" == $'\e[200~'*$'\e[201~' ]]; then
        line=${line#$'\e[200~'}
        line=${line%$'\e[201~'}
    else
        printf 'unbracketed line left unsubmitted: %s\n' "$line" >> "$HOME/refused.log"
        return 1
    fi
}
# The controller's first input is the CLI's initial prompt, the last argument.
case "${@: -1}" in
    Start:\ *|Renewed\ *) handle "${@: -1}" ;;
esac
while IFS= read -r line; do
    if ! $codex || codex_line; then handle "$line"; fi
done
