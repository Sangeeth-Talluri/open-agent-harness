//! Cloud-provider credential mechanisms:
//! - AWS: the standard credential chain (env → shared config/credentials
//!   files → SSO cache → instance metadata) and SigV4 request signing.
//! - Azure: Microsoft Entra ID tokens via client credentials, the Azure
//!   CLI, or managed identity.
//! - Google: Application Default Credentials (authorized-user refresh
//!   flow and service-account JWT exchange).

use anyhow::{anyhow, Context, Result};
use hmac::{Hmac, Mac};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

type HmacSha256 = Hmac<Sha256>;

// ---------------------------------------------------------------------
// AWS
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
    pub region: String,
}

pub fn default_aws_region() -> Option<String> {
    std::env::var("AWS_REGION")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok().filter(|s| !s.is_empty()))
}

fn aws_home() -> Option<std::path::PathBuf> {
    std::env::var("AWS_CONFIG_FILE")
        .ok()
        .map(std::path::PathBuf::from)
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| dirs::home_dir().map(|h| h.join(".aws")))
}

/// Parse an AWS INI file into profile → key → value.
pub fn parse_aws_ini(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut out: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current = "default".to_string();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim();
            current = name.strip_prefix("profile ").unwrap_or(name).to_string();
            out.entry(current.clone()).or_default();
            continue;
        }
        if let Some(eq) = line.find('=') {
            let key = line[..eq].trim().to_ascii_lowercase();
            let val = line[eq + 1..].trim().to_string();
            out.entry(current.clone()).or_default().insert(key, val);
        }
    }
    out
}

fn read_ini(path: &std::path::Path) -> BTreeMap<String, BTreeMap<String, String>> {
    std::fs::read_to_string(path)
        .map(|t| parse_aws_ini(&t))
        .unwrap_or_default()
}

/// The AWS credential chain. Async because SSO and IMDS are HTTP.
pub async fn aws_credential_chain() -> Result<AwsCredentials> {
    let region_hint = default_aws_region();
    // 1. Environment variables.
    if let (Ok(ak), Ok(sk)) = (
        std::env::var("AWS_ACCESS_KEY_ID"),
        std::env::var("AWS_SECRET_ACCESS_KEY"),
    ) {
        if !ak.is_empty() && !sk.is_empty() {
            return Ok(AwsCredentials {
                access_key_id: ak,
                secret_access_key: sk,
                session_token: std::env::var("AWS_SESSION_TOKEN").ok().filter(|s| !s.is_empty()),
                region: region_hint.unwrap_or_else(|| "us-east-1".to_string()),
            });
        }
    }
    let profile = std::env::var("AWS_PROFILE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());
    let home = aws_home().ok_or_else(|| anyhow!("cannot locate ~/.aws"))?;
    let creds_ini = read_ini(&home.join("credentials"));
    let config_ini = read_ini(&home.join("config"));
    let get = |ini: &BTreeMap<String, BTreeMap<String, String>>, key: &str| -> Option<String> {
        ini.get(&profile)
            .and_then(|p| p.get(key))
            .cloned()
            .filter(|s| !s.is_empty())
    };
    let region = get(&config_ini, "region")
        .or_else(|| get(&creds_ini, "region"))
        .or(region_hint)
        .unwrap_or_else(|| "us-east-1".to_string());
    // 2. Static keys in the shared credentials file.
    if let (Some(ak), Some(sk)) = (
        get(&creds_ini, "aws_access_key_id"),
        get(&creds_ini, "aws_secret_access_key"),
    ) {
        return Ok(AwsCredentials {
            access_key_id: ak,
            secret_access_key: sk,
            session_token: get(&creds_ini, "aws_session_token"),
            region,
        });
    }
    // 3. SSO: cached access token in ~/.aws/sso/cache → GetRoleCredentials.
    let sso_start = get(&config_ini, "sso_start_url").or_else(|| get(&creds_ini, "sso_start_url"));
    let sso_account = get(&config_ini, "sso_account_id").or_else(|| get(&creds_ini, "sso_account_id"));
    let sso_role = get(&config_ini, "sso_role_name").or_else(|| get(&creds_ini, "sso_role_name"));
    let sso_region = get(&config_ini, "sso_region")
        .or_else(|| get(&creds_ini, "sso_region"))
        .unwrap_or_else(|| region.clone());
    if let (Some(_start), Some(account), Some(role)) = (sso_start, sso_account, sso_role) {
        if let Some(creds) = sso_role_credentials(&account, &role, &sso_region, &region).await? {
            return Ok(creds);
        }
    }
    // 4. Instance metadata (EC2 IMDSv2).
    if let Some(creds) = imds_credentials(&region).await {
        return Ok(creds);
    }
    Err(anyhow!(
        "AWS credential chain found no credentials (checked env, ~/.aws/credentials, SSO cache, IMDS). Run `aws configure` or `aws sso login`, or set AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY."
    ))
}

async fn sso_role_credentials(
    account: &str,
    role: &str,
    sso_region: &str,
    region: &str,
) -> Result<Option<AwsCredentials>> {
    let home = match aws_home() {
        Some(h) => h,
        None => return Ok(None),
    };
    let cache_dir = home.join("sso").join("cache");
    let mut access_token: Option<String> = None;
    if let Ok(entries) = std::fs::read_dir(&cache_dir) {
        for e in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(e.path()) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(tok) = v.get("accessToken").and_then(|t| t.as_str()) {
                        access_token = Some(tok.to_string());
                    }
                }
            }
        }
    }
    let token = match access_token {
        Some(t) => t,
        None => return Ok(None),
    };
    let url = format!(
        "https://portal.sso.{sso_region}.amazonaws.com/federation/credentials?account_id={account}&role_name={role}"
    );
    let client = crate::http::client();
    let resp = client
        .get(&url)
        .header("x-amz-sso_bearer_token", &token)
        .send()
        .await
        .context("SSO GetRoleCredentials request failed")?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    #[derive(Deserialize)]
    struct SsoResp {
        #[serde(rename = "roleCredentials")]
        role_credentials: RoleCreds,
    }
    #[derive(Deserialize)]
    struct RoleCreds {
        #[serde(rename = "accessKeyId")]
        access_key_id: String,
        #[serde(rename = "secretAccessKey")]
        secret_access_key: String,
        #[serde(rename = "sessionToken")]
        session_token: String,
    }
    let parsed: SsoResp = resp.json().await.context("parsing SSO credentials")?;
    Ok(Some(AwsCredentials {
        access_key_id: parsed.role_credentials.access_key_id,
        secret_access_key: parsed.role_credentials.secret_access_key,
        session_token: Some(parsed.role_credentials.session_token),
        region: region.to_string(),
    }))
}

async fn imds_credentials(region: &str) -> Option<AwsCredentials> {
    let client = crate::http::client_builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .ok()?;
    let token = client
        .put("http://169.254.169.254/latest/api/token")
        .header("X-aws-ec2-metadata-token-ttl-seconds", "60")
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let role = client
        .get("http://169.254.169.254/latest/meta-data/iam/security-credentials/")
        .header("X-aws-ec2-metadata-token", &token)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let role = role.trim();
    if role.is_empty() {
        return None;
    }
    let text = client
        .get(format!(
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/{role}"
        ))
        .header("X-aws-ec2-metadata-token", &token)
        .send()
        .await
        .ok()?
        .text()
        .await
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(AwsCredentials {
        access_key_id: v.get("AccessKeyId")?.as_str()?.to_string(),
        secret_access_key: v.get("SecretAccessKey")?.as_str()?.to_string(),
        session_token: v.get("Token").and_then(|t| t.as_str()).map(|s| s.to_string()),
        region: region.to_string(),
    })
}

// ---------------------------------------------------------------------
// SigV4 signing
// ---------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// A signed request's extra headers.
pub struct SignedHeaders {
    pub authorization: String,
    pub amz_date: String,
    pub content_sha256: String,
}

/// Sign a request with SigV4. `headers` are the (lowercase-name, value)
/// pairs to include in the canonical request besides host/x-amz-date,
/// which are added automatically. Returns the headers to set.
pub fn sigv4_sign(
    method: &str,
    url: &url::Url,
    extra_headers: &[(String, String)],
    body: &[u8],
    creds: &AwsCredentials,
    region: &str,
    service: &str,
    amz_date: &str, // e.g. 20150830T123600Z
) -> SignedHeaders {
    let date_stamp = &amz_date[..8];
    let payload_hash = sha256_hex(body);
    let host = url
        .host_str()
        .map(|h| {
            if let Some(port) = url.port() {
                format!("{h}:{port}")
            } else {
                h.to_string()
            }
        })
        .unwrap_or_default();
    let mut headers: Vec<(String, String)> = vec![
        ("host".to_string(), host),
        ("x-amz-date".to_string(), amz_date.to_string()),
    ];
    for (k, v) in extra_headers {
        headers.push((k.to_ascii_lowercase(), v.trim().to_string()));
    }
    if creds.session_token.is_some() {
        // Session token is a real header but AWS test vectors omit it;
        // include it in signing when present.
        headers.push((
            "x-amz-security-token".to_string(),
            creds.session_token.clone().unwrap(),
        ));
    }
    headers.sort();
    headers.dedup_by(|a, b| a.0 == b.0);
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers = headers
        .iter()
        .map(|(k, v)| format!("{k}:{v}\n"))
        .collect::<String>();
    let canonical_uri = if url.path().is_empty() { "/" } else { url.path() };
    let canonical_query = url.query().unwrap_or("");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac(
        format!("AWS4{}", creds.secret_access_key).as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, service.as_bytes());
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex::encode(hmac(&k_signing, string_to_sign.as_bytes()));
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        creds.access_key_id
    );
    SignedHeaders {
        authorization,
        amz_date: amz_date.to_string(),
        content_sha256: payload_hash,
    }
}

pub fn amz_date_now() -> String {
    // Format current UTC time as YYYYMMDDTHHMMSSZ without a date crate:
    // derive from the unix timestamp.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_amz_date(secs)
}

pub fn format_amz_date(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days algorithm (Howard Hinnant).
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

// ---------------------------------------------------------------------
// Azure Entra ID
// ---------------------------------------------------------------------

/// Try, in order: client credentials (AZURE_TENANT_ID /
/// AZURE_CLIENT_ID / AZURE_CLIENT_SECRET), the Azure CLI
/// (`az account get-access-token`), managed identity (only when
/// OAH_AZURE_USE_MSI=1, to avoid metadata-endpoint hangs off Azure).
pub async fn azure_entra_token(client: &reqwest::Client) -> Result<Option<String>> {
    const RESOURCE: &str = "https://cognitiveservices.azure.com";
    if let (Ok(tenant), Ok(cid), Ok(secret)) = (
        std::env::var("AZURE_TENANT_ID"),
        std::env::var("AZURE_CLIENT_ID"),
        std::env::var("AZURE_CLIENT_SECRET"),
    ) {
        let url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token");
        let form = [
            ("grant_type", "client_credentials"),
            ("client_id", cid.as_str()),
            ("client_secret", secret.as_str()),
            ("scope", "https://cognitiveservices.azure.com/.default"),
        ];
        let resp = client.post(&url).form(&form).send().await?;
        if resp.status().is_success() {
            let v: serde_json::Value = resp.json().await?;
            if let Some(t) = v.get("access_token").and_then(|t| t.as_str()) {
                return Ok(Some(t.to_string()));
            }
        }
    }
    // Azure CLI.
    if let Ok(out) = tokio::process::Command::new("az")
        .args([
            "account",
            "get-access-token",
            "--resource",
            RESOURCE,
            "--query",
            "accessToken",
            "-o",
            "tsv",
        ])
        .output()
        .await
    {
        if out.status.success() {
            let tok = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !tok.is_empty() {
                return Ok(Some(tok));
            }
        }
    }
    // Managed identity.
    if std::env::var("OAH_AZURE_USE_MSI").is_ok() {
        let url = format!(
            "http://169.254.169.254/metadata/identity/oauth2/token?api-version=2018-02-01&resource={RESOURCE}"
        );
        let resp = client
            .get(&url)
            .header("Metadata", "true")
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await;
        if let Ok(resp) = resp {
            if resp.status().is_success() {
                let v: serde_json::Value = resp.json().await?;
                if let Some(t) = v.get("access_token").and_then(|t| t.as_str()) {
                    return Ok(Some(t.to_string()));
                }
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------
// Google Application Default Credentials
// ---------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct AdcFile {
    #[serde(rename = "type")]
    kind: String,
    // authorized_user
    client_id: Option<String>,
    client_secret: Option<String>,
    refresh_token: Option<String>,
    // service_account
    client_email: Option<String>,
    private_key: Option<String>,
    token_uri: Option<String>,
}

pub fn adc_exists() -> bool {
    adc_path().map(|p| p.exists()).unwrap_or(false)
}

pub fn adc_path() -> Option<std::path::PathBuf> {
    if let Ok(p) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS") {
        if !p.is_empty() {
            return Some(std::path::PathBuf::from(p));
        }
    }
    dirs::config_dir().map(|d| d.join("gcloud").join("application_default_credentials.json"))
}

/// Exchange ADC for an access token. Supports the authorized-user
/// (refresh token) flow and the service-account (signed JWT) flow.
pub async fn google_adc_token(client: &reqwest::Client) -> Result<Option<String>> {
    let path = match adc_path() {
        Some(p) if p.exists() => p,
        _ => return Ok(None),
    };
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading ADC file {}", path.display()))?;
    let adc: AdcFile = serde_json::from_str(&text).context("parsing ADC file")?;
    match adc.kind.as_str() {
        "authorized_user" => {
            let (cid, secret, rt) = match (adc.client_id, adc.client_secret, adc.refresh_token) {
                (Some(a), Some(b), Some(c)) => (a, b, c),
                _ => return Ok(None),
            };
            let form = [
                ("grant_type", "refresh_token"),
                ("client_id", cid.as_str()),
                ("client_secret", secret.as_str()),
                ("refresh_token", rt.as_str()),
            ];
            // OAH_GOOGLE_TOKEN_URL exists so tests can point the
            // exchange at a local mock server.
            let token_url = std::env::var("OAH_GOOGLE_TOKEN_URL")
                .unwrap_or_else(|_| "https://oauth2.googleapis.com/token".to_string());
            let resp = client
                .post(&token_url)
                .form(&form)
                .send()
                .await
                .context("ADC refresh request failed")?;
            if !resp.status().is_success() {
                return Ok(None);
            }
            let v: serde_json::Value = resp.json().await?;
            Ok(v.get("access_token")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string()))
        }
        "service_account" => {
            let (email, key) = match (adc.client_email, adc.private_key) {
                (Some(a), Some(b)) => (a, b),
                _ => return Ok(None),
            };
            let token_uri = adc
                .token_uri
                .unwrap_or_else(|| "https://oauth2.googleapis.com/token".to_string());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            #[derive(serde::Serialize)]
            struct Claims {
                iss: String,
                scope: String,
                aud: String,
                iat: u64,
                exp: u64,
            }
            let claims = Claims {
                iss: email,
                scope: "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/generative-language".to_string(),
                aud: token_uri.clone(),
                iat: now,
                exp: now + 3600,
            };
            let encoding = jsonwebtoken::EncodingKey::from_rsa_pem(key.as_bytes())
                .context("parsing service-account private key")?;
            let jwt = jsonwebtoken::encode(
                &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
                &claims,
                &encoding,
            )
            .context("signing service-account JWT")?;
            let form = [
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", jwt.as_str()),
            ];
            let resp = client
                .post(&token_uri)
                .form(&form)
                .send()
                .await
                .context("service-account token exchange failed")?;
            if !resp.status().is_success() {
                return Ok(None);
            }
            let v: serde_json::Value = resp.json().await?;
            Ok(v.get("access_token")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string()))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ini_parsing_profiles() {
        let text = "[default]\naws_access_key_id = AKIAFAKE\naws_secret_access_key = secret\n\n[profile prod]\nregion = eu-west-1\nsso_start_url = https://example.awsapps.com/start\n";
        let ini = parse_aws_ini(text);
        assert_eq!(ini["default"]["aws_access_key_id"], "AKIAFAKE");
        assert_eq!(ini["prod"]["region"], "eu-west-1");
    }

    #[test]
    fn amz_date_format() {
        // 2015-08-30T12:36:00Z = 1440938160
        assert_eq!(format_amz_date(1440938160), "20150830T123600Z");
        assert_eq!(format_amz_date(0), "19700101T000000Z");
    }

    #[test]
    fn sigv4_matches_aws_documented_example() {
        // The worked example from the AWS SigV4 documentation
        // ("Examples of the complete Version 4 signing process"):
        // GET https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08
        let creds = AwsCredentials {
            access_key_id: "AKIDEXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
            region: "us-east-1".to_string(),
        };
        let url = url::Url::parse("https://iam.amazonaws.com/?Action=ListUsers&Version=2010-05-08").unwrap();
        let signed = sigv4_sign(
            "GET",
            &url,
            &[(
                "content-type".to_string(),
                "application/x-www-form-urlencoded; charset=utf-8".to_string(),
            )],
            b"",
            &creds,
            "us-east-1",
            "iam",
            "20150830T123600Z",
        );
        assert!(
            signed.authorization.contains(
                "Signature=5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
            ),
            "unexpected authorization: {}",
            signed.authorization
        );
    }
}
