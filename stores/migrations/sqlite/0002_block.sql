CREATE TABLE IF NOT EXISTS block_record (
    header_hash          BLOB    NOT NULL PRIMARY KEY,
    prev_hash            BLOB    NOT NULL,
    height               INTEGER NOT NULL,
    weight               BLOB    NOT NULL,
    total_iters          BLOB    NOT NULL,
    in_main_chain        INTEGER NOT NULL DEFAULT 0,
    is_transaction_block INTEGER NOT NULL,
    sub_epoch_summary    BLOB,
    status               INTEGER NOT NULL DEFAULT 0,
    record               BLOB    NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS block_record_height_main ON block_record (height) WHERE in_main_chain = 1;
CREATE INDEX IF NOT EXISTS block_record_prev ON block_record (prev_hash);

CREATE TABLE IF NOT EXISTS block_body (
    header_hash BLOB NOT NULL PRIMARY KEY,
    body        BLOB NOT NULL,
    FOREIGN KEY (header_hash) REFERENCES block_record (header_hash)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS current_peak (
    id          INTEGER NOT NULL PRIMARY KEY CHECK (id = 0),
    header_hash BLOB    NOT NULL,
    height      INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS header_mmr_checkpoint (header_hash BLOB PRIMARY KEY, peaks BLOB NOT NULL);
