-- Reverts 0015_deployment_skipped. The older release does not show which services a deployment
-- kept stopped; the deployments themselves are kept.
DROP TABLE deployment_skipped;
