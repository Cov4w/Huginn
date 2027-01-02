use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub fallback_ttl_secs: u64,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"[REDACTED]")
            .field("fallback_ttl_secs", &self.fallback_ttl_secs)
            .finish()
    }
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn resolve_read_credentials(
    read_id: Option<String>,
    read_secret: Option<String>,
    fallback_id: Option<String>,
    fallback_secret: Option<String>,
) -> Option<(String, String)> {
    match (non_empty(read_id), non_empty(read_secret)) {
        (Some(id), Some(sec)) => Some((id, sec)),
        (None, None) => non_empty(fallback_id).zip(non_empty(fallback_secret)),
        _ => None,
    }
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl S3Config {
    pub fn from_env() -> Option<Self> {
        let endpoint = std::env::var("S3_ENDPOINT").ok()?;
        let bucket = std::env::var("S3_BUCKET").ok()?;
        let access_key_id = std::env::var("S3_ACCESS_KEY_ID").ok()?;
        let secret_access_key = std::env::var("S3_SECRET_ACCESS_KEY").ok()?;
        let region = std::env::var("S3_REGION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "auto".into());
        let ttl = std::env::var("S3_FALLBACK_TTL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(86_400)
            .clamp(60, 604_800);
        Self::new(
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            ttl,
        )
        .ok()
    }

    /// Read-only S3 config for `context-server` presigned GET URLs.
    /// Uses `S3_READ_ACCESS_KEY_ID` + `S3_READ_SECRET_ACCESS_KEY` if both are set;
    /// falls back to `S3_ACCESS_KEY_ID` + `S3_SECRET_ACCESS_KEY` only when both read vars are unset.
    pub fn from_env_for_read() -> Option<Self> {
        let endpoint = std::env::var("S3_ENDPOINT").ok()?;
        let bucket = std::env::var("S3_BUCKET").ok()?;
        let (access_key_id, secret_access_key) = resolve_read_credentials(
            std::env::var("S3_READ_ACCESS_KEY_ID").ok(),
            std::env::var("S3_READ_SECRET_ACCESS_KEY").ok(),
            std::env::var("S3_ACCESS_KEY_ID").ok(),
            std::env::var("S3_SECRET_ACCESS_KEY").ok(),
        )?;
        let region = std::env::var("S3_REGION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "auto".into());
        let ttl = std::env::var("S3_FALLBACK_TTL_SECS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(86_400)
            .clamp(60, 604_800);
        Self::new(
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            ttl,
        )
        .ok()
    }

    pub fn new(
        endpoint: String,
        bucket: String,
        region: String,
        access_key_id: String,
        secret_access_key: String,
        fallback_ttl_secs: u64,
    ) -> std::result::Result<Self, &'static str> {
        let endpoint = endpoint.trim().trim_end_matches('/').to_owned();
        let bucket = bucket.trim().to_owned();
        let region = region.trim().to_owned();
        let access_key_id = access_key_id.trim().to_owned();
        let secret_access_key = secret_access_key.trim().to_owned();
        let parsed = Url::parse(&endpoint).map_err(|_| "INVALID_S3_ENDPOINT")?;
        let scheme_ok =
            parsed.scheme() == "https" || (parsed.scheme() == "http" && is_loopback_host(&parsed));
        if !scheme_ok
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || !matches!(parsed.path(), "" | "/")
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err("INVALID_S3_ENDPOINT");
        }
        if bucket.is_empty()
            || region.is_empty()
            || access_key_id.is_empty()
            || secret_access_key.is_empty()
        {
            return Err("INVALID_S3_CONFIG");
        }
        Ok(Self {
            endpoint,
            bucket,
            region,
            access_key_id,
            secret_access_key,
            fallback_ttl_secs: fallback_ttl_secs.clamp(60, 604_800),
        })
    }

    pub fn host_header(&self) -> std::result::Result<String, &'static str> {
        let parsed = Url::parse(&self.endpoint).map_err(|_| "INVALID_S3_ENDPOINT")?;
        let host = parsed.host_str().ok_or("INVALID_S3_ENDPOINT")?;
        Ok(match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        })
    }
}

pub fn latest_context_key(project_id: Uuid) -> String {
    format!("projects/{project_id}/latest/context.json")
}

pub fn aws_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if unreserved || (!encode_slash && b == b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn signing_key(secret: &str, date_stamp: &str, region: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    hmac_sha256(&k_service, b"aws4_request")
}

pub fn presign_get_url(
    cfg: &S3Config,
    object_key: &str,
    now: DateTime<Utc>,
) -> std::result::Result<(String, DateTime<Utc>), &'static str> {
    let key = object_key.trim_start_matches('/');
    if key.is_empty() {
        return Err("INVALID_OBJECT_KEY");
    }
    let host = cfg.host_header()?;
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let credential = format!("{}/{scope}", cfg.access_key_id);
    let canonical_uri = format!(
        "/{}/{}",
        aws_encode(&cfg.bucket, true),
        aws_encode(key, false)
    );
    let canonical_query = format!(
        "X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential={}&X-Amz-Date={amz_date}&X-Amz-Expires={}&X-Amz-SignedHeaders=host",
        aws_encode(&credential, true),
        cfg.fallback_ttl_secs
    );
    let canonical_request =
        format!("GET\n{canonical_uri}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let req_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{req_hash}");
    let sig_key = signing_key(&cfg.secret_access_key, &date_stamp, &cfg.region);
    let signature = hex::encode(hmac_sha256(&sig_key, string_to_sign.as_bytes()));
    let url = format!(
        "{}{canonical_uri}?{canonical_query}&X-Amz-Signature={signature}",
        cfg.endpoint
    );
    let expires_at = now + Duration::seconds(cfg.fallback_ttl_secs as i64);
    Ok((url, expires_at))
}

pub struct SignedPut {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
}

pub fn sign_put_headers(
    cfg: &S3Config,
    object_key: &str,
    payload_sha256: &str,
    content_type: &str,
    now: DateTime<Utc>,
) -> std::result::Result<SignedPut, &'static str> {
    let key = object_key.trim_start_matches('/');
    if key.is_empty()
        || payload_sha256.len() != 64
        || !payload_sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("INVALID_PUT_INPUT");
    }
    let payload_sha256 = payload_sha256.to_ascii_lowercase();
    let payload_sha256_b64 = {
        let raw = hex::decode(&payload_sha256).map_err(|_| "INVALID_PUT_INPUT")?;
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, raw)
    };
    let host = cfg.host_header()?;
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let canonical_uri = format!(
        "/{}/{}",
        aws_encode(&cfg.bucket, true),
        aws_encode(key, false)
    );
    let signed_headers = "content-type;host;x-amz-checksum-sha256;x-amz-content-sha256;x-amz-date";
    let canonical_headers = format!(
        "content-type:{content_type}\nhost:{host}\nx-amz-checksum-sha256:{payload_sha256_b64}\nx-amz-content-sha256:{payload_sha256}\nx-amz-date:{amz_date}\n"
    );
    let canonical_request =
        format!("PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256}");
    let req_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{req_hash}");
    let sig_key = signing_key(&cfg.secret_access_key, &date_stamp, &cfg.region);
    let signature = hex::encode(hmac_sha256(&sig_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        cfg.access_key_id
    );
    Ok(SignedPut {
        url: format!("{}{canonical_uri}", cfg.endpoint),
        headers: vec![
            ("content-type", content_type.to_owned()),
            ("x-amz-checksum-sha256", payload_sha256_b64),
            ("x-amz-content-sha256", payload_sha256),
            ("x-amz-date", amz_date),
            ("authorization", authorization),
        ],
    })
}

pub fn sign_head_headers(
    cfg: &S3Config,
    object_key: &str,
    now: DateTime<Utc>,
) -> std::result::Result<SignedPut, &'static str> {
    let key = object_key.trim_start_matches('/');
    if key.is_empty() {
        return Err("INVALID_OBJECT_KEY");
    }
    let host = cfg.host_header()?;
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let canonical_uri = format!(
        "/{}/{}",
        aws_encode(&cfg.bucket, true),
        aws_encode(key, false)
    );
    let empty_sha = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let signed_headers = "host;x-amz-checksum-mode;x-amz-content-sha256;x-amz-date";
    let canonical_headers = format!(
        "host:{host}\nx-amz-checksum-mode:ENABLED\nx-amz-content-sha256:{empty_sha}\nx-amz-date:{amz_date}\n"
    );
    let canonical_request =
        format!("HEAD\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{empty_sha}");
    let req_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{req_hash}");
    let sig_key = signing_key(&cfg.secret_access_key, &date_stamp, &cfg.region);
    let signature = hex::encode(hmac_sha256(&sig_key, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        cfg.access_key_id
    );
    Ok(SignedPut {
        url: format!("{}{canonical_uri}", cfg.endpoint),
        headers: vec![
            ("x-amz-checksum-mode", "ENABLED".to_owned()),
            ("x-amz-content-sha256", empty_sha.to_owned()),
            ("x-amz-date", amz_date),
            ("authorization", authorization),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presigned_get_url_matches_sigv4_structure_and_determinism() {
        let cfg = S3Config::new(
            "https://acct.r2.cloudflarestorage.com/".into(),
            "huginn-backups".into(),
            "auto".into(),
            "AKIAEXAMPLE".into(),
            "secret-key-example".into(),
            86_400,
        )
        .unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-25T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let project = Uuid::nil();
        let (u1, exp) = presign_get_url(&cfg, &latest_context_key(project), now).unwrap();
        let (u2, _) = presign_get_url(&cfg, &latest_context_key(project), now).unwrap();
        assert_eq!(u1, u2);
        assert_eq!(exp.to_rfc3339(), "2026-12-26T00:00:00+00:00");
        assert!(u1.starts_with(
            "https://acct.r2.cloudflarestorage.com/huginn-backups/projects/00000000-0000-0000-0000-000000000000/latest/context.json?X-Amz-Algorithm=AWS4-HMAC-SHA256"
        ));
        assert!(u1.contains("X-Amz-Expires=86400"));
        assert!(u1.contains("&X-Amz-Signature="));
        assert!(!u1.contains("secret-key-example"));
        assert!(!format!("{cfg:?}").contains("secret-key-example"));
        // Verify official AWS S3 SigV4 signing key derivation vector (20130524 / us-east-1 / s3)
        let aws_key = signing_key(
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "20130524",
            "us-east-1",
        );
        assert_eq!(
            hex::encode(aws_key),
            "dbb893acc010964918f1fd433add87c70e8b0db6be30c1fbeafefa5ec6ba8378"
        );
        let put = sign_put_headers(
            &cfg,
            "backups/test/manifest.json",
            &hex::encode(Sha256::digest(b"{}")),
            "application/json",
            now,
        )
        .unwrap();
        assert_eq!(
            put.url,
            "https://acct.r2.cloudflarestorage.com/huginn-backups/backups/test/manifest.json"
        );
        assert!(put.headers.iter().any(|(k, v)| *k == "authorization"
            && v.starts_with(
                "AWS4-HMAC-SHA256 Credential=AKIAEXAMPLE/20261225/auto/s3/aws4_request"
            )));
    }

    #[test]
    fn rejects_invalid_s3_endpoint() {
        for bad in [
            "ftp://bad.example.com",
            "https://user:pass@acct.r2.cloudflarestorage.com",
            "https://acct.r2.cloudflarestorage.com/extra/path",
            "https://acct.r2.cloudflarestorage.com?foo=bar",
            "https://acct.r2.cloudflarestorage.com#frag",
            "http://acct.r2.cloudflarestorage.com",
            "http://10.0.0.1:9000",
        ] {
            assert!(
                S3Config::new(
                    bad.into(),
                    "b".into(),
                    "auto".into(),
                    "k".into(),
                    "s".into(),
                    3600
                )
                .is_err(),
                "{bad}"
            );
        }
        for ok in [
            "http://127.0.0.1:9000",
            "http://localhost:9000",
            "http://[::1]:9000",
            "https://acct.r2.cloudflarestorage.com",
        ] {
            assert!(
                S3Config::new(
                    ok.into(),
                    "b".into(),
                    "auto".into(),
                    "k".into(),
                    "s".into(),
                    3600
                )
                .is_ok(),
                "{ok}"
            );
        }
    }

    #[test]
    fn read_credentials_require_full_pair_or_both_empty() {
        assert_eq!(
            resolve_read_credentials(
                Some("r-id".into()),
                Some("r-sec".into()),
                Some("w-id".into()),
                Some("w-sec".into()),
            ),
            Some(("r-id".into(), "r-sec".into()))
        );
        assert_eq!(
            resolve_read_credentials(
                Some("".into()),
                None,
                Some("w-id".into()),
                Some("w-sec".into()),
            ),
            Some(("w-id".into(), "w-sec".into()))
        );
        assert_eq!(
            resolve_read_credentials(
                Some("r-id".into()),
                Some("".into()),
                Some("w-id".into()),
                Some("w-sec".into()),
            ),
            None
        );
        assert_eq!(
            resolve_read_credentials(
                None,
                Some("r-sec".into()),
                Some("w-id".into()),
                Some("w-sec".into()),
            ),
            None
        );
    }
}
