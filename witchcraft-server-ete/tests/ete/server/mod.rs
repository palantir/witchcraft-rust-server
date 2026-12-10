use bytes::Bytes;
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
use conjure_serde::json;
use http::Response;
use http_body_util::Empty;
use hyper::body::{Body, Incoming};
use hyper::client::conn::{http1, http2};
use hyper::Request;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::error::{self, Error};
use std::future::Future;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use std::{fs, thread};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::{task, time};
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::crypto::{aws_lc_rs, CryptoProvider, SupportedKxGroup};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ClientConfig, KeyLogFile, RootCertStore};
use tokio_rustls::TlsConnector;
use witchcraft_server::logging::api::objects::{AuditLogV3, LogLevel, RequestLogV2, ServiceLogV1};

// this is a bit racy, but should work in practice
fn open_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

fn setup_config(dir: &Path, builder: &Builder, port: u16) {
    let conf = dir.join("var/conf");
    fs::create_dir_all(&conf).unwrap();
    fs::write(
        conf.join("encrypted-config-value.key"),
        include_str!("encrypted-config-value.key"),
    )
    .unwrap();
    fs::write(
        conf.join("install.yml"),
        include_str!("install.yml")
            .replace("<PORT>", &port.to_string())
            .replace(
                "<MANAGEMENT_PORT>",
                &builder
                    .management_port
                    .map_or("null".to_string(), |p| p.to_string()),
            )
            .replace("<HTTP2>", &builder.http2.to_string())
            .replace(
                "<CLIENT_AUTH_TRUSTSTORE>",
                // An empty object uses the default path of var/security/ca.cer.
                if builder.post_quantum.is_some() {
                    "{}"
                } else {
                    "null"
                },
            ),
    )
    .unwrap();
    fs::write(
        conf.join("runtime.yml"),
        include_str!("runtime.yml").replace("<REQUEST_LOGGING_MODE>", builder.request_logging_mode),
    )
    .unwrap();

    let security = dir.join("var/security");
    fs::create_dir_all(&security).unwrap();
    if builder.post_quantum.is_some() {
        fs::write(security.join("cert.cer"), include_str!("pq/server.cer")).unwrap();
        fs::write(security.join("key.pem"), include_str!("pq/server-key.pem")).unwrap();
        fs::write(security.join("ca.cer"), include_str!("pq/ca.cer")).unwrap();
    } else {
        fs::write(security.join("cert.cer"), include_str!("cert.cer")).unwrap();
        fs::write(security.join("key.pem"), include_str!("key.pem")).unwrap();
    }
}

/// Creates a client config which only supports post-quantum algorithms.
///
/// The PKI in `pq/` uses ML-DSA-87 throughout, as required by CNSA 2.0, so the server's certificate chain and handshake
/// signature can only be verified with ML-DSA. The client authenticates with an ML-DSA
/// certificate, and the only key exchange group it offers is `kx_group`.
fn post_quantum_client_config(kx_group: &'static dyn SupportedKxGroup) -> ClientConfig {
    let provider = CryptoProvider {
        kx_groups: vec![kx_group],
        ..aws_lc_rs::default_provider()
    };

    let mut roots = RootCertStore::empty();
    let certs = rustls_pemfile::certs(&mut include_bytes!("pq/ca.cer").as_slice())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    roots.add_parsable_certificates(certs);

    let cert_chain = rustls_pemfile::certs(&mut include_bytes!("pq/client.cer").as_slice())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pemfile::private_key(&mut include_bytes!("pq/client-key.pem").as_slice())
        .unwrap()
        .unwrap();

    ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_client_auth_cert(cert_chain, key)
        .unwrap()
}

pub struct Server {
    dir: PathBuf,
    child: Child,
    stdout_rx: Option<oneshot::Receiver<String>>,
    connector: TlsConnector,
    port: u16,
    management_port: Option<u16>,
    shutdown: bool,
    http2: bool,
}

impl Drop for Server {
    fn drop(&mut self) {
        if thread::panicking() {
            println!("server dir: {}", self.dir.display());
            if !self.shutdown {
                let _ = self.child.kill();
            }
        } else {
            assert!(self.shutdown, "test did not shut down the server");
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

impl Server {
    pub fn builder() -> Builder {
        Builder {
            management_port: None,
            http2: false,
            recommend_node_selection: false,
            post_quantum: None,
            request_logging_mode: "ALL",
        }
    }

    pub async fn with<F, G>(test: F)
    where
        F: Fn(Server) -> G,
        G: Future<Output = ()>,
    {
        Self::builder().with(test).await
    }

    async fn new(builder: &Builder, handler_type: &str) -> Self {
        let dir = TempDir::new().unwrap();
        let port = open_port();

        setup_config(dir.path(), builder, port);

        let mut command = Command::new(env!("CARGO_BIN_EXE_witchcraft-server-ete"));
        command
            .current_dir(dir.path())
            .env("HANDLER_TYPE", handler_type)
            .env(
                "RECOMMEND_NODE_SELECTION",
                builder.recommend_node_selection.to_string(),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }

        let mut child = command.spawn().unwrap();

        let mut stdout = child.stdout.take().unwrap();
        let (tx, stdout_rx) = oneshot::channel();
        thread::spawn(move || {
            let mut buf = String::new();
            stdout.read_to_string(&mut buf).unwrap();
            let _ = tx.send(buf);
        });

        let mut client_config = match builder.post_quantum {
            Some(kx_group) => post_quantum_client_config(kx_group),
            None => {
                let mut roots = RootCertStore::empty();
                let certs = fs::read(dir.path().join("var/security/cert.cer")).unwrap();
                let certs = rustls_pemfile::certs(&mut &*certs)
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                roots.add_parsable_certificates(certs);

                // Both ring and aws-lc-rs are in the dependency graph, so rustls can't pick a
                // default provider.
                ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth()
            }
        };

        if builder.http2 {
            client_config.alpn_protocols = vec![b"h2".to_vec()];
        }

        client_config.key_log = Arc::new(KeyLogFile::new());

        let server = Server {
            dir: dir.keep(),
            child,
            stdout_rx: Some(stdout_rx),
            connector: TlsConnector::from(Arc::new(client_config)),
            port,
            management_port: builder.management_port,
            shutdown: false,
            http2: builder.http2,
        };

        server.wait_for_ready().await;

        server
    }

    async fn wait_for_ready(&self) {
        for _ in 0..50 {
            let client = match self.management_port {
                Some(_) => self.management_client().await,
                None => self.client().await,
            };

            let mut client = match client {
                Ok(client) => client,
                Err(_) => {
                    time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };

            let request = Request::builder()
                .uri("/witchcraft-ete/status/readiness")
                .body(Empty::<Bytes>::new())
                .unwrap();

            match client.send_request(request).await {
                Ok(response) if response.status().is_success() => return,
                _ => time::sleep(Duration::from_millis(100)).await,
            }
        }

        panic!("timed out waiting for the server to report readiness");
    }

    pub async fn client<B>(&self) -> Result<SendRequest<B>, Box<dyn Error + Sync + Send>>
    where
        B: Body + Unpin + 'static + Send,
        B::Data: Send,
        B::Error: Into<Box<dyn error::Error + Sync + Send>>,
    {
        self.client_inner(self.port).await
    }

    pub async fn management_client<B>(&self) -> Result<SendRequest<B>, Box<dyn Error + Sync + Send>>
    where
        B: Body + Unpin + 'static + Send,
        B::Data: Send,
        B::Error: Into<Box<dyn error::Error + Sync + Send>>,
    {
        self.client_inner(self.management_port.unwrap()).await
    }

    /// Opens a TLS connection to the server without starting an HTTP session on it.
    pub async fn tls_stream(&self) -> Result<TlsStream<TcpStream>, Box<dyn Error + Sync + Send>> {
        self.tls_stream_inner(self.port).await
    }

    async fn tls_stream_inner(
        &self,
        port: u16,
    ) -> Result<TlsStream<TcpStream>, Box<dyn Error + Sync + Send>> {
        let stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let stream = self
            .connector
            .connect("localhost".try_into().unwrap(), stream)
            .await?;
        Ok(stream)
    }

    async fn client_inner<B>(
        &self,
        port: u16,
    ) -> Result<SendRequest<B>, Box<dyn Error + Sync + Send>>
    where
        B: Body + Unpin + 'static + Send,
        B::Data: Send,
        B::Error: Into<Box<dyn error::Error + Sync + Send>>,
    {
        let stream = self.tls_stream_inner(port).await?;

        if self.http2 {
            let (client, connection) = http2::Builder::new(TokioExecutor::new())
                .handshake(TokioIo::new(stream))
                .await
                .unwrap();
            task::spawn(async {
                let _ = connection.await;
            });

            Ok(SendRequest::Http2(client))
        } else {
            let (client, connection) = http1::Builder::new()
                .handshake(TokioIo::new(stream))
                .await
                .unwrap();
            task::spawn(async {
                let _ = connection.await;
            });

            Ok(SendRequest::Http1(client))
        }
    }

    pub async fn shutdown(mut self) -> ServerLogs {
        self.start_shutdown();
        self.finish_shutdown().await
    }

    pub fn start_shutdown(&mut self) {
        unsafe {
            #[cfg(unix)]
            libc::kill(self.child.id() as libc::pid_t, libc::SIGINT);
            #[cfg(windows)]
            windows_sys::Win32::System::Console::GenerateConsoleCtrlEvent(
                windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
                self.child.id() as u32,
            );
        }
    }

    pub async fn finish_shutdown(mut self) -> ServerLogs {
        self.shutdown = true;

        let mut logs = ServerLogs {
            service: vec![],
            request: vec![],
            audit: vec![],
        };

        let stdout = self.stdout_rx.take().unwrap().await.unwrap();
        for line in stdout.lines() {
            if line.contains("service.1") {
                logs.service.push(json::server_from_str(line).unwrap());
            } else if line.contains("request.2") {
                logs.request.push(json::server_from_str(line).unwrap());
            } else if line.contains("audit.3") {
                logs.audit.push(json::server_from_str(line).unwrap());
            }
        }

        logs.assert_no_errors();
        logs
    }
}

pub struct Builder {
    management_port: Option<u16>,
    http2: bool,
    recommend_node_selection: bool,
    post_quantum: Option<&'static dyn SupportedKxGroup>,
    request_logging_mode: &'static str,
}

impl Builder {
    pub fn recommend_node_selection(mut self, recommend: bool) -> Self {
        self.recommend_node_selection = recommend;
        self
    }

    pub fn management_port(mut self) -> Self {
        self.management_port = Some(open_port());
        self
    }

    pub fn http2(mut self, http2: bool) -> Self {
        self.http2 = http2;
        self
    }

    /// Configures the server and client to use only post-quantum algorithms.
    ///
    /// The server uses an ML-DSA certificate and trusts ML-DSA client certificates. The client
    /// presents an ML-DSA certificate and only offers `kx_group` for key exchange.
    pub fn post_quantum(mut self, kx_group: &'static dyn SupportedKxGroup) -> Self {
        self.post_quantum = Some(kx_group);
        self
    }

    pub fn request_logging_mode(mut self, mode: &'static str) -> Self {
        self.request_logging_mode = mode;
        self
    }

    pub async fn with<F, G>(self, test: F)
    where
        F: Fn(Server) -> G,
        G: Future<Output = ()>,
    {
        for handler_type in ["blocking", "async"] {
            let server = Server::new(&self, handler_type).await;
            test(server).await;
        }
    }
}

pub struct ServerLogs {
    pub service: Vec<ServiceLogV1>,
    pub request: Vec<RequestLogV2>,
    pub audit: Vec<AuditLogV3>,
}

impl ServerLogs {
    fn assert_no_errors(&self) {
        for line in &self.service {
            match line.level() {
                LogLevel::Trace | LogLevel::Debug | LogLevel::Info => {}
                _ => {
                    // Filter out warnings from the minidump crate that we don't care about
                    if line.origin().is_some_and(|s| s.starts_with("minidump")) {
                        continue;
                    }

                    panic!("service error: {line:#?}")
                }
            }
        }
    }

    /// Returns request logs for API calls, filtering out readiness checks.
    pub fn api_requests(&self) -> impl Iterator<Item = &RequestLogV2> {
        self.request
            .iter()
            .filter(|l| l.path().starts_with("/witchcraft-ete/api/"))
    }

    pub fn only_request(&self) -> &RequestLogV2 {
        let mut real_logs = self.api_requests();
        let log = real_logs.next().expect("should have a request log");
        if real_logs.next().is_some() {
            panic!("expected only one request log");
        }
        log
    }
}

pub enum SendRequest<B> {
    Http1(http1::SendRequest<B>),
    Http2(http2::SendRequest<B>),
}

impl<B> SendRequest<B>
where
    B: Body + 'static,
{
    pub async fn send_request(
        &mut self,
        req: Request<B>,
    ) -> Result<Response<Incoming>, hyper::Error> {
        match self {
            SendRequest::Http1(s) => s.send_request(req).await,
            SendRequest::Http2(s) => s.send_request(req).await,
        }
    }
}
