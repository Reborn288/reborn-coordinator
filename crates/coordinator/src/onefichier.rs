//! Minimal 1Fichier API client for the copy verification: copy the staging
//! file into the central account, then download that copy and hash it.

use data_encoding::HEXLOWER;
use reborn_providers::net_guard::{NetPolicy, check_url, guarded_client};
use reqwest::Url;
use sha2::{Digest, Sha256};

/// Base of the 1Fichier API v1.
pub const API_BASE: &str = "https://api.1fichier.com/v1";

/// A downloaded body and its SHA-256 and size.
pub struct Hashed {
    pub sha256: String,
    pub size: i64,
}

/// The central account and the calls the verification needs.
pub struct OneFichier {
    http: reqwest::Client,
    api_key: String,
    base: String,
    policy: NetPolicy,
}

impl OneFichier {
    pub fn new(api_key: String, policy: NetPolicy) -> Result<Self, String> {
        Self::with_base(api_key, policy, API_BASE.to_string())
    }

    pub fn with_base(api_key: String, policy: NetPolicy, base: String) -> Result<Self, String> {
        let http = guarded_client(policy, reborn_providers::http::USER_AGENT)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            api_key,
            base,
            policy,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Copies the file behind `staging` into the central account and returns
    /// the central link.
    pub async fn copy_to_account(&self, staging: &str) -> Result<String, String> {
        let body = serde_json::json!({ "urls": [staging] });
        let r = self
            .http
            .post(self.url("/file/cp.cgi"))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?
            .error_for_status()
            .map_err(|e| e.without_url().to_string())?;
        let v: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
        v["urls"][0]["to_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("1fichier cp: no to_url in {v}"))
    }

    /// A temporary direct download link for `url`.
    pub async fn download_link(&self, url: &str) -> Result<String, String> {
        let body = serde_json::json!({ "url": url });
        let r = self
            .http
            .post(self.url("/download/get_token.cgi"))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?
            .error_for_status()
            .map_err(|e| e.without_url().to_string())?;
        let v: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
        v["url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("1fichier token: no url in {v}"))
    }

    /// Downloads `url` and hashes it while streaming. Never reads more than
    /// `max_size` bytes and gives up after an hour.
    pub async fn hash_download(&self, url: &str, max_size: i64) -> Result<Hashed, String> {
        let u = Url::parse(url).map_err(|e| e.to_string())?;
        check_url(&u, self.policy).map_err(|e| e.to_string())?;
        // At least an hour; longer for big files (never less than 5 MiB/s).
        let secs = (max_size.max(0) as u64 / (5 * 1024 * 1024)).max(3600);
        let deadline = std::time::Duration::from_secs(secs);
        let mut r = self
            .http
            .get(u)
            .timeout(deadline)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?
            .error_for_status()
            .map_err(|e| e.without_url().to_string())?;
        let mut hasher = Sha256::new();
        let mut size: i64 = 0;
        while let Some(chunk) = r.chunk().await.map_err(|e| e.without_url().to_string())? {
            size += chunk.len() as i64;
            if size > max_size {
                return Err(format!("1fichier download: larger than {max_size} bytes"));
            }
            hasher.update(&chunk);
        }
        Ok(Hashed {
            sha256: HEXLOWER.encode(&hasher.finalize()),
            size,
        })
    }

    /// Removes a file from the account (the central copy of a rejected task).
    pub async fn remove(&self, url: &str) -> Result<(), String> {
        let body = serde_json::json!({ "files": [ { "url": url } ] });
        let r = self
            .http
            .post(self.url("/file/rm.cgi"))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?
            .error_for_status()
            .map_err(|e| e.without_url().to_string())?;
        let v: serde_json::Value = r.json().await.map_err(|e| e.to_string())?;
        if v["status"].as_str() != Some("OK") {
            return Err(format!("1fichier rm: {v}"));
        }
        Ok(())
    }
}
