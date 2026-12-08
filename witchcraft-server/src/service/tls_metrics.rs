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
use crate::service::hyper::NewConnection;
use crate::service::{Layer, Service};
use std::sync::Arc;
use tokio_rustls::server::TlsStream;
use witchcraft_metrics::{MetricId, MetricRegistry};

/// A layer which records metrics about TLS handshakes.
pub struct TlsMetricsLayer {
    metrics: Arc<MetricRegistry>,
}

impl TlsMetricsLayer {
    pub fn new(metrics: &Arc<MetricRegistry>) -> Self {
        TlsMetricsLayer {
            metrics: metrics.clone(),
        }
    }
}

impl<S> Layer<S> for TlsMetricsLayer {
    type Service = TlsMetricsService<S>;

    fn layer(self, inner: S) -> Self::Service {
        TlsMetricsService {
            inner,
            metrics: self.metrics,
        }
    }
}

pub struct TlsMetricsService<S> {
    inner: S,
    metrics: Arc<MetricRegistry>,
}

impl<S, R, L> Service<NewConnection<TlsStream<R>, L>> for TlsMetricsService<S>
where
    S: Service<NewConnection<TlsStream<R>, L>> + Sync,
    R: Send,
    L: Send,
{
    type Response = S::Response;

    async fn call(&self, req: NewConnection<TlsStream<R>, L>) -> Self::Response {
        let connection = req.stream.get_ref().1;

        let protocol = connection.protocol_version().expect("session is active");

        let cipher = connection
            .negotiated_cipher_suite()
            .expect("session is active");

        // Resumed TLS 1.2 sessions don't perform a key exchange.
        let key_exchange = connection
            .negotiated_key_exchange_group()
            .map_or("none", |g| g.name().as_str().unwrap_or("unknown"));

        self.metrics
            .meter(
                MetricId::new("tls.handshake")
                    .with_tag("context", "server")
                    .with_tag("protocol", protocol.as_str().unwrap_or("unknown"))
                    .with_tag("cipher", cipher.suite().as_str().unwrap_or("unknown"))
                    .with_tag("keyExchange", key_exchange),
            )
            .mark(1);

        self.inner.call(req).await
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::service::ServiceBuilder;
    use std::path::{Path, PathBuf};
    use tokio::io;
    use tokio_rustls::rustls::crypto::aws_lc_rs::kx_group::{MLKEM1024, X25519, X25519MLKEM768};
    use tokio_rustls::rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    struct NoopService;

    impl<R> Service<R> for NoopService
    where
        R: Send,
    {
        type Response = ();

        async fn call(&self, _: R) {}
    }

    fn pq_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../witchcraft-server-ete/tests/ete/server/pq")
    }

    fn certs(name: &str) -> Vec<CertificateDer<'static>> {
        CertificateDer::pem_file_iter(pq_dir().join(name))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn provider(kx_group: &'static dyn SupportedKxGroup) -> Arc<CryptoProvider> {
        Arc::new(CryptoProvider {
            kx_groups: vec![kx_group],
            ..aws_lc_rs::default_provider()
        })
    }

    async fn handshake_metric(kx_group: &'static dyn SupportedKxGroup) {
        let server_config = ServerConfig::builder_with_provider(provider(kx_group))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                certs("server.cer"),
                PrivateKeyDer::from_pem_file(pq_dir().join("server-key.pem")).unwrap(),
            )
            .unwrap();

        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(certs("ca.cer"));
        let client_config = ClientConfig::builder_with_provider(provider(kx_group))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let (client, server) = io::duplex(64 * 1024);
        let (client, server) = tokio::join!(
            TlsConnector::from(Arc::new(client_config))
                .connect(ServerName::try_from("localhost").unwrap(), client),
            TlsAcceptor::from(Arc::new(server_config)).accept(server),
        );
        let _client = client.unwrap();

        let metrics = Arc::new(MetricRegistry::new());
        TlsMetricsLayer::new(&metrics)
            .layer(NoopService)
            .call(NewConnection {
                stream: server.unwrap(),
                service_builder: ServiceBuilder::new(),
            })
            .await;

        let handshakes = metrics.meter(
            MetricId::new("tls.handshake")
                .with_tag("context", "server")
                .with_tag("protocol", "TLSv1_3")
                .with_tag("cipher", "TLS13_AES_256_GCM_SHA384")
                .with_tag("keyExchange", kx_group.name().as_str().unwrap()),
        );
        assert_eq!(handshakes.count(), 1);
    }

    #[tokio::test]
    async fn key_exchange_tag() {
        for kx_group in [X25519MLKEM768, MLKEM1024, X25519] {
            handshake_metric(kx_group).await;
        }
    }
}
