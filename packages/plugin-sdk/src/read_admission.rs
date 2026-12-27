//! Asking the host which paths a running tool call may read.
//!
//! A call is authorized for what its arguments name. A tool that walks a directory finds more
//! than that, and asks here (`read-admission/v1`) before it returns the content or the name of
//! anything it found. The host answers by the rules that judged the call itself, and never
//! prompts: a path that a rule asks about counts as not readable.

use crate::{InvocationHostPort, NestedCall, NestedServiceError, ServiceOutcome};
use bcode_tool::admission::read_admission::ReadSelection;
use bcode_tool::admission::read_admission::client::{SelectEndpoint, SelectRequest};
use std::io::{Error, ErrorKind};
use std::path::Path;

/// The most paths a host answers for in one request.
pub const MAX_PATHS: usize = 4_096;

/// Bytes of paths asked for at once. Encoded, they stay below the limit of a nested call.
const MAX_PATH_BYTES: usize = crate::SERVICE_BRIDGE_MAX_REQUEST_BYTES / 8;

/// Select the absolute `paths` that the running tool call may read, in their order.
///
/// # Errors
///
/// * The host does not answer, or does not know this question. The tool then has to read none of
///   the paths.
/// * The call was cancelled ([`ErrorKind::Interrupted`]).
pub async fn readable<P: AsRef<Path> + Sync>(
    host: &InvocationHostPort,
    paths: &[P],
) -> Result<Vec<bool>, Error> {
    let mut answers = Vec::with_capacity(paths.len());
    let mut paths = paths.iter().peekable();
    while paths.peek().is_some() {
        let mut asked = Vec::new();
        let mut bytes = 0;
        while asked.len() < MAX_PATHS && bytes < MAX_PATH_BYTES {
            let Some(path) = paths.next() else {
                break;
            };
            let path = path.as_ref().to_string_lossy().into_owned();
            bytes += path.len();
            asked.push(path);
        }
        answers.extend(ask(host, asked).await?);
    }
    Ok(answers)
}

async fn ask(host: &InvocationHostPort, paths: Vec<String>) -> Result<Vec<bool>, Error> {
    let unanswered = |reason: &str| {
        Error::other(format!(
            "the host did not say which files the permission rules let this call read: {reason}"
        ))
    };
    let asked = paths.len();
    match host
        .invoke::<SelectEndpoint>(&SelectRequest { paths })
        .await
    {
        Ok(selection) if selection.readable.len() == asked => Ok(selection.readable),
        Ok(_) => Err(unanswered("its answer is not valid")),
        Err(NestedServiceError::Cancelled) => {
            Err(Error::new(ErrorKind::Interrupted, "the call was cancelled"))
        }
        Err(NestedServiceError::Unsupported) => {
            Err(unanswered("it does not know `read-admission/v1`"))
        }
        Err(NestedServiceError::Failed { message, .. } | NestedServiceError::Host(message)) => {
            Err(unanswered(&message))
        }
    }
}

/// For a host: the paths `call` asks for, or the answer that refuses it when it is not one that
/// a host answers: another operation, too many paths, or a path that is not absolute.
///
/// # Errors
///
/// The refusal.
pub fn requested(call: &NestedCall) -> Result<Vec<String>, ServiceOutcome> {
    call.read::<SelectEndpoint>()
        .map(|SelectRequest { paths }| paths)
        .filter(|paths| {
            paths.len() <= MAX_PATHS && paths.iter().all(|path| Path::new(path).is_absolute())
        })
        .ok_or_else(|| {
            ServiceOutcome::failed(
                "invalid_request",
                "read admission takes a bounded list of absolute paths",
            )
        })
}

/// For a host: the answer to a request for `asked` paths. One that does not cover each of them
/// is a failure.
#[must_use]
pub fn answer(asked: usize, readable: Option<Vec<bool>>) -> ServiceOutcome {
    readable
        .filter(|readable| readable.len() == asked)
        .map_or_else(
            || {
                ServiceOutcome::failed(
                    "read_admission_unavailable",
                    "the permission policy did not say which paths may be read",
                )
            },
            |readable| ServiceOutcome::answer::<SelectEndpoint>(&ReadSelection { readable }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServiceCancellation;
    use crate::definition::invocation_services::{HostAnswer, InvocationHost};
    use std::sync::{Arc, Mutex};

    /// Lets everything be read but paths that end with `-secret`, and notes the size of requests.
    #[derive(Default)]
    struct Host {
        asked: Mutex<Vec<usize>>,
        short_answer: bool,
    }

    impl InvocationHost for Host {
        fn call_service(&self, call: NestedCall) -> HostAnswer<ServiceOutcome> {
            let paths = requested(&call).expect("a valid request");
            self.asked.lock().unwrap().push(paths.len());
            let mut readable = paths
                .iter()
                .map(|path| !path.ends_with("-secret"))
                .collect::<Vec<_>>();
            if self.short_answer {
                readable.pop();
            }
            let answer = ServiceOutcome::answer::<SelectEndpoint>(&ReadSelection { readable });
            Box::pin(std::future::ready(answer))
        }
    }

    fn port(host: Arc<Host>) -> InvocationHostPort {
        InvocationHostPort::serving(host, ServiceCancellation::default())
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

    #[tokio::test]
    async fn many_paths_are_asked_in_bounded_requests_and_answered_in_order() {
        let host = Arc::new(Host::default());
        let paths = paths(MAX_PATHS + 3);
        let answers = readable(&port(host.clone()), &paths).await.unwrap();
        let expected = (0..paths.len()).map(|index| index % 2 == 0);
        assert_eq!(answers, expected.collect::<Vec<_>>());
        assert_eq!(*host.asked.lock().unwrap(), [MAX_PATHS, 3]);
    }

    #[tokio::test]
    async fn a_missing_or_incomplete_answer_is_an_error() {
        let paths = paths(2);
        let error = readable(&InvocationHostPort::default(), &paths)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("permission rules"), "{error}");
        let host = Host {
            short_answer: true,
            ..Host::default()
        };
        assert!(readable(&port(Arc::new(host)), &paths).await.is_err());
        assert!(matches!(
            answer(2, Some(vec![true])),
            ServiceOutcome::Failed { code, .. } if code == "read_admission_unavailable"
        ));
    }
}
