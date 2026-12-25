use crate::integrity::hash_file;
use chrono::Utc;
use reqwest::{Body, Client};
use std::{path::Path, time::Duration};
use tcrs_core::s3::{S3Config, sign_head_headers, sign_put_headers};

pub struct Uploader {
    client: Client,
    s3: S3Config,
    retry_base: Duration,
    max_attempts: u32,
}

impl Uploader {
    pub fn new(s3: S3Config, retry_base: Duration, max_attempts: u32) -> Result<Self, String> {
        let mut builder = Client::builder().timeout(Duration::from_secs(60));
        if s3.endpoint.starts_with("http://127.0.0.1")
            || s3.endpoint.starts_with("http://localhost")
        {
            builder = builder.no_proxy();
        }
        let client = builder
            .build()
            .map_err(|e| format!("build http client: {e}"))?;
        Ok(Self {
            client,
            s3,
            retry_base,
            max_attempts: max_attempts.max(1),
        })
    }

    /// Streams `file_path` per attempt (zero full-file heap buffering) and verifies
    /// existence + Content-Length via signed HEAD after PUT succeeds.
    pub async fn put_file(
        &self,
        object_key: &str,
        file_path: &Path,
        content_type: &str,
    ) -> Result<(), String> {
        let (size_bytes, payload_sha256) =
            hash_file(file_path).map_err(|e| format!("hash {}: {e}", file_path.display()))?;
        let mut last_err = String::new();
        for attempt in 1..=self.max_attempts {
            let file = tokio::fs::File::open(file_path)
                .await
                .map_err(|e| format!("open {}: {e}", file_path.display()))?;
            let signed = sign_put_headers(
                &self.s3,
                object_key,
                &payload_sha256,
                content_type,
                Utc::now(),
            )
            .map_err(|e| format!("sign put: {e}"))?;
            let mut req = self
                .client
                .put(&signed.url)
                .header("content-length", size_bytes.to_string())
                .body(Body::from(file));
            for (k, v) in signed.headers {
                req = req.header(k, v);
            }
            match req.send().await {
                Ok(res) if res.status().is_success() => {
                    match self
                        .verify_head(object_key, size_bytes, &payload_sha256)
                        .await
                    {
                        Ok(()) => return Ok(()),
                        Err(e) => last_err = e,
                    }
                }
                Ok(res) => {
                    last_err = format!("HTTP {} for {object_key}", res.status().as_u16());
                }
                Err(e) => {
                    last_err = format!("network error for {object_key}: {e}");
                }
            }
            if attempt < self.max_attempts {
                let delay = self.retry_base.saturating_mul(1u32 << (attempt - 1));
                tokio::time::sleep(delay).await;
            }
        }
        Err(format!(
            "upload failed after {} attempts: {last_err}",
            self.max_attempts
        ))
    }

    async fn verify_head(
        &self,
        object_key: &str,
        expected_size: u64,
        expected_sha256: &str,
    ) -> Result<(), String> {
        let signed = sign_head_headers(&self.s3, object_key, Utc::now())
            .map_err(|e| format!("sign head: {e}"))?;
        let mut req = self.client.head(&signed.url);
        for (k, v) in signed.headers {
            req = req.header(k, v);
        }
        let res = req
            .send()
            .await
            .map_err(|e| format!("HEAD verification network error for {object_key}: {e}"))?;
        if !res.status().is_success() {
            return Err(format!(
                "HEAD verification failed with HTTP {} for {object_key}",
                res.status().as_u16()
            ));
        }
        let Some(len) = res
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        else {
            return Err(format!(
                "HEAD response missing Content-Length for {object_key}"
            ));
        };
        if len != expected_size {
            return Err(format!(
                "HEAD size mismatch for {object_key}: expected {expected_size}, got {len}"
            ));
        }
        let Some(remote_b64) = res
            .headers()
            .get("x-amz-checksum-sha256")
            .and_then(|v| v.to_str().ok())
        else {
            return Err(format!(
                "HEAD response missing x-amz-checksum-sha256 for {object_key}"
            ));
        };
        let expected_bytes =
            hex::decode(expected_sha256).map_err(|_| "invalid expected sha256".to_owned())?;
        let remote_bytes = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            remote_b64.trim(),
        )
        .map_err(|_| format!("invalid Base64 HEAD checksum for {object_key}"))?;
        if remote_bytes != expected_bytes {
            return Err(format!("HEAD checksum mismatch for {object_key}"));
        }
        Ok(())
    }

    pub fn bucket_uri(&self, backup_id: &str) -> String {
        format!("s3://{}/backups/{backup_id}/", self.s3.bucket)
    }
}

pub async fn send_failure_alert(webhook_url: &str, backup_id: &str, error_msg: &str) {
    let mut builder = Client::builder().timeout(Duration::from_secs(10));
    if webhook_url.starts_with("http://127.0.0.1") || webhook_url.starts_with("http://localhost") {
        builder = builder.no_proxy();
    }
    let Ok(client) = builder.build() else {
        return;
    };
    let payload = serde_json::json!({
        "service": "huginn-backup-worker",
        "event": "BACKUP_FAILED",
        "backup_id": backup_id,
        "error": error_msg,
        "timestamp": Utc::now().to_rfc3339()
    });
    let _ = client
        .post(webhook_url)
        .header("content-type", "application/json")
        .body(payload.to_string())
        .send()
        .await;
}
