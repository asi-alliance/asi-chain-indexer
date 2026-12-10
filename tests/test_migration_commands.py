"""Exercise real PostgreSQL transitions, adoption and rollback through the public CLI."""

import asyncio
import json
import os
import sys
from datetime import datetime, timedelta, timezone
from decimal import Decimal
from urllib.parse import urlsplit, urlunsplit
from uuid import uuid4

import asyncpg
import pytest
import pytest_asyncio

from src.migration_support import CATALOG_SQL, LOCK_KEY, ROOT
from src.amounts import MAX_AMOUNT

pytestmark = pytest.mark.integration
SQL_FILES = sorted((ROOT / "migrations").glob("[0-9][0-9][0-9]_*.sql"))


@pytest_asyncio.fixture
async def isolated():
    url = os.environ.get("TEST_DATABASE_URL")
    if not url:
        pytest.skip(
            "Set TEST_DATABASE_URL to a disposable PostgreSQL server with CREATEDB."
        )
    admin = await asyncpg.connect(url)
    name = "revision_test_" + uuid4().hex
    conn = None
    try:
        await admin.execute(f'CREATE DATABASE "{name}"')
        test_url = urlunsplit(urlsplit(url)._replace(path="/" + name))
        conn = await asyncpg.connect(test_url)
        await conn.execute("SET search_path TO public, pg_catalog")
        yield conn, test_url
    finally:
        if conn:
            await conn.close()
        await admin.execute(f'DROP DATABASE IF EXISTS "{name}"')
        await admin.close()


async def cli(url, *args):
    env = dict(os.environ, DATABASE_URL=url)
    process = await asyncio.create_subprocess_exec(
        sys.executable,
        "-m",
        "src.migrate",
        *args,
        cwd=ROOT,
        env=env,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
    )
    stdout, stderr = await asyncio.wait_for(process.communicate(), 30)
    return process.returncode, stdout.decode(), stderr.decode()


async def apply_through(conn, revision):
    for i, path in enumerate(SQL_FILES[: revision + 1]):
        await conn.execute(path.read_text())
        if i == 0:
            await conn.execute("""
                INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
                VALUES ('legacy',1,1,'validator','finalized');
                INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                                        deployer_address,term,timestamp,sig)
                VALUES ('legacy','legacy',1,'sender','sender','term',1,'legacy');
                INSERT INTO transfers(deploy_id,block_hash,block_number,from_address,to_address,
                                      amount_dust,amount_asi,timestamp)
                VALUES ('legacy','legacy',1,'sender','receiver',123456789,1.23456789,1);
                UPDATE deployments SET phlo_price=9223372036854775807;
                INSERT INTO pending_deploys(sig,deployer,deployer_address,term,timestamp,phlo_price)
                VALUES ('pending','sender','sender','Nil',1,9223372036854775807);
            """)


@pytest.mark.asyncio
async def test_empty_upgrade_and_repeat_do_not_replay_sql(isolated):
    conn, url = isolated
    assert await cli(url, "status") == (0, "unversioned\n", "")
    for _ in range(2):
        code, _, error = await cli(url, "upgrade")
        assert code == 0, error
        assert await conn.fetchval("SELECT version_num FROM alembic_version") == "009"
    assert (
        await conn.fetchval(
            "SELECT data_type FROM information_schema.columns "
            "WHERE table_name='deployments' AND column_name='phlo_price'"
        )
        == "numeric"
    )
    assert await conn.fetchval("SELECT count(*) FROM native_transfer_calls") == 0
    assert (
        await conn.fetchval(
            "SELECT value FROM indexer_state WHERE key='native_transfer_backfill_required'"
        )
        == "0"
    )
    assert await cli(url, "status") == (0, "009\n", "")


@pytest.mark.parametrize("revision", range(10))
@pytest.mark.asyncio
async def test_adoption_and_upgrade_preserve_history_and_repair_flag(
    isolated, revision
):
    conn, url = isolated
    await apply_through(conn, revision)
    expected = json.loads(
        (ROOT / "migration_env/profiles" / f"{revision:03}.json").read_text()
    )
    assert dict(await conn.fetch(CATALOG_SQL)) == expected
    before = await conn.fetchrow("SELECT amount_dust,amount_asi FROM transfers")
    code, _, error = await cli(url, "adopt", "--revision", f"{revision:03}")
    assert code == 0, error
    assert (
        await conn.fetchval("SELECT version_num FROM alembic_version")
        == f"{revision:03}"
    )
    assert await conn.fetchrow("SELECT amount_dust,amount_asi FROM transfers") == before
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    assert await conn.fetchval("SELECT version_num FROM alembic_version") == "009"
    assert await conn.fetchrow("SELECT amount_dust,amount_asi FROM transfers") == before
    assert await conn.fetchval("SELECT token_decimals FROM transfers") == 8
    assert await conn.fetchval("SELECT count(*) FROM blocks") == 1
    assert (
        await conn.fetchval(
            "SELECT value FROM indexer_state WHERE key='native_transfer_backfill_required'"
        )
        == "1"
    )
    for table in ("deployments", "pending_deploys"):
        assert await conn.fetchval(f"SELECT phlo_price FROM {table}") == 2**63 - 1
        for price in (2**63, 10**19 + 1, 2**128, MAX_AMOUNT):
            await conn.execute(f"UPDATE {table} SET phlo_price=$1", Decimal(price))
            assert await conn.fetchval(f"SELECT phlo_price FROM {table}") == price
        for price in (-1, MAX_AMOUNT + 1):
            with pytest.raises(asyncpg.CheckViolationError):
                await conn.execute(f"UPDATE {table} SET phlo_price=$1", Decimal(price))


@pytest.mark.asyncio
async def test_existing_schema_requires_explicit_adoption(isolated):
    conn, url = isolated
    await apply_through(conn, 0)
    code, _, error = await cli(url, "upgrade")
    assert code != 0 and "adopt" in error
    assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None
    assert await conn.fetchval("SELECT count(*) FROM transfers") == 1


@pytest.mark.parametrize(
    "change",
    [
        "ALTER TABLE transfers DROP CONSTRAINT uq_transfer_event",
        "DROP VIEW native_transfer_lifecycle",
        "DROP TRIGGER new_transfer_notify ON transfers",
        "ALTER TABLE transfers DISABLE TRIGGER new_transfer_notify",
        "ALTER TABLE blocks ADD COLUMN unexpected_column integer",
        "DROP INDEX ix_native_transfer_results_call_id",
    ],
)
@pytest.mark.asyncio
async def test_partial_schema_is_not_stamped(isolated, change):
    conn, url = isolated
    await apply_through(conn, 3)
    await conn.execute(change)
    code, _, error = await cli(url, "adopt", "--revision", "003")
    assert code != 0 and "does not match" in error
    assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None


@pytest.mark.parametrize(
    "revision", [3, 4, 5, 6, 7], ids=["003", "004", "005", "006", "007"]
)
@pytest.mark.parametrize(
    "table,mode",
    [
        ("native_transfer_calls", "DISABLE"),
        ("blocks", "DISABLE"),
        ("native_transfer_calls", "ENABLE REPLICA"),
    ],
    ids=["disabled-child", "disabled-parent", "replica-only"],
)
@pytest.mark.asyncio
async def test_adoption_rejects_changed_fk_enforcement(isolated, revision, table, mode):
    conn, url = isolated
    await apply_through(conn, revision)
    trigger = await conn.fetchval(
        "SELECT t.tgname FROM pg_trigger t "
        "JOIN pg_constraint c ON c.oid=t.tgconstraint "
        "WHERE t.tgrelid=$1::regclass AND t.tgisinternal AND c.contype='f' "
        "ORDER BY t.tgname LIMIT 1",
        table,
    )
    assert trigger is not None
    await conn.execute(f'ALTER TABLE {table} {mode} TRIGGER "{trigger}"')
    code, _, error = await cli(url, "adopt", "--revision", f"{revision:03}")
    assert code != 0 and "fk-trigger:" in error
    assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None
    assert await conn.fetchval("SELECT count(*) FROM transfers") == 1


@pytest.mark.parametrize(
    "revision", [0, 4, 5, 6, 7], ids=["000", "004", "005", "006", "007"]
)
@pytest.mark.parametrize(
    "change",
    [
        "ALTER SEQUENCE transfers_id_seq AS smallint MAXVALUE 2",
        "ALTER SEQUENCE transfers_id_seq INCREMENT BY 2",
        "ALTER SEQUENCE transfers_id_seq MINVALUE 0",
        "ALTER SEQUENCE transfers_id_seq MAXVALUE 2",
        "ALTER SEQUENCE transfers_id_seq START WITH 2",
        "ALTER SEQUENCE transfers_id_seq CACHE 2",
        "ALTER SEQUENCE transfers_id_seq CYCLE",
        "ALTER SEQUENCE transfers_id_seq OWNED BY NONE",
        "ALTER SEQUENCE transfers_id_seq OWNED BY blocks.block_number",
        "CREATE SEQUENCE unexpected_seq OWNED BY transfers.id",
    ],
    ids=[
        "type",
        "increment",
        "minimum",
        "maximum",
        "start",
        "cache",
        "cycle",
        "unowned",
        "wrong-column",
        "extra-owned",
    ],
)
@pytest.mark.asyncio
async def test_adoption_rejects_changed_owned_sequence(isolated, revision, change):
    conn, url = isolated
    await apply_through(conn, revision)
    before = await conn.fetchrow("SELECT * FROM transfers")
    await conn.execute(change)
    code, _, error = await cli(url, "adopt", "--revision", f"{revision:03}")
    assert code != 0 and "sequence:" in error
    assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None
    assert await conn.fetchrow("SELECT * FROM transfers") == before


@pytest.mark.parametrize("is_called", [False, True])
@pytest.mark.asyncio
async def test_adoption_preserves_sequence_progress_and_unrelated_objects(
    isolated, is_called
):
    conn, url = isolated
    await apply_through(conn, 4)
    await conn.execute("SELECT setval('transfers_id_seq', 1000, $1)", is_called)
    await conn.execute(
        "CREATE TABLE unrelated (id SERIAL PRIMARY KEY); "
        "CREATE SEQUENCE unrelated_seq AS smallint INCREMENT BY 2 MAXVALUE 7"
    )
    code, _, error = await cli(url, "adopt", "--revision", "004")
    assert code == 0, error
    assert await cli(url, "status") == (0, "004\n", "")
    assert (await cli(url, "upgrade"))[0] == 0
    assert await conn.fetchval("SELECT nextval('transfers_id_seq')") == (
        1001 if is_called else 1000
    )
    assert await conn.fetchval("SELECT count(*) FROM transfers") == 1
    assert await conn.fetchval("SELECT to_regclass('unrelated')") is not None
    assert await conn.fetchval("SELECT to_regclass('unrelated_seq')") is not None


@pytest.mark.asyncio
async def test_wrong_revision_and_repeated_adoption_are_rejected(isolated):
    conn, url = isolated
    await apply_through(conn, 3)
    assert (await cli(url, "adopt", "--revision", "000"))[0] != 0
    assert (await cli(url, "adopt", "--revision", "003"))[0] == 0
    code, _, error = await cli(url, "adopt", "--revision", "003")
    assert code != 0 and "already" in error


@pytest.mark.asyncio
async def test_concurrent_migration_is_rejected_without_version_write(isolated):
    conn, url = isolated
    async with conn.transaction():
        await conn.execute("SELECT pg_advisory_xact_lock($1)", LOCK_KEY)
        code, _, error = await cli(url, "upgrade")
        assert code != 0 and "migration lock" in error
        assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None
    assert (await cli(url, "upgrade"))[0] == 0


@pytest.mark.asyncio
async def test_sql_failure_rolls_back_schema_data_and_revision(isolated):
    conn, url = isolated
    await apply_through(conn, 0)
    assert (await cli(url, "adopt", "--revision", "000"))[0] == 0
    # A negative legacy amount cannot pass the new uint256 constraint. The view
    # drop/column additions before that failure must roll back with the revision.
    await conn.execute("UPDATE transfers SET amount_dust=-1")
    code, _, _ = await cli(url, "upgrade")
    assert code != 0
    assert await conn.fetchval("SELECT version_num FROM alembic_version") == "000"
    assert (
        await conn.fetchval("SELECT to_regclass('transaction_history_view')")
        is not None
    )
    assert (
        await conn.fetchval(
            "SELECT count(*) FROM information_schema.columns "
            "WHERE table_name='blocks' AND column_name='token_decimals'"
        )
        == 0
    )
    assert await conn.fetchval("SELECT amount_dust FROM transfers") == -1


@pytest.mark.asyncio
async def test_004_failure_before_stamp_retains_schema_revision_and_lock(
    isolated, monkeypatch
):
    from alembic import op
    from src import migrate, migration_support

    conn, url = isolated
    await apply_through(conn, 3)
    assert (await cli(url, "adopt", "--revision", "003"))[0] == 0
    monkeypatch.setenv("DATABASE_URL", url)
    apply_sql = migration_support.apply_sql

    def fail_after_sql(filename):
        apply_sql(filename)
        if filename.startswith("004_"):

            async def check_lock(driver):
                competitor = await asyncpg.connect(url)
                try:
                    assert not await competitor.fetchval(
                        "SELECT pg_try_advisory_xact_lock($1)", LOCK_KEY
                    )
                finally:
                    await competitor.close()

            op.get_bind().connection.dbapi_connection.run_async(check_lock)
            raise RuntimeError("Injected failure after SQL and before stamping")

    monkeypatch.setattr(migration_support, "apply_sql", fail_after_sql)
    with pytest.raises(RuntimeError, match="Injected failure"):
        await migrate.run("upgrade")
    assert await conn.fetchval("SELECT version_num FROM alembic_version") == "003"
    for table in ("deployments", "pending_deploys"):
        assert await conn.fetchval(f"SELECT phlo_price FROM {table}") == 2**63 - 1
        assert (
            await conn.fetchval(
                "SELECT data_type FROM information_schema.columns "
                "WHERE table_name=$1 AND column_name='phlo_price'",
                table,
            )
            == "bigint"
        )
    assert await conn.fetchval("SELECT count(*) FROM transfers") == 1


async def network_metrics(conn):
    return await conn.fetch(
        "SELECT * FROM get_network_metrics(1, 6) ORDER BY bucket_start"
    )


@pytest.mark.asyncio
async def test_network_metrics_return_empty_buckets_without_data(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    before = await conn.fetchval("SELECT now()")
    rows = await network_metrics(conn)
    assert len(rows) == 6
    assert all(row["deployments_count"] == row["transfers_count"] == 0 for row in rows)
    assert rows[-1]["bucket_end"] >= before
    assert rows[-1]["bucket_end"] - rows[0]["bucket_start"] == timedelta(hours=1)

    await conn.execute("""
        INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
        VALUES ('only',0,1762770000000,'validator','finalized')
    """)
    rows = await network_metrics(conn)
    assert len(rows) == 6
    block_time = datetime.fromtimestamp(1762770000, timezone.utc)
    assert rows[-1]["bucket_end"] == block_time + timedelta(seconds=1)


@pytest.mark.asyncio
async def test_005_upgrade_replaces_failing_network_metrics_on_tracked_004(isolated):
    conn, url = isolated
    for path in SQL_FILES[:5]:
        await conn.execute(path.read_text())
    with pytest.raises(asyncpg.PostgresError, match="interval out of range"):
        await network_metrics(conn)
    assert (await cli(url, "adopt", "--revision", "004"))[0] == 0
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    assert await cli(url, "status") == (0, "009\n", "")
    assert len(await network_metrics(conn)) == 6


async def peak_tps(conn, hours=1, window=1):
    return await conn.fetch("SELECT * FROM get_peak_tps($1, $2)", hours, window)


@pytest.mark.asyncio
async def test_peak_tps_returns_zero_without_data(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    rows = await peak_tps(conn)
    assert len(rows) == 1
    assert rows[0]["peak_tps"] == 0
    assert rows[0]["window_start"] is None
    assert rows[0]["window_end"] is None
    assert rows[0]["deployments_count"] == 0


@pytest.mark.asyncio
async def test_peak_tps_uses_per_second_rollup_and_range(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    base = 1762770000000
    await conn.execute(
        """
        INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
        VALUES ('peak-block',1,$1,'validator','finalized');
        """,
        base + 2_000,
    )
    values = []
    for index in range(10):
        values.append((f"old-{index}", base - 2 * 3600 * 1000))
    for index in range(3):
        values.append((f"recent-a-{index}", base))
    for index in range(5):
        values.append((f"recent-b-{index}", base + 1_000))
    values.append(("recent-c", base + 2_000))
    await conn.executemany(
        """INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                                   deployer_address,term,timestamp,sig)
           VALUES ($1,'peak-block',1,'k','a','t',$2,$1)""",
        values,
    )
    await conn.execute("SELECT refresh_network_tps_seconds(0, 10)")

    recent = await peak_tps(conn, 1, 1)
    assert len(recent) == 1
    assert recent[0]["deployments_count"] == 5
    assert float(recent[0]["peak_tps"]) == 5.0
    assert recent[0]["window_start"] == datetime.fromtimestamp(
        (base + 1_000) / 1000, timezone.utc
    )
    assert recent[0]["window_end"] == datetime.fromtimestamp(
        (base + 2_000) / 1000, timezone.utc
    )

    all_time = await peak_tps(conn, 0, 1)
    assert all_time[0]["deployments_count"] == 10
    assert float(all_time[0]["peak_tps"]) == 10.0

    minute = await peak_tps(conn, 1, 60)
    assert minute[0]["deployments_count"] == 9
    assert float(minute[0]["peak_tps"]) == 0.15
    assert minute[0]["window_seconds"] == 60

    # A short rebuild window picks up late-indexed deploys and removed rows.
    await conn.execute(
        """INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                                   deployer_address,term,timestamp,sig)
           VALUES ('late','peak-block',1,'k','a','t',$1,'late')""",
        base + 1_000,
    )
    await conn.execute("SELECT refresh_network_tps_seconds(0, 10)")
    after_insert = await peak_tps(conn, 1, 1)
    assert after_insert[0]["deployments_count"] == 6
    await conn.execute("DELETE FROM deployments WHERE deploy_id='late'")
    await conn.execute("SELECT refresh_network_tps_seconds(0, 10)")
    after_delete = await peak_tps(conn, 1, 1)
    assert after_delete[0]["deployments_count"] == 5


@pytest.mark.asyncio
async def test_peak_tps_rejects_invalid_arguments(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    with pytest.raises(asyncpg.PostgresError, match="p_window_seconds"):
        await conn.fetch("SELECT * FROM get_peak_tps(1, 0)")
    with pytest.raises(asyncpg.PostgresError, match="p_range_hours"):
        await conn.fetch("SELECT * FROM get_peak_tps(-1, 1)")
    with pytest.raises(asyncpg.PostgresError, match="p_rebuild_minutes"):
        await conn.execute("SELECT refresh_network_tps_seconds(0, 0)")


@pytest.mark.asyncio
async def test_peak_tps_rejects_null_arguments(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    # Hasura exposes the defaulted arguments as nullable, so null must raise a
    # controlled error instead of a dynamic-SQL syntax error or an all-history
    # result with a null range.
    with pytest.raises(asyncpg.PostgresError, match="p_window_seconds"):
        await conn.fetch("SELECT * FROM get_peak_tps(1, NULL)")
    with pytest.raises(asyncpg.PostgresError, match="p_range_hours"):
        await conn.fetch("SELECT * FROM get_peak_tps(NULL, 1)")
    with pytest.raises(asyncpg.PostgresError, match="p_lookback_hours"):
        await conn.execute("SELECT refresh_network_tps_seconds(NULL, 10)")
    with pytest.raises(asyncpg.PostgresError, match="p_rebuild_minutes"):
        await conn.execute("SELECT refresh_network_tps_seconds(720, NULL)")


@pytest.mark.asyncio
async def test_first_tps_backfill_covers_the_boundary_second(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    # The data edge carries milliseconds; the lookback boundary must not drop
    # deployments earlier in the same second.
    base = 1762770002123
    boundary_second = ((base + 1_000 - 3_600_000) // 1_000) * 1_000
    await conn.execute(
        """
        INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
        VALUES ('edge-block',1,$1,'validator','finalized');
        """,
        base,
    )
    await conn.executemany(
        """INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                                   deployer_address,term,timestamp,sig)
           VALUES ($1,'edge-block',1,'k','a','t',$2,$1)""",
        [
            ("edge-early", boundary_second + 100),
            ("edge-late", boundary_second + 200),
            ("edge-latest", base),
        ],
    )
    await conn.execute("SELECT refresh_network_tps_seconds(1, 10)")
    assert await conn.fetchval(
        "SELECT deployments_count FROM network_tps_seconds WHERE second_start=$1",
        datetime.fromtimestamp(boundary_second / 1000, timezone.utc),
    ) == 2


@pytest.mark.asyncio
async def test_zero_lookback_rebuilds_history_older_than_the_tail(isolated):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    base = 1762770000000
    await conn.execute(
        """
        INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
        VALUES ('history-block',1,$1,'validator','finalized');
        """,
        base,
    )
    await conn.executemany(
        """INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                                   deployer_address,term,timestamp,sig)
           VALUES ($1,'history-block',1,'k','a','t',$2,$1)""",
        [
            ("history-2h", base - 2 * 3_600_000),
            ("history-1h", base - 3_600_000),
            ("history-now", base),
        ],
    )
    # A bounded lookback only aggregates its own window.
    await conn.execute("SELECT refresh_network_tps_seconds(1, 10)")
    assert await conn.fetchval("SELECT count(*) FROM network_tps_seconds") == 1
    # p_lookback_hours = 0 must aggregate all retained history, not just the
    # rebuild tail of the already aggregated rows.
    await conn.execute("SELECT refresh_network_tps_seconds(0, 10)")
    assert await conn.fetchval("SELECT count(*) FROM network_tps_seconds") == 3
    peak = await peak_tps(conn, 3, 1)
    assert peak[0]["deployments_count"] == 1
    assert peak[0]["window_start"] == datetime.fromtimestamp(
        (base - 2 * 3_600_000) / 1000, timezone.utc
    )


LIFECYCLE_ROWS = """
    INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
    VALUES ('b1',1,1,'validator','finalized'),('b2',2,2,'validator','finalized');
    INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                            deployer_address,term,timestamp,sig)
    VALUES ('start','b1',1,'k','a','t',1,'start'),('later','b2',2,'k','a','t',2,'later'),
           ('fork','b2',2,'k','a','t',2,'fork');
    INSERT INTO native_transfer_calls(id,block_hash,deploy_id,event_index,return_channel,
                                      requested_amount,token_decimals,timestamp)
    VALUES ('done','b1','start',0,'r0','5',18,1),('waiting','b1','start',1,'r1','6',18,1),
           ('copy','b2','fork',0,'r0','5',18,2);
    INSERT INTO native_transfer_results(id,call_id,block_hash,deploy_id,response_index,
                                        phase,success,timestamp)
    VALUES ('result','done','b2','later',0,'final',true,2);
    INSERT INTO native_transfer_result_aliases(result_id,call_id)
    VALUES ('result','copy'),('result','done');
    INSERT INTO transfers(deploy_id,block_hash,block_number,from_address,to_address,
                          amount_dust,amount_asi,timestamp,event_index,native_result_id)
    VALUES ('later','b2',2,'a','b',5,0.000000000000000005,2,0,'result');
"""


async def lifecycle(conn):
    rows = await conn.fetch(
        "SELECT * FROM native_transfer_lifecycle ORDER BY call_id, result_id"
    )
    return [dict(row) for row in rows]


@pytest.mark.asyncio
async def test_006_upgrade_keeps_lifecycle_rows_and_drops_self_aliases(isolated):
    conn, url = isolated
    for path in SQL_FILES[:6]:
        await conn.execute(path.read_text())
    await conn.execute(LIFECYCLE_ROWS)
    before = await lifecycle(conn)
    assert [(row["call_id"], row["status"]) for row in before] == [
        ("copy", "coalesced"),
        ("done", "completed"),
        ("waiting", "pending"),
    ]
    assert (await cli(url, "adopt", "--revision", "005"))[0] == 0
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    assert await cli(url, "status") == (0, "009\n", "")
    assert await lifecycle(conn) == before
    assert await conn.fetch(
        "SELECT result_id, call_id FROM native_transfer_result_aliases"
    ) == [("result", "copy")]


def plan_nodes(node):
    yield node
    for child in node.get("Plans", []):
        yield from plan_nodes(child)


FILLER_ROWS = """
    INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,
                            deployer_address,term,timestamp,sig)
    SELECT 'f' || i, 'b1', 1, 'k', 'a', 't', 1, 'f' || i FROM generate_series(1, 3000) i;
    INSERT INTO native_transfer_calls(id,block_hash,deploy_id,event_index,return_channel,
                                      requested_amount,token_decimals,timestamp)
    SELECT 'fc' || i, 'b1', 'f' || i, 0, 'r', '1', 18, 1 FROM generate_series(1, 3000) i;
    INSERT INTO native_transfer_results(id,call_id,block_hash,deploy_id,response_index,
                                        phase,success,timestamp)
    SELECT 'fr' || i, 'fc' || i, 'b1', 'f' || i, 0, 'final', true, 1
    FROM generate_series(1, 3000) i;
    INSERT INTO native_transfer_result_aliases(result_id,call_id)
    SELECT 'fr' || i, 'fc' || (i + 1) FROM generate_series(1, 2999, 10) i;
"""


@pytest.mark.parametrize("column", ["initiation_deploy_id", "completion_deploy_id"])
@pytest.mark.asyncio
async def test_006_lifecycle_lookup_by_deploy_uses_indexes(isolated, column):
    conn, url = isolated
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    await conn.execute(LIFECYCLE_ROWS)
    await conn.execute(FILLER_ROWS)
    await conn.execute("ANALYZE")
    plan = json.loads(
        await conn.fetchval(
            f"EXPLAIN (FORMAT JSON) SELECT * FROM native_transfer_lifecycle "
            f"WHERE {column} = 'later'"
        )
    )[0]["Plan"]
    nodes = list(plan_nodes(plan))
    assert not [n for n in nodes if n["Node Type"] in ("Unique", "SetOp", "Aggregate")]
    results = [n for n in nodes if n.get("Relation Name") == "native_transfer_results"]
    assert results
    for node in results:
        assert "Index Cond" in node, node["Node Type"]


TRANSFER_INDEXES = """
    SELECT indexname, indexdef FROM pg_indexes
    WHERE schemaname = 'public' AND tablename = 'transfers'
"""


async def address_indexes(conn):
    rows = await conn.fetch(TRANSFER_INDEXES)
    return {
        column: sorted(
            name for name, definition in rows if definition.endswith(f"({column})")
        )
        for column in ("from_address", "to_address")
    }


@pytest.mark.asyncio
async def test_block_heights_trigger_tracks_siblings_and_deletes(isolated):
    conn, url = isolated
    await apply_through(conn, 8)
    height = 9_007_199_254_740_993
    await conn.execute(
        """
        INSERT INTO blocks(block_hash, block_number, timestamp, proposer,
                           finalization_status, token_decimals)
        VALUES ('height_a', $1, 100, 'validator', 'finalized', 18),
               ('height_b', $1, 101, 'validator', 'unfinalized', 18)
        """,
        height,
    )
    row = await conn.fetchrow("SELECT * FROM block_heights WHERE height=$1", height)
    assert row["block_count"] == 2
    assert row["latest_block_hash"] == "height_b"
    assert row["latest_timestamp"] == 101
    assert row["finalized_count"] == 1

    await conn.execute("DELETE FROM blocks WHERE block_hash='height_b'")
    row = await conn.fetchrow("SELECT * FROM block_heights WHERE height=$1", height)
    assert row["block_count"] == 1
    assert row["latest_block_hash"] == "height_a"

    await conn.execute("UPDATE blocks SET timestamp=102 WHERE block_hash='height_a'")
    assert (
        await conn.fetchval(
            "SELECT latest_timestamp FROM block_heights WHERE height=$1", height
        )
        == 102
    )

    await conn.execute("DELETE FROM blocks WHERE block_hash='height_a'")
    assert (
        await conn.fetchval(
            "SELECT count(*) FROM block_heights WHERE height=$1", height
        )
        == 0
    )


@pytest.mark.asyncio
async def test_indexer_refreshes_a_sibling_finality_and_height_view(
    isolated, monkeypatch
):
    from src import block_indexer as block_indexer_module
    from src.database import Database

    conn, url = isolated
    await apply_through(conn, 8)

    test_db = Database(url)
    await test_db.connect()
    monkeypatch.setattr(block_indexer_module, "db", test_db)
    try:
        indexer = block_indexer_module.BlockIndexer()
        block_info = {
            "blockHash": "finality-block",
            "blockNumber": 42,
            "timestamp": 1000,
            "sender": "validator",
            "isFinalized": False,
            "blockSize": "1234",
            "postStateHash": "state",
            "bonds": [],
            "justifications": [],
            "parentsHashList": [],
            "sig": "sig",
            "sigAlgorithm": "secp256k1",
            "shardId": "root",
            "version": 1,
            "faultTolerance": 0.33,
        }
        block_data = {"blockInfo": block_info, "deploys": []}
        await indexer._index_block(block_data, traces=[])
        assert (
            await conn.fetchval(
                "SELECT finalization_status FROM blocks WHERE block_hash='finality-block'"
            )
            == "unfinalized"
        )
        assert (
            await conn.fetchval(
                "SELECT finalized_count FROM block_heights WHERE height=42"
            )
            == 0
        )
        assert (
            await conn.fetchval(
                "SELECT block_size FROM blocks WHERE block_hash='finality-block'"
            )
            == 1234
        )

        block_info["isFinalized"] = True
        await indexer._index_block(block_data, traces=[])
        block_info["isFinalized"] = False
        await indexer._index_block(block_data, traces=[])
        assert (
            await conn.fetchval(
                "SELECT finalization_status FROM blocks WHERE block_hash='finality-block'"
            )
            == "finalized"
        )
        assert (
            await conn.fetchval(
                "SELECT finalized_count FROM block_heights WHERE height=42"
            )
            == 1
        )
    finally:
        await test_db.disconnect()


@pytest.mark.asyncio
async def test_finality_backfill_pages_siblings_and_retries(isolated):
    import grpc
    from aiohttp import web
    from aiohttp.test_utils import TestServer
    from src.grpc_node_client import common
    import DeployServiceV1_pb2 as service

    conn, url = isolated
    await apply_through(conn, 8)
    await conn.executemany(
        "INSERT INTO blocks(block_hash, block_number, timestamp, proposer, finalization_status) "
        "VALUES ($1, $2, 1000, 'v', 'unfinalized')",
        [("a" * 64, 42), ("b", 42), ("c", 42), ("d", 600), ("outside", 601)],
    )
    calls = []
    recovered = False

    async def verdict(request, context):
        calls.append(request.hash)
        if request.hash == "b" and not recovered:
            await context.abort(grpc.StatusCode.UNAVAILABLE, "retry later")
        return service.IsFinalizedResponse(isFinalized=recovered or request.hash != "a" * 64)

    server = grpc.aio.server()
    server.add_generic_rpc_handlers((grpc.method_handlers_generic_handler(
        "casper.v1.DeployService",
        {"isFinalized": grpc.unary_unary_rpc_method_handler(
            verdict, request_deserializer=common.IsFinalizedQuery.FromString,
            response_serializer=service.IsFinalizedResponse.SerializeToString,
        )},
    ),))
    port = server.add_insecure_port("127.0.0.1:0")
    await server.start()

    async def known_hash(request):
        return web.json_response({"blockInfo": {"blockHash": request.match_info["hash"]}})

    app = web.Application()
    app.router.add_get("/api/block/{hash}", known_hash)
    http = TestServer(app)
    await http.start_server()

    async def run(*options):
        process = await asyncio.create_subprocess_exec(
            sys.executable, "-m", "src.backfill_block_finality",
            "--from-height", "42", "--to-height", "600", "--batch-size", "1", *options,
            cwd=ROOT, env=dict(os.environ, DATABASE_URL=url, NODE_HOST="127.0.0.1", GRPC_PORT=str(port), HTTP_PORT=str(http.port)),
            stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.STDOUT,
        )
        output, _ = await asyncio.wait_for(process.communicate(), 30)
        return process.returncode, output.decode()

    try:
        for dry_run in (True, False):
            calls.clear()
            code, output = await run(*(["--dry-run"] if dry_run else []))
            assert code == 1, output
            assert f"checked=4 confirmed=2 updated={0 if dry_run else 2} unfinalized=1 unavailable=1" in output
            assert calls == ["a" * 64, "b", "c", "d"]
            assert await conn.fetchval(
                "SELECT finalized_count FROM block_heights_view WHERE height=42"
            ) == (0 if dry_run else 1)
        recovered = True
        calls.clear()
        code, output = await run()
        assert code == 0, output
        assert "checked=2 confirmed=2 updated=2 unfinalized=0 unavailable=0" in output
        assert calls == ["a" * 64, "b"]
        assert await conn.fetchval("SELECT finalized_count FROM block_heights_view WHERE height=42") == 3
        assert await conn.fetchval("SELECT finalization_status FROM blocks WHERE block_hash='outside'") == "unfinalized"
    finally:
        await http.close()
        await server.stop(None)


@pytest.mark.asyncio
async def test_007_upgrade_drops_duplicate_transfer_address_indexes(isolated):
    conn, url = isolated
    await apply_through(conn, 6)
    assert await address_indexes(conn) == {
        "from_address": ["idx_transfers_from", "idx_transfers_from_address"],
        "to_address": ["idx_transfers_to", "idx_transfers_to_address"],
    }
    before = await conn.fetchrow("SELECT * FROM transfers")
    assert (await cli(url, "adopt", "--revision", "006"))[0] == 0
    code, _, error = await cli(url, "upgrade")
    assert code == 0, error
    assert await cli(url, "status") == (0, "009\n", "")
    assert await address_indexes(conn) == {
        "from_address": ["idx_transfers_from"],
        "to_address": ["idx_transfers_to"],
    }
    assert await conn.fetchrow("SELECT * FROM transfers") == before
    plan = await conn.fetchval(
        "EXPLAIN (FORMAT JSON) SELECT * FROM transfers "
        "WHERE from_address = 'sender' OR to_address = 'sender'"
    )
    assert "idx_transfers_from_address" not in plan


@pytest.mark.asyncio
async def test_007_sql_drops_only_the_public_duplicates(isolated):
    conn, url = isolated
    await apply_through(conn, 6)
    await conn.execute("""
        CREATE SCHEMA auxiliary;
        CREATE TABLE auxiliary.other_transfers (from_address text, to_address text);
        CREATE INDEX idx_transfers_from_address ON auxiliary.other_transfers (from_address);
        CREATE INDEX idx_transfers_to_address ON auxiliary.other_transfers (to_address);
        SET search_path TO auxiliary, public, pg_catalog;
    """)
    # The documented standalone path: psql runs the file with the caller's path.
    await conn.execute(SQL_FILES[7].read_text())
    assert [
        row["indexname"]
        for row in await conn.fetch(
            "SELECT indexname FROM pg_indexes WHERE schemaname = 'auxiliary' ORDER BY 1"
        )
    ] == ["idx_transfers_from_address", "idx_transfers_to_address"]
    assert await address_indexes(conn) == {
        "from_address": ["idx_transfers_from"],
        "to_address": ["idx_transfers_to"],
    }


@pytest.mark.asyncio
async def test_adoption_rejects_an_index_that_the_selected_revision_drops(isolated):
    conn, url = isolated
    await apply_through(conn, 6)
    code, _, error = await cli(url, "adopt", "--revision", "007")
    assert code != 0 and "index:idx_transfers_from_address" in error
    assert await conn.fetchval("SELECT to_regclass('alembic_version')") is None


@pytest.mark.asyncio
async def test_orm_declares_the_transfer_indexes_of_the_migrations(isolated):
    from sqlalchemy.ext.asyncio import create_async_engine

    from src.models import Base

    conn, url = isolated
    engine = create_async_engine(
        url.replace("postgresql://", "postgresql+asyncpg://", 1)
    )
    try:
        async with engine.begin() as orm:
            await orm.run_sync(Base.metadata.create_all)
    finally:
        await engine.dispose()
    profile = json.loads((ROOT / "migration_env/profiles/007.json").read_text())
    migrated = {
        key.split(":", 1)[1]: json.loads(value)[0]
        for key, value in profile.items()
        if key.startswith("index:") and " ON public.transfers " in value
    }
    assert dict(await conn.fetch(TRANSFER_INDEXES)) == migrated


@pytest.mark.asyncio
async def test_observer_identity_survives_repeat_reads_and_changes(isolated):
    from src.database import Database

    conn, url = isolated
    await apply_through(conn, 8)
    db = Database(url)
    await db.connect()
    read = "SELECT value, updated_at FROM indexer_state WHERE key='observer_identity'"
    try:
        await db.record_observer_identity("network/shard/a")
        first = await conn.fetchrow(read)
        await db.record_observer_identity("network/shard/a")
        assert await conn.fetchrow(read) == first
        await db.record_observer_identity("network/shard/b")
        state = json.loads((await conn.fetchrow(read))["value"])
        assert state["current"] == "network/shard/b"
        assert state["previous"] == "network/shard/a"
        assert state["changed_at"]
    finally:
        await db.disconnect()
