-- Request counters for the interval a row covers (`span_s` seconds): requests, status classes,
-- 429s from the rate limiter, bytes served, and latency to the first byte. In 15-minute rows the
-- counts are sums, p50 is an average and p95 is the worst 1-minute p95 (percentiles cannot be
-- averaged, so the maximum is the honest figure).
ALTER TABLE metrics_1m ADD COLUMN req INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s2xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s3xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s4xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN s5xx INTEGER;
ALTER TABLE metrics_1m ADD COLUMN limited INTEGER;
ALTER TABLE metrics_1m ADD COLUMN bytes_out INTEGER;
ALTER TABLE metrics_1m ADD COLUMN span_s REAL;
ALTER TABLE metrics_1m ADD COLUMN p50_ms REAL;
ALTER TABLE metrics_1m ADD COLUMN p95_ms REAL;
ALTER TABLE metrics_15m ADD COLUMN req INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s2xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s3xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s4xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN s5xx INTEGER;
ALTER TABLE metrics_15m ADD COLUMN limited INTEGER;
ALTER TABLE metrics_15m ADD COLUMN bytes_out INTEGER;
ALTER TABLE metrics_15m ADD COLUMN span_s REAL;
ALTER TABLE metrics_15m ADD COLUMN p50_ms REAL;
ALTER TABLE metrics_15m ADD COLUMN p95_ms REAL;
