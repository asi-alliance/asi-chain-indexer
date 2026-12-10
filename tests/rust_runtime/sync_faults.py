"""Exercise the Rust process, disposable Postgres and a fault-injected local observer.

Run from the Indexer checkout: INDEXER_FIXTURE_IMAGE=<Python test image> python3 tests/rust_runtime/sync_faults.py
"""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import uuid


HERE = Path(__file__).resolve().parent
CURSOR = "SELECT value FROM indexer_state WHERE key='last_indexed_block'"


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def wait_for(label, check, timeout=45):
    deadline = time.monotonic() + timeout
    while True:
        if check():
            return
        if time.monotonic() >= deadline:
            raise TimeoutError(label)
        time.sleep(0.25)


def run(override):
    env = os.environ.copy()
    image = env["INDEXER_FIXTURE_IMAGE"]
    env.update(BLOCKS="5", DEPLOYS="5", PAYMENTS="2")
    env.setdefault("INDEXER_PYTHON_IMAGE", image)
    env.setdefault("INDEXER_RUST_IMAGE", "asi-chain-indexer-rust:local")
    project = "asi-rust-fault-" + uuid.uuid4().hex[:12]
    compose = ["docker", "compose", "-p", project, "-f", str(HERE / "compose.yml"), "-f", str(override)]

    def command(*args, check=True):
        result = subprocess.run(args, text=True, capture_output=True, env=env)
        if check and result.returncode:
            print(result.stderr, file=sys.stderr)
            result.check_returncode()
        return result

    def dc(*args, check=True):
        return command(*compose, *args, check=check).stdout.strip()

    containers = {}

    def inside(service, *args):
        return command("docker", "exec", containers[service], *args).stdout.strip()

    def sql(statement, database="asichain"):
        return inside("pg-rust", "psql", "-XAt", "-v", "ON_ERROR_STOP=1",
                      "-U", "indexer", "-d", database, "-c", statement)

    def http(route, body=None):
        code = ("import json,sys,urllib.request as u;"
                "data=sys.argv[2].encode() if len(sys.argv)>2 else None;"
                "r=u.Request('http://127.0.0.1:40453/'+sys.argv[1],data=data,"
                "headers={'Content-Type':'application/json'});print(u.urlopen(r,timeout=3).read().decode())")
        args = ["python", "-c", code, route]
        if body is not None:
            args.append(json.dumps(body))
        return json.loads(inside("observer", *args))

    def control(tip, **faults):
        http("control", {"tip": tip, **faults})

    def read_counts(height, block_hash):
        return http("control", {"read_counts": {"height": height, "hash": block_hash}})

    def cursor(height):
        wait_for(f"committed height {height}", lambda: sql(CURSOR) == str(height))

    def state(key):
        raw = sql(f"SELECT value FROM indexer_state WHERE key='{key}'")
        return json.loads(raw) if raw else None

    def trace_attempts(block_hash):
        return http("ready")["traces"].get(block_hash, 0)

    def restart(crash=False):
        rust_id = containers["rust"]
        def started():
            return command("docker", "inspect", "-f", "{{.State.StartedAt}}", rust_id).stdout.strip()
        previous = started()
        if crash:
            command("docker", "kill", rust_id)
            command("docker", "start", rust_id)
        else:
            command("docker", "restart", rust_id)
        current = started()
        assert current != previous, "expected a fresh Rust process"
        return current

    def snapshot():
        # Include physical row IDs and write timestamps to detect delete/reinsert
        # as well as duplicate events or mutation of an already committed amount.
        components = []
        for table, key in (("blocks", "block_hash"), ("deployments", "deploy_id"),
                           ("transfers", "id"), ("native_transfer_calls", "id"), ("native_transfer_results", "id")):
            components.append(f"(SELECT md5(coalesce(jsonb_agg(to_jsonb(t) ORDER BY {key})::text,'[]')) FROM {table} t)")
        return sql("SELECT " + ", ".join(components))

    def test_startup():
        temporary = []
        sql("CREATE DATABASE startup TEMPLATE asichain")
        def db(query):
            return sql(query, "startup")
        def start(height, database="startup"):
            container = dc("run", "--pull", "never", "--no-deps", "-d",
                           "-e", f"START_FROM_BLOCK={height}",
                           "-e", f"DATABASE_URL=postgresql://indexer:localonly@pg-rust:5432/{database}", "rust")
            temporary.append(container)
            return container
        def logs(container):
            result = command("docker", "logs", "--tail", "100", container)
            return result.stdout + result.stderr
        def process_state(container):
            return command("docker", "inspect", "-f", "{{.State.Status}}", container).stdout.strip()
        try:
            control(0)
            writer = start(3)
            wait_for("healthy wait for future start", lambda: command(
                "docker", "exec", writer, "asi-chain-indexer", "--healthcheck", check=False).returncode == 0)
            assert db(CURSOR) == "-1" and db("SELECT count(*) FROM blocks") == "0"
            control(4, start_fault="probe_error")
            wait_for("failed boundary probe retried", lambda: "fixture boundary probe unavailable" in logs(writer))
            assert process_state(writer) == "running" and db(CURSOR) == "-1"
            control(4, start_fault="missing_start")
            wait_for("missing prefix stops writer", lambda: process_state(writer) == "exited")
            assert "set START_FROM_BLOCK=4" in logs(writer)
            assert db(CURSOR) == "-1" and db("SELECT count(*) FROM blocks") == "0"
            assert db("SELECT value FROM indexer_state WHERE key='initial_history_height'") == ""

            control(4, start_fault="unavailable_start")
            writer = start(3)
            wait_for("retry-only fresh start", lambda: "retryable bodies at height 3" in logs(writer))
            assert db(CURSOR) == "-1" and db("SELECT count(*) FROM blocks") == "0"
            assert db("SELECT value FROM indexer_state WHERE key='initial_history_height'") == ""
            command("docker", "stop", writer)
            control(4, start_fault="pruned")
            writer = start(4)
            wait_for("explicit pruned start accepted", lambda: db(CURSOR) == "4")
            assert db("SELECT count(*) FROM blocks") == "0"
            assert db("SELECT value FROM indexer_state WHERE key='initial_history_height'") == "4"
            command("docker", "stop", writer)
            # Emulate an older database with a pruned prefix and no stored initial height.
            db("DELETE FROM indexer_state WHERE key='initial_history_height'")
            control(5, start_fault="unavailable")
            writer = start(200)
            wait_for("resume requests next height despite changed config", lambda: "retryable bodies at height 5" in logs(writer))
            assert db(CURSOR) == "4"
            assert db("SELECT value FROM indexer_state WHERE key='initial_history_height'") == "4"
            address = command("docker", "inspect", "-f",
                              "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", writer).stdout.strip()
            status = json.loads(inside("observer", "python", "-c",
                "import sys,urllib.request as u;print(u.urlopen('http://'+sys.argv[1]+':9090/status',timeout=3).read().decode())",
                address))
            assert status["config"]["start_from_block"] == 200 and status["config"]["initial_history_height"] == 4
            assert status["indexer"]["syncing_from_genesis"] is False
            control(5)
            wait_for("resumed above pruned prefix", lambda: db(CURSOR) == "5")
            assert db("SELECT min(block_number) FROM blocks") == "5"
            command("docker", "stop", writer)
            sql("CREATE DATABASE startup_mixed TEMPLATE asichain")
            control(2, start_fault="mixed")
            writer = start(2, "startup_mixed")
            wait_for("mixed fresh start holds cursor", lambda: "retryable bodies at height 2" in logs(writer))
            assert sql(CURSOR, "startup_mixed") == "-1"
            assert sql("SELECT array_agg(block_number) FROM blocks", "startup_mixed") == "{2}"
            assert sql("SELECT value FROM indexer_state WHERE key='initial_history_height'", "startup_mixed") == "2"
            print("PASS future start, transient probe, explicit gap, retry-only and mixed starts, pruned prefix and legacy cursor resume", flush=True)
        finally:
            for container in temporary:
                command("docker", "rm", "-f", container, check=False)

    try:
        dc("up", "--pull", "never", "-d", "--wait", "--wait-timeout", "120", "pg-rust", "observer")
        for service in ("pg-rust", "observer"):
            containers[service] = dc("ps", "-aq", service)
        assert http("ready")["height"] == 5
        test_startup()
        control(0, scenario="sync_faults", pending=True)
        dc("up", "--pull", "never", "--no-deps", "-d", "rust")
        containers["rust"] = dc("ps", "-aq", "rust")
        cursor(0)
        pending = f"SELECT phlo_price::text || '/' || is_rejected::text FROM pending_deploys WHERE sig='{digest('pending')}'"
        wait_for("exact rejected pending deploy", lambda: sql(pending) == f"{2**80+17}/true")
        assert state("pending_deploys_status")["total_available"] == 3
        control(2, start_fault="interior_gap")
        wait_for("missing interior height holds progress", lambda:
                 "incomplete range after height 0" in command("docker", "logs", "--tail", "100", containers["rust"]).stdout)
        assert sql(CURSOR) == "0" and sql("SELECT count(*) FROM blocks") == "1"
        before = snapshot()
        control(1, start_fault="relocated_hash")
        wait_for("relocated hash processed", lambda:
                 sql(CURSOR) != "0" or read_counts(1, digest("block/0"))["ranges"] >= 2)
        assert sql(CURSOR) == "0", "the genesis hash cannot cover height one"
        assert before == snapshot()
        control(1, retry=1, pending=False)
        wait_for("two trace retries", lambda: trace_attempts(digest("block/1")) >= 2)
        assert sql(CURSOR) == "0" and sql("SELECT count(*) FROM blocks") == "1"
        wait_for("pending snapshot cleared", lambda: sql("SELECT count(*) FROM pending_deploys") == "0")
        restart(crash=True)
        attempts = trace_attempts(digest("block/1"))
        wait_for("retried after restart", lambda: trace_attempts(digest("block/1")) > attempts)
        assert sql(CURSOR) == "0"
        control(1)
        cursor(1)
        assert sql("SELECT count(*) FROM transfers") == "2"
        assert sql("SELECT block_hash FROM blocks WHERE block_number=1") == digest("block/1")
        print("PASS relocated hash rejection, corrected range, pending snapshot, retry rollback and process restart", flush=True)

        control(2, sibling="unavailable")
        wait_for("served sibling", lambda: sql("SELECT count(*) FROM blocks WHERE block_number=2") == "1")
        assert sql(CURSOR) == "1"
        # A previous process can have committed a sibling before the height
        # cursor advanced. Older schemas leave the size of that row NULL.
        command("docker", "stop", containers["rust"])
        stored = f"block_hash='{digest('block/2')}'"
        expected_size = sql(f"SELECT block_size FROM blocks WHERE {stored}")
        assert int(expected_size) > 0
        before = snapshot()
        sql(f"UPDATE blocks SET block_size=NULL WHERE {stored}")
        assert sql(f"SELECT block_size IS NULL FROM blocks WHERE {stored}") == "t"
        started = restart()
        wait_for("partial restart restores the existing block's size", lambda:
                 sql(f"SELECT block_size FROM blocks WHERE {stored}") == expected_size)
        # Wait for the second writer to process that same range again.
        wait_for("retryable sibling after restart", lambda: "retryable bodies at height 2" in
                 command("docker", "logs", "--since", started, containers["rust"]).stdout)
        healed = read_counts(2, digest("block/2"))
        # By the second new range request at least one full retry has finished.
        wait_for("complete sibling revisited", lambda:
                 read_counts(2, digest("block/2"))["ranges"] >= healed["ranges"] + 2)
        assert read_counts(2, digest("block/2"))["details"] == healed["details"]
        assert sql(CURSOR) == "1" and before == snapshot()
        control(2, sibling="pruned")
        cursor(2)
        sibling = digest("sibling/2")
        assert state("block_coverage")["heights"]["2"] == [sibling]
        restart()
        control(3)
        cursor(3)
        degraded = state("block_coverage")["degraded_blocks"][digest("block/3")]
        assert degraded == {"block_height": 3, "missing_parents": [sibling]}
        print("PASS partial restart restores NULL size and preserves complete rows, permanent pruning and durable degraded child", flush=True)

        hidden = digest("hidden/3")
        control(4, retry_hash=hidden)
        wait_for("hidden ancestor trace retry", lambda: trace_attempts(hidden) >= 1)
        assert sql(CURSOR) == "3"
        checkpoint = state("ancestor_recovery_path")
        assert [x[0] for x in checkpoint] == [digest("block/4"), hidden]
        restart(crash=True)
        control(4)
        cursor(4)
        assert state("ancestor_recovery_path") is None
        assert sql("SELECT count(*) FROM block_parents WHERE block_hash="
                   f"'{digest('block/4')}' AND parent_hash='{hidden}'") == "1"
        assert sql(f"SELECT count(*) FROM transfers WHERE block_hash='{hidden}'") == "1"
        assert sql("SELECT count(*) FROM blocks") == "6"
        print("PASS persisted ancestor checkpoint and out-of-order replay", flush=True)

        before = snapshot()
        control(5, gone=5)
        rust_id = containers["rust"]
        wait_for("fatal replay HTTP 410", lambda: command("docker","inspect","-f","{{.State.Status}}",rust_id).stdout.strip()=="exited")
        assert command("docker","inspect","-f","{{.State.ExitCode}}",rust_id).stdout.strip() != "0"
        logs = command("docker", "logs", "--tail", "100", rust_id)
        assert "HTTP 410" in logs.stdout + logs.stderr
        assert sql(CURSOR) == "4" and before == snapshot()
        control(5)
        restart()
        cursor(5)
        assert sql("SELECT count(*) FROM transfers") == "11"
        before = snapshot()
        restart()
        wait_for("restarted indexer ready", lambda:
                 command("docker", "exec", rust_id, "asi-chain-indexer", "--healthcheck", check=False).returncode == 0)
        assert sql(CURSOR) == "5" and before == snapshot()
        print("PASS fatal HTTP 410, recovery and idempotent restart", flush=True)
    except Exception:
        print(dc("logs", "--tail", "35", "rust", "observer", check=False))
        raise
    finally:
        dc("down", "--volumes", "--remove-orphans")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="indexer-sync-faults-") as workdir:
        override = Path(workdir) / "faults.yml"
        override.write_text("services:\n  observer:\n"
                            "    entrypoint: [python, /fixture/startup_observer.py]\n"
                            "  rust:\n    environment:\n"
                            "      PENDING_DEPLOYS_NODES: observer:40452\n"
                            "      PENDING_DEPLOYS_INTERVAL: '1'\n"
                            "      PENDING_DEPLOYS_TIMEOUT: '0.5'\n"
                            "      SYNC_INTERVAL: '0.2'\n"
                            "      ANCESTOR_RECOVERY_STEPS: '1'\n", encoding="utf-8")
        run(override)
