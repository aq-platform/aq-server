#!/usr/bin/env python3
"""Compatibility entry point for existing AQ tasks. Size limits were removed."""
from pathlib import Path
import runpy

if __name__ == "__main__":
    runpy.run_path(str(Path(__file__).with_name("check-test-targets.py")), run_name="__main__")
