-- Reorg-speed indexes (see the postgres twin). Created with a new database and kept through bulk
-- sync; a database that predates that gets them at its first reorg or at the sync->tip build.
CREATE INDEX IF NOT EXISTS coin_record_confirmed_index ON coin_record (confirmed_index);
-- Partial: only spent coins are indexed. A full index also holds every unspent coin under key 0,
-- ordered by its random coin name, so each new coin costs a random b-tree write. Rollback and
-- removed-at-height queries only ever look for spent_index > 0 and say so literally, which is
-- what lets the planner use this index (it also lets them use an older full index).
CREATE INDEX IF NOT EXISTS coin_record_spent_index ON coin_record (spent_index) WHERE spent_index > 0;
