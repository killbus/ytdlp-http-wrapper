"""Run the Rust grammar differential gate against this Python's real yt-dlp."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def main():
    with tempfile.TemporaryDirectory(prefix="ytdlp-parser-contract-") as directory:
        oracle = Path(directory) / "oracle.json"
        with oracle.open("wb") as output:
            subprocess.run([sys.executable, "-B", str(ROOT / "scripts/argument-oracle.py")],
                           cwd=ROOT, stdout=output, check=True)
        env = dict(os.environ, YTDLP_ARGUMENT_ORACLE=str(oracle))
        subprocess.run(["cargo", "test", "--locked", "--test", "argument_differential", "--", "--ignored", "--nocapture"],
                       cwd=ROOT, env=env, check=True)


if __name__ == "__main__":
    main()
