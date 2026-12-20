"""Limit a feature run to its changed integration binaries for test-only diffs."""
import os
import shlex
import sys


def selected(command, scope, domains):
    if scope in {"full", "rust"}:
        return command
    if scope != "domains" or not domains:
        raise ValueError("expected a valid feature-run scope and changed domains")
    args = []
    matched = False
    it = iter(command)
    for arg in it:
        if arg == "--test":
            binary = next(it)
            if binary in domains:
                args.extend(["--test", binary])
                matched = True
        else:
            args.append(arg)
    return args if matched else []


if __name__ == "__main__":
    args = selected(sys.argv[1:], os.environ["CI_SCOPE"], os.environ["CI_DOMAINS"].split())
    if args:
        print(shlex.join(args), flush=True)
        os.execvp(args[0], args)
    print("Skipped feature run outside changed integration domains.")
