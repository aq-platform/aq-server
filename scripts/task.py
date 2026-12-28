#!/usr/bin/env python3
"""AQ: create graph tasks in the aq workspace (optionally A blocks B).

usage: task.py ID TITLE BODY [--blocks OTHER_ID [--why REASON]] [--priority N]
       task.py --show ID...
       task.py --retire ID REASON
"""
import json, os, sys, urllib.request
from pathlib import Path
BASE = Path(os.environ.get("AQ_STACK_HOME", Path.home() / ".local/share/aq"))
GRAPH = os.environ.get("AQ_DEV_GRAPH_URL", "http://127.0.0.1:28741")  # set by demo.sh per stack
URL = GRAPH + "/v1/workspaces/e0000000-0000-4000-8000-000000000001"
TOKEN = (BASE / "secrets/graph_token").read_text().strip()

def call(path, body=None):
    req = urllib.request.Request(URL + path, data=None if body is None else json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json", "Authorization": "Bearer " + TOKEN})
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.load(r)

if sys.argv[1] == "--show":
    ready = {i["id"] for i in call("/ready")["items"]}
    for n in sys.argv[2:]:
        x = call("/nodes/" + n); x = x.get("node", x)
        print(json.dumps({"id": n, "title": x["title"], "task_state": x["task_state"], "version": x["version"],
                          "ready": n in ready}))
    sys.exit(0)
if sys.argv[1] == "--retire":  # owner tidy-up: retire a task node (leaves the ready page)
    ident, reason = sys.argv[2:4]
    x = call("/nodes/" + ident); x = x.get("node", x)
    m = call("/mutations", dict(idempotency_key="retire-" + ident, reason="AQ cleanup: " + reason,
             operations=[dict(op="update_node", id=ident, expected_version=x["version"],
                              patch=dict(retired=True, retirement_reason=reason))]))
    print(json.dumps({"id": ident, "retired": True, "change_set_id": m.get("change_set_id")}))
    sys.exit(0)
ident, title, body = sys.argv[1:4]
node = dict(op="create_node", id=ident, kind="task", task_state="active", title=title, body=body)
if "--priority" in sys.argv:  # AQ scheduling priority (Graph metadata aq:priority)
    node["metadata"] = {"aq:priority": int(sys.argv[sys.argv.index("--priority") + 1])}
ops = [node]
if "--blocks" in sys.argv:
    why = sys.argv[sys.argv.index("--why") + 1].strip() if "--why" in sys.argv else "ordering only"
    if not why:
        sys.exit("A dependency reason must not be blank.")
    ops.append(dict(op="add_edge", source=ident, target=sys.argv[sys.argv.index("--blocks") + 1],
                    edge_type="blocks", description=why))
m = call("/mutations", dict(idempotency_key="task-" + ident, reason="AQ demo task", operations=ops))
print(json.dumps({"id": ident, "change_set_id": m.get("change_set_id")}))
