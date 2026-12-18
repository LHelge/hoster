-- Stopped services (ADR-0077 §1, docs/architecture.md §5.6): one row per service the operator
-- stopped, until Start deletes it. `stopped_at` is in milliseconds since the Unix epoch (UTC),
-- `stopped_by` the operator's GitHub login (NULL for an action with no operator), and
-- `reminded_at` when the notifier recorded the one 24 h reminder (ADR-0077 §6), NULL until then.
--
-- Its own table, not a column of `services`: the commit point rewrites the pointer row of every
-- service a deployment changes, a stopped one included (ADR-0077 §3), and must leave the mark
-- and its `stopped_at` alone. It hangs off the pointer row, which cascades from `stacks`: only a
-- deployed service can be stopped, and the mark goes when its pointer does, at a commit that
-- removes the service from the stack and when the stack is removed.
CREATE TABLE stopped_services (
    stack       TEXT    NOT NULL,
    service     TEXT    NOT NULL,
    stopped_at  INTEGER NOT NULL,
    stopped_by  TEXT,
    reminded_at INTEGER,
    PRIMARY KEY (stack, service),
    FOREIGN KEY (stack, service) REFERENCES services (stack, name) ON DELETE CASCADE
) STRICT;
