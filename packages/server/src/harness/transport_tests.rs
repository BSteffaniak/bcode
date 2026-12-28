//! What a native harness plugin reaches through the calls the daemon makes to it.

use super::credentials_only;
use crate::tests::load_test_plugins;
use bcode_plugin_sdk::NestedServiceError;
use bcode_plugin_sdk::background_job::contract::{self, client};
use bcode_plugin_sdk::background_job::host_contract::client as host;
use bcode_plugin_sdk::background_job::{StatusResponse, TerminateResponse};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const PLUGIN: &str = "bcode.asking-harness";
const MANIFEST: &str = "id='bcode.asking-harness'\nname='Asking'\nversion='0.0.1'\n[[services]]\nclass='control'\ninterface_id='background-job/v1'\nname='Jobs'\n[runtime]\ntype='native'\nabi_version=5\nlibrary='unused.dylib'\n";

/// What each call to the host answered.
static ANSWERS: Mutex<Vec<Result<bool, NestedServiceError>>> = Mutex::new(Vec::new());

/// A plugin that calls the host for a service a tool of a session would be answered.
#[derive(Default)]
struct Asking;

impl Plugin for Asking {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn contract::v1::BackgroundJob>();
    }
}

impl contract::v1::BackgroundJob for Asking {
    async fn status(
        &self,
        cx: &Call,
        _request: contract::JobRequest,
    ) -> author::Result<StatusResponse> {
        let port = bcode_plugin_sdk::definition::product_invocation(cx)
            .expect("invocation")
            .host;
        let answer = port.invoke::<host::InputWaitingEndpoint>(&()).await;
        let answer = answer.map(|answer| answer.waiting);
        ANSWERS.lock().unwrap().push(answer);
        Ok(StatusResponse::Unknown)
    }

    fn terminate(
        &self,
        _cx: &Call,
        _request: contract::JobRequest,
    ) -> impl Future<Output = author::Result<TerminateResponse>> + Send {
        std::future::ready(Ok(TerminateResponse { known: false }))
    }
}

#[tokio::test]
async fn a_native_harness_call_reaches_no_host_service() {
    let plugins = load_test_plugins(
        &bcode_plugin::PluginSelection {
            mode: bcode_plugin::PluginSelectionMode::Explicit,
            enabled: BTreeSet::from([PLUGIN.into()]),
            disabled: BTreeSet::new(),
        },
        &[bcode_plugin::StaticBundledPlugin::from_definition(
            MANIFEST,
            || {
                fixture_definition!(
                    Asking,
                    MANIFEST,
                    [(
                        contract::SERVICE_DESCRIPTOR,
                        bcode_plugin_sdk::background_job::bpdl::SERVICE_PACKAGES
                    )]
                )
            },
        )],
    )
    .expect("load the plugin");
    let status = client::StatusRequest {
        request: contract::JobRequest {
            job_id: "job".into(),
            artifact_root: None,
        },
    };
    // With the credentials of an admitted call, and without a declared provider.
    let admitted = credentials_only(Arc::new(|_, _| Box::pin(std::future::ready(Err(())))));
    for authority in [Some(admitted), None] {
        plugins
            .invoke_service_with_authority_scoped(
                PLUGIN,
                contract::INTERFACE_ID_STR,
                contract::OP_STATUS.as_str(),
                bcode_plugin_sdk::endpoint_request_payload::<client::StatusEndpoint>(&status)
                    .expect("request"),
                bcode_plugin::PluginInvocationScope::Global,
                authority,
            )
            .await
            .expect("the plugin answers");
    }
    drop(plugins);
    let answers = std::mem::take(&mut *ANSWERS.lock().unwrap());
    assert_eq!(answers.len(), 2);
    for answer in answers {
        assert!(
            matches!(
                answer,
                Err(NestedServiceError::Host(_) | NestedServiceError::Unsupported)
            ),
            "{answer:?}"
        );
    }
}
