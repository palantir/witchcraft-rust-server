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
use crate::logging::LogObserver;
use bytes::{BufMut, Bytes, BytesMut};
use conjure_serde::json;
use futures_sink::Sink;
use pin_project::pin_project;
use serde::Serialize;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

#[pin_project]
pub struct JsonAppender<S> {
    #[pin]
    inner: S,
    buf: BytesMut,
    log_type: &'static str,
    observer: Option<Arc<dyn LogObserver>>,
}

impl<S> JsonAppender<S> {
    pub fn new(inner: S, log_type: &'static str, observer: Option<Arc<dyn LogObserver>>) -> Self {
        JsonAppender {
            inner,
            buf: BytesMut::new(),
            log_type,
            observer,
        }
    }
}

impl<T, S> Sink<T> for JsonAppender<S>
where
    T: Serialize,
    S: Sink<Bytes, Error = io::Error>,
{
    type Error = io::Error;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_ready(cx)
    }

    fn start_send(self: Pin<&mut Self>, value: T) -> io::Result<()> {
        let this = self.project();
        json::to_writer(this.buf.writer(), &value)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        this.buf.put_u8(b'\n');

        let bytes = this.buf.split().freeze();
        if let Some(observer) = this.observer {
            observer.observe(this.log_type, &bytes);
        }

        this.inner.start_send(bytes)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_flush(cx)
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.project().inner.poll_close(cx)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use futures_util::SinkExt;
    use parking_lot::Mutex;
    use serde::Serialize;

    struct VecSink(Vec<Bytes>);

    impl Sink<Bytes> for VecSink {
        type Error = io::Error;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(mut self: Pin<&mut Self>, item: Bytes) -> io::Result<()> {
            self.0.push(item);
            Ok(())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    struct RecordingObserver(Mutex<Vec<(&'static str, Bytes)>>);

    impl LogObserver for RecordingObserver {
        fn observe(&self, log_type: &'static str, record: &Bytes) {
            self.0.lock().push((log_type, record.clone()));
        }
    }

    #[derive(Serialize)]
    struct Sample {
        message: &'static str,
    }

    #[tokio::test]
    async fn notifies_observer_and_forwards_to_inner_sink() {
        let observer = Arc::new(RecordingObserver(Mutex::new(Vec::new())));
        let mut appender =
            JsonAppender::new(VecSink(Vec::new()), "service.1", Some(observer.clone()));

        appender.send(Sample { message: "hello" }).await.unwrap();
        appender.send(Sample { message: "world" }).await.unwrap();

        let expected = vec![
            Bytes::from_static(b"{\"message\":\"hello\"}\n"),
            Bytes::from_static(b"{\"message\":\"world\"}\n"),
        ];
        assert_eq!(appender.inner.0, expected);
        assert_eq!(
            *observer.0.lock(),
            vec![
                ("service.1", expected[0].clone()),
                ("service.1", expected[1].clone()),
            ],
        );
    }

    #[tokio::test]
    async fn forwards_without_observer() {
        let mut appender = JsonAppender::new(VecSink(Vec::new()), "request.2", None);
        appender.send(Sample { message: "ok" }).await.unwrap();
        assert_eq!(
            appender.inner.0,
            vec![Bytes::from_static(b"{\"message\":\"ok\"}\n")],
        );
    }
}
