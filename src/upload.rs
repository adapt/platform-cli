//! A seekable file can be checksummed once and replayed at the node's byte offset.
use crate::{
    api::{self, Api},
    input::ResourceRef,
};
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::Duration,
};
use uuid::Uuid;

const PART_BYTES: usize = 8 * 1024 * 1024;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    offset: u64,
    complete: bool,
    sandbox_id: Uuid,
}

pub(crate) async fn put(
    api: &Api,
    sandbox: &ResourceRef,
    local: &Path,
    remote: &str,
) -> Result<Uuid> {
    let path = local.to_path_buf();
    let (mut file, size, digest) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let mut hash = Sha256::new();
        let mut block = vec![0; 256 * 1024];
        loop {
            let n = file.read(&mut block)?;
            if n == 0 {
                break;
            }
            hash.update(&block[..n]);
        }
        Ok((file, size, hex::encode(hash.finalize())))
    })
    .await??;
    let route = format!("/v1/sandboxes/{sandbox}/file-uploads/{}", Uuid::new_v4());
    let input = json!({"path":remote,"size":size,"sha256":digest});
    let mut progress: Option<Progress> = None;
    let mut retries = 0;
    loop {
        let attempt: Result<Progress> = async {
            let Some(current) = &progress else {
                return Ok(serde_json::from_value(
                    api.json(Method::PUT, &route, Some(&input), &[], None)
                        .await?,
                )?);
            };
            let length = (size - current.offset).min(PART_BYTES as u64) as usize;
            file.seek(SeekFrom::Start(current.offset))?;
            let mut data = vec![0; length];
            file.read_exact(&mut data)
                .context("Local file changed during upload")?;
            let response = api
                .request(Method::PUT, &format!("{route}/data"))?
                .query(&[("offset", current.offset), ("length", length as u64)])
                .header("Content-Type", "application/octet-stream")
                .body(data)
                .timeout(api.timeout)
                .send()
                .await?;
            let bytes = api::limited_bytes(api::ensure_success(response).await?, 8192).await?;
            let next: Progress = serde_json::from_slice(&bytes)?;
            ensure!(
                next.complete || next.offset > current.offset,
                "The upload made no progress"
            );
            Ok(next)
        }
        .await;
        match attempt {
            Ok(next) => {
                ensure!(
                    next.offset <= size && (!next.complete || next.offset == size),
                    "Invalid upload acknowledgement"
                );
                if next.complete {
                    return Ok(next.sandbox_id);
                }
                if progress.is_some() {
                    retries = 0;
                }
                progress = Some(next);
            }
            Err(error) => {
                let backoff = Duration::from_millis(250 << retries);
                let conflict = error
                    .downcast_ref::<api::ApiError>()
                    .is_some_and(|e| matches!(e.status.as_u16(), 404 | 409));
                let delay = if conflict {
                    Some(backoff)
                } else {
                    api::read_retry_delay(&error, backoff)
                };
                let Some(delay) = delay.filter(|delay| retries < 3 && *delay < api.timeout) else {
                    return Err(error);
                };
                retries += 1;
                tokio::time::sleep(delay).await;
                progress = None;
            }
        }
    }
}
