use std::{pin::Pin, time::Duration};

use axum::http::{header, HeaderName};
use base64::{engine::general_purpose, Engine};
use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::Response;

pub type DownloadBody = Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>;

pub struct DownloadResult {
    pub body: DownloadBody,
    pub content_length: Option<u64>,
    pub filename: String,
    pub filename_ascii: String,
    pub caption: String,
}

/// Inspect up to four bytes, replaying the original chunks without copying their data.
pub async fn peek_zip_prefix(body: DownloadBody) -> std::io::Result<(bool, DownloadBody)> {
    let mut body = body.fuse();
    let mut prefix = [0; 4];
    let mut read = 0;
    let mut chunks = Vec::new();
    while read < prefix.len() {
        let Some(chunk) = body.try_next().await? else {
            break;
        };
        if chunk.is_empty() {
            continue;
        }
        let count = chunk.len().min(prefix.len() - read);
        prefix[read..read + count].copy_from_slice(&chunk[..count]);
        read += count;
        chunks.push(Ok(chunk));
    }
    let is_zip = read == 4 && matches!(&prefix, b"PK\x03\x04" | b"PK\x05\x06");
    let replay = futures::stream::iter(chunks).chain(body);
    Ok((is_zip, Box::pin(replay)))
}

pub fn idle_response_body(
    response: Response,
    idle: Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    with_read_idle_timeout(response.bytes_stream().map_err(std::io::Error::other), idle)
}

fn with_read_idle_timeout(
    stream: impl Stream<Item = std::io::Result<Bytes>>,
    idle: Duration,
) -> impl Stream<Item = std::io::Result<Bytes>> {
    futures::stream::unfold(Some(Box::pin(stream)), move |state| async move {
        let mut stream = state?;
        match tokio::time::timeout(idle, async {
            loop {
                match stream.try_next().await {
                    Ok(Some(bytes)) if bytes.is_empty() => continue,
                    result => break result,
                }
            }
        })
        .await
        {
            Ok(Ok(Some(bytes))) => Some((Ok(bytes), Some(stream))),
            Ok(Ok(None)) => None,
            Ok(Err(err)) => Some((Err(err), None)),
            Err(_) => Some((
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "files server body idle timeout",
                )),
                None,
            )),
        }
    })
}

/// Spools a response body to disk, refusing up-front when `Content-Length` exceeds
/// `max_bytes` and enforcing the same cap while streaming (chunked / lying servers).
pub async fn spool_body_capped(
    response: Response,
    max_bytes: usize,
    idle: Option<Duration>,
) -> Result<super::temp_file::TempFile, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(len) = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .or_else(|| response.content_length())
    {
        if len > max_bytes as u64 {
            return Err(Box::new(std::io::Error::other(format!(
                "response body too large: {len} > {max_bytes} bytes"
            ))));
        }
    }

    let stream = match idle {
        Some(idle) => futures::future::Either::Left(idle_response_body(response, idle)),
        None => {
            futures::future::Either::Right(response.bytes_stream().map_err(std::io::Error::other))
        }
    };
    futures::pin_mut!(stream);
    let (guard, file) = super::temp_file::TempFile::create()?;
    let mut file = tokio::fs::File::from_std(file);
    let mut size = 0;
    while let Some(chunk) = stream.try_next().await? {
        if chunk.len() > max_bytes - size {
            return Err(Box::new(std::io::Error::other(format!(
                "response body exceeded {max_bytes} bytes"
            ))));
        }
        use tokio::io::AsyncWriteExt;
        file.write_all(&chunk).await?;
        size += chunk.len();
    }
    use tokio::io::AsyncWriteExt;
    file.flush().await?;
    Ok(guard)
}

const FALLBACK_FILENAME: &str = "file.bin";
// RFC 8187 attr-char, except for the enclosing parameter's syntax characters.
const FILENAME_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'!')
    .remove(b'#')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b'-')
    .remove(b'.')
    .remove(b'^')
    .remove(b'_')
    .remove(b'`')
    .remove(b'|')
    .remove(b'~');

pub fn sanitize_content_disposition_filename(filename_ascii: &str) -> String {
    let sanitized: String = filename_ascii
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .map(|c| match c {
            '"' => "\\\"".to_string(),
            '\\' => "\\\\".to_string(),
            other => other.to_string(),
        })
        .collect();

    if sanitized.trim().is_empty() {
        FALLBACK_FILENAME.to_string()
    } else {
        sanitized
    }
}

pub fn build_download_headers(
    filename: &str,
    filename_ascii: &str,
    caption: &str,
    content_length: Option<u64>,
) -> Vec<(HeaderName, String)> {
    let encoder = general_purpose::STANDARD;
    let sanitized_filename = sanitize_content_disposition_filename(filename_ascii);

    let mut headers = vec![
        (
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"{sanitized_filename}\"; filename*=UTF-8''{}",
                utf8_percent_encode(filename, FILENAME_ENCODE_SET)
            ),
        ),
        (
            HeaderName::from_static("x-filename-b64"),
            encoder.encode(filename),
        ),
        (
            HeaderName::from_static("x-caption-b64"),
            encoder.encode(caption),
        ),
    ];

    if let Some(len) = content_length {
        headers.push((header::CONTENT_LENGTH, len.to_string()));
    }

    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(body: &'static [u8], declared: Option<usize>) -> Response {
        let mut builder = axum::http::Response::builder();
        if let Some(size) = declared {
            builder = builder.header(header::CONTENT_LENGTH, size);
        }
        builder.body(reqwest::Body::from(body)).unwrap().into()
    }

    #[tokio::test]
    async fn spooling_enforces_declared_and_actual_caps() {
        assert!(spool_body_capped(response(b"abc", Some(100)), 3, None)
            .await
            .is_err());
        assert!(spool_body_capped(response(b"abcd", None), 3, None)
            .await
            .is_err());
        let file = spool_body_capped(response(b"abc", None), 3, None)
            .await
            .unwrap();
        assert_eq!(file.size().unwrap(), 3);
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut file.open().unwrap(), &mut content).unwrap();
        assert_eq!(content, b"abc");
    }

    #[test]
    fn test_build_download_headers_base64_roundtrip() {
        let filename = "книга.pdf";
        let filename_ascii = "book.pdf";
        let caption = "Автор: Тест — Книга";

        let headers = build_download_headers(filename, filename_ascii, caption, None);

        let filename_b64 = headers
            .iter()
            .find(|(name, _)| name == "x-filename-b64")
            .map(|(_, v)| v.clone())
            .expect("x-filename-b64 header missing");
        let caption_b64 = headers
            .iter()
            .find(|(name, _)| name == "x-caption-b64")
            .map(|(_, v)| v.clone())
            .expect("x-caption-b64 header missing");

        let decoded_filename = general_purpose::STANDARD.decode(filename_b64).unwrap();
        let decoded_caption = general_purpose::STANDARD.decode(caption_b64).unwrap();

        assert_eq!(String::from_utf8(decoded_filename).unwrap(), filename);
        assert_eq!(String::from_utf8(decoded_caption).unwrap(), caption);
    }

    #[test]
    fn test_build_download_headers_content_length_present() {
        let headers = build_download_headers("f.pdf", "f.pdf", "cap", Some(12345));

        let content_length = headers
            .iter()
            .find(|(name, _)| name == header::CONTENT_LENGTH)
            .map(|(_, v)| v.clone());

        assert_eq!(content_length, Some("12345".to_string()));
    }

    #[test]
    fn test_build_download_headers_content_length_absent() {
        let headers = build_download_headers("f.pdf", "f.pdf", "cap", None);

        let content_length = headers
            .iter()
            .find(|(name, _)| name == header::CONTENT_LENGTH);

        assert!(content_length.is_none());
    }

    #[test]
    fn test_build_download_headers_content_disposition_escaping() {
        let filename_ascii = "my \"file\"; test.pdf";

        let headers = build_download_headers("filename.pdf", filename_ascii, "cap", None);

        let content_disposition = headers
            .iter()
            .find(|(name, _)| name == header::CONTENT_DISPOSITION)
            .map(|(_, v)| v.clone())
            .expect("content-disposition header missing");

        assert_eq!(
            content_disposition,
            "attachment; filename=\"my \\\"file\\\"; test.pdf\"; filename*=UTF-8''filename.pdf"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn body_idle_timeout_resets_on_progress() {
        let chunks = futures::stream::iter([b"a", b"b"])
            .then(|chunk| async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                Ok(Bytes::from_static(chunk))
            })
            .chain(futures::stream::pending());
        let body = with_read_idle_timeout(chunks, Duration::from_secs(5));
        futures::pin_mut!(body);
        assert_eq!(body.try_next().await.unwrap().unwrap(), "a");
        assert_eq!(body.try_next().await.unwrap().unwrap(), "b");
        assert_eq!(
            body.try_next().await.unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(body.try_next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn peek_zip_detects_packaging_across_chunks_and_replays_bytes() {
        for (data, expected) in [
            (b"PK\x03\x04zip".as_slice(), true),
            (b"PK\x05\x06", true),
            (b"<html>", false),
            (b"PK", false),
        ] {
            let input =
                futures::stream::iter(data.chunks(2).map(|chunk| Ok(Bytes::from_static(chunk))));
            let (is_zip, body) = peek_zip_prefix(Box::pin(input)).await.unwrap();
            assert_eq!(is_zip, expected);
            let replay: Vec<Bytes> = body.try_collect().await.unwrap();
            assert_eq!(replay.concat(), data);
        }
    }

    #[test]
    fn test_sanitize_strips_non_ascii_and_control_chars() {
        let input = "café\u{0007}report.pdf";
        let sanitized = sanitize_content_disposition_filename(input);

        assert_eq!(sanitized, "cafreport.pdf");
    }

    #[test]
    fn test_sanitize_fallback_on_empty_input() {
        assert_eq!(sanitize_content_disposition_filename(""), FALLBACK_FILENAME);
    }

    #[test]
    fn test_sanitize_fallback_on_all_non_ascii_input() {
        assert_eq!(
            sanitize_content_disposition_filename("книга"),
            FALLBACK_FILENAME
        );
    }
}
