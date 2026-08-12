/*
    Licensed under the Apache License, Version 2.0 (the "License");
    you may not use this file except in compliance with the License.
    You may obtain a copy of the License at

        https://www.apache.org/licenses/LICENSE-2.0

    Unless required by applicable law or agreed to in writing, software
    distributed under the License is distributed on an "AS IS" BASIS,
    WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
    See the License for the specific language governing permissions and
    limitations under the License.
*/
mod planner_bridge;
mod worker_bridge;

use anyhow::{Context, Result, anyhow};
use controller::embedded::WorkerFactory;
use model::ConnectorKind;
use model::database::{Database, StateBackend};
use model::identifier::QueryId;
use model::ml_model::GetMlModel;
use model::query::GetQuery;
use model::query::query_fragment::{self, QueryFragmentError, QueryFragmentState};
use model::query::query_state::QueryState;
use model::request::{Payload, Request};
use model::sink::GetSink;
use model::source::logical::GetLogicalSource;
use model::source::physical::GetPhysicalSource;
use model::statement::{Statement, StatementResult};
use model::worker::GetWorker;
use model::worker::endpoint::NetworkAddr;
use planner_bridge::{FfiSqlPlanner, PlanningFailure};
use sea_orm::{DatabaseTransaction, EntityTrait};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::watch;
use worker_bridge::BridgeWorkerFactory;

#[cxx::bridge]
pub mod ffi {
    enum WorkerMode {
        Embedded,
        Remote,
    }

    struct LogicalSource {
        name: String,
        schema_json: String,
    }

    struct SourceDescriptor {
        id: i64,
        logical_source_name: String,
        host_addr: String,
        source_type: String,
        source_config_json: String,
        parser_config_json: String,
        is_anonymous: bool,
    }

    struct SinkDescriptor {
        id: i64,
        name: String,
        host_addr: String,
        sink_type: String,
        schema_json: String,
        config_json: String,
    }

    struct MlModel {
        name: String,
        path: String,
        input_schema_json: String,
        output_schema_json: String,
        imported_json: String,
    }

    struct Worker {
        host_addr: String,
        data_addr: String,
        max_operators: i32,
    }

    struct NetworkLink {
        src_addr: String,
        dst_addr: String,
    }

    struct Topology {
        nodes: Vec<String>,
        links: Vec<NetworkLink>,
    }

    /// An error crossing the FFI boundary, or the absence of one: `code` is zero when nothing failed. cxx shared
    /// structs cannot hold an `Option`, so the zero code stands in for it.
    #[namespace = "NES"]
    struct BridgeError {
        code: u16,
        msg: String,
        trace: String,
    }

    #[namespace = "NES"]
    struct PlannedQueryFragment {
        host_addr: String,
        plan: Vec<u8>,
        num_operators: i32,
        has_source: bool,
    }

    /// `error` reports whether planning succeeded; the remaining fields are only meaningful when it
    /// did. Planning failures travel in the struct rather than as a thrown exception so the NES
    /// error code and stacktrace survive, which a cxx exception (message only) would drop.
    #[namespace = "NES"]
    struct PlannedStatement {
        error: BridgeError,
        json: String,
        fragments: Vec<PlannedQueryFragment>,
        source_ids: Vec<i64>,
        sink_ids: Vec<i64>,
    }

    #[namespace = "NES"]
    unsafe extern "C++" {
        include!("PlannerBridge.hpp");

        fn plan_sql(
            ctx: &TransactionContext,
            sql: &str,
            optimizer_config: &str,
            default_host: &str,
        ) -> Result<PlannedStatement>;
    }

    /// `error` reports whether the status read itself worked; the remaining fields are only meaningful when it did.
    /// `query_error` is the failure the query recorded on the worker, which a successful read reports as data.
    #[namespace = "NES"]
    struct BridgeQueryStatus {
        error: BridgeError,
        state: i32,
        start_ms: u64,
        stop_ms: u64,
        query_error: BridgeError,
    }

    #[namespace = "NES"]
    unsafe extern "C++" {
        include!("WorkerBridge.hpp");

        type WorkerBridge;
        fn start_worker(config_json: &str) -> Result<UniquePtr<WorkerBridge>>;
        fn start_query(bridge: Pin<&mut WorkerBridge>, serialized_fragment: &[u8]) -> BridgeError;
        fn stop_query(bridge: Pin<&mut WorkerBridge>, id: i64) -> BridgeError;
        fn query_status(bridge: Pin<&mut WorkerBridge>, id: i64) -> BridgeQueryStatus;
        fn call_enable_memcom();
    }

    #[namespace = "NES"]
    extern "Rust" {
        type TransactionContext;

        /// Test-support: a `TransactionContext` backed by a throwaway in-memory catalog, so C++ tests can run the
        /// optimizer without a running coordinator. Seed it with `execute_seed_statement`, then hand `context()`
        /// to a `QueryOptimizer`.
        type TestTransactionContext;
        fn create_test_planner_context() -> Result<Box<TestTransactionContext>>;
        fn context(self: &TestTransactionContext) -> &TransactionContext;
        fn execute_seed_statement(
            self: &TestTransactionContext,
            statement_json: &str,
        ) -> Result<()>;

        fn get_logical_source(ctx: &TransactionContext, name: &str) -> Result<LogicalSource>;
        fn get_source_descriptors(
            ctx: &TransactionContext,
            logical_source_name: &str,
        ) -> Result<Vec<SourceDescriptor>>;
        fn get_sink_descriptor(ctx: &TransactionContext, name: &str) -> Result<SinkDescriptor>;
        fn get_worker(ctx: &TransactionContext, host_addr: &str) -> Result<Worker>;
        fn get_topology(ctx: &TransactionContext) -> Result<Topology>;
        fn get_ml_model(ctx: &TransactionContext, name: &str) -> Result<MlModel>;
        fn create_anonymous_source(
            ctx: &TransactionContext,
            internal: bool,
            source_type: &str,
            schema_json: &str,
            source_config_json: &str,
            parser_config_json: &str,
            host_addr: &str,
        ) -> Result<i64>;
        fn create_anonymous_sink(
            ctx: &TransactionContext,
            internal: bool,
            sink_type: &str,
            schema_json: &str,
            config_json: &str,
            host_addr: &str,
        ) -> Result<i64>;
    }

    /// The lifecycle state a query or one of its fragments is in, as the catalog records it. Mirrors
    /// the catalog's own enums so a caller matches on a state rather than on an integer.
    #[namespace = "NES"]
    enum CatalogState {
        Pending,
        Started,
        Running,
        Completed,
        Stopped,
        Failed,
    }

    /// What one submitted statement produced. `error` reports whether it succeeded, and `query_id` is
    /// the id of the query it created, zero for a statement that creates none.
    #[namespace = "NES"]
    struct SubmittedStatement {
        error: BridgeError,
        query_id: i64,
    }

    /// One fragment's contribution to a query's status. `error` is the failure the worker recorded,
    /// which a healthy fragment reports with a zero code.
    #[namespace = "NES"]
    struct FragmentStatus {
        id: i64,
        host_addr: String,
        state: CatalogState,
        start_ms: u64,
        stop_ms: u64,
        error: BridgeError,
    }

    /// A typed status read. `error` reports whether the read itself worked and `found` whether the
    /// query exists; the remaining fields are only meaningful when both say yes. An unset timestamp
    /// reads as zero, since a cxx shared struct cannot hold an optional.
    #[namespace = "NES"]
    struct CatalogQueryStatus {
        error: BridgeError,
        found: bool,
        id: i64,
        name: String,
        state: CatalogState,
        start_ms: u64,
        stop_ms: u64,
        fragments: Vec<FragmentStatus>,
    }

    #[namespace = "NES"]
    extern "Rust" {
        /// An embedded coordinator owned by a C++ frontend. It holds the long-lived
        /// request channel and its runtime; dropping the box shuts the coordinator down.
        type EmbeddedCoordinator;
        fn start_embedded_coordinator(
            db_path: &str,
            mode: WorkerMode,
            optimizer_config: &str,
        ) -> Result<Box<EmbeddedCoordinator>>;
        fn submit_sql(self: &EmbeddedCoordinator, sql: &str, as_json: bool) -> Result<String>;
        fn await_termination(self: &EmbeddedCoordinator, as_json: bool) -> Result<String>;
        fn cancel_await_termination(self: &EmbeddedCoordinator);

        /// The typed counterpart to the rendering submit above, for a caller that has to act on what
        /// came back. None of the four throws: a failure travels in the returned error field, so an
        /// error code survives instead of being flattened into an exception message.
        fn submit(self: &EmbeddedCoordinator, sql: &str) -> SubmittedStatement;
        fn status(self: &EmbeddedCoordinator, query_id: i64) -> CatalogQueryStatus;
        fn status_by_name(self: &EmbeddedCoordinator, name: &str) -> CatalogQueryStatus;
        fn await_query(self: &EmbeddedCoordinator, query_id: i64) -> CatalogQueryStatus;
    }
}

/// Reported for a failure that carries no error code of its own. Matches the C++ code for an
/// unknown exception, so a caller mapping codes back to exceptions does not need a special case.
const UNKNOWN_ERROR_CODE: u16 = 9999;

/// The error every function C++ calls returns. cxx renders a returned `Err` with `Display`, and
/// anyhow's `Display` prints only the outermost context, so the cause chain would be dropped at the
/// boundary. Flattening on construction keeps the root cause, which for a catalog read is the part
/// that says why the database refused.
pub struct FfiError(String);

impl std::fmt::Display for FfiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<anyhow::Error> for FfiError {
    fn from(error: anyhow::Error) -> Self {
        Self(format!("{error:#}"))
    }
}

impl From<serde_json::Error> for FfiError {
    fn from(error: serde_json::Error) -> Self {
        anyhow::Error::new(error).into()
    }
}

impl From<sea_orm::DbErr> for FfiError {
    fn from(error: sea_orm::DbErr) -> Self {
        anyhow::Error::new(error).into()
    }
}

pub struct TransactionContext {
    txn: DatabaseTransaction,
    handle: tokio::runtime::Handle,
}

impl TransactionContext {
    pub(crate) fn new(txn: DatabaseTransaction, handle: tokio::runtime::Handle) -> Self {
        Self { txn, handle }
    }

    pub(crate) fn into_txn(self) -> DatabaseTransaction {
        self.txn
    }

    fn execute_blocking<E: model::Execute>(&self, req: E) -> Result<E::Response> {
        self.handle.block_on(req.execute(&self.txn))
    }
}

/// A `TransactionContext` over a throwaway in-memory catalog, kept alive together with the `Database` whose single pooled
/// connection the transaction borrows. Test-support only: it lets the optimizer test seed a catalog and read it back
/// through the same FFI the coordinator uses in production.
pub struct TestTransactionContext {
    // Held in `Option` so `Drop` can drop them, in order, inside an entered runtime context (see below).
    ctx: Option<TransactionContext>,
    db: Option<Database>,
}

impl TestTransactionContext {
    fn context(&self) -> &TransactionContext {
        self.ctx
            .as_ref()
            .expect("test planner context used after drop")
    }

    /// Run one already-planned `Statement` (the JSON produced by `plan_sql`) against the seeding transaction. The write
    /// stays in the same uncommitted transaction the optimizer later reads, matching how a real request sees its own writes.
    fn execute_seed_statement(&self, statement_json: &str) -> Result<(), FfiError> {
        let statement: Statement = serde_json::from_str(statement_json)?;
        let ctx = self.context();
        ctx.handle
            .block_on(statement.execute_on(&ctx.txn))
            .map_err(|e| anyhow!("failed to execute seed statement: {e:#}"))?;
        Ok(())
    }
}

impl Drop for TestTransactionContext {
    fn drop(&mut self) {
        // The transaction and its pooled sqlx connection must be dropped inside a Tokio context or sqlx panics. This
        // `drop` runs on the C++ test thread, which has no runtime, so enter the static one and drop them here
        // (transaction first, then pool) while the guard is live. The emptied `Option` fields then drop later.
        let _guard = test_runtime().enter();
        drop(self.ctx.take());
        drop(self.db.take());
    }
}

/// A runtime for the test contexts. It outlives every `TestTransactionContext` (and thus the
/// `Handle` each stores), so the optimizer's blocking catalog reads always have a runtime.
fn test_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build test runtime")
    })
}

fn create_test_planner_context() -> Result<Box<TestTransactionContext>, FfiError> {
    let runtime = test_runtime();
    let db = runtime.block_on(Database::for_test());
    let txn = runtime.block_on(db.begin())?;
    let ctx = TransactionContext::new(txn, runtime.handle().clone());
    Ok(Box::new(TestTransactionContext {
        ctx: Some(ctx),
        db: Some(db),
    }))
}

fn get_logical_source(
    ctx: &TransactionContext,
    name: &str,
) -> Result<ffi::LogicalSource, FfiError> {
    let logical_source = ctx
        .execute_blocking(GetLogicalSource::all().with_name(name.to_string()))?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("logical source '{name}' not found"))?;
    Ok(ffi::LogicalSource {
        name: logical_source.name,
        schema_json: serde_json::to_string(&logical_source.schema)?,
    })
}

fn get_source_descriptors(
    ctx: &TransactionContext,
    logical_source_name: &str,
) -> Result<Vec<ffi::SourceDescriptor>, FfiError> {
    ctx.execute_blocking(
        GetPhysicalSource::all().with_logical_source(logical_source_name.to_string()),
    )?
    .into_iter()
    .map(|s| {
        Ok(ffi::SourceDescriptor {
            id: *s.id,
            logical_source_name: s.logical_source.unwrap_or_default(),
            host_addr: s.host_addr.to_string(),
            source_type: s.source_type.to_string(),
            source_config_json: serde_json::to_string(&s.source_config)?,
            parser_config_json: serde_json::to_string(&s.parser_config)?,
            is_anonymous: if s.kind == ConnectorKind::Shared {
                false
            } else {
                true
            },
        })
    })
    .collect()
}

fn get_sink_descriptor(
    ctx: &TransactionContext,
    name: &str,
) -> Result<ffi::SinkDescriptor, FfiError> {
    let sinks = ctx.execute_blocking(GetSink::all().with_name(name.to_string()))?;
    let sink = sinks
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("sink '{name}' not found"))?;
    Ok(ffi::SinkDescriptor {
        id: *sink.id,
        name: sink.name.unwrap_or_default(),
        host_addr: sink.host_addr.to_string(),
        sink_type: sink.sink_type.to_string(),
        schema_json: serde_json::to_string(&sink.schema)?,
        config_json: serde_json::to_string(&sink.config)?,
    })
}

fn get_ml_model(ctx: &TransactionContext, name: &str) -> Result<ffi::MlModel, FfiError> {
    let model = ctx
        .execute_blocking(GetMlModel::all().with_name(name.to_string()))?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("ml model '{name}' not found"))?;
    Ok(ffi::MlModel {
        name: model.name,
        path: model.path,
        input_schema_json: serde_json::to_string(&model.input_schema)?,
        output_schema_json: serde_json::to_string(&model.output_schema)?,
        imported_json: serde_json::to_string(&model.imported)?,
    })
}

fn get_worker(ctx: &TransactionContext, host_addr: &str) -> Result<ffi::Worker, FfiError> {
    let addr: NetworkAddr = host_addr.parse().map_err(|e: String| anyhow!("{e}"))?;
    let workers = ctx.execute_blocking(GetWorker::all().with_host_addr(addr))?;
    let worker = workers
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("worker '{host_addr}' not found"))?;
    Ok(ffi::Worker {
        host_addr: worker.host_addr.to_string(),
        data_addr: worker.data_addr.to_string(),
        max_operators: worker.max_operators.unwrap_or(-1),
    })
}

fn get_topology(ctx: &TransactionContext) -> Result<ffi::Topology, FfiError> {
    let workers = ctx.execute_blocking(GetWorker::all())?;
    let links = ctx
        .handle
        .block_on(model::worker::network_link::Entity::find().all(&ctx.txn))?;
    Ok(ffi::Topology {
        nodes: workers
            .into_iter()
            .map(|w| w.host_addr.to_string())
            .collect(),
        links: links
            .into_iter()
            .map(|l| ffi::NetworkLink {
                src_addr: l.source_host_addr.to_string(),
                dst_addr: l.target_host_addr.to_string(),
            })
            .collect(),
    })
}

fn create_anonymous_source(
    ctx: &TransactionContext,
    internal: bool,
    source_type: &str,
    _schema_json: &str,
    source_config_json: &str,
    parser_config_json: &str,
    host_addr: &str,
) -> Result<i64, FfiError> {
    use model::source::physical::CreateAnonymousSource;
    let source = ctx.execute_blocking(CreateAnonymousSource {
        source_type: source_type.to_string(),
        source_config: serde_json::from_str(source_config_json)?,
        parser_config: serde_json::from_str(parser_config_json)?,
        host_addr: host_addr.parse().map_err(|e: String| anyhow!("{e}"))?,
        internal,
    })?;
    Ok(*source.id)
}

fn create_anonymous_sink(
    ctx: &TransactionContext,
    internal: bool,
    sink_type: &str,
    schema_json: &str,
    config_json: &str,
    host_addr: &str,
) -> Result<i64, FfiError> {
    use model::sink::CreateAnonymousSink;
    let sink = ctx.execute_blocking(CreateAnonymousSink {
        sink_type: sink_type.to_string(),
        schema: serde_json::from_str(schema_json)?,
        config: serde_json::from_str(config_json)?,
        host_addr: host_addr.parse().map_err(|e: String| anyhow!("{e}"))?,
        internal,
    })?;
    Ok(*sink.id)
}

pub struct CoordinatorHandle {
    pub sender: flume::Sender<Request>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl CoordinatorHandle {
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.runtime
            .as_ref()
            .expect("runtime present until drop")
            .handle()
            .block_on(fut)
    }

    pub fn send(&self, input: Payload) -> Result<StatementResult> {
        let (rx, req) = Request::from(input);
        self.sender
            .send(req)
            .map_err(|_| anyhow!("coordinator shut down"))?;
        self.block_on(rx)?
    }

    /// Like `send`, but gives up as soon as `cancel` carries true, answering `None`. The reply is
    /// abandoned rather than withdrawn: the coordinator still holds the parked request and answers
    /// it later into a receiver nobody reads.
    pub fn send_until(
        &self,
        input: Payload,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<Option<StatementResult>> {
        if *cancel.borrow_and_update() {
            return Ok(None);
        }
        let (rx, req) = Request::from(input);
        self.sender
            .send(req)
            .map_err(|_| anyhow!("coordinator shut down"))?;
        self.block_on(async {
            tokio::select! {
                reply = rx => reply.map_err(anyhow::Error::from).and_then(|r| r).map(Some),
                _ = cancel.changed() => Ok(None),
            }
        })
    }
}

impl Drop for CoordinatorHandle {
    fn drop(&mut self) {
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(500));
        }
    }
}

fn build_coordinator(
    state_backend: StateBackend,
    mode: ffi::WorkerMode,
    optimizer_config: &str,
) -> Result<CoordinatorHandle> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .enable_io()
        .build()
        .context("failed to create coordinator runtime")?;

    // Embedded deployments run a single in-process worker, so a statement that omits its HOST
    // clause is unambiguous: default it to that worker. Remote deployments require an explicit host.
    let default_host = match mode {
        ffi::WorkerMode::Embedded => "localhost:8080",
        _ => "",
    };

    let planner: Arc<dyn coordinator::SqlPlanner> = Arc::new(FfiSqlPlanner {
        rt_handle: runtime.handle().clone(),
        optimizer_config: optimizer_config.to_string(),
        default_host: default_host.to_string(),
    });

    let factory: Option<Arc<dyn WorkerFactory>> = match mode {
        ffi::WorkerMode::Embedded => {
            ffi::call_enable_memcom();
            Some(Arc::new(BridgeWorkerFactory))
        }
        _ => None,
    };

    let sender = coordinator::start_with_runtime(
        &runtime,
        Some(state_backend),
        Some(planner),
        factory,
        None,
    )?;
    Ok(CoordinatorHandle {
        sender,
        runtime: Some(runtime),
    })
}

pub fn start_coordinator(
    db_path: &str,
    mode: ffi::WorkerMode,
    optimizer_config: &str,
) -> Result<CoordinatorHandle> {
    build_coordinator(StateBackend::sqlite(db_path), mode, optimizer_config)
}

/// Owns a `CoordinatorHandle` on behalf of a C++ frontend that operates the coordinator
/// by SQL string rather than by typed request. Statements go in as strings and come back
/// rendered as strings, so no catalog model types cross the FFI boundary.
pub struct EmbeddedCoordinator {
    handle: CoordinatorHandle,
    /// Set to true to release a shutdown wait early. Held here rather than passed in per call so
    /// that another thread can reach it while the waiting thread is parked inside the FFI.
    cancel: watch::Sender<bool>,
}

/// Start a coordinator for a C++ frontend. An empty `db_path` selects the ephemeral
/// in-memory catalog; a non-empty path selects a persistent sqlite catalog at that path.
fn start_embedded_coordinator(
    db_path: &str,
    mode: ffi::WorkerMode,
    optimizer_config: &str,
) -> Result<Box<EmbeddedCoordinator>, FfiError> {
    let state_backend = if db_path.is_empty() {
        StateBackend::Memory
    } else {
        StateBackend::sqlite(db_path)
    };
    Ok(Box::new(EmbeddedCoordinator {
        handle: build_coordinator(state_backend, mode, optimizer_config)?,
        cancel: watch::channel(false).0,
    }))
}

impl EmbeddedCoordinator {
    /// Submit one SQL statement and render its result. No statement waits for a query to reach a
    /// runtime state, so a result reports the state at the time of the catalog write and a query
    /// started or stopped by the statement will still be moving. The catalog write itself has
    /// already happened when this returns. Waiting is confined to shutdown, in `await_termination`.
    fn submit_sql(&self, sql: &str, as_json: bool) -> Result<String, FfiError> {
        let payload = Payload::sql(sql.to_string());
        Ok(render(self.handle.send(payload)?, as_json)?)
    }

    /// Blocks until every currently installed query has reached a terminal state, then returns their
    /// final states. Used by a frontend to wait for outstanding queries on shutdown. Returns an empty
    /// string if `cancel_await_termination` released the wait before the queries finished.
    fn await_termination(&self, as_json: bool) -> Result<String, FfiError> {
        let payload = Payload::parsed(Statement::GetQuery(GetQuery::all())).until_terminated(None);
        match self
            .handle
            .send_until(payload, &mut self.cancel.subscribe())?
        {
            Some(result) => Ok(render(result, as_json)?),
            None => Ok(String::new()),
        }
    }

    /// Releases a shutdown wait without waiting for the queries. Meant for a frontend that has been
    /// asked to terminate and wants to stop waiting on queries that may still run for a long time.
    /// Safe to call when nothing is waiting; the next wait then returns immediately.
    fn cancel_await_termination(&self) {
        let _ = self.cancel.send(true);
    }

    /// Submit one SQL statement and report whether it was applied, plus the id of the query it
    /// created. Waits for nothing beyond the catalog write, so a query it started is still moving.
    fn submit(&self, sql: &str) -> ffi::SubmittedStatement {
        match self.handle.send(Payload::sql(sql.to_string())) {
            Ok(StatementResult::CreatedQuery(query, _)) => ffi::SubmittedStatement {
                error: no_error(),
                query_id: *query.id,
            },
            // Every other statement is a catalog write the caller named itself, so there is nothing
            // to hand back but the fact that it worked.
            Ok(_) => ffi::SubmittedStatement {
                error: no_error(),
                query_id: 0,
            },
            Err(error) => ffi::SubmittedStatement {
                error: ffi::BridgeError::from(&error),
                query_id: 0,
            },
        }
    }

    /// Read one query's status as the catalog holds it, including each fragment's error with the
    /// code the worker reported. An id matching nothing is a successful read that found nothing.
    fn status(&self, query_id: i64) -> ffi::CatalogQueryStatus {
        self.read(GetQuery::all().with_id(QueryId::new(query_id)))
    }

    /// Reads by the name the query was submitted under. The catalog stores the SQL case-folded
    /// spelling, so an unquoted name has to be looked up in upper case.
    fn status_by_name(&self, name: &str) -> ffi::CatalogQueryStatus {
        self.read(GetQuery::all().with_name(name.to_string()))
    }

    /// Blocks until the given query is terminal, then returns its final status. Has no deadline, and
    /// the shutdown wait's cancellation does not release it: one query's wait must not end because
    /// another part of the process decided to stop waiting.
    fn await_query(&self, query_id: i64) -> ffi::CatalogQueryStatus {
        let filter = GetQuery::all().with_id(QueryId::new(query_id));
        match self
            .handle
            .send(Payload::parsed(Statement::GetQuery(filter)).until_terminated(None))
        {
            // The parked reply is assembled without fragments, so the per-fragment codes have to
            // come from a second read. A terminal query cannot change, which makes that read safe.
            Ok(StatementResult::Queries(queries)) if !queries.is_empty() => self.status(query_id),
            Ok(_) => not_found(),
            Err(error) => failed_read(&error),
        }
    }

    fn read(&self, filter: GetQuery) -> ffi::CatalogQueryStatus {
        let payload = Payload::parsed(Statement::GetQuery(filter.with_fragments()));
        match self.handle.send(payload) {
            Ok(StatementResult::Queries(queries)) => queries
                .into_iter()
                .next()
                .map_or_else(not_found, |(query, fragments)| {
                    query_status(query, fragments)
                }),
            Ok(other) => failed_read(&anyhow!("query read answered with {other}")),
            Err(error) => failed_read(&error),
        }
    }
}

/// The absence of a failure, which the boundary spells as a zero code.
fn no_error() -> ffi::BridgeError {
    ffi::BridgeError {
        code: 0,
        msg: String::new(),
        trace: String::new(),
    }
}

fn not_found() -> ffi::CatalogQueryStatus {
    ffi::CatalogQueryStatus {
        error: no_error(),
        found: false,
        id: 0,
        name: String::new(),
        state: ffi::CatalogState::Pending,
        start_ms: 0,
        stop_ms: 0,
        fragments: Vec::new(),
    }
}

fn failed_read(error: &anyhow::Error) -> ffi::CatalogQueryStatus {
    ffi::CatalogQueryStatus {
        error: ffi::BridgeError::from(error),
        ..not_found()
    }
}

fn query_status(
    query: model::query::Model,
    fragments: Vec<query_fragment::Model>,
) -> ffi::CatalogQueryStatus {
    ffi::CatalogQueryStatus {
        error: no_error(),
        found: true,
        id: *query.id,
        name: query.name.unwrap_or_default(),
        state: query.state.into(),
        start_ms: query
            .start_timestamp
            .map_or(0, |t| t.timestamp_millis() as u64),
        stop_ms: query
            .stop_timestamp
            .map_or(0, |t| t.timestamp_millis() as u64),
        fragments: fragments
            .into_iter()
            .map(|fragment| ffi::FragmentStatus {
                id: *fragment.id,
                host_addr: fragment.host_addr.to_string(),
                state: fragment.current_state.into(),
                start_ms: fragment
                    .start_timestamp
                    .map_or(0, |t| t.timestamp_millis() as u64),
                stop_ms: fragment
                    .stop_timestamp
                    .map_or(0, |t| t.timestamp_millis() as u64),
                error: fragment.error.as_ref().map_or_else(no_error, Into::into),
            })
            .collect(),
    }
}

impl From<&anyhow::Error> for ffi::BridgeError {
    fn from(error: &anyhow::Error) -> Self {
        match error.downcast_ref::<PlanningFailure>() {
            Some(failure) => Self {
                code: failure.code,
                msg: failure.msg.clone(),
                trace: failure.trace.clone(),
            },
            // A failure the planner did not raise, a rejected catalog write for example, carries no
            // code of its own. Reporting zero would read as success, so it reports the unknown one.
            None => Self {
                code: UNKNOWN_ERROR_CODE,
                msg: format!("{error:#}"),
                trace: String::new(),
            },
        }
    }
}

impl From<&QueryFragmentError> for ffi::BridgeError {
    fn from(error: &QueryFragmentError) -> Self {
        match error {
            QueryFragmentError::Internal { code, msg, trace } => Self {
                code: *code,
                msg: msg.clone(),
                trace: trace.clone(),
            },
            QueryFragmentError::Transport { msg } => Self {
                code: UNKNOWN_ERROR_CODE,
                msg: msg.clone(),
                trace: String::new(),
            },
        }
    }
}

impl From<QueryState> for ffi::CatalogState {
    fn from(state: QueryState) -> Self {
        match state {
            QueryState::Pending => Self::Pending,
            QueryState::Started => Self::Started,
            QueryState::Running => Self::Running,
            QueryState::Completed => Self::Completed,
            QueryState::Stopped => Self::Stopped,
            QueryState::Failed => Self::Failed,
        }
    }
}

impl From<QueryFragmentState> for ffi::CatalogState {
    fn from(state: QueryFragmentState) -> Self {
        match state {
            QueryFragmentState::Pending => Self::Pending,
            QueryFragmentState::Started => Self::Started,
            QueryFragmentState::Running => Self::Running,
            QueryFragmentState::Completed => Self::Completed,
            QueryFragmentState::Stopped => Self::Stopped,
            QueryFragmentState::Failed => Self::Failed,
        }
    }
}

fn render(result: StatementResult, as_json: bool) -> Result<String> {
    if as_json {
        Ok(serde_json::to_string_pretty(&result)?)
    } else {
        Ok(format!("{result}"))
    }
}
