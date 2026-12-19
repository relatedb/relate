//! Store-wide live transaction and query registry (ADR-0948).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use relate_core::{CancelToken, Value};
use relate_engine_api::{
    LiveQueryProgress, LiveQuerySnapshot, LiveTransactionSnapshot, TerminateOutcome,
    TransactionRegistry, TransactionStatus,
};
use relate_executor::TxMetadata;

thread_local! {
    static CURRENT_TXN_ID: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Helper to obtain current UTC time in nanoseconds since UNIX epoch.
pub(crate) fn utc_now_nanos() -> i128 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0)
}

/// State of the currently executing query within a transaction.
struct ActiveQueryState {
    query_id: u64,
    query_text: String,
    parameters: BTreeMap<String, Value>,
    start_time_utc_nanos: i128,
    started_at: web_time::Instant,
    progress: Arc<LiveQueryProgress>,
    cancel: CancelToken,
}

/// Explicit state machine for a transaction's active query slot.
enum TxnQuerySlot {
    Idle,
    Running(ActiveQueryState),
}

/// A registered open transaction in the store-wide registry.
struct LiveTransactionEntry {
    txn_id: u64,
    database: &'static str,
    username: Cow<'static, str>,
    protocol: &'static str,
    start_time_utc_nanos: i128,
    started_at: web_time::Instant,
    status: TransactionStatus,
    status_details: &'static str,
    metadata: Option<TxMetadata>,
    terminated: Option<Arc<AtomicBool>>,
    query: TxnQuerySlot,
}

fn cow_username(username: &str) -> Cow<'static, str> {
    if username.is_empty() {
        Cow::Borrowed("")
    } else {
        Cow::Owned(username.to_owned())
    }
}

/// In-memory store-wide live transaction and query registry.
pub(crate) struct LiveTransactionRegistry {
    entries: Mutex<BTreeMap<u64, LiveTransactionEntry>>,
    next_query_id: AtomicU64,
}

impl Default for LiveTransactionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveTransactionRegistry {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(BTreeMap::new()),
            next_query_id: AtomicU64::new(1),
        }
    }

    fn lock_entries(&self) -> MutexGuard<'_, BTreeMap<u64, LiveTransactionEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn remove_entry(&self, txn_id: u64) {
        self.lock_entries().remove(&txn_id);
    }

    /// Register an explicit transaction started via `BEGIN`.
    pub(crate) fn register_explicit(
        self: &Arc<Self>,
        txn_id: u64,
        database: &'static str,
        username: &str,
        start_time_utc_nanos: i128,
        metadata: TxMetadata,
    ) -> ExplicitTxnRegistration {
        let terminated = Arc::new(AtomicBool::new(false));
        let entry = LiveTransactionEntry {
            txn_id,
            database,
            username: cow_username(username),
            protocol: "embedded",
            start_time_utc_nanos,
            started_at: web_time::Instant::now(),
            status: TransactionStatus::Running,
            status_details: "",
            metadata: Some(metadata),
            terminated: Some(Arc::clone(&terminated)),
            query: TxnQuerySlot::Idle,
        };
        self.lock_entries().insert(txn_id, entry);
        ExplicitTxnRegistration {
            registry: Arc::clone(self),
            txn_id,
            terminated,
        }
    }

    /// Attach an executing query to an already-registered explicit transaction.
    pub(crate) fn enter_explicit_query(
        self: &Arc<Self>,
        txn_id: u64,
        cypher: &str,
        parameters: BTreeMap<String, Value>,
        cancel: CancelToken,
    ) -> ActiveQueryGuard {
        let query_id = self.next_query_id.fetch_add(1, Ordering::Relaxed);
        let progress = Arc::new(LiveQueryProgress::new());
        let state = ActiveQueryState {
            query_id,
            query_text: cypher.to_owned(),
            parameters,
            start_time_utc_nanos: utc_now_nanos(),
            started_at: web_time::Instant::now(),
            progress: Arc::clone(&progress),
            cancel,
        };
        {
            let mut entries = self.lock_entries();
            if let Some(entry) = entries.get_mut(&txn_id) {
                entry.query = TxnQuerySlot::Running(state);
            }
        }
        let prev_txn_id = CURRENT_TXN_ID.with(|cell| cell.replace(Some(txn_id)));
        ActiveQueryGuard {
            kind: ActiveQueryKind::Explicit {
                registry: Arc::clone(self),
                txn_id,
                query_id,
                progress,
            },
            prev_txn_id,
        }
    }

    /// Register a statement-scoped autocommit transaction and its query.
    pub(crate) fn enter_autocommit_query(
        self: &Arc<Self>,
        txn_id: u64,
        database: &'static str,
        username: &str,
        cypher: &str,
        parameters: BTreeMap<String, Value>,
        cancel: CancelToken,
    ) -> ActiveQueryGuard {
        let query_id = self.next_query_id.fetch_add(1, Ordering::Relaxed);
        let progress = Arc::new(LiveQueryProgress::new());
        let now_utc = utc_now_nanos();
        let now_inst = web_time::Instant::now();
        let state = ActiveQueryState {
            query_id,
            query_text: cypher.to_owned(),
            parameters,
            start_time_utc_nanos: now_utc,
            started_at: now_inst,
            progress: Arc::clone(&progress),
            cancel,
        };
        let entry = LiveTransactionEntry {
            txn_id,
            database,
            username: cow_username(username),
            protocol: "embedded",
            start_time_utc_nanos: now_utc,
            started_at: now_inst,
            status: TransactionStatus::Running,
            status_details: "",
            metadata: None,
            terminated: None,
            query: TxnQuerySlot::Running(state),
        };
        self.lock_entries().insert(txn_id, entry);
        let prev_txn_id = CURRENT_TXN_ID.with(|cell| cell.replace(Some(txn_id)));
        ActiveQueryGuard {
            kind: ActiveQueryKind::AutoCommit {
                registry: Arc::clone(self),
                txn_id,
                progress,
            },
            prev_txn_id,
        }
    }
}

impl TransactionRegistry for LiveTransactionRegistry {
    fn list_transactions(&self) -> Vec<LiveTransactionSnapshot> {
        let entries = self.lock_entries();
        entries
            .values()
            .map(|entry| {
                let current_query = match &entry.query {
                    TxnQuerySlot::Idle => None,
                    TxnQuerySlot::Running(q) => Some(LiveQuerySnapshot {
                        query_id: format!("query-{}", q.query_id),
                        query_text: q.query_text.clone(),
                        parameters: q.parameters.clone(),
                        start_time_utc_nanos: q.start_time_utc_nanos,
                        elapsed_nanos: q.started_at.elapsed().as_nanos(),
                        status: "running",
                        progress: q.progress.snapshot(),
                    }),
                };
                LiveTransactionSnapshot {
                    transaction_id: format!(
                        "{}-transaction-{}",
                        entry.database.to_lowercase(),
                        entry.txn_id
                    ),
                    database: entry.database.to_owned(),
                    username: entry.username.as_ref().to_owned(),
                    connection_id: String::new(),
                    client_address: None,
                    protocol: entry.protocol.to_owned(),
                    start_time_utc_nanos: entry.start_time_utc_nanos,
                    elapsed_nanos: entry.started_at.elapsed().as_nanos(),
                    status: entry.status,
                    status_details: entry.status_details.to_owned(),
                    meta_data: entry
                        .metadata
                        .as_ref()
                        .map(TxMetadata::to_btree_map)
                        .unwrap_or_default(),
                    outer_transaction_id: None,
                    current_query,
                }
            })
            .collect()
    }

    fn terminate_transaction(&self, canonical_id: &str) -> TerminateOutcome {
        let (canonical_target, parsed) = match canonical_id.split_once("-transaction-") {
            Some((database, rest)) => {
                let db_lower = database.to_lowercase();
                let target = format!("{db_lower}-transaction-{rest}");
                let id = rest.parse::<u64>().ok().map(|n| (db_lower, n));
                (target, id)
            }
            None => (canonical_id.to_owned(), None),
        };

        let Some((db_lower, txn_id)) = parsed else {
            return TerminateOutcome {
                transaction_id: canonical_target,
                username: None,
                message: "Transaction not found.",
            };
        };

        let mut entries = self.lock_entries();
        let Some(entry) = entries
            .get_mut(&txn_id)
            .filter(|e| e.database.eq_ignore_ascii_case(&db_lower))
        else {
            return TerminateOutcome {
                transaction_id: canonical_target,
                username: None,
                message: "Transaction not found.",
            };
        };

        entry.status = TransactionStatus::Terminated;
        if let Some(ref terminated) = entry.terminated {
            terminated.store(true, Ordering::Release);
        }

        let is_self = CURRENT_TXN_ID.with(|cell| cell.get() == Some(entry.txn_id));
        if !is_self {
            if let TxnQuerySlot::Running(ref q) = entry.query {
                q.cancel.cancel();
            }
        }

        TerminateOutcome {
            transaction_id: canonical_target,
            username: Some(entry.username.as_ref().to_owned()),
            message: "Transaction terminated.",
        }
    }
}

/// RAII registration of an explicit transaction in the store-wide registry.
pub(crate) struct ExplicitTxnRegistration {
    registry: Arc<LiveTransactionRegistry>,
    txn_id: u64,
    terminated: Arc<AtomicBool>,
}

impl ExplicitTxnRegistration {
    pub(crate) fn is_terminated(&self) -> bool {
        self.terminated.load(Ordering::Acquire)
    }
}

impl Drop for ExplicitTxnRegistration {
    fn drop(&mut self) {
        self.registry.remove_entry(self.txn_id);
    }
}

enum ActiveQueryKind {
    Explicit {
        registry: Arc<LiveTransactionRegistry>,
        txn_id: u64,
        query_id: u64,
        progress: Arc<LiveQueryProgress>,
    },
    AutoCommit {
        registry: Arc<LiveTransactionRegistry>,
        txn_id: u64,
        progress: Arc<LiveQueryProgress>,
    },
}

/// RAII guard representing statement execution within a transaction.
pub(crate) struct ActiveQueryGuard {
    kind: ActiveQueryKind,
    prev_txn_id: Option<u64>,
}

impl ActiveQueryGuard {
    pub(crate) fn progress(&self) -> &Arc<LiveQueryProgress> {
        match &self.kind {
            ActiveQueryKind::Explicit { progress, .. }
            | ActiveQueryKind::AutoCommit { progress, .. } => progress,
        }
    }
}

impl Drop for ActiveQueryGuard {
    fn drop(&mut self) {
        CURRENT_TXN_ID.with(|cell| cell.set(self.prev_txn_id));
        match &self.kind {
            ActiveQueryKind::Explicit {
                registry,
                txn_id,
                query_id,
                ..
            } => {
                let mut entries = registry.lock_entries();
                if let Some(entry) = entries.get_mut(txn_id) {
                    if let TxnQuerySlot::Running(ref q) = entry.query {
                        if q.query_id == *query_id {
                            entry.query = TxnQuerySlot::Idle;
                        }
                    }
                }
            }
            ActiveQueryKind::AutoCommit {
                registry, txn_id, ..
            } => {
                registry.remove_entry(*txn_id);
            }
        }
    }
}
