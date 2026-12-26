//! Asking the host which paths a running tool call may read.
//!
//! A call is authorized for what its arguments name. A tool that walks a directory finds more
//! than that, and asks here (`read-admission/v1`) before it returns the content or the name of
//! anything it found. The host answers by the rules that judged the call itself, and never
//! prompts: a path that a rule asks about counts as not readable.

use crate::{ServiceBridge, ServiceBridgeRequest, ServiceBridgeResponse};
use bcode_tool::admission::read_admission;
use bcode_tool::{
    READ_ADMISSION_MAX_PATHS, ToolInvocationServiceRequest, ToolInvocationServiceResolution,
};
use std::io::{Error, ErrorKind};
use std::path::Path;

/// Bytes of paths asked for at once. Quoted for the bridge, they stay below its limit.
const MAX_PATH_BYTES: usize = crate::SERVICE_BRIDGE_MAX_REQUEST_BYTES / 8;

/// Select the absolute `paths` that the tool call `invocation_id` may read, in their order.
///
/// `request_id` tells this question apart from others of the same call.
///
/// # Errors
///
/// * The host does not answer, or does not know this question. The tool then has to read none of
///   the paths.
/// * The call was cancelled ([`ErrorKind::Interrupted`]).
pub fn readable<P: AsRef<Path>>(
    bridge: &ServiceBridge,
    invocation_id: &str,
    request_id: &str,
    paths: &[P],
) -> Result<Vec<bool>, Error> {
    let mut answers = Vec::with_capacity(paths.len());
    let mut paths = paths.iter().peekable();
    while paths.peek().is_some() {
        let mut asked = Vec::new();
        let mut bytes = 0;
        while asked.len() < READ_ADMISSION_MAX_PATHS && bytes < MAX_PATH_BYTES {
            let Some(path) = paths.next() else {
                break;
            };
            let path = path.as_ref().to_string_lossy().into_owned();
            bytes += path.len();
            asked.push(path);
        }
        let request_id = format!("{request_id}-{}", answers.len());
        answers.extend(ask(bridge, invocation_id, request_id, asked)?);
    }
    Ok(answers)
}

fn ask(
    bridge: &ServiceBridge,
    invocation_id: &str,
    request_id: String,
    paths: Vec<String>,
) -> Result<Vec<bool>, Error> {
    let unanswered = |reason: &str| {
        Error::other(format!(
            "the host did not say which files the permission rules let this call read: {reason}"
        ))
    };
    let asked = paths.len();
    let payload = serde_json::to_value(read_admission::client::SelectRequest { paths })
        .map_err(|error| unanswered(&error.to_string()))?;
    let request = ServiceBridgeRequest::InvokeService(ToolInvocationServiceRequest {
        invocation_id: invocation_id.to_owned(),
        request_id,
        route_id: None,
        interface_id: read_admission::INTERFACE_ID_STR.to_owned(),
        operation: read_admission::OP_SELECT.as_str().to_owned(),
        payload,
    });
    let ServiceBridgeResponse::Service(resolution) = bridge
        .request(&request)
        .map_err(|error| unanswered(&error.to_string()))?;
    match resolution {
        ToolInvocationServiceResolution::Responded { payload } => {
            serde_json::from_value::<read_admission::ReadSelection>(payload)
                .ok()
                .map(|selection| selection.readable)
                .filter(|readable| readable.len() == asked)
                .ok_or_else(|| unanswered("its answer is not valid"))
        }
        ToolInvocationServiceResolution::Cancelled => {
            Err(Error::new(ErrorKind::Interrupted, "the call was cancelled"))
        }
        ToolInvocationServiceResolution::Unsupported => {
            Err(unanswered("it does not know `read-admission/v1`"))
        }
        ToolInvocationServiceResolution::Failed { message, .. } => Err(unanswered(&message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ServiceBridgeError, ServiceCancellation};
    use std::sync::{Arc, Mutex};

    /// Lets everything be read but paths that end with `-secret`, and notes the size of requests.
    #[derive(Debug, Default)]
    struct Host {
        asked: Mutex<Vec<usize>>,
        short_answer: bool,
    }

    impl crate::ProductHostBridge for Host {
        fn request(
            &self,
            request: &ServiceBridgeRequest,
        ) -> Result<ServiceBridgeResponse, ServiceBridgeError> {
            let ServiceBridgeRequest::InvokeService(request) = request;
            assert_eq!(request.invocation_id, "call");
            let paths = bcode_tool::read_admission_paths(request).expect("a valid request");
            self.asked.lock().unwrap().push(paths.len());
            let mut readable = paths
                .iter()
                .map(|path| !path.ends_with("-secret"))
                .collect::<Vec<_>>();
            if self.short_answer {
                readable.pop();
            }
            Ok(ServiceBridgeResponse::Service(
                ToolInvocationServiceResolution::Responded {
                    payload: serde_json::json!({ "readable": readable }),
                },
            ))
        }
    }

    fn paths(count: usize) -> Vec<String> {
        let root = if cfg!(windows) { "C:/" } else { "/" };
        (0..count)
            .map(|index| {
                format!(
                    "{root}{index}{}",
                    if index % 2 == 0 { "" } else { "-secret" }
                )
            })
            .collect()
    }

    #[test]
    fn many_paths_are_asked_in_bounded_requests_and_answered_in_order() {
        let host = Arc::new(Host::default());
        let bridge = ServiceBridge::from_owned(host.clone(), ServiceCancellation::default());
        let paths = paths(READ_ADMISSION_MAX_PATHS + 3);
        let answers = readable(&bridge, "call", "one", &paths).unwrap();
        let expected = (0..paths.len()).map(|index| index % 2 == 0);
        assert_eq!(answers, expected.collect::<Vec<_>>());
        assert_eq!(*host.asked.lock().unwrap(), [READ_ADMISSION_MAX_PATHS, 3]);
    }

    #[test]
    fn a_missing_or_incomplete_answer_is_an_error() {
        let paths = paths(2);
        let error = readable(&ServiceBridge::default(), "call", "one", &paths).unwrap_err();
        assert!(error.to_string().contains("permission rules"), "{error}");
        let host = Host {
            short_answer: true,
            ..Host::default()
        };
        let bridge = ServiceBridge::from_owned(Arc::new(host), ServiceCancellation::default());
        assert!(readable(&bridge, "call", "one", &paths).is_err());
    }
}
