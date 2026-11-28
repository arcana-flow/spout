"""Build and smoke-test both portable archives on the target OS."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
from urllib.request import urlretrieve


PYTHON_RELEASE = "20261124"
PYTHON_VERSION = "3.12.16"
RUNTIME_HASHES = {
    "x86_64-unknown-linux-gnu": "6774c7f49ee21c1723f7ac91961a5bf9f3ee3ae6e4d82ff58bd358958b546461",
    "x86_64-apple-darwin": "ccce24cfd3f56f62561d2c9480fcc567ca3a9bac68450cd73e11aeb631befa1f",
    "aarch64-apple-darwin": "431b99a9c2cdd37ad9b06e425be0e520d2dbce0552abe454257abef592fe3634",
    "x86_64-pc-windows-msvc": "8152ff5b6c6c044ddbbaa3531dda59cb9ce5bd6cb670d4c9ac2e3ab91afa8778",
}
ROOT = Path(__file__).resolve().parents[2]
WINDOWS = os.name == "nt"
BUNDLED_PYTHON = Path("python/python.exe" if WINDOWS else "python/bin/python3")


def install_dependencies(python: Path, *, target_python: Path | None = None) -> None:
    target = ["--python", target_python] if target_python is not None else []
    subprocess.run([
        python, "-I", "-m", "pip", "--isolated", *target, "install", "--require-hashes",
        "--only-binary=:all:", "--no-compile", "--quiet", "-r", ROOT / "bridge/requirements.lock",
    ], check=True)


def bundle_runtime(stage: Path, temporary: Path, target: str) -> None:
    name = f"cpython-{PYTHON_VERSION}%2B{PYTHON_RELEASE}-{target}-install_only.tar.gz"
    url = f"https://github.com/astral-sh/python-build-standalone/releases/download/{PYTHON_RELEASE}/{name}"
    archive = temporary / "python.tar.gz"
    urlretrieve(url, archive)
    with archive.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    if digest != RUNTIME_HASHES[target]:
        raise SystemExit(f"Python archive hash mismatch for {target}: {digest}")
    with tarfile.open(archive) as source:
        source.extractall(stage, filter="data")
    install_dependencies(stage / BUNDLED_PYTHON)
    (stage / "bridge/full-runtime").touch()


def smoke_test(archive: Path, temp: Path, binary: str, external: Path, full: bool) -> None:
    extracted = temp / f"extracted {'full' if full else 'slim'}"
    # These archives were created above from the verified staging trees.
    if WINDOWS:
        shutil.unpack_archive(archive, extracted)
    else:
        shutil.unpack_archive(archive, extracted, filter="data")
    cwd = temp / "working directory"
    cwd.mkdir(exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("SPOUT_", "PYTHON"))}
    env["PIP_NO_INDEX"] = "1"
    env["ANONYMIZED_TELEMETRY"] = "false"
    executable = extracted / binary
    env["PATH"] = str(external.parent) + os.pathsep + env.get("PATH", "")

    def check(expected: Path) -> None:
        result = subprocess.check_output(
            [executable, "_check-studio-runtime"], cwd=cwd, env=env, text=True,
        )
        resolved = json.loads(result)
        if not Path(resolved["python"]).samefile(expected):
            raise RuntimeError(f"wrong Python interpreter in {archive.name}: {resolved}")
        if resolved["browser_use"] != "0.13.14":
            raise RuntimeError(f"unexpected Browser Use version in {archive.name}: {resolved}")

    check(extracted / BUNDLED_PYTHON if full else external)
    if full:
        env["SPOUT_STUDIO_PYTHON"] = str(external)
        check(external)
        del env["SPOUT_STUDIO_PYTHON"]
        (extracted / "python").rename(extracted / "missing-python")
        result = subprocess.run([executable, "_check-studio-runtime"], cwd=cwd, env=env,
                                text=True, capture_output=True, check=False)
        if result.returncode == 0 or "missing bundled Python" not in result.stderr:
            raise RuntimeError(f"damaged full archive did not report missing bundled Python: {result}")
    print(f"Verified {archive.name}", flush=True)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=RUNTIME_HASHES)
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
        bundle_runtime(stage, temporary, args.target)
        full = Path(shutil.make_archive(f"{prefix}-full", fmt, stage))

        # Use the verified runtime's pip to evaluate platform markers for both
        # environments. ensurepip on the runner can seed an older pip.
        subprocess.run([sys.executable, "-m", "venv", "--without-pip", temporary / "external"], check=True)
        external = temporary / ("external/Scripts/python.exe" if WINDOWS else "external/bin/python3")
        install_dependencies(stage / BUNDLED_PYTHON, target_python=external)
        smoke_test(slim, temporary, args.binary.name, external, full=False)
        smoke_test(full, temporary, args.binary.name, external, full=True)


if __name__ == "__main__":
    main()
