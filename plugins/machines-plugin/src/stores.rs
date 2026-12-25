//! The enabled services that keep files for machines.
use crate::providers::call;
use bcode_client::BcodeClient;
use bcode_machine_models::store::{
    self, FileLinksRequest, FileReadRequest, FileStoreInfo, FileWriteRequest, FilesDeleteRequest,
    client as api,
};
use bmux_plugin_sdk::TypedServiceEndpoint;

/// One store plugin.
pub struct Store<'a> {
    client: &'a BcodeClient,
    plugin_id: String,
    info: FileStoreInfo,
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
        call::<E>(self.client, &self.plugin_id, request)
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
    let services = client
        .plugin_services()
        .await
        .map_err(|error| error.to_string())?;
    let mut stores = Vec::new();
    for service in services {
        if service.interface_id != store::INTERFACE_ID_STR {
            continue;
        }
        let info = call::<api::DescribeEndpoint>(client, &service.plugin_id, &())
            .await
            .map_err(|error| format!("{}: {}", service.plugin_id, error.message))?;
        stores.push(Store {
            client,
            plugin_id: service.plugin_id,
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
mod tests {
    use super::*;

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
