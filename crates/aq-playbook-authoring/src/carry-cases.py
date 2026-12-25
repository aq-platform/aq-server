#!/usr/bin/env python3
"""Add explicit output facts to previous cases, keeping their proven expectations."""
import argparse
import json
from pathlib import Path


def add(old, facts):
    if not isinstance(old, dict) or not isinstance(facts, dict):
        if old != facts:
            raise ValueError("carry-forward cannot replace an existing fact")
        return
    for key, value in facts.items():
        if key in old:
            add(old[key], value)
        else:
            old[key] = value


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("case", help="previous/cases/file.json or a previous child case")
    parser.add_argument("--command", required=True)
    parser.add_argument("--outcome", required=True)
    parser.add_argument("--facts", required=True, help="JSON object of additional output facts")
    args = parser.parse_args()
    source = Path(args.case)
    relative = source.relative_to("previous")
    if ".." in relative.parts or relative.parts[-2] != "cases":
        parser.error("choose a case inside previous/cases/ or previous/children/<name>/cases/")
    case = json.loads(source.read_text())
    facts = json.loads(args.facts)
    if not isinstance(facts, dict) or not facts:
        parser.error("--facts must be a nonempty JSON object")
    count = 0
    for answer in case.get("returns", {}).get(args.command, []):
        if answer.get("outcome") == args.outcome:
            add(answer["output"], facts)
            count += 1
    if not count:
        parser.error("this case has no matching return")
    target = relative
    if target.exists():
        parser.error(f"{target} already exists; add facts there explicitly")
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(case, indent=2) + "\n")
    print(f"Carried {case['name']} to {target}; run aq-playbooks try {target}, then save.")


if __name__ == "__main__":
    main()
