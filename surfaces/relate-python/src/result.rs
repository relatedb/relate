//! The Python [`QueryResult`] object and the assembly of one engine result into
//! it: row dicts, mutation stats, result metadata and notifications.
//!
//! The value conversions themselves live in [`crate::convert`]; this module
//! only arranges its output on the result object.

use super::convert::{engine_value_to_py, json_to_py, notifications_to_py};
use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyList, PyString, PyType};
use pyo3::PyTypeInfo;
use relate::query_stats_to_wire;

pub(crate) struct RecordFactory {
    cls: Py<PyType>,
    dict_new: Py<PyAny>,
}

impl RecordFactory {
    pub(crate) fn new(py: Python<'_>, cls: Bound<'_, PyType>) -> PyResult<Self> {
        if !cls.is_subclass_of::<PyDict>()? {
            return Err(PyTypeError::new_err("record class must be a dict subclass"));
        }
        let dict_new = PyDict::type_object(py).getattr("__new__")?.unbind();
        Ok(Self {
            cls: cls.unbind(),
            dict_new,
        })
    }
}

static RECORD_FACTORY: PyOnceLock<RecordFactory> = PyOnceLock::new();

/// Register the Python `Record` class used by [`QueryResult`] to construct rows
/// directly without Python-side post-processing. Idempotent when re-registered
/// with the same class; raises `RuntimeError` if a different class is passed.
#[pyfunction]
pub(crate) fn _register_record_class(py: Python<'_>, cls: Bound<'_, PyType>) -> PyResult<()> {
    let registered = RECORD_FACTORY.get_or_try_init(py, || RecordFactory::new(py, cls.clone()))?;
    if !registered.cls.bind(py).is(&cls) {
        return Err(PyRuntimeError::new_err(
            "a different record class is already registered",
        ));
    }
    Ok(())
}

enum RowCtor<'py> {
    Record {
        factory: &'py RecordFactory,
        cols: Bound<'py, PyList>,
        col_attr: Bound<'py, PyString>,
    },
    Dict,
}

impl<'py> RowCtor<'py> {
    fn new(
        py: Python<'py>,
        py_cols: &[Bound<'py, PyString>],
        factory: Option<&'py RecordFactory>,
    ) -> PyResult<Self> {
        match factory {
            Some(factory) => Ok(Self::Record {
                factory,
                cols: PyList::new(py, py_cols)?,
                col_attr: pyo3::intern!(py, "_columns").clone(),
            }),
            None => Ok(Self::Dict),
        }
    }

    fn build(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        match self {
            Self::Record {
                factory,
                cols,
                col_attr,
            } => {
                let obj = factory.dict_new.bind(py).call1((&factory.cls,))?;
                obj.setattr(col_attr, cols)?;
                Ok(obj)
            }
            Self::Dict => Ok(PyDict::new(py).into_any()),
        }
    }
}

/// Assemble engine rows into a `PyList` of `Record` (when `factory` is `Some`)
/// or plain `PyDict` (when `factory` is `None`, e.g. Rust-only unit tests).
pub(crate) fn build_rows(
    py: Python<'_>,
    columns: &[String],
    rows: &[Vec<relate::Value>],
    ns: relate::Namespace,
    factory: Option<&RecordFactory>,
) -> PyResult<Py<PyList>> {
    if rows.is_empty() {
        return Ok(PyList::empty(py).unbind());
    }
    let py_cols: Vec<Bound<'_, PyString>> = columns.iter().map(|c| PyString::new(py, c)).collect();
    let ctor = RowCtor::new(py, &py_cols, factory)?;

    let mut out: Vec<Py<PyAny>> = Vec::with_capacity(rows.len());
    for row in rows {
        let row_obj = ctor.build(py)?;
        let dict = row_obj.cast::<PyDict>()?;
        for (col, val) in py_cols.iter().zip(row) {
            dict.set_item(col, engine_value_to_py(py, val, ns)?)?;
        }
        out.push(row_obj.unbind());
    }
    Ok(PyList::new(py, &out)?.unbind())
}

/// A Relate query result.
///
/// Beyond the rows, every result carries two construction-time stamps
/// (ADR-0285): `namespace`, the statement's *resolved* namespace (ADR-0117
/// §7) — the `USE` target when the statement carries one, else the session
/// namespace — and `query_type`, the plan-time classification (ADR-0162) as
/// its Neo4j Query API v2 wire code: `"r"` (read), `"w"` (a write with no
/// returned columns), `"rw"` (a write with returned columns) or `"s"`
/// (schema), the split per ADR-0332.
#[pyclass]
#[derive(Debug)]
pub(super) struct QueryResult {
    #[pyo3(get)]
    pub(super) columns: Vec<String>,
    /// Result rows as a Python list of `Record` (`dict` subclass) instances
    /// once `relate.connection` registers `Record`, or plain `dict`s in
    /// Rust-only unit tests.
    #[pyo3(get)]
    pub(super) data: Py<PyList>,
    stats: relate::QueryStats,
    #[pyo3(get)]
    pub(super) namespace: &'static str,
    #[pyo3(get)]
    pub(super) query_type: &'static str,
    /// The statement's bookmark (ADR-0502 §7): an auto-commit write's
    /// commit sequence spelled `relate:<n>` (ADR-0310), monotonic per
    /// store; `None` when the statement committed nothing — a read, or any
    /// statement inside an explicit transaction (whose bookmark the commit
    /// returns).
    #[pyo3(get)]
    pub(super) bookmark: Option<String>,
    /// The engine-reported statement elapsed in wall-clock milliseconds
    /// (ADR-0221).
    #[pyo3(get)]
    pub(super) elapsed_ms: f64,
    /// The statement's PARSE phase in milliseconds (ADR-0491) — the
    /// front-end parse and lowering window of `elapsed_ms`.
    #[pyo3(get)]
    pub(super) parse_ms: f64,
    /// The statement's PLAN phase in milliseconds (ADR-0491) — binding,
    /// logical planning, admission classification.
    #[pyo3(get)]
    pub(super) plan_ms: f64,
    /// The statement's EXECUTE phase in milliseconds (ADR-0491) — the
    /// dispatch, or the EXPLAIN plan render.
    #[pyo3(get)]
    pub(super) execute_ms: f64,
    /// Per-column result types (ADR-0224): one of the 18 canonical type
    /// names per column, same length and order as `columns`, derived from
    /// the first row (`ANY` for a Null cell or a result with no rows).
    #[pyo3(get)]
    pub(super) column_types: Vec<String>,
    /// The query notifications derived with the plan tree (ADR-0363):
    /// `EXPLAIN`/`PROFILE` populate the list, every plain run leaves it
    /// empty. Each entry is a dict in the engine-native shape — `code`,
    /// `gql_status`, `severity`, `category`, `title`, `description`,
    /// `remedy` and, on operator-scoped kinds, `operator_id` — serialized
    /// by the shared `relate_model::wire` encoder.
    #[pyo3(get)]
    pub(super) notifications: Vec<Py<PyDict>>,
    /// The statement's structured plan as a `relate.plan/v1` document
    /// (LABS-370, ADR-0381), or `None` when the statement carried no plan.
    /// Each node's `warnings` carry the engine's remedy-bearing
    /// notifications (ADR-0363), joined by operator id.
    #[pyo3(get)]
    pub(super) plan: Option<Py<PyDict>>,
}

impl QueryResult {
    /// Build the Python result from one engine result.
    pub(super) fn from_engine(py: Python<'_>, result: relate::QueryResult) -> PyResult<Self> {
        // Engine rows are rectangular — one value per column, in column
        // order — so zip the columns with each row's values: every cell is
        // present by construction (no map lookup, no missing-key fallback).
        // Element ids are spelled in the statement's resolved namespace —
        // the namespace `elementId()` reads (ADR-0116 §7).
        let ns = result.header.namespace;
        let data = build_rows(
            py,
            &result.header.columns,
            &result.rows,
            ns,
            RECORD_FACTORY.get(py),
        )?;

        let namespace = result.header.namespace.as_str();
        let query_type = result.header.query_type.as_str();
        let elapsed_ms = result.elapsed_ms();
        // The ADR-0491 phase split, read from the same engine result before
        // its header fields are moved out below.
        let parse_ms = result.parse_ms();
        let plan_ms = result.plan_ms();
        let execute_ms = result.execute_ms();
        let notifications = notifications_to_py(py, result.notifications())?;
        // The structured plan (LABS-370, ADR-0381): the model's one
        // projection over the engine's plan root, with the result's
        // notifications joined in per operator — `None` when the statement
        // carried no plan (a plain run). Built before `header` is moved
        // out below. A plan past the plan-wire budget (ADR-0628) raises
        // the typed refusal — its text states the scope: the statement
        // itself executed; only its plan document is refused.
        let plan = match relate::plan_wire_json(&result) {
            Ok(Some(document)) => Some(json_to_py(py, &document)?.bind(py).extract()?),
            Ok(None) => None,
            Err(e) => return Err(crate::relate_err_to_py(py, &e)),
        };
        let column_types = result.header.column_types;
        let stats = result.stats;
        Ok(QueryResult {
            columns: result.header.columns,
            data,
            stats,
            namespace,
            query_type,
            bookmark: result.bookmark,
            elapsed_ms,
            parse_ms,
            plan_ms,
            execute_ms,
            column_types,
            notifications,
            plan,
        })
    }
}

#[pymethods]
impl QueryResult {
    #[getter]
    pub(super) fn has_columns(&self) -> bool {
        !self.columns.is_empty()
    }

    #[getter]
    pub(super) fn stats(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let stats = query_stats_to_wire(&self.stats);
        let dict = PyDict::new(py);
        dict.set_item("nodes_created", stats.nodes_created as i64)?;
        dict.set_item("nodes_deleted", stats.nodes_deleted as i64)?;
        dict.set_item("relationships_created", stats.relationships_created as i64)?;
        dict.set_item("relationships_deleted", stats.relationships_deleted as i64)?;
        dict.set_item("properties_set", stats.properties_set as i64)?;
        dict.set_item("labels_added", stats.labels_added as i64)?;
        dict.set_item("labels_removed", stats.labels_removed as i64)?;
        dict.set_item("indexes_added", stats.indexes_added as i64)?;
        dict.set_item("indexes_removed", stats.indexes_removed as i64)?;
        dict.set_item("constraints_added", stats.constraints_added as i64)?;
        dict.set_item("constraints_removed", stats.constraints_removed as i64)?;
        Ok(dict.unbind())
    }

    pub(super) fn __repr__(&self, py: Python<'_>) -> String {
        format!(
            "QueryResult(columns={:?}, rows={})",
            self.columns,
            self.data.bind(py).len()
        )
    }
}
