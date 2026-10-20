-- One row per buy that let a device in: a buy lets in one pass.
CREATE TABLE IF NOT EXISTS claims (
  signature TEXT PRIMARY KEY,
  pass TEXT NOT NULL,
  wallet TEXT NOT NULL,
  at INTEGER NOT NULL,
  moved_at INTEGER
);
CREATE INDEX IF NOT EXISTS claims_wallet ON claims (wallet, at);
-- Requests per address per minute (lib/limit.mjs); swept as minutes end.
CREATE TABLE IF NOT EXISTS hits (
  k TEXT PRIMARY KEY,
  n INTEGER NOT NULL,
  until INTEGER NOT NULL
);
