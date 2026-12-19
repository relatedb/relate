//! Live transaction and query registry contracts.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

use relate_core::Value;

/// Lock-free atomic counters for live query progress.
#[derive(Default)]
pub struct LiveQueryProgress {
    nodes_created: AtomicU64,
    nodes_deleted: AtomicU64,
    relationships_created: AtomicU64,
    relationships_deleted: AtomicU64,
    properties_set: AtomicU64,
    labels_added: AtomicU64,
    labels_removed: AtomicU64,
    file_lines_read: AtomicU64,
    transactions_started: AtomicU64,
    transactions_committed: AtomicU64,
    transactions_rolled_back: AtomicU64,
}

impl LiveQueryProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_nodes_created(&self, count: u64) {
        self.nodes_created.fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_nodes_deleted(&self, count: u64) {
        self.nodes_deleted.fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_relationships_created(&self, count: u64) {
        self.relationships_created
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_relationships_deleted(&self, count: u64) {
        self.relationships_deleted
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_properties_set(&self, count: u64) {
        self.properties_set.fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_labels_added(&self, count: u64) {
        self.labels_added.fetch_add(count, Ordering::Relaxed);
    }

    pub fn add_labels_removed(&self, count: u64) {
        self.labels_removed.fetch_add(count, Ordering::Relaxed);
    }

    pub fn inc_file_lines_read(&self) {
        self.file_lines_read.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_transactions_started(&self) {
        self.transactions_started.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_transactions_committed(&self) {
        self.transactions_committed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_transactions_rolled_back(&self) {
        self.transactions_rolled_back
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> QueryProgressSnapshot {
        QueryProgressSnapshot {
            file_lines_read: self.file_lines_read.load(Ordering::Relaxed),
            labels_added: self.labels_added.load(Ordering::Relaxed),
            labels_removed: self.labels_removed.load(Ordering::Relaxed),
            nodes_created: self.nodes_created.load(Ordering::Relaxed),
            nodes_deleted: self.nodes_deleted.load(Ordering::Relaxed),
            properties_set: self.properties_set.load(Ordering::Relaxed),
            relationships_created: self.relationships_created.load(Ordering::Relaxed),
            relationships_deleted: self.relationships_deleted.load(Ordering::Relaxed),
            transactions_committed: self.transactions_committed.load(Ordering::Relaxed),
            transactions_rolled_back: self.transactions_rolled_back.load(Ordering::Relaxed),
            transactions_started: self.transactions_started.load(Ordering::Relaxed),
        }
    }
}

/// Frozen snapshot of query progress counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryProgressSnapshot {
    pub file_lines_read: u64,
    pub labels_added: u64,
    pub labels_removed: u64,
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub properties_set: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub transactions_committed: u64,
    pub transactions_rolled_back: u64,
    pub transactions_started: u64,
}

impl QueryProgressSnapshot {
    pub fn to_value_map(&self) -> Value {
        Value::map(BTreeMap::from([
            (
                "fileLinesRead".to_string(),
                Value::Int(self.file_lines_read as i64),
            ),
            (
                "labelsAdded".to_string(),
                Value::Int(self.labels_added as i64),
            ),
            (
                "labelsRemoved".to_string(),
                Value::Int(self.labels_removed as i64),
            ),
            (
                "nodesCreated".to_string(),
                Value::Int(self.nodes_created as i64),
            ),
            (
                "nodesDeleted".to_string(),
                Value::Int(self.nodes_deleted as i64),
            ),
            (
                "propertiesSet".to_string(),
                Value::Int(self.properties_set as i64),
            ),
            (
                "relationshipsCreated".to_string(),
                Value::Int(self.relationships_created as i64),
            ),
            (
                "relationshipsDeleted".to_string(),
                Value::Int(self.relationships_deleted as i64),
            ),
            (
                "transactionsCommitted".to_string(),
                Value::Int(self.transactions_committed as i64),
            ),
            (
                "transactionsRolledBack".to_string(),
                Value::Int(self.transactions_rolled_back as i64),
            ),
            (
                "transactionsStarted".to_string(),
                Value::Int(self.transactions_started as i64),
            ),
        ]))
    }
}

/// Status of a live transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionStatus {
    Running,
    Terminated,
}

impl TransactionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Terminated => "Terminated",
        }
    }
}

/// Snapshot of an actively running query within a transaction.
#[derive(Clone, Debug)]
pub struct LiveQuerySnapshot {
    pub query_id: String,
    pub query_text: String,
    pub parameters: BTreeMap<String, Value>,
    pub start_time_utc_nanos: i128,
    pub elapsed_nanos: u128,
    pub status: &'static str,
    pub progress: QueryProgressSnapshot,
}

/// Snapshot of an open transaction across the database.
#[derive(Clone, Debug)]
pub struct LiveTransactionSnapshot {
    pub transaction_id: String,
    pub database: String,
    pub username: String,
    pub connection_id: String,
    pub client_address: Option<String>,
    pub protocol: String,
    pub start_time_utc_nanos: i128,
    pub elapsed_nanos: u128,
    pub status: TransactionStatus,
    pub status_details: String,
    pub meta_data: BTreeMap<String, Value>,
    pub outer_transaction_id: Option<String>,
    pub current_query: Option<LiveQuerySnapshot>,
}

/// Outcome of attempting to terminate a transaction.
#[derive(Clone, Debug)]
pub struct TerminateOutcome {
    pub transaction_id: String,
    pub username: Option<String>,
    pub message: &'static str,
}

/// Store-wide registry of active transactions and queries.
pub trait TransactionRegistry: Send + Sync {
    fn list_transactions(&self) -> Vec<LiveTransactionSnapshot>;
    fn terminate_transaction(&self, canonical_id: &str) -> TerminateOutcome;
}
