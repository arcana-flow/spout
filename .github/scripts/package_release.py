"""Build and smoke-test the portable slim archive on the target OS."""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[2]
WINDOWS = os.name == "nt"


def smoke_test(archive: Path, temp: Path, binary: str, external: Path) -> None:
    extracted = temp / "extracted slim"
    # The archive was created from the staging tree below.
    if WINDOWS:
        shutil.unpack_archive(archive, extracted)
    else:
        shutil.unpack_archive(archive, extracted, filter="data")
    cwd = temp / "working directory"
    cwd.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("SPOUT_", "PYTHON"))}
    env["PIP_NO_INDEX"] = "1"
    env["ANONYMIZED_TELEMETRY"] = "false"
    env["BROWSER_USE_CONFIG_DIR"] = str(temp / "browser-use")
    env["BROWSER_USE_VERSION_CHECK"] = "false"
    executable = extracted / binary
    env["PATH"] = str(external.parent) + os.pathsep + env.get("PATH", "")

    result = subprocess.check_output(
        [executable, "_check-studio-runtime"], cwd=cwd, env=env, text=True,
    )
    resolved = json.loads(result)
    if not Path(resolved["python"]).samefile(external):
        raise RuntimeError(f"wrong Python interpreter in {archive.name}: {resolved}")
    if resolved["browser_use"] != "0.13.14":
        raise RuntimeError(f"unexpected Browser Use version in {archive.name}: {resolved}")
    print(f"Verified {archive.name}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--archive-prefix", required=True, type=Path)
    parser.add_argument("--binary", required=True, type=Path)
    args = parser.parse_args()
    prefix = args.archive_prefix.resolve()
    prefix.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="spout-release-") as directory:
        temporary = Path(directory)
        stage = temporary / "stage"
        stage.mkdir()
        shutil.copy2(args.binary, stage)
        shutil.copytree(ROOT / "bridge", stage / "bridge",
                        ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        fmt = "zip" if WINDOWS else "gztar"
        slim = Path(shutil.make_archive(f"{prefix}-slim", fmt, stage))

        environment = temporary / "external"
        subprocess.run([sys.executable, "-m", "venv", environment], check=True)
        external = environment / ("Scripts/python.exe" if WINDOWS else "bin/python3")
        subprocess.run([
            external, "-I", "-m", "pip", "--isolated", "--disable-pip-version-check",
            "install", "--require-hashes",
            "--only-binary=:all:", "--no-compile", "--quiet", "-r", ROOT / "bridge/requirements.lock",
        ], check=True)
        smoke_test(slim, temporary, args.binary.name, external)


if __name__ == "__main__":
    main()
