"""Reproduce the 5 November pilot from the bundled reconstructed quotes."""
import json
import subprocess
import sys
from hashlib import sha256
from pathlib import Path

ROOT = Path(__file__).resolve().parent


def main():
    manifest = json.loads((ROOT / "input/nov05-input-manifest.json").read_text())
    (ROOT / "results").mkdir(exist_ok=True)
    for symbol, feed in manifest["feeds"].items():
        source = ROOT / "input" / feed["reconstructed_csv"]
        if sha256(source.read_bytes()).hexdigest() != feed["sha256_csv"]:
            raise ValueError(f"Source quote checksum mismatch for {symbol}")
        sessions = {"00": ("00:20", "02:20"), "07": ("07:20", "09:20")}
        start, end = sessions[feed["requested_from"][11:13]]
        subprocess.run([
            sys.executable, "replay.py", str(source),
            "--start", f"2026-11-05T{start}Z", "--end", f"2026-11-05T{end}Z",
            "--ledger", f"results/{symbol}.csv", "--summary", f"results/{symbol}.json",
        ], cwd=ROOT, check=True)
    subprocess.run([sys.executable, "summarize.py"], cwd=ROOT, check=True)


if __name__ == "__main__":
    main()
