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
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$HOME/inputs.log"
    case "$line" in
        /exit) exit 0 ;;
        CRASH) exit 23 ;;
<<<<<<< HEAD
        PRINT\ *) printf '%s\n' "${line#PRINT }" ;;
=======
        Mail\ *)
            if [[ -f "$PWD/respond-to-mail" ]]; then
                read -r _ message _ <<< "$line"
                recipient=$(cat "$PWD/mailbox.json")
                printf '{"params":{"recipient":%s,"message_id":"%s","offset":"0","max_bytes":16384}}' "$recipient" "$message" |
                    "$PWD/broker" tool message.body > "$HOME/read.json"
                printf '{"params":{"body":"Fixture reply to the owner."}}' |
                    "$PWD/broker" tool supervisor.post > "$HOME/post.json"
            fi
            ;;
>>>>>>> refs/remotes/central/main
        aq\ *)
            read -ra words <<< "$line"
            command="${words[1]}.${words[2]}"
            printf '{"params":{}}' | /usr/local/bin/aq-supervisor-host tool "$command"
            ;;
    esac
    if [[ ! -f "$PWD/no-idle" ]]; then
        printf '{"hook_event_name":"Stop","last_assistant_message":"ready"}\n' > "$AQ_SUPERVISOR_STOP_FILE.tmp"
        mv "$AQ_SUPERVISOR_STOP_FILE.tmp" "$AQ_SUPERVISOR_STOP_FILE"
    fi
done
