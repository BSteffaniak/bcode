//! The enabled services that keep files for machines.
use crate::providers::{Host, call};
use bcode_client::BcodeClient;
use bcode_machine_models::store::{
    self, FileLinksRequest, FileReadRequest, FileStoreInfo, FileWriteRequest, FilesDeleteRequest,
    client as api,
};
use bcode_machine_models::store_bpdl::file_store_cas::{
    self as cas, ConditionalWrite, client as conditional,
};
use bmux_plugin_sdk::TypedServiceEndpoint;

/// One store plugin.
pub struct Store<'a> {
    host: &'a dyn Host,
    plugin_id: String,
    info: FileStoreInfo,
    conditional: bool,
}

impl Store<'_> {
    pub async fn read(&self, name: &str) -> Result<Option<String>, String> {
        let request = FileReadRequest {
            name: name.to_owned(),
        };
        self.call::<api::ReadEndpoint>(&api::ReadRequest { request })
            .await
            .map(|file| file.content)
    }

    fn require_conditional(&self) -> Result<(), String> {
        if self.conditional {
            Ok(())
        } else {
            Err(format!(
                "{} does not support conditional writes; upgrade the store plugin to support {}",
                self.info.display_name,
                cas::INTERFACE_ID_STR
            ))
        }
    }

    /// Read one snapshot (body, opaque version). Legacy stores cannot supply versions.
    pub async fn read_versioned(&self, name: &str) -> Result<Option<(String, String)>, String> {
        self.require_conditional()?;
        let request = FileReadRequest {
            name: name.to_owned(),
        };
        let reply = self
            .call::<conditional::ReadVersionedEndpoint>(&conditional::ReadVersionedRequest {
                request,
            })
            .await?;
        Ok(reply.file.map(|file| (file.content, file.version)))
    }

    /// Create only when absent, or replace only the expected version. False means conflict.
    /// Fail rather than emulate the operation on a legacy store.
    pub async fn compare_write(
        &self,
        name: &str,
        expected: Option<&str>,
        content: String,
    ) -> Result<bool, String> {
        self.require_conditional()?;
        let request = ConditionalWrite {
            name: name.to_owned(),
            expected: expected.map(str::to_owned),
            content,
        };
        self.call::<conditional::CompareWriteEndpoint>(&conditional::CompareWriteRequest {
            request,
        })
        .await
        .map(|result| result.written)
    }

    pub async fn write(&self, name: &str, content: String) -> Result<(), String> {
        let request = FileWriteRequest {
            name: name.to_owned(),
            content,
        };
        self.call::<api::WriteEndpoint>(&api::WriteRequest { request })
            .await
            .map(drop)
    }

    /// One link for each name, to `upload` or else to load it.
    pub async fn links(
        &self,
        names: Vec<String>,
        upload: bool,
        lifetime_seconds: u64,
    ) -> Result<Vec<String>, String> {
        let wanted = names.len();
        let request = FileLinksRequest {
            names,
            upload,
            lifetime_seconds,
        };
        let links = self
            .call::<api::LinksEndpoint>(&api::LinksRequest { request })
            .await?
            .links;
        // They become lines, and then part of curl's settings.
        let plain = |link: &String| {
            link.bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b'"' && byte != b'\\')
        };
        if links.len() != wanted || !links.iter().all(plain) {
            return Err(format!("{}: unexpected links", self.info.display_name));
        }
        Ok(links)
    }

    pub async fn delete(&self, names: Vec<String>) -> Result<(), String> {
        let request = FilesDeleteRequest { names };
        self.call::<api::DeleteEndpoint>(&api::DeleteRequest { request })
            .await
            .map(drop)
    }

    async fn call<E: TypedServiceEndpoint>(
        &self,
        request: &E::Request,
    ) -> Result<E::Response, String> {
        call::<E>(self.host, &self.plugin_id, request)
            .await
            .map_err(|error| format!("{}: {}", self.info.display_name, error.message))
    }
}

/// The store for prepared machines: the named one, or the only one that is ready. Without any,
/// machines are prepared for copying only.
pub async fn choose<'a>(
    client: &'a BcodeClient,
    named: Option<&str>,
) -> Result<Option<Store<'a>>, String> {
    if named == Some("none") {
        return Ok(None);
    }
    #[cfg(test)]
    if let Some(files) = tests::FILES.get() {
        return Ok(Some(files.store()));
    }
    let services = client
        .plugin_services()
        .await
        .map_err(|error| error.to_string())?;
    let mut stores = Vec::new();
    for service in &services {
        if service.interface_id != store::INTERFACE_ID_STR {
            continue;
        }
        let info = call::<api::DescribeEndpoint>(client, &service.plugin_id, &())
            .await
            .map_err(|error| format!("{}: {}", service.plugin_id, error.message))?;
        stores.push(Store {
            host: client,
            conditional: services.iter().any(|other| {
                other.plugin_id == service.plugin_id && other.interface_id == cas::INTERFACE_ID_STR
            }),
            plugin_id: service.plugin_id.clone(),
            info,
        });
    }
    let infos: Vec<_> = stores.iter().map(|store| &store.info).collect();
    let index = choose_index(&infos, named)?;
    Ok(index.map(|index| stores.swap_remove(index)))
}

fn choose_index(stores: &[&FileStoreInfo], named: Option<&str>) -> Result<Option<usize>, String> {
    let ids = |stores: &[&FileStoreInfo]| -> String {
        let ids: Vec<_> = stores.iter().map(|info| &*info.store_id).collect();
        ids.join(", ")
    };
    if let Some(named) = named {
        let index = stores
            .iter()
            .position(|info| info.store_id == named)
            .ok_or_else(|| {
                format!(
                    "no store for prepared machines is called {named} (available: {})",
                    ids(stores)
                )
            })?;
        return stores[index]
            .problem
            .as_ref()
            .map_or(Ok(Some(index)), |problem| {
                Err(format!(
                    "{} is not ready: {problem}",
                    stores[index].display_name
                ))
            });
    }
    let ready: Vec<_> = (0..stores.len())
        .filter(|index| stores[*index].problem.is_none())
        .collect();
    match ready[..] {
        [] => Ok(None),
        [index] => Ok(Some(index)),
        _ => Err(format!(
            "set `store` in the machine settings to one of: {}",
            ids(stores)
        )),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use bcode_machine_models::store::{FileContent, FileLinks, FilesChanged};
    use bcode_plugin_sdk::{ServiceRequest, ServiceResponse};
    use bmux_plugin_sdk::{decode_service_message, encode_service_message, service_contract};
    use cas::{VersionedFile, VersionedRead, WriteResult};
    use futures_util::future::BoxFuture;
    use sha2::{Digest as _, Sha256};
    use std::{cell::Cell, io::Write as _, path::PathBuf, sync::Mutex};

    thread_local! {
        /// The store of this test, which runs on a thread of its own.
        pub static FILES: Cell<Option<&'static Files>> = const { Cell::new(None) };
    }

    /// A store that is a directory, whose links are files.
    pub struct Files(pub PathBuf);

    impl Files {
        /// Have the only store of this test in a directory.
        pub fn use_directory(directory: PathBuf) {
            FILES.set(Some(Box::leak(Box::new(Self(directory)))));
        }

        pub fn store(&self) -> Store<'_> {
            Store {
                host: self,
                conditional: true,
                plugin_id: "files".to_owned(),
                info: FileStoreInfo {
                    store_id: "files".to_owned(),
                    display_name: "Files".to_owned(),
                    problem: None,
                },
            }
        }

        fn answer(&self, operation: &str, body: &[u8]) -> Vec<u8> {
            // Serialize all test clients, even distinct Files handles to the same directory.
            static LOCK: Mutex<()> = Mutex::new(());
            let _guard = LOCK.lock().expect("store");
            let path = |name: &str| self.0.join(name);
            let snapshot = |name: &str| match std::fs::read_to_string(path(name)) {
                Ok(content) => Some(VersionedFile {
                    version: STANDARD.encode(Sha256::digest(content.as_bytes())),
                    content,
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("read {name}: {error}"),
            };
            let write = |name: &str, content: &str| {
                let target = path(name);
                let parent = target.parent().expect("directory");
                std::fs::create_dir_all(parent).expect("directory");
                let mut temp = tempfile::NamedTempFile::new_in(parent).expect("temp");
                temp.write_all(content.as_bytes()).expect("write");
                temp.persist(target).expect("publish");
            };
            let answer = match operation {
                "read-versioned" => {
                    let wanted: conditional::ReadVersionedRequest =
                        decode_service_message(body).expect("read-versioned");
                    encode_service_message(&VersionedRead {
                        file: snapshot(&wanted.request.name),
                    })
                }
                "compare-write" => {
                    let wanted: conditional::CompareWriteRequest =
                        decode_service_message(body).expect("compare-write");
                    let request = wanted.request;
                    let written =
                        snapshot(&request.name).map(|file| file.version) == request.expected;
                    if written {
                        write(&request.name, &request.content);
                    }
                    encode_service_message(&WriteResult { written })
                }
                "write" => {
                    let wanted: api::WriteRequest = decode_service_message(body).expect("write");
                    write(&wanted.request.name, &wanted.request.content);
                    encode_service_message(&FilesChanged { count: 1 })
                }
                "read" => {
                    let wanted: api::ReadRequest = decode_service_message(body).expect("read");
                    let content = std::fs::read_to_string(path(&wanted.request.name)).ok();
                    encode_service_message(&FileContent { content })
                }
                "links" => {
                    let wanted: api::LinksRequest = decode_service_message(body).expect("links");
                    let links = wanted.request.names.iter().map(|name| {
                        let target = path(name);
                        if wanted.request.upload
                            && let Some(parent) = target.parent()
                        {
                            std::fs::create_dir_all(parent).expect("directory");
                        }
                        format!("file://{}", target.display())
                    });
                    encode_service_message(&FileLinks {
                        links: links.collect(),
                    })
                }
                "delete" => {
                    let wanted: api::DeleteRequest = decode_service_message(body).expect("delete");
                    for name in &wanted.request.names {
                        let _ = std::fs::remove_file(path(name));
                    }
                    encode_service_message(&FilesChanged { count: 1 })
                }
                other => panic!("{other} was not expected"),
            };
            answer.expect("answer")
        }
    }

    impl Host for Files {
        fn invoke(&self, _: String, request: ServiceRequest) -> BoxFuture<'_, ServiceResponse> {
            let interface = request.interface_id.as_str();
            let identity = match interface {
                cas::INTERFACE_ID_STR => cas::SERVICE_CONTRACT,
                store::INTERFACE_ID_STR => store::SERVICE_CONTRACT,
                other => panic!("unexpected interface {other}"),
            };
            let body = service_contract::decode_for(interface, identity, &request.payload);
            let answer = self.answer(&request.operation, body.expect("request"));
            let payload = service_contract::encode_response(&answer);
            Box::pin(async {
                ServiceResponse {
                    payload,
                    error: None,
                }
            })
        }
    }

    #[tokio::test]
    async fn writes_require_the_current_snapshot_or_an_absent_file() {
        let dir = tempfile::tempdir().expect("store");
        let files = Files(dir.path().to_owned());
        let store = files.store();
        let key = "layers/index";
        assert_eq!(store.read_versioned(key).await, Ok(None));
        assert_eq!(
            store
                .compare_write(key, Some("missing"), "bad".into())
                .await,
            Ok(false)
        );
        assert_eq!(store.compare_write(key, None, "a".into()).await, Ok(true));
        let (body, tag) = store
            .read_versioned(key)
            .await
            .expect("read")
            .expect("file");
        assert_eq!(body, "a");
        assert_eq!(
            store.compare_write(key, None, "bad".into()).await,
            Ok(false)
        );
        assert_eq!(
            store.compare_write(key, Some(&tag), "b".into()).await,
            Ok(true)
        );
        assert_eq!(
            store.compare_write(key, Some(&tag), "bad".into()).await,
            Ok(false)
        );
        assert_eq!(store.read(key).await, Ok(Some("b".into())));
    }

    #[tokio::test]
    async fn legacy_files_remain_usable_without_emulating_conditional_writes() {
        let dir = tempfile::tempdir().expect("store");
        let files = Files(dir.path().to_owned());
        let mut legacy = files.store();
        legacy.conditional = false;
        legacy
            .write("index", "original".into())
            .await
            .expect("write");
        assert!(legacy.read_versioned("index").await.is_err());
        assert!(
            legacy
                .compare_write("index", None, "bad".into())
                .await
                .is_err()
        );
        assert_eq!(legacy.read("index").await, Ok(Some("original".into())));
    }

    #[test]
    fn a_store_is_used_when_ready_and_never_guessed() {
        let info = |id: &str, problem: Option<&str>| FileStoreInfo {
            store_id: id.into(),
            display_name: id.to_uppercase(),
            problem: problem.map(str::to_owned),
        };
        let (one, two, out) = (
            info("one", None),
            info("two", None),
            info("out", Some("sign in")),
        );
        assert_eq!(choose_index(&[], None), Ok(None));
        assert_eq!(choose_index(&[&out], None), Ok(None));
        assert_eq!(choose_index(&[&out, &one], None), Ok(Some(1)));
        assert_eq!(choose_index(&[&one, &two], Some("two")), Ok(Some(1)));
        assert!(choose_index(&[&one, &two], None).is_err());
        assert!(choose_index(&[&one], Some("missing")).is_err());
        assert_eq!(
            choose_index(&[&out], Some("out")),
            Err("OUT is not ready: sign in".to_owned())
        );
    }
}
