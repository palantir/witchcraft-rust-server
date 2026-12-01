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
use crate::logging::LogObserver;
use crate::shutdown_hooks::ShutdownHooks;
use bytes::Bytes;
use conjure_error::Error;
use futures_sink::Sink;
use serde::Serialize;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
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
    observer: Option<Arc<dyn LogObserver>>,
    hooks: &mut ShutdownHooks,
) -> Result<Appender<T>, Error>
where
    T: Serialize + LogFormat + 'static + Send,
    T::Reporter: 'static + Send,
{
    let appender: Pin<Box<dyn Sink<Bytes, Error = io::Error> + Sync + Send>> = if config
        .use_console_log()
    {
        Box::pin(StdoutAppender::new())
    } else {
        let appender =
            RollingFileAppender::new(T::FILE_STEM, T::SIZE_LIMIT_GB, T::TIME_LIMIT_DAYS).await?;
        Box::pin(appender)
    };

    let appender = JsonAppender::new(appender, T::TYPE, observer);
    let appender = MetricsAppender::new(appender, metrics);
    let appender = AsyncAppender::new(appender, metrics, hooks);

    Ok(appender)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::logging::api::objects::{LogLevel, ServiceLogV1};
    use conjure_object::Utc;
    use futures_util::SinkExt;
    use parking_lot::Mutex;

    struct RecordingObserver(Mutex<Vec<(&'static str, Bytes)>>);

    impl LogObserver for RecordingObserver {
        fn observe(&self, log_type: &'static str, record: &Bytes) {
            self.0.lock().push((log_type, record.clone()));
        }
    }

    #[tokio::test]
    async fn appender_notifies_observer_with_sls_log_type() {
        let config = InstallConfig::builder()
            .product_name("test")
            .product_version("1.0.0")
            .port(8080)
            .context_path("/test")
            .use_console_log(true)
            .build()
            .unwrap();
        let metrics = MetricRegistry::new();
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let mut hooks = ShutdownHooks::new();

        let mut appender =
            appender::<ServiceLogV1>(&config, &metrics, Some(observer.clone()), &mut hooks)
                .await
                .unwrap();

        let record = ServiceLogV1::builder()
            .type_("service.1")
            .level(LogLevel::Info)
            .time(Utc::now())
            .message("hello observer")
            .build();
        appender.send(record).await.unwrap();
        appender.close().await.unwrap();

        let observed = observer.0.lock();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].0, "service.1");
        let parsed: serde_json::Value = serde_json::from_slice(&observed[0].1).unwrap();
        assert_eq!(parsed["type"], "service.1");
        assert_eq!(parsed["message"], "hello observer");
    }
}
