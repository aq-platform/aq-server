# Long-running supervisors live qualification

Owner-run checklist for ms1 after deployment with `long_running_supervisors`.
Record the server and supervisor image revisions, deployment date, operator,
project and conversation IDs here before starting. Leave outcomes blank until
observed on the deployment; fixture tests do not qualify live providers.

| Step | Check and evidence to retain | Outcome |
| --- | --- | --- |
| 1 | Start one project supervisor and the global supervisor on Claude; record session IDs, running phases and initial chat. | |
| 2 | Switch the project supervisor to Codex; record its profile and new running CLI session. | |
| 3 | Deliver owner mail and supervisor mail; confirm pointer delivery into the existing CLI and the answer in owner chat. | |
| 4 | Observe a periodic digest and read its findings through the inbox. | |
| 5 | Kill the CLI; confirm crash count, resume arguments and retained conversation context. | |
| 6 | Restart the controller; confirm adoption with the same CLI PID and no duplicate start input. | |
| 7 | Trigger context renewal at idle; confirm notes, inbox and archived transcript survive. | |
| 8 | Observe credential renewal; confirm the staged credential changes and commands continue. | |
| 9 | Refresh the Codex login; confirm lease write-back and adoption of a newer store version. | |
| 10 | From global, inspect the project supervisor and answer the owner from its recorded state. | |
| 11 | From global, nudge the project supervisor and confirm inbox delivery. | |
| 12 | From global, request resume and fresh restarts; confirm controller reconciliation. | |
| 13 | Pause and resume project work; confirm running work continues and new admission follows the pause. | |
| 14 | View phase, running since, restarts, unread count, open findings and last command without a shell. | |
| 15 | View each live terminal; confirm owner access and refusal of typing, resize and other supervisors. | |
| 16 | Inspect actions, notes and chat; confirm internal inbox mail stays out of owner chat. | |
| 17 | Make the global supervisor crashloop or stop reporting; confirm one Discord attention episode, recovery resolution and no alert on intentional disable. | |

Deployment notes and evidence links:

