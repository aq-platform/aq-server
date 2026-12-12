#!/usr/bin/env python3
"""Run the release-pair helper with the pre-migration host's receipt names."""

import os
from pathlib import Path
import runpy


if __name__ == "__main__":
    os.environ.setdefault("AQ_RELEASE_ARTIFACT_PREFIX", "ms1-release")
    os.environ.setdefault("AQ_RELEASE_RECEIPT_FILE", "ms1-release.json")
    runpy.run_path(str(Path(__file__).with_name("release-pair.py")), run_name="__main__")
