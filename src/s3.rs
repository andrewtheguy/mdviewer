//! The job runner's view of the document bucket: list keys, read objects.

use std::time::Duration;

use anyhow::{Context, anyhow};
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{DisplayErrorContext, ProvideErrorMetadata, SdkError};
use aws_sdk_s3::operation::get_object::GetObjectError;

use crate::cli::S3Args;

/// One object from a listing.
#[derive(Clone, Debug)]
pub struct ObjectInfo {
    pub key: String,
    pub size: i64,
    /// Unix milliseconds; `None` when S3 did not say.
    pub last_modified_ms: Option<i64>,
}

#[derive(Clone)]
pub struct Bucket {
    client: aws_sdk_s3::Client,
    name: String,
    fetch_timeout: Duration,
}

/// Per object: one S3 request plus reading its body.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// An endpoint with a scheme, `https://` when none is given.
fn normalize_endpoint(endpoint: &str) -> String {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        endpoint.to_string()
    } else {
        format!("https://{endpoint}")
    }
}

impl Bucket {
    pub fn new(args: &S3Args) -> Self {
        let config = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(args.s3_region.clone()))
            .endpoint_url(normalize_endpoint(&args.s3_endpoint))
            .credentials_provider(Credentials::new(
                &args.s3_access_key_id,
                &args.s3_secret_access_key,
                None,
                None,
                "mdviewer",
            ))
            .force_path_style(true)
            // Self-hosted S3 servers (Garage, Ceph) don't all speak the newer
            // default checksums.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
            .build();
        Self {
            client: aws_sdk_s3::Client::from_conf(config),
            name: args.s3_bucket.clone(),
            fetch_timeout: FETCH_TIMEOUT,
        }
    }

    /// Every object under `prefix`, across all pages.
    pub async fn list(&self, prefix: &str) -> anyhow::Result<Vec<ObjectInfo>> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.name)
            .prefix(prefix)
            .into_paginator()
            .send();
        let mut objects = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| s3_error(&format!("list {prefix:?}"), &e))?;
            objects.extend(page.contents().iter().filter_map(|o| {
                Some(ObjectInfo {
                    key: o.key()?.to_string(),
                    size: o.size().unwrap_or_default(),
                    last_modified_ms: o.last_modified().and_then(|t| t.to_millis().ok()),
                })
            }));
        }
        Ok(objects)
    }

    /// An object's body as text (invalid UTF-8 replaced); `None` when the key
    /// does not exist.
    pub async fn get_text(&self, key: &str) -> anyhow::Result<Option<String>> {
        let fetch = async {
            let response = match self
                .client
                .get_object()
                .bucket(&self.name)
                .key(key)
                .send()
                .await
            {
                Ok(response) => response,
                Err(e) if is_not_found(&e) => return Ok(None),
                Err(e) => return Err(s3_error(&format!("get {key:?}"), &e)),
            };
            let body = response
                .body
                .collect()
                .await
                .with_context(|| format!("read {key:?}"))?;
            Ok(Some(
                String::from_utf8_lossy(&body.into_bytes()).into_owned(),
            ))
        };
        tokio::time::timeout(self.fetch_timeout, fetch)
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out after {}s: get {key:?}",
                    self.fetch_timeout.as_secs()
                )
            })?
    }
}

fn is_not_found<R>(e: &SdkError<GetObjectError, R>) -> bool {
    matches!(e.as_service_error(), Some(GetObjectError::NoSuchKey(_)))
        || e.code() == Some("NotFound")
}

fn s3_error<E, R>(operation: &str, e: &SdkError<E, R>) -> anyhow::Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
    R: std::fmt::Debug,
{
    match (e.code(), e.message()) {
        (Some(code), Some(message)) => anyhow!("{operation}: {code}: {message}"),
        (Some(code), None) => anyhow!("{operation}: {code}"),
        _ => anyhow!("{operation}: {}", DisplayErrorContext(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_get_a_scheme() {
        assert_eq!(
            normalize_endpoint("s3.example.com"),
            "https://s3.example.com"
        );
        assert_eq!(
            normalize_endpoint("http://127.0.0.1:9000"),
            "http://127.0.0.1:9000"
        );
    }
}
