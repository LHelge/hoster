-- Reverts 0016_image_removal_events. The older release cannot decode the image removal kinds,
-- which would break its Events page and dashboard feed, so those events go.
DELETE FROM events WHERE kind IN ('image_removed', 'images_pruned');
