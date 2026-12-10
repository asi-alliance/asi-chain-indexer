"""Run two complete Indexers sequentially against the same immutable reports."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import uuid
import time


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--blocks", type=int, default=20)
    parser.add_argument("--deploys", type=int, default=1000)
    parser.add_argument("--payments", type=int, default=50)
    parser.add_argument("--rust-first", action="store_true")
    parser.add_argument("--verify-peaks", action="store_true",
                        help="compare historical deployment peaks after both timed runs")
    parser.add_argument("--verify-maintenance", action="store_true",
                        help="exercise finality backfill and interrupted transfer repair on this disposable DB")
    args = parser.parse_args()
    if min(args.blocks, args.deploys, args.payments) < 1:
        parser.error("positive fixture dimensions required")
    fixture = Path(__file__).resolve().parent
    project = "indexer-bench-" + uuid.uuid4().hex[:12]
    env = dict(os.environ, BLOCKS=str(args.blocks), DEPLOYS=str(args.deploys), PAYMENTS=str(args.payments))
    compose = ["docker", "compose", "-p", project, "-f", str(fixture / "compose.yml")]
    def run(*cmd, capture=False, check=True):
        return subprocess.run(cmd, check=check, env=env, text=True,
                              stdout=subprocess.PIPE if capture else None)
    def dc(*cmd, **opts):
        return run(*compose, *cmd, **opts)
    def observer(*cmd, **opts):
        return dc("exec", "-T", "observer", *cmd, **opts)
    def wait(check, deadline):
        end = time.monotonic() + deadline
        while not check():
            if time.monotonic() > end:
                raise TimeoutError("local benchmark service did not become ready")
            time.sleep(.5)
    cgroup_version = run("docker", "info", "--format", "{{.CgroupVersion}}", capture=True).stdout.strip()
    print("Docker project", project, flush=True)
    try:
        dc("up", "-d", "observer", "pg-python", "pg-rust")
        wait(lambda: observer("curl", "-fsS", "-o","/dev/null", "http://localhost:40453/ready",
                              capture=True, check=False).returncode == 0, 360)
        for target in (["rust", "python"] if args.rust_first else ["python", "rust"]):
            observer("curl", "-fsS", "-X", "POST", "-H", "Content-Type: application/json",
                     "-d", '{"tip":0}', "http://localhost:40453/control", capture=True)
            dc("up", "-d", target)
            def genesis():
                if not dc("ps", "--status", "running", "-q", target, capture=True).stdout.strip():
                    raise RuntimeError(f"{target} exited while initializing")
                return dc("exec", "-T", f"pg-{target}", "psql", "-U", "indexer", "-d", "asichain",
                          "-Atc", "SELECT value FROM indexer_state WHERE key='last_indexed_block'",
                          capture=True, check=False).stdout.strip() == "0"
            wait(genesis, 120)
            container = dc("ps", "-q", target, capture=True).stdout.strip()
            def pg_cpu_seconds():
                if cgroup_version == "1":
                    probe = ('for file in /sys/fs/cgroup/cpuacct/cpuacct.usage '
                             '/sys/fs/cgroup/cpu,cpuacct/cpuacct.usage; do '
                             'if [ -r "$file" ]; then cat "$file"; exit; fi; done; exit 1')
                    usage = dc("exec", "-T", f"pg-{target}", "sh", "-c", probe, capture=True).stdout
                    return int(usage) / 1e9
                counters = dc("exec", "-T", f"pg-{target}", "cat", "/sys/fs/cgroup/cpu.stat",
                              capture=True).stdout.splitlines()
                return int(next(line.split()[1] for line in counters if line.startswith("usage_usec ")))/1e6
            db_cpu = pg_cpu_seconds()
            run("docker", "run", "--rm", "--user", "0:0", "--cap-drop", "ALL", "--cap-add",
                "SYS_PTRACE", "--read-only", "--network", f"{project}_default",
                f"--pid=container:{container}", "-v", f"{fixture}:/fixture:ro", "--entrypoint",
                "python", env["INDEXER_FIXTURE_IMAGE"], "/fixture/measure.py", target)
            print(json.dumps({"target":target, "postgres_cgroup_cpu_seconds":pg_cpu_seconds()-db_cpu}), flush=True)
            dc("stop", target)
        moves = args.deploys * args.payments
        compare = ["python", "/fixture/compare.py", str(args.deploys), str(moves), str(moves), str(args.blocks)]
        observer(*compare)
        if args.verify_peaks:
            peaks = {}
            for target in ("python", "rust"):
                query = """
                    SELECT public.refresh_network_tps_seconds(0);
                    SELECT jsonb_agg(to_jsonb(p) ORDER BY p.window_seconds)
                    FROM (VALUES (1), (60)) AS windows(seconds)
                    CROSS JOIN LATERAL public.get_peak_tps(0, windows.seconds) p;
                """
                output = dc("exec", "-T", f"pg-{target}", "psql", "-XAtq", "-v", "ON_ERROR_STOP=1",
                            "-U", "indexer", "-d", "asichain", "-c", query, capture=True).stdout
                peaks[target] = json.loads(output)
            assert peaks["python"] == peaks["rust"], peaks
            assert [row["window_seconds"] for row in peaks["rust"]] == [1, 60], peaks
            assert all(row["deployments_count"] > 0 for row in peaks["rust"]), peaks
            print(json.dumps({"historical_deployment_peaks": peaks["rust"]}), flush=True)
        if args.verify_maintenance:
            def sql(query):
                return dc("exec", "-T", "pg-rust", "psql", "-v", "ON_ERROR_STOP=1",
                          "-U", "indexer", "-d", "asichain", "-Atc", query, capture=True).stdout.strip()
            def offline(*args, check=True):
                return dc("run", "--rm", "--no-deps", "-T", "rust", *args, check=check)
            sql("UPDATE blocks SET finalization_status='unfinalized' WHERE block_number=1")
            offline("backfill-finality", "--from-height", "1", "--to-height", "1", "--dry-run")
            status = "SELECT finalization_status FROM blocks WHERE block_number=1"
            assert sql(status) == "unfinalized"
            offline("backfill-finality", "--from-height", "1", "--to-height", "1")
            assert sql(status) == "finalized"
            flag = "SELECT value FROM indexer_state WHERE key='native_transfer_backfill_required'"
            sql("UPDATE indexer_state SET value='1' WHERE key='native_transfer_backfill_required'")
            def set_retry(height):
                observer("curl", "-fsS", "-X", "POST", "-H", "Content-Type: application/json", "-d",
                         json.dumps({"tip": args.blocks, "retry": height}), "http://localhost:40453/control")
            set_retry(1)
            assert offline("reindex-transfers", check=False).returncode != 0
            assert sql(flag) == "1"
            set_retry(None)
            offline("reindex-transfers")
            assert sql(flag) == "0"
            observer(*compare)
    except BaseException:
        dc("logs", "--tail", "20", "observer", "python", "rust", check=False)
        raise
    finally:
        dc("down", "--volumes", "--remove-orphans")


if __name__ == "__main__":
    main()
