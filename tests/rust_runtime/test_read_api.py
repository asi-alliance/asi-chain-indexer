"""Opt-in REST contract checks for an empty, migrated, disposable indexer database.

Run the API on that database with the sync loop idle. Set TEST_RUST_API_URL and
TEST_RUST_API_DATABASE_URL and run this file with Python 3 and psql on PATH.
"""
import json
import os
import subprocess
import unittest
from urllib.error import HTTPError
from urllib.request import urlopen

if __name__ != "__main__":
    import pytest

    pytestmark = pytest.mark.integration


BASE = os.environ.get("TEST_RUST_API_URL", "").rstrip("/")
DATABASE = os.environ.get("TEST_RUST_API_DATABASE_URL")
UINT256_MAX = str(2**256 - 1)


def sql(statement):
    result = subprocess.run(
        ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", DATABASE],
        input=statement, text=True, capture_output=True, check=True,
    )
    return result.stdout.strip()


def get(path, status=200):
    try:
        response = urlopen(BASE + path, timeout=5)
    except HTTPError as error:
        response = error
    with response:
        data = response.read().decode()
        if response.status != status:
            raise AssertionError(f"{path} returned {response.status}: {data}")
        return data if path == "/metrics" else json.loads(data)


@unittest.skipUnless(BASE and DATABASE, "Set TEST_RUST_API_URL and TEST_RUST_API_DATABASE_URL")
class ReadApiTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if sql("SELECT count(*) FROM blocks;") != "0":
            raise RuntimeError("The REST fixture requires an empty disposable database")
        # Two sibling blocks have the same height and timestamp. The preceding
        # block sits exactly on the open lower boundary of the chain TPS window.
        sql(f"""
            BEGIN;
            INSERT INTO blocks(block_hash,block_number,timestamp,proposer,finalization_status)
            VALUES ('api-old',9,1000,'alice','finalized'),('api-a',10,61000,'alice','finalized'),
                   ('api-b',10,61000,'bob','finalized');
            INSERT INTO deployments(deploy_id,block_hash,block_number,deployer,deployer_address,
                                    term,timestamp,sig,phlo_price,errored,deployment_type)
            SELECT block_hash,block_hash,block_number,proposer,proposer,'Nil',9007199254740993,
                   block_hash,{UINT256_MAX},proposer='bob','smart_contract' FROM blocks;
            INSERT INTO transfers(deploy_id,block_hash,block_number,from_address,to_address,
                                  amount_dust,amount_asi,token_decimals,timestamp,event_index)
            VALUES ('api-a','api-a',10,'alice','bob',{UINT256_MAX},{UINT256_MAX},0,61000,0);
            INSERT INTO validators(public_key,total_stake) VALUES ('api-validator',{UINT256_MAX});
            INSERT INTO validator_bonds(block_hash,block_number,validator_public_key,stake)
            VALUES ('api-b',10,'api-validator',{UINT256_MAX});
            COMMIT;
        """)
        cls.addClassCleanup(sql, """
            BEGIN;
            DELETE FROM blocks WHERE block_hash IN ('api-a','api-b','api-old');
            DELETE FROM validators WHERE public_key='api-validator';
            COMMIT;
        """)

    def test_hash_identity_and_pagination(self):
        blocks = get("/api/blocks?limit=2")
        self.assertEqual(blocks["pagination"], {"page": 1, "limit": 2, "total": 3, "pages": 2})
        self.assertEqual([b["block_hash"] for b in blocks["blocks"]], ["api-a", "api-b"])
        self.assertEqual(get("/api/blocks?page=4&limit=2")["blocks"], [])
        self.assertEqual(get("/api/blocks/search?q=api-o")["blocks"][0]["block_hash"], "api-old")
        block = get("/api/blocks/10")
        self.assertEqual(block["block_hash"], "api-a")
        self.assertEqual(block["bonds"], [])
        self.assertEqual([d["deploy_id"] for d in block["deployments"]], ["api-a"])
        failed = get("/api/deployments?deployer=bob&errored=true")
        self.assertEqual(failed["pagination"]["total"], 1)
        self.assertEqual(failed["deployments"][0]["block_hash"], "api-b")
        self.assertEqual(get("/api/deployments")["pagination"]["total"], 3)
        self.assertEqual(get("/api/deployments/search?q=alice")["search_term"], "alice")

    def test_exact_amounts_and_filtered_transfer_reads(self):
        row = get("/api/deployments/api-a")
        self.assertEqual(row["phlo_price"], UINT256_MAX)
        self.assertEqual(row["timestamp"], "9007199254740993")
        for ledger in [
            row["transfers"],
            get("/api/transfers?from=alice&to=bob")["transfers"],
            get("/api/address/bob/transfers")["transfers"],
        ]:
            self.assertEqual(len(ledger), 1)
            self.assertEqual(ledger[0]["amount_dust"], UINT256_MAX)
            self.assertEqual(ledger[0]["amount_asi"], UINT256_MAX + "." + "0" * 77)
        self.assertEqual(get("/api/transfers?from=bob")["transfers"], [])
        self.assertEqual(get("/api/validators")["validators"][0]["total_stake"], UINT256_MAX)

    def test_status_chain_time_and_endpoint_labels(self):
        self.assertEqual(get("/health")["status"], "healthy")
        status = get("/status")
        self.assertEqual(status["database"]["total_blocks"], 3)
        self.assertIn("prune_floor", status["coverage"])
        self.assertIn("recent", status["block_finality"])
        stats = get("/api/stats/network")
        self.assertEqual(stats["network"]["total_blocks"], 3)
        self.assertAlmostEqual(stats["network"]["chain_deployments_per_second"], 2 / 60)
        self.assertEqual(stats["network"]["chain_tps_window_end_ms"], 61000)
        self.assertIn("indexing_deployments_per_second", stats["indexer"])
        metrics = get("/metrics")
        self.assertIn("indexer_chain_deployments_per_second", metrics)
        self.assertIn("indexer_indexing_deployments_per_second", metrics)
        self.assertIn('endpoint="/status"', metrics)
        self.assertNotIn('endpoint="/api/deployments/api-a"', metrics)

    def test_errors(self):
        for path, code in [
            ("/api/blocks/search", 400), ("/api/deployments/search?q=%20", 400),
            ("/api/deployments/missing", 404), ("/api/blocks/oops", 400),
            ("/api/blocks/999999", 404), ("/api/blocks?limit=0", 400),
            ("/api/address/invalid", 400), ("/api/transfers?page=bad", 400),
        ]:
            with self.subTest(path=path):
                self.assertIn("error", get(path, code))


if __name__ == "__main__":
    unittest.main()
