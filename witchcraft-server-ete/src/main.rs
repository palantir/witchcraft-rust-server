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
#![recursion_limit = "256"]
use crate::audit_service::AuditService;
use crate::client_auth_service::ClientAuthService;
use crate::conjure::endpoints::{AsyncTestServiceEndpoints, TestServiceEndpoints};
use conjure_error::Error;
use refreshable::Refreshable;
use std::collections::HashSet;
use std::env;
use std::sync::Arc;
use witchcraft_server::config::install::InstallConfig;
use witchcraft_server::config::runtime::RuntimeConfig;
use witchcraft_server::tls::TlsClientAuthenticationService;
use witchcraft_server::{NodeSelectionStrategy, Witchcraft};

mod async_handler;
mod audit_service;
mod client_auth_service;
mod handler;

#[allow(dead_code, warnings)]
mod conjure {
    include!(concat!(env!("OUT_DIR"), "/conjure/mod.rs"));
}

#[witchcraft_server::main(
    recommended_node_selection_strategies = recommended_node_selection_strategies()
)]
fn main(
    _: InstallConfig,
    _: Refreshable<RuntimeConfig, Error>,
    wc: &mut Witchcraft,
) -> Result<(), Error> {
    let trusted_client_names = Arc::new(Refreshable::new(HashSet::from(["client".to_string()])).0);
    let client_auth_service =
        TlsClientAuthenticationService::new(ClientAuthService, trusted_client_names);

    match &*env::var("HANDLER_TYPE").unwrap() {
        "async" => {
            wc.api(AsyncTestServiceEndpoints::new(async_handler::TestResource));
            wc.api(AuditService);
            wc.api(client_auth_service);
        }
        "blocking" => {
            wc.blocking_api(TestServiceEndpoints::new(handler::TestResource));
            wc.blocking_api(AuditService);
            wc.blocking_api(client_auth_service);
        }
        ty => panic!("invalid handler type {ty}"),
    }

    Ok(())
}

fn recommended_node_selection_strategies() -> Vec<NodeSelectionStrategy> {
    if env::var("RECOMMEND_NODE_SELECTION").as_deref() == Ok("true") {
        vec![
            NodeSelectionStrategy::Balanced,
            NodeSelectionStrategy::PinUntilError,
            NodeSelectionStrategy::PinUntilErrorWithoutReshuffle,
        ]
    } else {
        vec![]
    }
}
