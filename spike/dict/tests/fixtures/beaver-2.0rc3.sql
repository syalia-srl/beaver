-- Schema produced by AsyncBeaverDB.connect() from the released v2.0rc3 tag
-- b13480f99de2f30be56b0b0d1cf60643a8d8c35e. SQLite creates the FTS shadow
-- tables when it executes the virtual table DDL.
CREATE TABLE __beaver_blobs__ (
                store_name TEXT NOT NULL,
                key TEXT NOT NULL,
                data BLOB NOT NULL,
                metadata TEXT,
                PRIMARY KEY (store_name, key)
            );

CREATE TABLE __beaver_manager_versions__ (
                namespace TEXT PRIMARY KEY,
                version INTEGER NOT NULL DEFAULT 0
            );

CREATE TABLE __beaver_dicts__ (
                dict_name TEXT NOT NULL,
                key TEXT NOT NULL,
                value TEXT NOT NULL,
                expires_at REAL,
                PRIMARY KEY (dict_name, key)
            );

CREATE TABLE __beaver_lists__ (
                list_name TEXT NOT NULL,
                item_order REAL NOT NULL,
                item_value TEXT NOT NULL,
                PRIMARY KEY (list_name, item_order)
            );

CREATE TABLE __beaver_lock_waiters__ (
                lock_name TEXT NOT NULL,
                waiter_id TEXT NOT NULL,
                requested_at REAL NOT NULL,
                expires_at REAL NOT NULL,
                PRIMARY KEY (lock_name, requested_at)
            );

CREATE INDEX idx_lock_expires ON __beaver_lock_waiters__ (lock_name, expires_at);

CREATE INDEX idx_lock_waiter_id ON __beaver_lock_waiters__ (lock_name, waiter_id);

CREATE TABLE __beaver_logs__ (
                log_name TEXT NOT NULL,
                timestamp REAL NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (log_name, timestamp)
            );

CREATE INDEX idx_logs_timestamp ON __beaver_logs__ (log_name, timestamp);

CREATE TABLE __beaver_priority_queues__ (
                queue_name TEXT NOT NULL,
                priority REAL NOT NULL,
                timestamp REAL NOT NULL,
                data TEXT NOT NULL
            );

CREATE INDEX idx_priority_queue_order ON __beaver_priority_queues__ (queue_name, priority ASC, timestamp ASC);

CREATE TABLE __beaver_pubsub_log__ (
                timestamp REAL PRIMARY KEY,
                channel_name TEXT NOT NULL,
                message_payload TEXT NOT NULL
            );

CREATE INDEX idx_pubsub_channel_timestamp ON __beaver_pubsub_log__ (channel_name, timestamp);

CREATE TABLE __beaver_sketches__ (
                name TEXT PRIMARY KEY,
                type TEXT NOT NULL,
                capacity INTEGER NOT NULL,
                error_rate REAL NOT NULL,
                data BLOB NOT NULL
            );

CREATE TABLE __beaver_documents__ (
                collection TEXT NOT NULL,
                item_id TEXT NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (collection, item_id)
            );

CREATE VIRTUAL TABLE __beaver_fts_index__ USING fts5(
                collection,
                item_id,
                field_path,
                field_content,
                tokenize = 'porter'
            );

CREATE TABLE __beaver_trigrams__ (
                collection TEXT NOT NULL,
                item_id TEXT NOT NULL,
                trigram TEXT NOT NULL,
                PRIMARY KEY (collection, item_id, trigram)
            );

CREATE INDEX idx_trigram_lookup ON __beaver_trigrams__ (collection, trigram);

CREATE TABLE __beaver_edges__ (
                collection TEXT NOT NULL,
                source_item_id TEXT NOT NULL,
                target_item_id TEXT NOT NULL,
                label TEXT NOT NULL,
                metadata TEXT,
                PRIMARY KEY (collection, source_item_id, target_item_id, label)
            );

CREATE INDEX idx_edges_target
            ON __beaver_edges__ (collection, target_item_id)
        ;

CREATE TABLE __beaver_vectors__ (
                collection TEXT NOT NULL,
                item_id TEXT NOT NULL,
                vector BLOB NOT NULL,
                metadata TEXT,
                PRIMARY KEY (collection, item_id)
            );

CREATE TABLE __beaver_lsh_config__ (
                collection TEXT PRIMARY KEY,
                hyperplanes BLOB NOT NULL
            );

CREATE TABLE __beaver_lsh_index__ (
                collection TEXT NOT NULL,
                bucket_id INTEGER NOT NULL,
                item_id TEXT NOT NULL,
                PRIMARY KEY (collection, bucket_id, item_id)
            );

CREATE INDEX idx_lsh_lookup ON __beaver_lsh_index__ (collection, bucket_id);

PRAGMA user_version=0;
