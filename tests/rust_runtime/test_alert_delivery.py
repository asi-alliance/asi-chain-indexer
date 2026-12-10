"""Opt-in startup/exit checks. Supply a local binary and a fresh migrated test DB."""
import json
import os
import queue
import socket
import subprocess
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

if __name__ != "__main__":
    import pytest

    pytestmark = pytest.mark.integration


BINARY = os.environ.get("TEST_RUST_INDEXER_BIN")
DATABASE = os.environ.get("TEST_RUST_API_DATABASE_URL")


@unittest.skipUnless(BINARY and DATABASE, "Set TEST_RUST_INDEXER_BIN and TEST_RUST_API_DATABASE_URL")
class AlertsTest(unittest.TestCase):
    def test_startup_delivery_and_persistent_throttle(self):
        messages = queue.Queue()

        class Callback(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers["Content-Length"])
                messages.put(json.loads(self.rfile.read(length)))
                self.send_response(200)
                self.end_headers()

            def log_message(self, *args):
                pass

        def db_query(statement):
            return subprocess.check_output(
                ["psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-d", DATABASE, "-c", statement],
                text=True,
            ).strip()

        key = "alert_last_sent:node_unreachable"
        row = f"FROM indexer_state WHERE key='{key}'"
        self.assertEqual(db_query("SELECT count(*) " + row), "0", "use a fresh test database")
        self.addCleanup(db_query, "DELETE " + row)
        with ThreadingHTTPServer(("127.0.0.1", 0), Callback) as peer, socket.socket() as unused:
            worker = threading.Thread(target=peer.serve_forever, daemon=True)
            worker.start()
            try:
                # Bound but not listening, to produce a repeatable transport failure.
                unused.bind(("127.0.0.1", 0))
                port = str(unused.getsockname()[1])
                env = dict(os.environ, ALERTS_ENABLED="true", ALERT_ENVIRONMENT="local",
                           MATTERMOST_WEBHOOK_URL=f"http://127.0.0.1:{peer.server_port}/private-hook-token",
                           DATABASE_URL=DATABASE, NODE_HOST="127.0.0.1", GRPC_PORT=port, HTTP_PORT=port,
                           MONITORING_PORT=port, NODE_TIMEOUT="0.25", DATABASE_POOL_TIMEOUT="0.25")

                def invoke(*args, **changes):
                    result = subprocess.run(
                        [BINARY, *args], env=dict(env, **changes), capture_output=True,
                        text=True, timeout=12,
                    )
                    self.assertNotIn("private-hook-token", result.stdout + result.stderr)
                    return result.returncode

                self.assertEqual(invoke("--healthcheck", ENABLE_HEALTH_CHECK="false",
                                        ENABLE_METRICS="false"), 0)
                self.assertNotEqual(invoke("--healthcheck", ENABLE_HEALTH_CHECK="false",
                                           ENABLE_METRICS="true"), 0)

                self.assertNotEqual(invoke(DATABASE_URL=f"postgresql://test@127.0.0.1:{port}/db"), 0)
                self.assertIn("Database unreachable", messages.get_nowait()["text"])
                self.assertNotEqual(invoke(), 0)
                self.assertIn("Node unreachable", messages.get_nowait()["text"])
                self.assertGreater(float(db_query("SELECT value " + row)), 0)
                self.assertNotEqual(invoke(), 0)
                self.assertTrue(messages.empty(), "restart must reuse stored throttle")
            finally:
                peer.shutdown()
                worker.join(timeout=3)


if __name__ == "__main__":
    unittest.main()
