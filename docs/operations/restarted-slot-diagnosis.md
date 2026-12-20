# A cancelled assignment from an earlier worker boot

After a worker restarts, the receiver can inspect a sealed journal created by an earlier registration of the same enrolled node. When its current slot report is fresh and lists the slot as available, an idle diagnostics poll requests that check automatically for a revoked, cancelling reservation. Explicit jobs take priority. The automatic request records the polling node as its actor. Inspect the result in held_slot_diagnostics. An unavailable dispatch can be retried after five minutes. A recorded result, including an unknown outcome, ends automatic inspection for that assignment on this receiver boot.

The request names the original assignment boot, node, slot, generation and attempt. The currently registered boot separately fences the receiver, inventory and receipt. A change during dispatch invalidates the observation. The available-slot path reads journal evidence only. The worker's ordinary recovery replays its own undelivered stop and result reports; source custody is read from the task branch in aq-git.

A worker registration change does not establish a machine reboot. A missing journal or an available slot does not prove that any process stopped. A valid physical stop still requires settlement of effects and source custody before releasing the reservation. Do not discard a pending result to free a slot.
