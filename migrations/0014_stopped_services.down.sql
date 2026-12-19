-- Reverts 0014_stopped_services. The marks go with the table: after a downgrade the reconciler
-- of the older release starts the stopped services again within one pass.
DROP TABLE stopped_services;
-- The older release cannot decode the event kinds added with the stopped services, which would
-- break its Events page and dashboard feed, so those events go too.
DELETE FROM events WHERE kind IN ('service_stopped', 'service_started', 'service_restarted',
    'service_still_stopped', 'volume_deleted');
-- The same holds for the kinds of the container terminal and file transfer (ADR-0076 §7), which
-- came without a migration of their own in the same release.
DELETE FROM events WHERE kind IN ('terminal_opened', 'terminal_closed', 'file_downloaded',
    'file_uploaded');
