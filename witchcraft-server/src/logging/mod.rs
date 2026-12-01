// Copyright 2021 Palantir Technologies, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Logging APIs
use crate::extensions::AuditLogEntry;
use crate::logging::api::objects::{AuditLogV3, EventLogV2, RequestLogV2};
use crate::shutdown_hooks::ShutdownHooks;
use bytes::Bytes;
use conjure_error::Error;
use conjure_serde::json;
use futures::executor::block_on;
use futures::SinkExt;
use lazycell::AtomicLazyCell;
pub(crate) use logger::Appender;
use once_cell::sync::OnceCell;
use refreshable::Refreshable;
use std::io;
use std::io::Write as _;
use std::sync::Arc;
use tokio::sync::Mutex;
use witchcraft_metrics::MetricRegistry;
use witchcraft_server_config::install::InstallConfig;
use witchcraft_server_config::runtime::LoggingConfig;

pub use witchcraft_logging_api as api;

/// An observer notified when serialized SLS log records are emitted.
///
/// Implementations are invoked on the server's background logging worker tasks after each record
/// is serialized to JSON (including its trailing newline), and before it is written to the
/// configured log destination (stdout or rolling files).
///
/// Implementations must not block, perform slow I/O, or panic, as doing so can delay or halt
/// flushing of log streams (including `audit.3`). Forward records onto a bounded, non-blocking
/// channel (dropping when full) if asynchronous processing is needed.
pub trait LogObserver: 'static + Sync + Send {
    /// Observes a single serialized JSON log record (including its trailing newline).
    ///
    /// `log_type` is the SLS log type (for example `"service.1"`, `"request.2"`, `"metric.1"`,
    /// `"trace.1"`, `"audit.3"`, or `"event.2"`).
    fn observe(&self, log_type: &'static str, record: &Bytes);
}

mod cleanup;
mod format;
mod logger;
pub mod mdc;
mod metric;
mod service;
mod trace;

pub(crate) static AUDIT_LOGGER: AtomicLazyCell<Arc<Mutex<Appender<AuditLogV3>>>> =
    AtomicLazyCell::NONE;

static EVENT_LOGGER: OnceCell<Appender<EventLogV2>> = OnceCell::new();
static REQUEST_LOGGER: OnceCell<Arc<Appender<RequestLogV2>>> = OnceCell::new();

pub(crate) const REQUEST_ID_KEY: &str = "_requestId";
pub(crate) const SAMPLED_KEY: &str = "_sampled";

pub(crate) struct Loggers {
    pub request_logger: Arc<Appender<RequestLogV2>>,
    pub audit_logger: Arc<Mutex<Appender<AuditLogV3>>>,
}

pub(crate) fn early_init() {
    service::early_init()
}

pub(crate) async fn init(
    metrics: &Arc<MetricRegistry>,
    install: &InstallConfig,
    runtime: &Refreshable<LoggingConfig, Error>,
    observer: Option<Arc<dyn LogObserver>>,
    hooks: &mut ShutdownHooks,
) -> Result<Loggers, Error> {
    metric::init(metrics, install, observer.clone(), hooks).await?;
    service::init(metrics, install, runtime, observer.clone(), hooks).await?;
    trace::init(metrics, install, runtime, observer.clone(), hooks).await?;
    let request_logger = logger::appender(install, metrics, observer.clone(), hooks).await?;
    let request_logger = Arc::new(request_logger);
    let audit_logger = logger::appender(install, metrics, observer.clone(), hooks).await?;
    let audit_logger = Arc::new(Mutex::new(audit_logger));
    let event_logger = logger::appender(install, metrics, observer, hooks).await?;

    REQUEST_LOGGER
        .set(request_logger.clone())
        .ok()
        .expect("Request logger already initialized");

    AUDIT_LOGGER
        .fill(audit_logger.clone())
        .ok()
        .expect("Audit logger already initialized");

    EVENT_LOGGER
        .set(event_logger)
        .ok()
        .expect("Event logger already initialized");

    cleanup::cleanup_logs().await;

    Ok(Loggers {
        request_logger,
        audit_logger,
    })
}

pub(crate) fn get_existing() -> Result<Loggers, Error> {
    let audit_logger = AUDIT_LOGGER
        .borrow()
        .ok_or_else(|| Error::internal_safe("Audit logger not initialized"))?;

    let request_logger = REQUEST_LOGGER
        .get()
        .ok_or_else(|| Error::internal_safe("Event logger not initialized"))?;

    Ok(Loggers {
        request_logger: request_logger.clone(),
        audit_logger: audit_logger.clone(),
    })
}

/// Write the provided v3 audit log entry to the audit log using the global audit logger.
///
/// Returns an error if the global audit logger is not initialized.
///
/// The returned future completes once the audit log has been successfully queued.
pub async fn audit_log(entry: AuditLogEntry) -> Result<(), Error> {
    let audit_logger = AUDIT_LOGGER
        .borrow()
        .ok_or_else(|| Error::internal_safe("Audit logger not initialized"))?;

    audit_logger
        .lock()
        .await
        .feed(entry.0)
        .await
        .map_err(|_| Error::internal_safe("Audit logger is closed or not ready"))?;

    Ok(())
}

/// Blocking variant of [audit_log].
pub fn audit_log_blocking(entry: AuditLogEntry) -> Result<(), Error> {
    block_on(audit_log(entry))
}

/// Writes the provided V2 event log entry using the standard logging appender without blocking.
///
/// If the logging appender is not initialized, this instead writes out to stdout.
pub fn event_log(entry: EventLogV2) {
    match EVENT_LOGGER.get() {
        Some(event_logger) => {
            let _ = event_logger.try_send(entry);
        }
        None => {
            let mut buf = json::to_vec(&entry).unwrap();
            buf.push(b'\n');
            let _ = io::stdout().write_all(&buf);
        }
    }
}
