-- The services a deployment deploys without starting them, because the operator stopped them
-- (ADR-0077 §3, docs/architecture.md §5.1): it creates and commits their new containers but
-- never starts or probes them. Written when the deployment's plan is accepted (and again should
-- a queued deployment be re-planned), so its page can name them while it runs; CI's status JSON
-- reads them as `skipped` (ADR-0070).
CREATE TABLE deployment_skipped (
    deployment_id INTEGER NOT NULL REFERENCES deployments (id) ON DELETE CASCADE,
    service       TEXT    NOT NULL,
    PRIMARY KEY (deployment_id, service)
) STRICT;
