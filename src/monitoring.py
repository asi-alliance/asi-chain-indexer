"""Monitoring and health check endpoints."""

from src.time_utils import utc_now
from typing import Dict, Any, List
from decimal import Decimal
import asyncio
import json
import time

from aiohttp import web
from prometheus_client import Counter, Gauge, Histogram, generate_latest, REGISTRY
import structlog

from src.addr import is_valid_vault_address
from src.block_coverage import empty_state, summarize
from src.block_finality import HISTORY_STATUS_KEY, STATUS_KEY
from src.config import settings
from src.database import db
from src.read_cache import read_cache

logger = structlog.get_logger(__name__)

INTERNAL_ERROR = {"error": "Internal server error"}
MAX_BALANCE_LOOKUPS = 4

# Prometheus metrics
blocks_indexed = Counter(
    "indexer_blocks_indexed_total",
    "Total number of blocks indexed"
)

deployments_indexed = Counter(
    "indexer_deployments_indexed_total",
    "Total number of deployments indexed"
)

transfers_extracted = Counter(
    "indexer_transfers_extracted_total",
    "Total number of ASI transfers extracted"
)

sync_lag = Gauge(
    "indexer_sync_lag_blocks",
    "Number of blocks behind the chain head"
)

last_block_height = Gauge(
    "indexer_last_block_height",
    "Last indexed block height"
)

sync_duration = Histogram(
    "indexer_sync_duration_seconds",
    "Time taken to sync a batch of blocks",
    buckets=[0.1, 0.5, 1, 2, 5, 10, 30, 60, 120, 300, 600]
)

node_request_duration = Histogram(
    "indexer_node_request_duration_seconds",
    "Time taken for node API requests made by the sync loop, by request",
    ["request"],
    buckets=[0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2, 5, 10]
)

block_stage_duration = Histogram(
    "indexer_block_stage_duration_seconds",
    "Time taken by each stage of indexing one block",
    ["stage"],
    buckets=[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30]
)

EVENT_LOOP_LAG_INTERVAL = 0.1

event_loop_lag = Histogram(
    "indexer_event_loop_lag_seconds",
    "How much later than scheduled a task that sleeps 0.1 s wakes up",
    buckets=[0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5]
)


async def sample_event_loop_lag(interval: float = EVENT_LOOP_LAG_INTERVAL):
    """Record how late the event loop resumes a sleeping task, until cancelled."""
    loop = asyncio.get_running_loop()
    while True:
        due = loop.time() + interval
        await asyncio.sleep(interval)
        event_loop_lag.observe(max(0.0, loop.time() - due))

node_reachable = Gauge(
    "indexer_node_reachable",
    "1 when the last sync-loop read of the last finalized block succeeded, 0 otherwise"
)

pruned_block_hashes = Counter(
    "indexer_pruned_block_hashes_total",
    "Block bodies the observer reported as permanently pruned, counted on first sighting"
)

pruned_degraded_blocks = Counter(
    "indexer_pruned_degraded_blocks_total",
    "Indexed blocks whose stored ancestry crosses a permanently pruned body"
)

prune_floor_height = Gauge(
    "indexer_prune_floor_height",
    "Highest retention floor the observer reported with a pruned body; NaN before the first"
)

replay_history_gone = Counter(
    "indexer_replay_history_gone_total", "Replay trace requests rejected with HTTP 410"
)
retention_margin = Gauge(
    "indexer_retention_margin_blocks", "Indexed height minus the current observer prune floor"
)
retention_margin.set(float("nan"))

chain_tip_height = Gauge(
    "indexer_chain_tip_height",
    "Last finalized height from the last successful sync-loop read; NaN before the first"
)

chain_tip_observed = Gauge(
    "indexer_chain_tip_observed_timestamp_seconds",
    "Unix time of the last successful sync-loop read of the last finalized block; "
    "NaN before the first"
)

UNKNOWN = float("nan")

http_request_duration = Histogram(
    "indexer_http_request_duration_seconds",
    "Time taken to serve a monitoring or API request, by route template",
    ["endpoint", "method", "status"],
    buckets=[0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10]
)

# Bounded label values: the route template (never the raw path) and a fixed method set.
_UNMATCHED_ENDPOINT = "unmatched"
_LABELLED_METHODS = frozenset({"GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"})


def _endpoint_label(request) -> str:
    route = request.match_info.route if request.match_info is not None else None
    resource = route.resource if route is not None else None
    return resource.canonical if resource is not None else _UNMATCHED_ENDPOINT


@web.middleware
async def observe_request_duration(request, handler):
    """Record the serving time of every request under its route template."""
    started = time.perf_counter()
    status = 500
    try:
        response = await handler(request)
        status = response.status
        return response
    except web.HTTPException as e:
        status = e.status
        raise
    finally:
        method = request.method if request.method in _LABELLED_METHODS else "OTHER"
        http_request_duration.labels(
            _endpoint_label(request), method, str(status)
        ).observe(time.perf_counter() - started)


class MonitoringServer:
    """HTTP server for monitoring endpoints."""

    def __init__(self, indexer):
        self.indexer = indexer
        self.app = web.Application(middlewares=[observe_request_duration])
        self._balance_lookups: dict[str, asyncio.Task] = {}
        self.app.on_cleanup.append(self._cancel_balance_lookups)
        self._event_loop_lag_task = None
        self._setup_routes()

    def _client(self):
        # reuse the indexer's client: opening one per request leaks a grpc channel every time
        return self.indexer.client if self.indexer else None

    def _chain_tip(self):
        """Last finalized height and its observation time, as the sync loop saw them.

        /metrics and /status use this instead of a node RPC per request, so a
        scrape never reaches the node more often than the sync loop does.
        """
        if not self.indexer or not getattr(self.indexer, "node_reachable", False):
            return None, getattr(self.indexer, "chain_tip_observed_at", None)
        return self.indexer.chain_tip, self.indexer.chain_tip_observed_at

    def _json_response(self, data, status=200):
        """Create a JSON response with custom serialization."""

        def default_serializer(obj):
            if hasattr(obj, 'isoformat'):
                return obj.isoformat()
            elif isinstance(obj, Decimal):
                return format(obj, "f")
            raise TypeError(f"Object of type {type(obj)} is not JSON serializable")

        return web.Response(
            text=json.dumps(data, default=default_serializer),
            content_type='application/json',
            status=status
        )

    def _serialize_result(self, data):
        """Convert database results to JSON-serializable format."""
        if isinstance(data, list):
            return [self._serialize_result(item) for item in data]
        if isinstance(data, dict):
            return {key: self._serialize_result(value) for key, value in data.items()}
        if isinstance(data, Decimal):
            return format(data, "f")
        if isinstance(data, int) and abs(data) > 2**53 - 1:
            return str(data)
        if hasattr(data, "isoformat"):
            return data.isoformat()
        return data

    def _setup_routes(self):
        """Setup HTTP routes."""
        # Health and monitoring
        self.app.router.add_get("/health", self.health_check)
        self.app.router.add_get("/readiness", self.readiness_check)
        self.app.router.add_get("/ready", self.readiness_check)  # Alias for compatibility
        self.app.router.add_get("/metrics", self.metrics)
        self.app.router.add_get("/status", self.status)

        # Data access endpoints
        self.app.router.add_get("/api/blocks", self.get_blocks)
        self.app.router.add_get("/api/blocks/search", self.search_blocks)  # Must come before parameterized route
        self.app.router.add_get("/api/blocks/{block_number}", self.get_block)
        self.app.router.add_get("/api/deployments", self.get_deployments)
        self.app.router.add_get("/api/deployments/search",
                                self.search_deployments)  # Must come before parameterized route
        self.app.router.add_get("/api/deployments/{deploy_id}", self.get_deployment)
        self.app.router.add_get("/api/transfers", self.get_transfers)
        self.app.router.add_get("/api/validators", self.get_validators)
        self.app.router.add_get("/api/stats/network", self.get_network_stats)
        self.app.router.add_get("/api/address/{address}", self.get_address_balance)
        self.app.router.add_get("/api/address/{address}/transfers", self.get_address_transfers)

    async def health_check(self, request):
        """Basic health check endpoint."""
        return web.json_response({
            "status": "healthy",
            "timestamp": utc_now().isoformat(),
            "version": "1.0.0"
        })

    async def readiness_check(self, request):
        """Readiness check - verifies all dependencies are available."""
        # "rchain_node" is a deprecated alias of "node", kept for one release after
        # the rename; drop it in the next release (see CHANGELOG, Deprecated)
        checks = {
            "database": False,
            "node": False,
            "rchain_node": False
        }

        # Check database
        try:
            await db.execute_raw("SELECT 1")
            checks["database"] = True
        except Exception as e:
            logger.error("Database health check failed", error=str(e))

        # Check node connectivity
        try:
            client = self._client()
            # Try to get last finalized block as health check
            last_block = await client.get_last_finalized_block() if client else None
            node_ok = last_block is not None
        except Exception as e:
            logger.error("Node health check failed", error=str(e))
            node_ok = False
        checks["node"] = checks["rchain_node"] = node_ok

        # Overall status, judged on the canonical keys only so the alias can
        # never decide readiness by itself
        all_healthy = checks["database"] and checks["node"]
        status_code = 200 if all_healthy else 503

        return web.json_response({
            "ready": all_healthy,
            "checks": checks,
            "timestamp": utc_now().isoformat()
        }, status=status_code)

    async def metrics(self, request):
        """Prometheus metrics endpoint."""
        try:
            # Update dynamic metrics
            await self._update_metrics()

            # Generate Prometheus format
            metrics_data = generate_latest(REGISTRY)
            return web.Response(
                body=metrics_data,
                content_type="text/plain; version=0.0.4",
                charset="utf-8"
            )
        except Exception as e:
            logger.error("Failed to generate metrics", error=str(e))
            return web.Response(
                text="# Error generating metrics\n",
                content_type="text/plain",
                status=500
            )

    async def status(self, request):
        """Detailed status endpoint."""
        status_data = await self._get_status()
        return web.json_response(status_data)

    async def _update_metrics(self):
        """Update dynamic metrics values.

        The tip comes from the sync loop, not from a node RPC. Without a valid
        observation the lag is NaN, never a stale or default zero. The age of a
        valid observation is time() - indexer_chain_tip_observed_timestamp_seconds.
        """
        latest_block, observed_at = self._chain_tip()
        last_tip = getattr(self.indexer, "chain_tip", None)
        node_reachable.set(0 if latest_block is None else 1)
        chain_tip_height.set(UNKNOWN if last_tip is None else last_tip)
        chain_tip_observed.set(UNKNOWN if observed_at is None else observed_at.timestamp())
        try:
            last_indexed = await db.get_last_indexed_block()
            last_block_height.set(last_indexed)
            sync_lag.set(
                UNKNOWN if latest_block is None else max(0, latest_block - last_indexed)
            )
        except Exception as e:
            sync_lag.set(UNKNOWN)
            logger.error("Failed to update metrics", error=str(e))

    async def _get_status(self) -> Dict[str, Any]:
        """Get detailed indexer status."""
        try:
            # Full-table counts change only when a block is committed: cached
            counts = await read_cache.get_or_load("status", "counts", self._load_status_counts)
            # Cursor and the small validators table: read live
            db_stats = await db.execute_raw("""
                SELECT
                    (SELECT COUNT(*) FROM validators) as total_validators,
                    (SELECT value
                     FROM indexer_state
                     WHERE key = 'last_indexed_block') as last_indexed_block,
                    (SELECT updated_at
                     FROM indexer_state
                     WHERE key = 'last_indexed_block') as last_sync_time,
                    (SELECT MAX(block_number) FROM blocks) as highest_stored_block,
                    EXISTS(SELECT 1 FROM blocks WHERE block_number = 0) as has_genesis,
                    (SELECT value
                     FROM indexer_state
                     WHERE key = $1) as block_finality_status,
                    (SELECT value
                     FROM indexer_state
                     WHERE key = $2) as block_finality_history_status,
                    (SELECT value FROM indexer_state WHERE key = 'observer_identity') as observer_identity
            """, STATUS_KEY, HISTORY_STATUS_KEY)

            stats = {**counts, **(dict(db_stats[0]) if db_stats else {})}
            block_finality = {}
            for scope, key in (
                ("recent", "block_finality_status"),
                ("history", "block_finality_history_status"),
            ):
                value = stats.pop(key, None)
                try:
                    block_finality[scope] = json.loads(value) if value else None
                except (TypeError, ValueError):
                    block_finality[scope] = None

            # Node status as the sync loop last observed it; no node RPC here
            latest_block, observed_at = self._chain_tip()
            node_status = {
                "connected": latest_block is not None,
                "latest_block": latest_block,
                "latest_block_observed_at": observed_at.isoformat() if observed_at else None,
            }

            # Calculate sync status
            last_indexed = int(stats.get("last_indexed_block") or -1)
            coverage = (
                self.indexer.coverage_summary()
                if self.indexer is not None and hasattr(self.indexer, "coverage_summary")
                else summarize(empty_state())
            )

            return {
                "indexer": {
                    "version": "2.0.0",
                    "indexer_type": "grpc",
                    "running": self.indexer.running if self.indexer else False,
                    "last_indexed_block": last_indexed,
                    "last_sync_time": stats.get("last_sync_time").isoformat() if stats.get("last_sync_time") else None,
                    "sync_lag": max(0, latest_block - last_indexed) if latest_block else None,
                    "sync_percentage": (last_indexed / latest_block * 100) if latest_block else 0,
                    "syncing_from_genesis": bool(stats.get("has_genesis")) if last_indexed >= 0 else settings.start_from_block == 0
                },
                "coverage": coverage,
                "block_finality": block_finality,
                "observer_identity": json.loads(stats["observer_identity"]) if stats.get("observer_identity") else None,
                "database": {
                    "total_blocks": stats.get("total_blocks", 0),
                    "total_deployments": stats.get("total_deployments", 0),
                    "total_transfers": stats.get("total_transfers", 0),
                    "total_validators": stats.get("total_validators", 0)
                },
                "config": {
                    "sync_interval": settings.sync_interval,
                    "batch_size": settings.batch_size,
                    "start_from_block": settings.start_from_block
                },
                "client": {
                    "node_host": settings.node_host,
                    "grpc_port": settings.grpc_port,
                    "http_port": settings.http_port
                },
                "node": {
                    "connected": node_status.get("connected", False),
                    "host": settings.node_host,
                    # "grpc_port": settings.grpc_port,
                    # "http_port": settings.http_port,
                    "latest_block": node_status.get("latest_block"),
                    "latest_block_observed_at": node_status.get("latest_block_observed_at")
                },
                "timestamp": utc_now().isoformat()
            }
        except Exception as e:
            logger.error("Failed to get status", error=str(e))
            return {
                "error": INTERNAL_ERROR["error"],
                "timestamp": utc_now().isoformat()
            }

    async def _load_status_counts(self) -> Dict[str, Any]:
        rows = await db.execute_raw("""
            SELECT
                (SELECT COUNT(*) FROM blocks) as total_blocks,
                (SELECT COUNT(*) FROM deployments) as total_deployments,
                (SELECT COUNT(*) FROM transfers) as total_transfers
        """)
        return dict(rows[0]) if rows else {}

    async def get_blocks(self, request):
        """Get list of blocks with pagination."""
        try:
            # Get query parameters
            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)  # Max 100 per page
            offset = (page - 1) * limit

            # Query blocks
            query = """
                SELECT block_number, block_hash, timestamp, proposer, deployment_count
                FROM blocks
                ORDER BY block_number DESC
                LIMIT $1 OFFSET $2
            """
            blocks = await db.execute_raw(query, limit, offset)

            # Get total count
            count_result = await db.execute_raw("SELECT COUNT(*) as count FROM blocks")
            total = count_result[0]['count'] if count_result else 0

            return web.json_response({
                "blocks": self._serialize_result([dict(b) for b in blocks]),
                "pagination": {
                    "page": page,
                    "limit": limit,
                    "total": total,
                    "pages": (total + limit - 1) // limit
                }
            })
        except Exception as e:
            logger.error("Failed to get blocks", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_block(self, request):
        """Get block details by number."""
        try:
            block_number = int(request.match_info['block_number'])

            # Get block
            query = "SELECT * FROM blocks WHERE block_number = $1"
            result = await db.execute_raw(query, block_number)
            if not result:
                return web.json_response({"error": "Block not found"}, status=404)

            block = dict(result[0])

            # Get deployments for this block
            deploy_query = """
                SELECT deploy_id, deployer, timestamp, errored, error_message
                FROM deployments
                WHERE block_number = $1
                ORDER BY timestamp
            """
            deployments = await db.execute_raw(deploy_query, block_number)
            block['deployments'] = [dict(d) for d in deployments]

            # Get validator bonds for this block
            bonds_query = """
                SELECT vb.validator_public_key, vb.stake, vb.token_decimals, v.name
                FROM validator_bonds vb
                JOIN validators v ON vb.validator_public_key = v.public_key
                WHERE vb.block_number = $1
            """
            bonds = await db.execute_raw(bonds_query, block_number)
            block['bonds'] = [dict(b) for b in bonds]

            return web.json_response(self._serialize_result(block))
        except ValueError:
            return web.json_response({"error": "Invalid block number"}, status=400)
        except Exception as e:
            logger.error("Failed to get block", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_deployments(self, request):
        """Get list of deployments with pagination."""
        try:
            # Get query parameters
            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)
            offset = (page - 1) * limit
            deployer = request.query.get('deployer')
            errored = request.query.get('errored')

            # Build query
            query = """
                SELECT d.deploy_id, d.deployer, d.timestamp, d.block_number, 
                       d.errored, d.error_message, b.block_hash
                FROM deployments d
                JOIN blocks b ON d.block_number = b.block_number
            """
            params = []
            where_clauses = []

            if deployer:
                where_clauses.append(f"d.deployer = ${len(params) + 1}")
                params.append(deployer)

            if errored is not None:
                where_clauses.append(f"d.errored = ${len(params) + 1}")
                params.append(errored.lower() == 'true')

            if where_clauses:
                query += " WHERE " + " AND ".join(where_clauses)

            query += f" ORDER BY d.timestamp DESC LIMIT ${len(params) + 1} OFFSET ${len(params) + 2}"
            params.extend([limit, offset])

            deployments = await db.execute_raw(query, *params)

            # Get total count
            count_query = "SELECT COUNT(*) as count FROM deployments d"
            if where_clauses:
                count_query += " WHERE " + " AND ".join(where_clauses)
            count_result = await db.execute_raw(count_query, *params[:-2] if params else [])
            total = count_result[0]['count'] if count_result else 0

            return web.json_response({
                "deployments": self._serialize_result([dict(d) for d in deployments]),
                "pagination": {
                    "page": page,
                    "limit": limit,
                    "total": total,
                    "pages": (total + limit - 1) // limit
                }
            })
        except Exception as e:
            logger.error("Failed to get deployments", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_deployment(self, request):
        """Get deployment details by ID."""
        try:
            deploy_id = request.match_info['deploy_id']

            # Get deployment with full details
            query = """
                SELECT d.*, b.block_hash
                FROM deployments d
                JOIN blocks b ON d.block_number = b.block_number
                WHERE d.deploy_id = $1
            """
            result = await db.execute_raw(query, deploy_id)
            if not result:
                return web.json_response({"error": "Deployment not found"}, status=404)

            deployment = dict(result[0])

            # Get any transfers from this deployment
            transfer_query = """
                SELECT * FROM transfers
                WHERE deploy_id = $1
            """
            transfers = await db.execute_raw(transfer_query, deploy_id)
            deployment['transfers'] = [dict(t) for t in transfers]

            return web.json_response(self._serialize_result(deployment))
        except Exception as e:
            logger.error("Failed to get deployment", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_transfers(self, request):
        """Get list of ASI transfers with pagination."""
        try:
            # Get query parameters
            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)
            from_address = request.query.get('from')
            to_address = request.query.get('to')

            payload = await read_cache.get_or_load(
                "transfers", (page, limit, from_address, to_address),
                lambda: self._load_transfers(page, limit, from_address, to_address)
            )
            return web.json_response(payload)
        except Exception as e:
            logger.error("Failed to get transfers", error=str(e))
            return self._json_response(INTERNAL_ERROR, status=500)

    async def _load_transfers(self, page, limit, from_address, to_address):
        offset = (page - 1) * limit
        # Build query
        query = """
            SELECT
                t.id, t.deploy_id, t.block_number, t.from_address, t.to_address,
                t.amount_dust, t.amount_asi, t.token_decimals, t.status, t.created_at,
                d.timestamp
            FROM transfers t
            JOIN deployments d ON t.deploy_id = d.deploy_id
        """
        params = []
        where_clauses = []

        if from_address:
            where_clauses.append(f"t.from_address = ${len(params) + 1}")
            params.append(from_address)

        if to_address:
            where_clauses.append(f"t.to_address = ${len(params) + 1}")
            params.append(to_address)

        if where_clauses:
            query += " WHERE " + " AND ".join(where_clauses)

        query += f" ORDER BY d.timestamp DESC LIMIT ${len(params) + 1} OFFSET ${len(params) + 2}"
        params.extend([limit, offset])

        transfers = await db.execute_raw(query, *params)

        # Get total count
        count_query = "SELECT COUNT(*) as count FROM transfers t"
        if where_clauses:
            count_query += " WHERE " + " AND ".join(where_clauses)
        count_result = await db.execute_raw(count_query, *params[:-2] if params else [])
        total = count_result[0]['count'] if count_result else 0

        return {
            "transfers": self._serialize_result([dict(t) for t in transfers]),
            "pagination": {
                "page": page,
                "limit": limit,
                "total": total,
                "pages": (total + limit - 1) // limit
            }
        }

    async def get_validators(self, request):
        """Get list of validators."""
        try:
            query = """
                SELECT * FROM validators
                ORDER BY total_stake DESC
            """
            validators = await db.execute_raw(query)

            return web.json_response({
                "validators": self._serialize_result([dict(v) for v in validators])
            })
        except Exception as e:
            logger.error("Failed to get validators", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def search_blocks(self, request):
        """Search blocks by hash (partial match)."""
        try:
            search_term = request.query.get('q', '').strip()
            if not search_term:
                return web.json_response({"error": "Search term required"}, status=400)

            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)
            offset = (page - 1) * limit

            # Search by partial hash
            query = """
                SELECT block_number, block_hash, timestamp, proposer, deployment_count
                FROM blocks
                WHERE block_hash LIKE $1
                ORDER BY block_number DESC
                LIMIT $2 OFFSET $3
            """
            blocks = await db.execute_raw(query, f"{search_term}%", limit, offset)

            # Get count
            count_query = "SELECT COUNT(*) as count FROM blocks WHERE block_hash LIKE $1"
            count_result = await db.execute_raw(count_query, f"{search_term}%")
            total = count_result[0]['count'] if count_result else 0

            return web.json_response({
                "blocks": self._serialize_result([dict(b) for b in blocks]),
                "search_term": search_term,
                "pagination": {
                    "page": page,
                    "limit": limit,
                    "total": total,
                    "pages": (total + limit - 1) // limit if limit else 0
                }
            })
        except Exception as e:
            logger.error("Failed to search blocks", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def search_deployments(self, request):
        """Search deployments by deploy ID or deployer."""
        try:
            search_term = request.query.get('q', '').strip()
            if not search_term:
                return web.json_response({"error": "Search term required"}, status=400)

            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)
            offset = (page - 1) * limit

            # Search by deploy ID or deployer
            query = """
                SELECT d.*, d.deployment_type
                FROM deployments d
                WHERE d.deploy_id LIKE $1 OR d.deployer LIKE $1
                ORDER BY d.timestamp DESC
                LIMIT $2 OFFSET $3
            """
            deployments = await db.execute_raw(query, f"%{search_term}%", limit, offset)

            # Get count
            count_query = """
                SELECT COUNT(*) as count FROM deployments 
                WHERE deploy_id LIKE $1 OR deployer LIKE $1
            """
            count_result = await db.execute_raw(count_query, f"%{search_term}%")
            total = count_result[0]['count'] if count_result else 0

            return web.json_response({
                "deployments": self._serialize_result([dict(d) for d in deployments]),
                "search_term": search_term,
                "pagination": {
                    "page": page,
                    "limit": limit,
                    "total": total,
                    "pages": (total + limit - 1) // limit if limit else 0
                }
            })
        except Exception as e:
            logger.error("Failed to search deployments", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_network_stats(self, request):
        """Get network statistics."""
        try:
            # Get basic stats from the view
            stats_query = """
                SELECT 
                    total_blocks,
                    avg_block_time_seconds,
                    earliest_block_time,
                    latest_block_time
                FROM network_stats
            """
            stats_result = await db.execute_raw(stats_query)

            if not stats_result:
                return web.json_response({
                    "error": "No statistics available",
                    "total_blocks": 0
                })

            stats = dict(stats_result[0])

            # Calculate additional metrics
            avg_block_time = float(stats.get('avg_block_time_seconds') or 0)
            if avg_block_time > 0:
                blocks_per_hour = 3600 / avg_block_time
                blocks_per_day = 86400 / avg_block_time
            else:
                blocks_per_hour = 0
                blocks_per_day = 0

            # Get validator stats
            validator_query = """
                SELECT 
                    COUNT(DISTINCT v.public_key) as validator_count,
                    MAX(v.block_count) as max_blocks_by_validator
                FROM (
                    SELECT proposer as public_key, COUNT(*) as block_count
                    FROM blocks
                    GROUP BY proposer
                ) v
            """
            validator_result = await db.execute_raw(validator_query)
            validator_stats = dict(validator_result[0]) if validator_result else {}

            # Get deployment type distribution
            deployment_query = """
                SELECT deployment_type, COUNT(*) as count
                FROM deployments
                WHERE deployment_type IS NOT NULL
                GROUP BY deployment_type
                ORDER BY count DESC
            """
            deployment_types = await db.execute_raw(deployment_query)

            return web.json_response({
                "network": {
                    "total_blocks": stats.get('total_blocks', 0),
                    "avg_block_time_seconds": avg_block_time,
                    "blocks_per_hour": round(blocks_per_hour, 2),
                    "blocks_per_day": round(blocks_per_day, 2),
                    "earliest_block_time": stats.get('earliest_block_time'),
                    "latest_block_time": stats.get('latest_block_time')
                },
                "validators": {
                    "total": validator_stats.get('validator_count', 0),
                    "max_blocks_by_single_validator": validator_stats.get('max_blocks_by_validator', 0)
                },
                "deployments": {
                    "by_type": [dict(d) for d in deployment_types]
                },
                "timestamp": utc_now().isoformat()
            })
        except Exception as e:
            logger.error("Failed to get network stats", error=str(e))
            return web.json_response(INTERNAL_ERROR, status=500)

    async def get_address_balance(self, request):
        address = request.match_info["address"]
        if not is_valid_vault_address(address):
            return web.json_response({"error": "Invalid ASI vault address"}, status=400)
        client = self._client()
        if client is None:
            return web.json_response({"error": "Balance unavailable"}, status=503)
        lookup = self._balance_lookups.get(address)
        if lookup is None:
            if len(self._balance_lookups) >= MAX_BALANCE_LOOKUPS:
                return web.json_response({"error": "Balance lookup busy"}, status=503,
                                         headers={"Retry-After": "1"})
            lookup = asyncio.create_task(self._load_balance(client, address))
            self._balance_lookups[address] = lookup
        status, payload = await asyncio.shield(lookup)
        return web.json_response(payload, status=status)

    async def _load_balance(self, client, address):
        try:
            snapshot = await client.get_address_balance(address)
            if snapshot is None:
                return 503, {"error": "Balance unavailable"}
            return 200, snapshot
        except Exception:
            logger.exception("Unexpected error reading observer balance")
            return 500, INTERNAL_ERROR
        finally:
            self._balance_lookups.pop(address, None)

    async def _cancel_balance_lookups(self, app):
        tasks = list(self._balance_lookups.values())
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)

    async def get_address_transfers(self, request):
        """Get transfers for a specific address."""
        try:
            address = request.match_info['address']
            page = int(request.query.get('page', 1))
            limit = min(int(request.query.get('limit', 20)), 100)

            payload = await read_cache.get_or_load(
                "address_transfers", (address, page, limit),
                lambda: self._load_address_transfers(address, page, limit)
            )
            return web.json_response(payload)
        except Exception as e:
            logger.error("Failed to get address transfers", error=str(e))
            return self._json_response(INTERNAL_ERROR, status=500)

    async def _load_address_transfers(self, address, page, limit):
        offset = (page - 1) * limit

        # Get transfers where address is sender or receiver
        query = """
            SELECT
                id, deploy_id, block_number, from_address, to_address,
                amount_dust, amount_asi, token_decimals, status, created_at
            FROM transfers
            WHERE from_address = $1 OR to_address = $1
            ORDER BY block_number DESC
            LIMIT $2 OFFSET $3
        """
        transfers = await db.execute_raw(query, address, limit, offset)

        # Get count
        count_query = """
            SELECT COUNT(*) as count FROM transfers
            WHERE from_address = $1 OR to_address = $1
        """
        count_result = await db.execute_raw(count_query, address)
        total = count_result[0]['count'] if count_result else 0

        return {
            "address": address,
            "transfers": self._serialize_result([dict(t) for t in transfers]),
            "pagination": {
                "page": page,
                "limit": limit,
                "total": total,
                "pages": (total + limit - 1) // limit if limit else 0
            }
        }

    async def start(self):
        """Start the monitoring server."""
        self._event_loop_lag_task = asyncio.create_task(sample_event_loop_lag())
        runner = web.AppRunner(self.app)
        await runner.setup()
        site = web.TCPSite(runner, "0.0.0.0", settings.monitoring_port)
        await site.start()

        logger.info(
            "Monitoring server started",
            port=settings.monitoring_port,
            endpoints=["/health", "/readiness", "/metrics", "/status",
                       "/api/blocks", "/api/blocks/search", "/api/deployments", "/api/deployments/search",
                       "/api/transfers", "/api/validators", "/api/stats/network",
                       "/api/address/{address}", "/api/address/{address}/transfers"]
        )
