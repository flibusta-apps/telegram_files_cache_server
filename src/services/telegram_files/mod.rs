use std::time::Duration;

use reqwest::{
    header,
    multipart::{Form, Part},
    Response,
};
use serde::Deserialize;

use crate::config::CONFIG;
use crate::error::{check_status, BoxError};
use crate::http_client::CLIENT;
use crate::services::download_utils::spool_body_capped;
use crate::services::retry::{is_transient_error, retry_connect_only, retry_transient};
use crate::services::temp_file::TempFile;

/// Upper bound for a spooled downloader response before it is uploaded.
const MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

#[derive(Deserialize)]
pub struct UploadData {
    pub chat_id: i64,
    pub message_id: i64,
}

#[derive(Deserialize)]
pub struct UploadResult {
    pub backend: String,
    pub data: UploadData,
}

pub async fn download_from_telegram_files(
    message_id: i64,
    chat_id: i64,
    max_retries: u32,
) -> Result<Response, Box<dyn std::error::Error + Send + Sync>> {
    retry_transient(max_retries, || async {
        let url = format!(
            "{}/api/v1/files/download_by_message/{chat_id}/{message_id}",
            CONFIG.files_url
        );

        let request = CLIENT
            .get(&url)
            .header("Authorization", CONFIG.files_api_key.clone())
            .send();
        // RequestBuilder::timeout stays attached to the body. Limit only send()
        // here, then enforce an independent idle timeout on each body read.
        let response = tokio::time::timeout(
            Duration::from_secs(CONFIG.files_download_header_timeout_secs),
            request,
        )
        .await??;

        if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            // A 429 without Retry-After may need its JSON body for the hint.
            return match tokio::time::timeout(files_download_body_idle(), check_status(response))
                .await
            {
                Ok(result) => result,
                Err(_) => Err(Box::new(crate::error::RateLimitedError {
                    retry_after_secs: crate::error::DEFAULT_RETRY_AFTER_SECS,
                }) as BoxError),
            };
        }
        check_status(response).await
    })
    .await
}

pub fn files_download_body_idle() -> Duration {
    Duration::from_secs(CONFIG.files_download_body_idle_timeout_secs)
}

/// Payload for `upload_bytes_to_telegram_files`: disk-backed file plus the
/// metadata needed for the multipart upload to the internal `files_server`.
pub struct UploadPayload {
    pub file: TempFile,
    pub filename: String,
    pub caption: String,
}

/// Streams a disk-backed payload to the internal `files_server`. Used both by the cold
/// path (`upload_to_telegram_files`, after spooling a downloader `Response`) and by the
/// cross-normalized reuse path (`services::reuse`), which never has a downloader
/// `Response` to begin with.
pub async fn upload_bytes_to_telegram_files(
    payload: UploadPayload,
    max_retries: u32,
) -> Result<UploadData, Box<dyn std::error::Error + Send + Sync>> {
    let size = payload.file.size()?;
    let file_size = size.to_string();
    let filename = payload.filename;
    let caption = payload.caption;
    let file = std::sync::Arc::new(payload.file);

    let file_size_clone = file_size.clone();
    let filename_clone = filename.clone();
    let caption_clone = caption.clone();

    let result = retry_connect_only(max_retries, move || {
        let file = file.clone();
        let filename = filename_clone.clone();
        let file_size = file_size_clone.clone();
        let caption = caption_clone.clone();

        async move {
            let url = format!("{}/api/v1/files/upload/", CONFIG.files_url);

            let part =
                Part::stream_with_length(file.body().await?, size).file_name(filename.clone());

            let form = Form::new()
                .text("caption", caption)
                .text("file_size", file_size)
                .text("filename", filename)
                .part("file", part);

            // `timeout` is a total deadline (connect + upload + reading the response body).
            let response = CLIENT
                .post(&url)
                .header("Authorization", CONFIG.files_api_key.clone())
                .timeout(Duration::from_secs(CONFIG.upload_timeout_secs))
                .multipart(form)
                .send()
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            let response = check_status(response).await?;

            let text = response
                .text()
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?;
            match serde_json::from_str::<UploadResult>(&text) {
                Ok(v) => Ok(v.data),
                Err(err) => {
                    tracing::error!(
                        "Failed to decode UploadResult from files server: {}. Response body: {:?}",
                        err,
                        text
                    );
                    Err(Box::new(err) as Box<dyn std::error::Error + Send + Sync>)
                }
            }
        }
    })
    .await;

    if let Err(err) = &result {
        if let Some(reqwest_err) = err.downcast_ref::<reqwest::Error>() {
            if is_transient_error(reqwest_err) && !reqwest_err.is_connect() {
                tracing::warn!(
                    "Upload to files server failed with a non-connect transient error and was not retried \
                     (to avoid duplicating a Telegram message if the first attempt actually succeeded \
                     server-side): {}",
                    reqwest_err
                );
            }
        }
    }

    result
}

pub async fn upload_to_telegram_files(
    data_response: Response,
    filename: String,
    caption: String,
    max_retries: u32,
) -> Result<UploadData, Box<dyn std::error::Error + Send + Sync>> {
    // Validated for parity with prior behavior even though the byte count used for the
    // upload is now derived from the spooled body itself (`payload.file.size()` in
    // `upload_bytes_to_telegram_files`), not this header value.
    data_response
        .headers()
        .get(header::CONTENT_LENGTH)
        .ok_or_else(|| {
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "missing Content-Length",
            )) as Box<dyn std::error::Error + Send + Sync>
        })?;

    let file = spool_body_capped(data_response, MAX_UPLOAD_BYTES, None).await?;

    upload_bytes_to_telegram_files(
        UploadPayload {
            file,
            filename,
            caption,
        },
        max_retries,
    )
    .await
}
