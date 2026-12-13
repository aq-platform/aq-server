# Global supervisor host execution

`host.exec` runs a shell command on the AQ host as a dedicated account. It is
available to the global supervisor after the owner enables
`global.supervisor_limits.host_exec_enabled`. The default is `0` (off).
Project supervisors and worker attempts receive a typed scope refusal.

## Install on the host

1. Create a dedicated non-root account such as `aq-host-exec` with its own
   home, no login, and only the permissions needed for its AQ duties. Keep it
   out of privileged groups, including Docker, the deployment account's
   groups, and the group that can connect to the exec socket. Give it narrowly
   scoped log access or filesystem ACLs for the AQ configuration it will
   maintain. Keep the deploy spool, deploy checkout and scripts, AQ server
   configuration and authentication material under their existing trusted
   accounts and permissions.
2. Install the current `aq-host-control` binary through the same build and
   installation process used for [host control](host-control.md#host-setup).
   Install [aq-host-exec.service](../../deploy/systemd/aq-host-exec.service)
   as a **system** service. Its root broker launches a separate transient
   systemd unit per call under the configured UID. The existing restart and
   deploy service keeps its current service account and flags.
3. Add `[exec]` to the root-managed host-control TOML file. Set `socket_gid`
   to a dedicated group whose members can connect from aq-server. The root
   broker creates a `0660` socket under its root-owned runtime directory.

   ```toml
   [exec]
   socket = "/run/aq-host-exec/exec.sock"
   socket_gid = 6550
   user = "aq-host-exec"
   timeout_secs = 30
   allow_sudo = false
   credential_paths = [
     "/etc/aq/credentials",
     "/etc/aq/credentials/codex-auth.json",
     "/etc/aq/credentials/claude-login.json",
   ]
   ```

   List the installation's actual credential files and directories, including
   provider auth files, deploy secrets, and any service login material. The
   transient unit masks these paths. List individual credential files as well
   as containing directories to scrub their literal contents from output. File
   redaction reads UTF-8 files up to 64 KiB, including JSON string values.
   Keep the execution account unable to read credentials through filesystem
   permissions as well. The host refuses direct references to known credential
   names or configured paths, including paths relative to the command's working
   directory. Shell commands and reasons belong in the audit trail. Keep
   credential values out of both.
4. Run `systemctl daemon-reload` and `systemctl enable --now aq-host-exec.service`.
   Mount the **directory** containing the socket read-only into a containerized
   aq-server and grant the server process the socket group's numeric GID.
   Deploy the AQ release through the existing host flow. Then set
   `exec_socket = "/run/aq-host-exec/exec.sock"` in the server's
   `[host_control]` section and restart aq-server. The socket and host service
   are optional configuration. For rollback across the new database format,
   retain the prior server configuration and a pre-deploy database backup.
   [Host control migration and rollback](host-control.md#migrations-and-rollback)

The shell has a clean environment, EOF on stdin, no TTY, and a private network
namespace. The default deadline is 30 seconds and the host file accepts 1–60.
The host serves one command at a time and bounds stdout and stderr at 8 KiB each.
An over-limit stream is omitted and its truncation flag is set. Known credential
patterns, credential environment values and configured credential file values are
redacted before the server receives output.

### Privileged operations

For a specific privileged action, add a root-managed sudoers rule with an
exact executable and arguments. For example, to permit a worker service restart
on a host with that unit, install the following rule with `visudo`, and set
`allow_sudo = true` in the root-owned host-control file.

```sudoers
aq-host-exec ALL=(root) NOPASSWD: /usr/bin/systemctl restart aq-worker.service
```

The corresponding command is `sudo -n /usr/bin/systemctl restart aq-worker.service`.
For a more complex operation, use a root-owned wrapper with fixed paths and
validated inputs. Give the account explicit access only to those actions.

## Enable, use and disable

As the owner, read the setting and its revision with `settings.get`. Set its
value to `1` with `settings.set`, providing the current revision, a reason and
a fresh operation ID. The global supervisor can then post a request to
`/api/v1/commands/host.exec`.

```json
{
  "operation_id": "9ae02043-b7fe-4e84-9a8d-84514a4f1353",
  "reason": "Inspect the AQ host working directory",
  "params": {
    "command": "pwd",
    "cwd": "/srv/aq"
  }
}
```

Omit `cwd` to start in the execution account's home. The result includes the
status, stdout, stderr, exit code when available, duration, and per-stream
truncation flags. Replay the same request with its original `operation_id` to
recover the saved outcome. The operation and request digest prevent a replay
from running the command again, including after a server restart. If the
server loses the outcome before recording it, the replay can report
`interrupted`.

The owner's global supervisor activity feed shows each call. Its corresponding
`command_audit` row contains the request reason, command, working directory,
exit code, duration and digest of the redacted output. The stored operation
receipt retains the bounded redacted streams for replay.

Set `host_exec_enabled` to `0` to disable access. The server records the
cancellation of accepted calls and signals the host to stop the transient
units and their child processes. A later re-enable leaves those cancellations
in effect. For host-side shutdown, run `systemctl stop aq-host-exec.service`.
Effects a command already applied remain in effect.
