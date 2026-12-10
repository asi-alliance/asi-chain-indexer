"""Add a per-second deployment rollup and peak TPS queries."""

from src.migration_support import apply_sql

revision = "009"
down_revision = "008"
branch_labels = None
depends_on = None


def upgrade():
    apply_sql("009_network_peak_tps.sql")


def downgrade():
    raise NotImplementedError(
        "These history-preserving migrations are forward-only; restore a backup."
    )
