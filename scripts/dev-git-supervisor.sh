#!/bin/sh
# One authority owns this private state/socket. The child PID is diagnostic only.
set -eu
child=''
# Spec 0016 §5.2: with AQ_GIT_HTTP_SOCKET set, aq-git also serves git
# smart-HTTP for task attempts on that socket, beside the JSON one in the same
# shared directory. Only an aq-git with git smart-HTTP accepts the flag, so it
# is passed only when the socket is set.
set --
if [ -n "${AQ_GIT_HTTP_SOCKET:-}" ]; then
    set -- --git-http-socket "$AQ_GIT_HTTP_SOCKET"
fi
# An operator-held profile file (a read-only mount) instead of the one in the state directory.
if [ -n "${AQ_GIT_CREDENTIAL_PROFILES:-}" ]; then
    set -- "$@" --credential-profiles "$AQ_GIT_CREDENTIAL_PROFILES"
fi
shutdown() {
    trap '' TERM INT
    if [ -n "$child" ]; then
        kill -TERM "$child" 2>/dev/null || true
        wait "$child" || true
        kill -KILL "-$child" 2>/dev/null || true
    fi
    exit 0
}
trap shutdown TERM INT
while :; do
    # Keep the guard and its engine in a separate process group. If the guard
    # itself dies, no orphaned engine may keep serving during a restart loop.
    setsid aq-git --state-dir /var/lib/aq/git --git-executable /opt/aq-git-runtime/bin/git --listen /run/aq-git/central.sock "$@" serve &
    child=$!
    printf '%s\n' "$child" > /run/aq-git/child.pid
    wait "$child" || true
    kill -TERM "-$child" 2>/dev/null || true
    kill -KILL "-$child" 2>/dev/null || true
    child=''
    # A short bounded delay makes outages observable and avoids a hot crash loop.
    sleep 5 &
    child=$!
    wait "$child" || true
    child=''
done
