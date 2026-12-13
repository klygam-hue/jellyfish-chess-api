# SPDX-License-Identifier: GPL-3.0-or-later
"""Launch the Rust service from an existing Python CLI installation."""

import os
from pathlib import Path
import subprocess
import sys


def main(argv=None):
    filename = "jellyfish-api.exe" if os.name == "nt" else "jellyfish-api"
    binary = Path(__file__).resolve().parents[1] / "rust-api" / "target" / "release" / filename
    if not binary.is_file():
        print("Build the Rust API first: cargo build --locked --release --manifest-path rust-api/Cargo.toml",
              file=sys.stderr)
        return 2
    return subprocess.call([str(binary), *(sys.argv[1:] if argv is None else argv)])


if __name__ == "__main__":
    raise SystemExit(main())
