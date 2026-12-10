"""Exercise validator, epoch, consensus, pending and alias projections in both services."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import uuid

HERE = Path(__file__).resolve().parent


def main():
    env = dict(os.environ, BLOCKS="201", DEPLOYS="0", PAYMENTS="0")
    for image in (
        "INDEXER_FIXTURE_IMAGE",
        "INDEXER_PYTHON_IMAGE",
        "INDEXER_RUST_IMAGE",
    ):
        if not env.get(image):
            raise ValueError(f"{image} must name a local image")
    project = "indexer-aux-" + uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory() as work:
        override = Path(work) / "auxiliary.json"
        config = {
            "START_FROM_BLOCK": "100",
            "PENDING_DEPLOYS_NODES": "observer:40452",
            "PENDING_DEPLOYS_INTERVAL": "1",
            "PENDING_DEPLOYS_TIMEOUT": "0.5",
        }
        override.write_text(
            json.dumps(
                {
                    "services": {
                        target: {"environment": config} for target in ("python", "rust")
                    }
                }
            ),
            encoding="utf-8",
        )
        compose = [
            "docker",
            "compose",
            "-p",
            project,
            "-f",
            str(HERE / "compose.yml"),
            "-f",
            str(override),
        ]

        def dc(*args, check=True, timeout=180):
            return subprocess.run(
                [*compose, *args], env=env, check=check, timeout=timeout
            )

        print(f"Auxiliary parity project {project}", flush=True)
        try:
            dc("up", "-d", "--wait", "observer", "pg-python", "pg-rust")
            dc(
                "exec",
                "-T",
                "observer",
                "curl",
                "-fsS",
                "-X",
                "POST",
                "-H",
                "Content-Type: application/json",
                "-d",
                '{"scenario":"auxiliary","tip":100}',
                "http://localhost:40453/control",
            )
            dc("up", "-d", "python", "rust")
            dc(
                "exec",
                "-T",
                "observer",
                "python",
                "/fixture/auxiliary_assertions.py",
                timeout=420,
            )
        except BaseException:
            dc("logs", "--tail", "35", "observer", "python", "rust", check=False)
            raise
        finally:
            dc("down", "--volumes", "--remove-orphans")


if __name__ == "__main__":
    main()
