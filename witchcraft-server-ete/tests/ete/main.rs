// Copyright 2022 Palantir Technologies, Inc.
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
use bytes::Bytes;
use conjure_object::Any;
use http::{HeaderMap, HeaderValue};
use http_body_util::{BodyExt, Empty, Full};
use hyper::body::{Body, Frame};
use hyper::{Request, StatusCode};
use server::Server;
use std::pin::Pin;
use std::str;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::time;
use tokio_rustls::rustls::crypto::aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384;
use tokio_rustls::rustls::crypto::aws_lc_rs::kx_group::{MLKEM1024, MLKEM768, X25519MLKEM768};
use tokio_rustls::rustls::crypto::SupportedKxGroup;
use tokio_rustls::rustls::ProtocolVersion;

mod server;

#[tokio::test]
async fn node_selection_recommendations() {
    for recommend in [false, true] {
        Server::builder()
            .recommend_node_selection(recommend)
            .with(|server| async move {
                let mut client = server.client().await.unwrap();
                let request = Request::builder()
                    .uri("/witchcraft-ete/api/test/slowBody?delayMillis=0")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_node_selection_recommendation(response.headers(), recommend);
                assert_eq!(
                    response.headers()["content-type"],
                    "application/octet-stream"
                );
                assert!(response.headers().contains_key("server"));
                assert_eq!(
                    response.into_body().collect().await.unwrap().to_bytes(),
                    &[0, 0][..]
                );

                // A missing required query parameter exercises an endpoint error response.
                let request = Request::builder()
                    .uri("/witchcraft-ete/api/test/slowBody")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                assert_node_selection_recommendation(response.headers(), recommend);
                assert_eq!(response.headers()["content-type"], "application/json");
                let body = response.into_body().collect().await.unwrap().to_bytes();
                let error: conjure_error::SerializableError =
                    conjure_serde::json::client_from_slice(&body).unwrap();
                assert_eq!(
                    error.error_code(),
                    &conjure_error::ErrorCode::InvalidArgument
                );

                // Unmatched routes also pass through the recommendation layer.
                let request = Request::builder()
                    .uri("/witchcraft-ete/missing")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                assert_node_selection_recommendation(response.headers(), recommend);
                assert!(response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty());

                drop(client);
                server.shutdown().await;
            })
            .await;
    }
}

#[tokio::test]
async fn node_selection_recommendations_on_both_listeners() {
    Server::builder()
        .recommend_node_selection(true)
        .management_port()
        .with(|server| async move {
            for (mut client, status) in [
                (server.client().await.unwrap(), StatusCode::NOT_FOUND),
                (
                    server.management_client().await.unwrap(),
                    StatusCode::NO_CONTENT,
                ),
            ] {
                let request = Request::builder()
                    .uri("/witchcraft-ete/status/liveness")
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                // The service listener has no management endpoints when a separate port is configured.
                assert_eq!(response.status(), status);
                assert_node_selection_recommendation(response.headers(), true);
                assert!(response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .is_empty());
            }
            server.shutdown().await;
        })
        .await;
}

fn assert_node_selection_recommendation(headers: &HeaderMap, recommend: bool) {
    assert_eq!(
        headers
            .get("node-selection-strategy")
            .map(|value| value.to_str().unwrap()),
        recommend.then_some("BALANCED,PIN_UNTIL_ERROR,PIN_UNTIL_ERROR_WITHOUT_RESHUFFLE"),
    );
}

#[tokio::test]
async fn safe_params() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/safeParams/expected%20safe%20path/expected%20unsafe%20path?safeQueryId=\
                  expected%20safe%20query&unsafeQueryId=expected%20unsafe%20query")
            .header("Safe-Header", "expected safe header")
            .header("Unsafe-Header", "expected unsafe header")
            .body(Empty::<Bytes>::new()).unwrap();
        let response = server.client().await.unwrap().send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let logs = server.shutdown().await;
        let request = logs.only_request();

        assert_eq!(
            request.path(),
            "/witchcraft-ete/api/test/safeParams/{safePath}/{unsafePath}",
        );
        assert_eq!(
            request.params()["safePath"],
            Any::new("expected safe path").unwrap(),
        );
        assert_eq!(
            request.params()["safeQuery"],
            Any::new("expected safe query").unwrap(),
        );
        assert_eq!(
            request.params()["safeHeader"],
            Any::new("expected safe header").unwrap(),
        );
        assert_eq!(request.params().get("unsafePath"), None);
        assert_eq!(request.params().get("unsafeQuery"), None);
        assert_eq!(request.params().get("unsafeHeader"), None);
    }).await;
}

#[tokio::test]
async fn keep_alive_slow_headers() {
    // the server is configured with a 2 second idle timeout
    Server::with(|server| async move {
        let mut client = server.client().await.unwrap();

        // 1.5 second delay before headers shouldn't count towards idle time.
        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowHeaders?delayMillis=1500")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = client.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // should only be at 1 second idle, not 2.5 seconds
        time::sleep(Duration::from_secs(1)).await;

        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowHeaders?delayMillis=0")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = client.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // connection should close after 2.25 seconds of idle time
        time::sleep(Duration::from_millis(2250)).await;

        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowHeaders?delayMillis=0")
            .body(Empty::<Bytes>::new())
            .unwrap();
        client.send_request(request).await.err().unwrap();

        drop(client);
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn keep_alive_slow_body() {
    // the server is configured with a 2 second idle timeout
    Server::with(|server| async move {
        let mut client = server.client().await.unwrap();

        // 1.5 second delay writing body shouldn't count towards idle time
        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowBody?delayMillis=1500")
            .body(Empty::<Bytes>::new())
            .unwrap();

        let start = Instant::now();
        let response = client.send_request(request).await.unwrap();
        // make sure we receive headers quickly
        assert!(start.elapsed() < Duration::from_millis(250));
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap();
        assert_eq!(&*body.to_bytes(), &[0, 0]);

        // should only be at 1 second idle, not 2.5 seconds
        time::sleep(Duration::from_secs(1)).await;

        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowHeaders?delayMillis=0")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = client.send_request(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // connection should close after 2.25 seconds of idle time
        time::sleep(Duration::from_millis(2250)).await;

        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowHeaders?delayMillis=0")
            .body(Empty::<Bytes>::new())
            .unwrap();
        client.send_request(request).await.err().unwrap();

        drop(client);
        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn graceful_shutdown() {
    Server::with(|mut server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/api/test/slowBody?delayMillis=1500")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let mut body = response.into_body();
        let chunk = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(&chunk[..], &[0]);

        server.start_shutdown();

        body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert_eq!(&chunk[..], &[0]);

        let logs = server.finish_shutdown().await;
        logs.only_request();
    })
    .await;
}

#[tokio::test]
async fn health_check_bad_auth() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/status/health")
            .header("Authorization", "Bearer hunter2")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn health_check() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/status/health")
            .header("Authorization", "Bearer health-check")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = str::from_utf8(&body).unwrap();
        assert!(body.contains("HEALTH_CHECK_COMPUTATION_STALENESS"));

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn diagnostic_types_bad_auth() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/debug/diagnostic/diagnostic.types.v1")
            .header("Authorization", "Bearer hunter2")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn diagnostic_types_diagnostic() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/debug/diagnostic/diagnostic.types.v1")
            .header("Authorization", "Bearer debug")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("Safe-Loggable").unwrap(), "true");
        assert_eq!(
            response.headers().get("Content-Type").unwrap(),
            "application/json"
        );

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = str::from_utf8(&body).unwrap();
        assert!(body.contains("\"diagnostic.types.v1\""));

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn thread_dump_diagnostic() {
    Server::with(|server| async move {
        let request = Request::builder()
            .uri("/witchcraft-ete/debug/diagnostic/rust.thread.dump.v1")
            .header("Authorization", "Bearer debug")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get("Safe-Loggable").unwrap(), "true");
        assert_eq!(
            response.headers().get("Content-Type").unwrap(),
            "text/plain"
        );

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body = str::from_utf8(&body).unwrap();
        println!("{body}");
        // We know there should be one thread in the thread dump diagnostic code, so this is an
        // easy way to infer if we were able to symbolicate the stack traces.
        assert!(body.contains("ThreadDumpDiagnostic"));

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn audit_logs() {
    Server::with(|server| async move {
        let request = Request::builder()
            .method("GET")
            .uri("/witchcraft-ete/api/audit")
            .body(Empty::<Bytes>::new())
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let logs = server.shutdown().await;
        assert_eq!(logs.audit.len(), 1);
        assert_eq!(logs.audit[0].name(), "TEST");
    })
    .await;
}

#[tokio::test]
async fn trailers() {
    Server::builder()
        .http2(true)
        .with(|server| async move {
            let request = Request::builder()
                .method("POST")
                .uri("/witchcraft-ete/api/test/trailers")
                .header("Content-Type", "application/octet-stream")
                .body(TrailersBody { state: 0 })
                .unwrap();
            let response = server
                .client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            let body = response.collect().await.unwrap();

            let trailers = body.trailers().unwrap();
            assert_eq!(
                trailers.get("Response-Trailer").unwrap(),
                "expected response trailer value",
            );

            assert_eq!(body.to_bytes(), "expected response body");

            server.shutdown().await;
        })
        .await;
}

struct TrailersBody {
    state: u8,
}

impl Body for TrailersBody {
    type Data = Bytes;

    type Error = String;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.state += 1;
        match self.state {
            1 => Poll::Ready(Some(Ok(Frame::data(Bytes::from("expected request body"))))),
            2 => {
                let mut trailers = HeaderMap::new();
                trailers.insert(
                    "Request-Trailer",
                    HeaderValue::from_static("expected request trailer value"),
                );
                Poll::Ready(Some(Ok(Frame::trailers(trailers))))
            }
            _ => Poll::Ready(None),
        }
    }
}

#[tokio::test]
async fn io_after_eof() {
    Server::with(|server| async move {
        let request = Request::builder()
            .method("POST")
            .uri("/witchcraft-ete/api/test/ioAfterEof")
            .header("Content-Type", "application/octet-stream")
            .body(Full::new(Bytes::from("hello world")))
            .unwrap();
        let response = server
            .client()
            .await
            .unwrap()
            .send_request(request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        drop(response);

        server.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn management_port() {
    Server::builder()
        .management_port()
        .with(|server| async move {
            let request = Request::builder()
                .uri("/witchcraft-ete/debug/diagnostic/diagnostic.types.v1")
                .header("Authorization", "Bearer debug")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = server
                .management_client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::OK);

            let request = Request::builder()
                .uri("/witchcraft-ete/debug/diagnostic/diagnostic.types.v1")
                .header("Authorization", "Bearer debug")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = server
                .client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND);

            let request = Request::builder()
                .uri("/witchcraft-ete/status/liveness")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = server
                .management_client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NO_CONTENT);

            let request = Request::builder()
                .uri("/witchcraft-ete/status/liveness")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = server
                .client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::NOT_FOUND);

            server.shutdown().await;
        })
        .await;
}

/// ML-DSA-87, ML-KEM-1024, and AES-256-GCM with SHA-384 make up the CNSA 2.0 suite.
#[tokio::test]
async fn post_quantum_cnsa() {
    post_quantum(MLKEM1024).await;
}

#[tokio::test]
async fn post_quantum_mlkem768_kx() {
    post_quantum(MLKEM768).await;
}

#[tokio::test]
async fn post_quantum_hybrid_kx() {
    post_quantum(X25519MLKEM768).await;
}

async fn post_quantum(kx_group: &'static dyn SupportedKxGroup) {
    Server::builder()
        .post_quantum(kx_group)
        .with(|server| async move {
            let stream = server.tls_stream().await.unwrap();
            let connection = stream.get_ref().1;
            assert_eq!(
                connection.protocol_version(),
                Some(ProtocolVersion::TLSv1_3)
            );
            assert_eq!(
                connection.negotiated_key_exchange_group().unwrap().name(),
                kx_group.name(),
            );
            assert_eq!(
                connection.negotiated_cipher_suite().unwrap().suite(),
                TLS13_AES_256_GCM_SHA384.suite(),
            );

            // The endpoint is guarded by TlsClientAuthenticationService, so this only succeeds if
            // the server validated the client's ML-DSA certificate.
            let request = Request::builder()
                .uri("/witchcraft-ete/api/clientAuth")
                .body(Empty::<Bytes>::new())
                .unwrap();
            let response = server
                .client()
                .await
                .unwrap()
                .send_request(request)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);

            server.shutdown().await;
        })
        .await;
}

/// Sends an unsampled successful request, a sampled successful request, and an unsampled failing request to a server
/// configured with the specified request logging mode, and asserts the `(sampled, status)` pairs of the request logs.
async fn request_logs_for_mode(mode: &'static str, expected: &'static [(bool, u16)]) {
    Server::builder()
        .request_logging_mode(mode)
        .with(|server| async move {
            let mut client = server.client().await.unwrap();
            for (sampled, valid, status) in [
                (false, true, StatusCode::NO_CONTENT),
                (true, true, StatusCode::NO_CONTENT),
                (false, false, StatusCode::BAD_REQUEST),
            ] {
                // omitting the required query parameters causes a 400
                let query = if valid {
                    "?safeQueryId=expected%20safe%20query&unsafeQueryId=expected%20unsafe%20query"
                } else {
                    ""
                };
                let request = Request::builder()
                    .uri(format!(
                        "/witchcraft-ete/api/test/safeParams/expected%20safe%20path/expected%20unsafe%20path{query}"
                    ))
                    .header("Safe-Header", "expected safe header")
                    .header("Unsafe-Header", "expected unsafe header")
                    .header("X-B3-Sampled", if sampled { "1" } else { "0" })
                    .body(Empty::<Bytes>::new())
                    .unwrap();
                let response = client.send_request(request).await.unwrap();
                assert_eq!(response.status(), status);
                response.into_body().collect().await.unwrap();
            }
            drop(client);

            let logs = server.shutdown().await;
            let actual = logs
                .api_requests()
                .map(|l| {
                    let sampled = l.params().get("_sampled") == Some(&Any::new(true).unwrap());
                    (sampled, l.status() as u16)
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "mode: {mode}");
        })
        .await;
}

#[tokio::test]
async fn request_logging_mode_all() {
    request_logs_for_mode("ALL", &[(false, 204), (true, 204), (false, 400)]).await;
}

#[tokio::test]
async fn request_logging_mode_abnormal_or_sampled() {
    request_logs_for_mode("abnormal_or_sampled", &[(true, 204), (false, 400)]).await;
}

#[tokio::test]
async fn request_logging_mode_abnormal() {
    request_logs_for_mode("ABNORMAL", &[(false, 400)]).await;
}

#[tokio::test]
async fn request_logging_mode_none() {
    request_logs_for_mode("NONE", &[]).await;
}
