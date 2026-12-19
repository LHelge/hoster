-- The event kinds of removing images from the System page (ADR-0078 §6): `image_removed` and
-- `images_pruned`, operator events of no stack. The `kind` column is free text, so the schema
-- does not change; the migration exists so that its down script can drop those rows, which an
-- older release cannot decode.
SELECT 1;
