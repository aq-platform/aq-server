The stopped-hold expiry playbook uses `stopped_hold.condition.json`, a portable
playbook `Expr` evaluated against the `facts` root. The server exposes result
existence, retention, effects, publication uncertainty, node-reported slot
occupancy, current task holds and pending owner decisions. It evaluates this
condition again under the attempt/hot locks before abandoning the attempt.

A recorded result always stays on the existing delivery/supervisor path,
regardless of its auto-settlement or how long it has been held. Pending retention
with a reported held slot protects work waiting for transfer; the existing
retention and effects safety requirements also continue to apply. An open hold
or pending owner decision never authorizes expiry. The configured expiry cutoff
still determines when other stopped attempts can retry; there is no new timer.
