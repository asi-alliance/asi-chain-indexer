"""Verify migration 009 and public Hasura peaks using deployments written by Rust.

Run with the same INDEXER_FIXTURE_IMAGE and INDEXER_RUST_IMAGE as sync_faults.py.
Services and test credentials stay in a disposable, internal Compose network.
"""
import json
import os
from datetime import datetime
from decimal import Decimal
from pathlib import Path
import subprocess
import tempfile
import uuid

from sync_faults import CURSOR, wait_for


HERE = Path(__file__).resolve().parent
BASE_MS = 1771000000000
PROFILE = """
services:
  peak-graphql:
    image: hasura/graphql-engine:v2.51.4
    environment:
      HASURA_GRAPHQL_DATABASE_URL: postgresql://indexer:localonly@pg-rust:5432/asichain
      HASURA_GRAPHQL_ADMIN_SECRET: localonly
      HASURA_GRAPHQL_UNAUTHORIZED_ROLE: public
      HASURA_GRAPHQL_ENABLE_TELEMETRY: "false"
      HASURA_GRAPHQL_STRINGIFY_NUMERIC_TYPES: "true"
      GHCRTS: "-N2"
    depends_on:
      pg-rust: {condition: service_healthy}
  observer:
    volumes:
      - ../../scripts/full-init-hasura.sh:/peak-metadata.sh:ro
  pg-rust:
    volumes:
      - ../../scripts/refresh-network-metrics-once.sh:/peak-refresh.sh:ro
"""


def check_row(row, count, seconds, start_ms):
    assert int(row["deployments_count"]) == count, row
    assert row["range_hours"] == 1 and row["window_seconds"] == seconds, row
    # PostgreSQL numeric division rounds repeating fractions at its result scale.
    assert abs(Decimal(str(row["peak_tps"])) * seconds - count) < Decimal("1e-14"), row
    if start_ms is None:
        assert row["window_start"] is None and row["window_end"] is None, row
    else:
        start = datetime.fromisoformat(row["window_start"])
        end = datetime.fromisoformat(row["window_end"])
        assert start.tzinfo and end.tzinfo, row
        assert round(start.timestamp() * 1000) == start_ms, row
        assert (end - start).total_seconds() == seconds, row


def run(profile):
    env = dict(os.environ, BLOCKS="62", DEPLOYS="65", PAYMENTS="1")
    env.setdefault("INDEXER_RUST_IMAGE", "asi-chain-indexer-rust:local")
    env.setdefault("INDEXER_PYTHON_IMAGE", env["INDEXER_FIXTURE_IMAGE"])
    compose = ["docker", "compose", "-p", "rust-peak-" + uuid.uuid4().hex[:12],
               "-f", str(HERE / "compose.yml"), "-f", str(profile)]

    def dc(*args, deadline=120):
        result = subprocess.run(compose + list(args), env=env, encoding="utf-8",
                                errors="replace", capture_output=True, timeout=deadline)
        if result.returncode:
            raise RuntimeError(f"Compose {args[0]} failed: {result.stderr[-1800:] or result.stdout[-1800:]}")
        return result.stdout.strip()

    def sql(statement):
        return dc("exec", "-T", "pg-rust", "psql", "-XAtq", "-v", "ON_ERROR_STOP=1",
                  "-U", "indexer", "-d", "asichain", "-c", statement)

    def http(url, payload=None):
        args = ["exec", "-T", "observer", "curl", "--max-time", "10", "-fsS"]
        if payload is not None:
            args.extend(["-H", "Content-Type: application/json", "-d", json.dumps(payload)])
        return json.loads(dc(*args, url))

    def graphql(query):
        # Anonymous, exactly as an explorer client queries the public role.
        return http("http://peak-graphql:8080/v1/graphql", {"query": query})

    def check_peak(count, seconds, start_ms):
        query = ("{ get_peak_tps(args:{p_range_hours:1,p_window_seconds:%d}) "
                 "{ peak_tps deployments_count window_start window_end window_seconds range_hours } }") % seconds
        result = graphql(query)
        assert "errors" not in result, result
        rows = result["data"]["get_peak_tps"]
        assert len(rows) == 1 and isinstance(rows[0]["peak_tps"], str), rows
        check_row(rows[0], count, seconds, start_ms)
        stored = json.loads(sql(f"SELECT jsonb_agg(p) FROM public.get_peak_tps(1,{seconds}) p"),
                            parse_float=Decimal)
        assert len(stored) == 1, stored
        check_row(stored[0], count, seconds, start_ms)

    def refresh():
        output = dc("exec", "-T", "pg-rust", "sh", "/peak-refresh.sh", "--db_url",
                    "postgresql://indexer:localonly@pg-rust:5432/asichain")
        # The cron script logs SQL failures and can exit successfully after logging.
        assert "finished successfully" in output, output

    def release(height):
        http("http://observer:40453/control", {"tip": height})
        wait_for(f"Rust committed height {height}", lambda: sql(CURSOR) == str(height), timeout=120)

    try:
        dc("up", "-d", "--wait", "--wait-timeout", "120", "observer", "pg-rust", "peak-graphql",
           deadline=180)
        dc("up", "-d", "--wait", "--wait-timeout", "90", "rust")
        wait_for("Rust indexed genesis", lambda: sql(CURSOR) == "0")
        dc("exec", "-T", "-w", "/tmp", "-e", "HASURA_BASE=http://peak-graphql:8080",
           "-e", "HASURA_ADMIN_SECRET=localonly", "observer", "bash", "/peak-metadata.sh", deadline=180)
        public = graphql("{ __schema { queryType { fields { name } } mutationType { fields { name } } } }")
        schema = public["data"]["__schema"]
        fields = {f["name"] for f in schema["queryType"]["fields"]}
        mutations = {f["name"] for f in (schema["mutationType"] or {}).get("fields", [])}
        assert "get_peak_tps" in fields and "network_tps_seconds" not in fields, fields
        assert "refresh_network_tps_seconds" not in fields | mutations
        assert "errors" in graphql("{ network_tps_seconds(limit:1) { deployments_count } }")
        check_peak(0, 1, None)

        # Heights 1..3 have two deploys each. Heights 4..62 have one each.
        # Each height is a second apart. The earliest tied 1s peak is height 1.
        release(2)
        refresh()
        check_peak(2, 1, BASE_MS + 1000)
        check_peak(4, 60, BASE_MS + 1000)
        release(62)
        assert sql("SELECT count(*) FROM deployments") == "65"
        for _ in range(2):
            refresh()
            check_peak(2, 1, BASE_MS + 1000)
            check_peak(63, 60, BASE_MS + 1000)
            assert sql("SELECT count(*) || '/' || sum(deployments_count) FROM network_tps_seconds") == "62/65"
        # The trailing chain rate includes blocks (2s,62s]. The historical
        # sliding peak includes [1s,61s). Restart resets only process counters.
        dc("restart", "rust")
        def healthy():
            try:
                return http("http://rust:9090/readiness")["ready"]
            except RuntimeError:
                return False
        wait_for("restarted Rust API", healthy)
        stats = http("http://rust:9090/api/stats/network")
        assert stats["network"]["chain_tps_window_end_ms"] == BASE_MS + 62000, stats
        assert stats["network"]["chain_deployments_per_second"] == 61 / 60, stats
        assert stats["indexer"]["indexing_deployments_per_second"] == 0, stats
        check_peak(63, 60, BASE_MS + 1000)
        print("65 Rust-written deployments; public SQL/GraphQL peaks 2 and 63/60; "
              "trailing block-time 61/60; process rate 0 after restart", flush=True)
    finally:
        dc("down", "--volumes", "--remove-orphans")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        overlay = Path(directory) / "peak.yml"
        overlay.write_text(PROFILE, encoding="utf-8")
        run(overlay)
