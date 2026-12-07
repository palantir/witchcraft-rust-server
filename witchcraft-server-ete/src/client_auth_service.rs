// Copyright 2026 Palantir Technologies, Inc.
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

use conjure_error::Error;
use conjure_http::server::{
    AsyncEndpoint, AsyncResponseBody, AsyncService, BoxAsyncEndpoint, ConjureRuntime, Endpoint,
    EndpointMetadata, PathSegment, ResponseBody, Service,
};
use http::{Extensions, Method, Request, Response};
use std::borrow::Cow;
use std::sync::Arc;

/// A service with a single endpoint which returns an empty response.
///
/// It is meant to be wrapped in a `TlsClientAuthenticationService` so tests can check that a client
/// certificate was received and validated.
pub struct ClientAuthService;

impl<I, O> Service<I, O> for ClientAuthService {
    fn endpoints(&self, _: &Arc<ConjureRuntime>) -> Vec<Box<dyn Endpoint<I, O> + Sync + Send>> {
        vec![Box::new(ClientAuthEndpoint)]
    }
}

impl<I, O> AsyncService<I, O> for ClientAuthService
where
    I: 'static + Send,
{
    fn endpoints(&self, _: &Arc<ConjureRuntime>) -> Vec<BoxAsyncEndpoint<'static, I, O>> {
        vec![BoxAsyncEndpoint::new(ClientAuthEndpoint)]
    }
}

struct ClientAuthEndpoint;

impl EndpointMetadata for ClientAuthEndpoint {
    fn method(&self) -> Method {
        Method::GET
    }

    fn path(&self) -> &[PathSegment] {
        &[PathSegment::Literal(Cow::Borrowed("clientAuth"))]
    }

    fn template(&self) -> &str {
        "/clientAuth"
    }

    fn service_name(&self) -> &str {
        "ClientAuthService"
    }

    fn name(&self) -> &str {
        "clientAuth"
    }

    fn deprecated(&self) -> Option<&str> {
        None
    }
}

impl<I, O> Endpoint<I, O> for ClientAuthEndpoint {
    fn handle(
        &self,
        _: Request<I>,
        _: &mut Extensions,
    ) -> Result<Response<ResponseBody<O>>, Error> {
        Ok(Response::new(ResponseBody::Empty))
    }
}

impl<I, O> AsyncEndpoint<I, O> for ClientAuthEndpoint
where
    I: 'static + Send,
{
    async fn handle(
        &self,
        _: Request<I>,
        _: &mut Extensions,
    ) -> Result<Response<AsyncResponseBody<O>>, Error> {
        Ok(Response::new(AsyncResponseBody::Empty))
    }
}
