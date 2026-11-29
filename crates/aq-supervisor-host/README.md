# Supervisor session controller

`aq-supervisor-host serve SERVICE_CONFIG` maintains one interactive Claude or
Codex CLI in tmux in a dedicated server-side container. It starts when enabled,
adopts the same instance after a controller restart, resumes after a CLI crash,
and renews context only at an idle point. Supervisors use their own swarm
capacity and never consume worker slots.

Mail and digests arrive as short pointers at idle points. Delivery is journaled
before input, so a controller restart cannot type the same pointer twice.
The supervisor reads and acknowledges its inbox through the AQ broker and uses
`supervisor.post` to publish to the owner chat. Final CLI output is not published
automatically. Notes live in `/workspace/notes.md` and survive renewal.

The protected, owner-only JSON configuration is `service::ServiceConfig`:
`database_url`, `conversation_id`, `authority_id`, `root`, `workspace`, `homes`,
`helper`, `tmux`, `tmux_version`, `image_digest`, and `server_origin`.
For Codex, supply `native` and `native_digest`; the controller leases and
refreshes its login through the server's versioned login store. For Claude,
supply `claude` with `native`, `native_digest`, and a protected `secret_file`.
Provider login bytes and session credentials never belong in prompts or logs.

Run with a read-only root, a private PID namespace, writable state and workspace
volumes, and native UID 10001. The root controller owns configuration and
lifecycle operations. Each native session has its own private home and credential.
Stop requires the tmux session to be absent and no UID 10001 process to remain;
only then are credentials revoked and login copies cleaned. The owner terminal
is read-only; owner requests use chat.

`scripts/supervisor-service-manager.py` provisions and upgrades the fleet.
Build and deploy the server and supervisor images from the same source and
feature set because the host embeds the command registry. See
[the operations guide](../../docs/operations/supervisors.md) for cutover and
rollback. Settings control digest thresholds, delivery frequency, crash-loop
handling, context renewal, credential lifetime, and retention.

`internal CONFIG` remains the separate internal-work controller. `tool`, `mcp`,
`repo sync`, and `session-native` support broker access and interactive launches.
