CREATE TABLE usage (class TEXT PRIMARY KEY, units BIGINT NOT NULL);
BEGIN;
INSERT INTO usage (class, units) VALUES ('L', 220), ('M', 600), ('H', 180);
COMMIT;
SELECT class, units FROM usage ORDER BY class;
SELECT SUM(2 * units) AS baseline, SUM(CASE class WHEN 'L' THEN 1 WHEN 'M' THEN 2 ELSE 6 END * units) AS candidate FROM usage;
