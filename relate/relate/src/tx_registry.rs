//! Store-wide live transaction and query registry (ADR-0948).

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

/// Connection surface metadata for live transaction records.
#[derive(Debug, Clone)]
pub(crate) struct SurfaceFacts {
    pub(crate) protocol: &'static str,
    pub(crate) connection_id: String,
    pub(crate) client_address: Option<String>,
}

impl SurfaceFacts {
    pub(crate) fn embedded() -> Self {
        Self {
            protocol: "embedded",
            connection_id: String::new(),
            client_address: None,
        }
    }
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

impl ActiveQueryState {
    fn new(
        query_id: u64,
        query_text: String,
        parameters: BTreeMap<String, Value>,
        start_time_utc_nanos: i128,
        started_at: web_time::Instant,
        progress: Arc<LiveQueryProgress>,
        cancel: CancelToken,
    ) -> Self {
        Self {
            query_id,
            query_text,
            parameters,
            start_time_utc_nanos,
            started_at,
            progress,
            cancel,
        }
    }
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
    username: Option<String>,
    surface: SurfaceFacts,
    start_time_utc_nanos: i128,
    started_at: web_time::Instant,
    status: TransactionStatus,
    status_details: &'static str,
    metadata: Option<TxMetadata>,
    terminated: Option<Arc<AtomicBool>>,
    query: TxnQuerySlot,
}

impl LiveTransactionEntry {
    #[allow(clippy::too_many_arguments)]
    fn open(
        txn_id: u64,
        database: &'static str,
        username: Option<String>,
        surface: SurfaceFacts,
        start_time_utc_nanos: i128,
        started_at: web_time::Instant,
        metadata: Option<TxMetadata>,
        terminated: Option<Arc<AtomicBool>>,
        query: TxnQuerySlot,
    ) -> Self {
        Self {
            txn_id,
            database,
            username,
            surface,
            start_time_utc_nanos,
            started_at,
            status: TransactionStatus::Running,
            status_details: "",
            metadata,
            terminated,
            query,
        }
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
        principal: Option<&str>,
        surface: SurfaceFacts,
        start_time_utc_nanos: i128,
        metadata: TxMetadata,
    ) -> ExplicitTxnRegistration {
        let terminated = Arc::new(AtomicBool::new(false));
        let entry = LiveTransactionEntry::open(
            txn_id,
            database,
            principal.map(ToOwned::to_owned),
            surface,
            start_time_utc_nanos,
            web_time::Instant::now(),
            Some(metadata),
            Some(Arc::clone(&terminated)),
            TxnQuerySlot::Idle,
        );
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
        let state = ActiveQueryState::new(
            query_id,
            cypher.to_owned(),
            parameters,
            relate_core::TransactionClock::begin().epoch_nanos(),
            web_time::Instant::now(),
            Arc::clone(&progress),
            cancel,
        );
        {
            let mut entries = self.lock_entries();
            let entry = entries
                .get_mut(&txn_id)
                .expect("explicit transaction must remain registered while active");
            entry.query = TxnQuerySlot::Running(state);
        }
        let prev_txn_id = CURRENT_TXN_ID.with(|cell| cell.replace(Some(txn_id)));
        ActiveQueryGuard {
            registry: Arc::clone(self),
            txn_id,
            progress,
            scope: ActiveQueryScope::Explicit { query_id },
            prev_txn_id,
        }
    }

    /// Register a statement-scoped autocommit transaction and its query.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn enter_autocommit_query(
        self: &Arc<Self>,
        txn_id: u64,
        database: &'static str,
        principal: Option<&str>,
        surface: SurfaceFacts,
        cypher: &str,
        parameters: BTreeMap<String, Value>,
        cancel: CancelToken,
    ) -> ActiveQueryGuard {
        let query_id = self.next_query_id.fetch_add(1, Ordering::Relaxed);
        let progress = Arc::new(LiveQueryProgress::new());
        let now_utc = relate_core::TransactionClock::begin().epoch_nanos();
        let now_inst = web_time::Instant::now();
        let state = ActiveQueryState::new(
            query_id,
            cypher.to_owned(),
            parameters,
            now_utc,
            now_inst,
            Arc::clone(&progress),
            cancel,
        );
        let entry = LiveTransactionEntry::open(
            txn_id,
            database,
            principal.map(ToOwned::to_owned),
            surface,
            now_utc,
            now_inst,
            None,
            None,
            TxnQuerySlot::Running(state),
        );
        self.lock_entries().insert(txn_id, entry);
        let prev_txn_id = CURRENT_TXN_ID.with(|cell| cell.replace(Some(txn_id)));
        ActiveQueryGuard {
            registry: Arc::clone(self),
            txn_id,
            progress,
            scope: ActiveQueryScope::AutoCommit,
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
                        status: relate_engine_api::QueryStatus::Running,
                        progress: q.progress.snapshot(),
                    }),
                };
                LiveTransactionSnapshot {
                    transaction_id: relate_engine_api::format_transaction_id(
                        entry.database,
                        entry.txn_id,
                    ),
                    database: entry.database.to_owned(),
                    username: entry.username.as_deref().unwrap_or("").to_owned(),
                    connection_id: entry.surface.connection_id.clone(),
                    client_address: entry.surface.client_address.clone(),
                    protocol: entry.surface.protocol.to_owned(),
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
        let canonical_target = relate_engine_api::canonical_transaction_id(canonical_id);
        let Some((db_lower, txn_id)) = relate_engine_api::parse_transaction_id(canonical_id) else {
            return TerminateOutcome::NotFound {
                transaction_id: canonical_target,
            };
        };

        let mut entries = self.lock_entries();
        let Some(entry) = entries
            .get_mut(&txn_id)
            .filter(|e| e.database.eq_ignore_ascii_case(&db_lower))
        else {
            return TerminateOutcome::NotFound {
                transaction_id: canonical_target,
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

        TerminateOutcome::Terminated {
            transaction_id: canonical_target,
            username: entry.username.as_deref().unwrap_or("").to_owned(),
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

enum ActiveQueryScope {
    Explicit { query_id: u64 },
    AutoCommit,
}

/// RAII guard representing statement execution within a transaction.
pub(crate) struct ActiveQueryGuard {
    registry: Arc<LiveTransactionRegistry>,
    txn_id: u64,
    progress: Arc<LiveQueryProgress>,
    scope: ActiveQueryScope,
    prev_txn_id: Option<u64>,
}

impl ActiveQueryGuard {
    pub(crate) fn txn_id(&self) -> u64 {
        self.txn_id
    }

    pub(crate) fn progress(&self) -> &Arc<LiveQueryProgress> {
        &self.progress
    }
}

impl Drop for ActiveQueryGuard {
    fn drop(&mut self) {
        CURRENT_TXN_ID.with(|cell| cell.set(self.prev_txn_id));
        match &self.scope {
            ActiveQueryScope::Explicit { query_id } => {
                let mut entries = self.registry.lock_entries();
                let entry = entries
                    .get_mut(&self.txn_id)
                    .expect("explicit transaction must remain registered while active");
                if let TxnQuerySlot::Running(ref q) = entry.query {
                    if q.query_id == *query_id {
                        entry.query = TxnQuerySlot::Idle;
                    }
                }
            }
            ActiveQueryScope::AutoCommit => {
                self.registry.remove_entry(self.txn_id);
            }
        }
    }
}
