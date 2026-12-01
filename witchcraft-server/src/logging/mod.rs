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
use crate::logging::api::objects::{
    AuditLogV3, EventLogV2, MetricLogV1, RequestLogV2, ServiceLogV1, TraceLogV1,
};
use crate::logging::format::LogFormat;
use crate::shutdown_hooks::ShutdownHooks;
use bytes::Bytes;
use conjure_error::Error;
use conjure_serde::json;
use futures::executor::block_on;
use futures::SinkExt;
use futures_sink::Sink;
use lazycell::AtomicLazyCell;
pub(crate) use logger::Appender;
use once_cell::sync::OnceCell;
use refreshable::Refreshable;
use std::io;
use std::io::Write as _;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::Mutex;
use witchcraft_metrics::MetricRegistry;
use witchcraft_server_config::install::InstallConfig;
use witchcraft_server_config::runtime::LoggingConfig;

pub use witchcraft_logging_api as api;

/// A boxed byte sink that receives serialized SLS JSON log lines (each ending in `\n`).
pub type LogSink = Pin<Box<dyn Sink<Bytes, Error = io::Error> + Send>>;

/// The SLS log stream associated with a log appender.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LogType {
    /// `service.1` logs.
    Service,
    /// `request.2` logs.
    Request,
    /// `metric.1` logs.
    Metric,
    /// `trace.1` logs.
    Trace,
    /// `audit.3` logs.
    Audit,
    /// `event.2` logs.
    Event,
}

impl LogType {
    /// Returns the SLS log type string (for example `"service.1"` or `"audit.3"`).
    #[inline]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Service => ServiceLogV1::TYPE,
            Self::Request => RequestLogV2::TYPE,
            Self::Metric => MetricLogV1::TYPE,
            Self::Trace => TraceLogV1::TYPE,
            Self::Audit => AuditLogV3::TYPE,
            Self::Event => EventLogV2::TYPE,
        }
    }
}

/// How Witchcraft should construct the underlying [`LogSink`] for an SLS log stream.
pub enum LogAppender {
    /// Use Witchcraft's default sink (`stdout` when `use-console-log` is enabled, or rolling files
    /// otherwise).
    Default,
    /// Replace Witchcraft's default sink with the provided sink. The default sink is not created.
    Custom(LogSink),
    /// Wrap Witchcraft's default sink (for example to tee records to another destination while
    /// preserving stdout or rolling-file output).
    Wrap(Box<dyn FnOnce(LogSink) -> LogSink + Send>),
}

/// A factory for customizing the underlying [`LogSink`] used by each SLS log stream.
///
/// Sinks returned by this factory are driven by Witchcraft's background logging worker tasks (one
/// per log stream), behind the server's bounded async queue, metrics reporting, and JSON
/// serialization. Slow or blocking sinks can apply backpressure to log producers, including
/// `audit.3`.
pub trait LogAppenderFactory: 'static + Sync + Send {
    /// Returns how to construct the underlying [`LogSink`] for `log_type`.
    fn appender(&self, log_type: LogType) -> LogAppender;
}

impl<F> LogAppenderFactory for F
where
    F: Fn(LogType) -> LogAppender + 'static + Sync + Send,
{
    fn appender(&self, log_type: LogType) -> LogAppender {
        self(log_type)
    }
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
    factory: Option<&dyn LogAppenderFactory>,
    hooks: &mut ShutdownHooks,
) -> Result<Loggers, Error> {
    metric::init(metrics, install, factory, hooks).await?;
    service::init(metrics, install, runtime, factory, hooks).await?;
    trace::init(metrics, install, runtime, factory, hooks).await?;
    let request_logger = logger::appender(install, metrics, factory, hooks).await?;
    let request_logger = Arc::new(request_logger);
    let audit_logger = logger::appender(install, metrics, factory, hooks).await?;
    let audit_logger = Arc::new(Mutex::new(audit_logger));
    let event_logger = logger::appender(install, metrics, factory, hooks).await?;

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
