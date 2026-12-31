#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]
//! Files for machines in a bucket of any S3-compatible service, such as Cloudflare R2.

mod cli;
mod s3;

use bcode_machine_models::store::{
    self, FileContent, FileLinks, FileLinksRequest, FileReadRequest, FileStoreInfo,
    FileWriteRequest, FilesChanged, FilesDeleteRequest,
};
use bcode_machine_models::store_bpdl::file_store_cas::{
    self as cas, ConditionalWrite, VersionedFile, VersionedRead, WriteResult,
};
use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use s3::Bucket;
use std::future::{Future, ready};

/// The store in the user's bucket.
///
/// Links expire after a week at most, even when a longer life is asked for. No part of a file's
/// name between slashes may be empty or start with `.`.
#[derive(Default)]
pub struct S3StorePlugin;

impl Plugin for S3StorePlugin {
    fn declare(d: &mut Declarations<Self>) {
        d.provide::<dyn store::v1::FileStore>()
            .provide::<dyn cas::v1::FileStoreCas>();
    }
}

impl store::v1::FileStore for S3StorePlugin {
    fn describe(&self, _cx: &Call) -> impl Future<Output = author::Result<FileStoreInfo>> + Send {
        let problem = match s3::saved() {
            Ok(Some(_)) => None,
            Ok(None) => Some("run `bcode s3-store login` first".to_owned()),
            Err(error) => Some(error),
        };
        ready(Ok(FileStoreInfo {
            store_id: "s3".to_owned(),
            display_name: "S3 storage".to_owned(),
            problem,
        }))
    }

    fn read(
        &self,
        _cx: &Call,
        request: FileReadRequest,
    ) -> impl Future<Output = author::Result<FileContent>> + Send {
        ready(answer(|bucket| {
            bucket
                .read(&request.name)
                .map(|content| FileContent { content })
        }))
    }

    fn write(
        &self,
        _cx: &Call,
        request: FileWriteRequest,
    ) -> impl Future<Output = author::Result<FilesChanged>> + Send {
        ready(answer(|bucket| {
            bucket
                .write(&request.name, &request.content)
                .map(|()| FilesChanged { count: 1 })
        }))
    }

    fn links(
        &self,
        _cx: &Call,
        request: FileLinksRequest,
    ) -> impl Future<Output = author::Result<FileLinks>> + Send {
        let method = if request.upload { "PUT" } else { "GET" };
        ready(answer(|bucket| {
            request
                .names
                .iter()
                .map(|name| bucket.link(method, name, request.lifetime_seconds))
                .collect::<Result<_, _>>()
                .map(|links| FileLinks { links })
        }))
    }

    fn delete(
        &self,
        _cx: &Call,
        request: FilesDeleteRequest,
    ) -> impl Future<Output = author::Result<FilesChanged>> + Send {
        ready(answer(|bucket| {
            bucket.delete(&request.names).map(|()| FilesChanged {
                count: request.names.len() as u64,
            })
        }))
    }
}

impl cas::v1::FileStoreCas for S3StorePlugin {
    fn read_versioned(
        &self,
        _cx: &Call,
        request: FileReadRequest,
    ) -> impl Future<Output = author::Result<VersionedRead>> + Send {
        ready(answer(|bucket| {
            let file = bucket
                .read_versioned(&request.name)?
                .map(|(content, version)| VersionedFile { content, version });
            Ok(VersionedRead { file })
        }))
    }

    fn compare_write(
        &self,
        _cx: &Call,
        request: ConditionalWrite,
    ) -> impl Future<Output = author::Result<WriteResult>> + Send {
        ready(answer(|bucket| {
            let written = bucket.compare_write(
                &request.name,
                request.expected.as_deref(),
                &request.content,
            )?;
            Ok(WriteResult { written })
        }))
    }
}

fn answer<T>(work: impl FnOnce(&Bucket) -> Result<T, String>) -> author::Result<T> {
    s3::saved()
        .and_then(|bucket| bucket.ok_or_else(|| "run `bcode s3-store login` first".to_owned()))
        .and_then(|bucket| work(&bucket))
        .map_err(|error| author::Error::service("file_store_failed", error))
}

bcode_plugin_sdk::declared_plugin!(
    S3StorePlugin,
    manifest = include_str!("../bcode-plugin.toml"),
    provides = [
        (
            store::SERVICE_DESCRIPTOR,
            bcode_machine_models::store_bpdl::SERVICE_PACKAGES
        ),
        (
            cas::SERVICE_DESCRIPTOR,
            bcode_machine_models::store_bpdl::SERVICE_PACKAGES
        )
    ],
    frontend =
        bcode_plugin_sdk::definition::ProductRegistrations::default().with_cli(cli::registration()),
);
