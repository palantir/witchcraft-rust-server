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
use crate::logging::format::LogFormat;
use crate::logging::logger::json::JsonAppender;
use crate::logging::logger::metrics::MetricsAppender;
use crate::logging::logger::r#async::AsyncAppender;
use crate::logging::logger::rolling_file::RollingFileAppender;
use crate::logging::logger::stdout::StdoutAppender;
use crate::logging::{LogAppender, LogAppenderFactory, LogSink};
use crate::shutdown_hooks::ShutdownHooks;
use conjure_error::Error;
use serde::Serialize;
use witchcraft_metrics::MetricRegistry;
use witchcraft_server_config::install::InstallConfig;

pub mod r#async;
mod byte_buffer;
pub mod json;
pub mod metrics;
pub mod rolling_file;
pub mod stdout;

pub type Appender<T> = AsyncAppender<T>;

pub async fn appender<T>(
    config: &InstallConfig,
    metrics: &MetricRegistry,
    factory: Option<&dyn LogAppenderFactory>,
    hooks: &mut ShutdownHooks,
) -> Result<Appender<T>, Error>
where
    T: Serialize + LogFormat + 'static + Send,
    T::Reporter: 'static + Send,
{
    let appender = match factory.map(|f| f.appender(T::LOG_TYPE)) {
        Some(LogAppender::Custom(sink)) => sink,
        Some(LogAppender::Wrap(wrap)) => wrap(default_sink::<T>(config).await?),
        Some(LogAppender::Default) | None => default_sink::<T>(config).await?,
    };

    let appender = JsonAppender::new(appender);
    let appender = MetricsAppender::new(appender, metrics);
    let appender = AsyncAppender::new(appender, metrics, hooks);

    Ok(appender)
}

async fn default_sink<T: LogFormat>(config: &InstallConfig) -> Result<LogSink, Error> {
    if config.use_console_log() {
        Ok(Box::pin(StdoutAppender::new()))
    } else {
        let appender =
            RollingFileAppender::new(T::FILE_STEM, T::SIZE_LIMIT_GB, T::TIME_LIMIT_DAYS).await?;
        Ok(Box::pin(appender))
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::logging::api::objects::{LogLevel, ServiceLogV1};
    use crate::logging::LogType;
    use bytes::Bytes;
    use conjure_object::Utc;
    use futures_sink::Sink;
    use futures_util::SinkExt;
    use parking_lot::Mutex;
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll};

    struct RecordingSink {
        records: Arc<Mutex<Vec<Bytes>>>,
    }

    impl Sink<Bytes> for RecordingSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Bytes) -> io::Result<()> {
            self.records.lock().push(item);
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    fn test_config(use_console_log: bool) -> InstallConfig {
        InstallConfig::builder()
            .product_name("test")
            .product_version("1.0.0")
            .port(8080)
            .context_path("/test")
            .use_console_log(use_console_log)
            .build()
            .unwrap()
    }

    fn sample_service_log(message: &str) -> ServiceLogV1 {
        ServiceLogV1::builder()
            .type_("service.1")
            .level(LogLevel::Info)
            .time(Utc::now())
            .message(message)
            .build()
    }

    #[tokio::test]
    async fn custom_appender_replaces_default_sink() {
        let config = test_config(false);
        let metrics = MetricRegistry::new();
        let records = Arc::new(Mutex::new(Vec::new()));
        let seen_types = Arc::new(Mutex::new(Vec::new()));
        let mut hooks = ShutdownHooks::new();

        let factory = {
            let records = records.clone();
            let seen_types = seen_types.clone();
            move |log_type: LogType| {
                seen_types.lock().push(log_type);
                LogAppender::Custom(Box::pin(RecordingSink {
                    records: records.clone(),
                }))
            }
        };

        let mut appender = appender::<ServiceLogV1>(&config, &metrics, Some(&factory), &mut hooks)
            .await
            .unwrap();
        appender
            .send(sample_service_log("custom sink"))
            .await
            .unwrap();
        appender.close().await.unwrap();

        assert_eq!(*seen_types.lock(), vec![LogType::Service]);
        let records = records.lock();
        assert_eq!(records.len(), 1);
        let parsed: serde_json::Value = serde_json::from_slice(&records[0]).unwrap();
        assert_eq!(parsed["type"], "service.1");
        assert_eq!(parsed["message"], "custom sink");
    }

    #[tokio::test]
    async fn wrap_appender_tees_default_sink() {
        let config = test_config(true);
        let metrics = MetricRegistry::new();
        let records = Arc::new(Mutex::new(Vec::new()));
        let mut hooks = ShutdownHooks::new();

        let factory = {
            let records = records.clone();
            move |log_type: LogType| match log_type {
                LogType::Service => {
                    let records = records.clone();
                    LogAppender::Wrap(Box::new(move |default| {
                        Box::pin(default.fanout(RecordingSink { records }))
                    }))
                }
                _ => LogAppender::Default,
            }
        };

        let mut appender = appender::<ServiceLogV1>(&config, &metrics, Some(&factory), &mut hooks)
            .await
            .unwrap();
        appender
            .send(sample_service_log("wrapped sink"))
            .await
            .unwrap();
        appender.close().await.unwrap();

        let records = records.lock();
        assert_eq!(records.len(), 1);
        let parsed: serde_json::Value = serde_json::from_slice(&records[0]).unwrap();
        assert_eq!(parsed["type"], "service.1");
        assert_eq!(parsed["message"], "wrapped sink");
    }
}
