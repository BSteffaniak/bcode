//! Per-spawn admission for literal media argv, separate from recap tool permission.
use bcode_plugin_sdk::InvocationHostPort;
use bcode_recap::process::{Admission, ProcessAdmission, ProcessError, ProcessRequest};
use bcode_tool::admission::{process_admission, web_admission};
use std::path::{Path, PathBuf};

pub struct HostProcessAdmission {
    pub host: InvocationHostPort,
    pub root: PathBuf,
}

impl std::fmt::Debug for HostProcessAdmission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HostProcessAdmission")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl ProcessAdmission for HostProcessAdmission {
    fn authorize_web<'a>(&'a self, url: &'a str) -> Admission<'a> {
        Box::pin(async move {
            let request = web_admission::client::AuthorizeRequest { url: url.into() };
            self.host
                .invoke::<web_admission::client::AuthorizeEndpoint>(&request)
                .await
                .map_err(|_| ProcessError::AdmissionDenied)
        })
    }

    fn authorize<'a>(&'a self, request: &'a ProcessRequest) -> Admission<'a> {
        Box::pin(async move {
            let request = process_admission::client::AuthorizeRequest {
                operation: self.operation(request)?,
            };
            self.host
                .invoke::<process_admission::client::AuthorizeEndpoint>(&request)
                .await
                .map_err(|_| ProcessError::AdmissionDenied)
        })
    }
}

impl HostProcessAdmission {
    /// The literal facts of `request`, when it stays within what a recap runs and touches.
    fn operation(
        &self,
        request: &ProcessRequest,
    ) -> Result<process_admission::ProcessOperation, ProcessError> {
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or(ProcessError::AdmissionDenied)
        };
        let executable = text(&request.program)?;
        if !matches!(executable.as_str(), "ffprobe" | "ffmpeg" | "yt-dlp") {
            return Err(ProcessError::AdmissionDenied);
        }
        let arguments: Vec<String> = request
            .args
            .iter()
            .map(|arg| {
                arg.to_str()
                    .map(str::to_owned)
                    .ok_or(ProcessError::AdmissionDenied)
            })
            .collect::<Result<_, _>>()?;
        let mut reads = Vec::new();
        let mut urls = Vec::new();
        for argument in &arguments {
            if argument.starts_with("https://") {
                urls.push(
                    bcode_recap::source::youtube_url(argument)
                        .map_err(|_| ProcessError::AdmissionDenied)?,
                );
            } else if Path::new(argument).is_absolute() {
                let path = Path::new(argument);
                if !path.starts_with(&self.root)
                    || path
                        .components()
                        .any(|component| matches!(component, std::path::Component::ParentDir))
                {
                    return Err(ProcessError::AdmissionDenied);
                }
                if path.exists() {
                    reads.push(argument.clone());
                }
            }
        }
        let mut writes = Vec::new();
        if let Some((directory, _)) = &request.file_budget {
            let directory = directory
                .canonicalize()
                .map_err(|_| ProcessError::AdmissionDenied)?;
            if !directory.starts_with(self.root.join(".recap")) {
                return Err(ProcessError::AdmissionDenied);
            }
            writes.push(text(&directory)?);
        }
        Ok(process_admission::ProcessOperation {
            executable,
            arguments,
            working_directory: request.cwd.as_deref().map(text).transpose()?,
            read_paths: reads,
            write_paths: writes,
            network_urls: urls,
        })
    }
}
