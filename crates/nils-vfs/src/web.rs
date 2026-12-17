use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::redirect::Policy;
use url::Url;

use crate::{Entry, EntryKind, Provider, ReadResult, Stat, VfsError, WriteResult};

const CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 10 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;

struct Cached {
    at: Instant,
    bytes: Vec<u8>,
    mime: String,
}

pub struct WebProvider {
    client: reqwest::Client,
    cache: Mutex<HashMap<String, Cached>>,
}

impl WebProvider {
    pub fn new() -> Result<Self, VfsError> {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("nils/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| VfsError::Io(error.to_string()))?;
        Ok(Self {
            client,
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn target(path: &str) -> Result<Option<String>, VfsError> {
        let path = path.trim_matches('/');
        if path.is_empty() || path == "web" {
            return Ok(None);
        }
        let Some(rest) = path.strip_prefix("web/") else {
            return Err(VfsError::NotFound {
                path: path.to_string(),
            });
        };
        if rest.is_empty() || !rest.contains('/') {
            return Ok(None);
        }
        let mut parts = rest.splitn(3, '/');
        let scheme = parts.next().unwrap_or_default();
        let host = parts.next().unwrap_or_default();
        let tail = parts.next().unwrap_or_default();
        if !matches!(scheme, "http" | "https") || host.is_empty() || tail.is_empty() {
            return Ok(None);
        }
        if !host_allowed(host) {
            return Err(VfsError::Escape {
                path: path.to_string(),
            });
        }
        Ok(Some(format!("{scheme}://{host}/{tail}")))
    }

    async fn fetch(&self, url: &str) -> Result<(Vec<u8>, String), VfsError> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap()
            .get(url)
            .filter(|entry| entry.at.elapsed() < CACHE_TTL)
        {
            return Ok((cached.bytes.clone(), cached.mime.clone()));
        }
        let mut current = Url::parse(url).map_err(|error| VfsError::Io(error.to_string()))?;
        for _ in 0..=MAX_REDIRECTS {
            if !host_allowed(current.host_str().unwrap_or_default()) {
                return Err(VfsError::Escape {
                    path: current.to_string(),
                });
            }
            let response = self
                .client
                .get(current.clone())
                .send()
                .await
                .map_err(|error| VfsError::Io(error.to_string()))?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| VfsError::Io("redirect without Location".to_string()))?;
                current = current
                    .join(location)
                    .map_err(|error| VfsError::Io(error.to_string()))?;
                continue;
            }
            if !response.status().is_success() {
                return Err(VfsError::Io(format!("HTTP {}", response.status())));
            }
            let mime = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("application/octet-stream")
                .to_string();
            let bytes = response
                .bytes()
                .await
                .map_err(|error| VfsError::Io(error.to_string()))?;
            if bytes.len() > MAX_BYTES {
                return Err(VfsError::Io("response exceeds 10 MB".to_string()));
            }
            let bytes = bytes.to_vec();
            self.cache.lock().unwrap().insert(
                url.to_string(),
                Cached {
                    at: Instant::now(),
                    bytes: bytes.clone(),
                    mime: mime.clone(),
                },
            );
            return Ok((bytes, mime));
        }
        Err(VfsError::Io("too many redirects".to_string()))
    }
}

#[async_trait]
impl Provider for WebProvider {
    fn scheme(&self) -> &'static str {
        "res"
    }

    async fn list(&self, path: &str) -> Result<Vec<Entry>, VfsError> {
        let path = path.trim_matches('/');
        let names: &[&str] = match path {
            "" => &["web"],
            "web" => &["http", "https"],
            _ => &[],
        };
        Ok(names
            .iter()
            .map(|name| Entry {
                name: (*name).to_string(),
                kind: EntryKind::Directory,
            })
            .collect())
    }

    async fn read(&self, path: &str) -> Result<ReadResult, VfsError> {
        let Some(url) = Self::target(path)? else {
            return Err(VfsError::NotDirectory {
                path: path.to_string(),
            });
        };
        let (bytes, mime) = self.fetch(&url).await?;
        Ok(ReadResult {
            bytes,
            mime,
            version: None,
        })
    }

    async fn write(&self, path: &str, _bytes: &[u8]) -> Result<WriteResult, VfsError> {
        Err(VfsError::ReadOnly {
            path: path.to_string(),
        })
    }

    async fn stat(&self, path: &str) -> Result<Stat, VfsError> {
        let path = path.trim_matches('/');
        match Self::target(path)? {
            None => Ok(Stat {
                kind: EntryKind::Directory,
                size: 0,
                version: None,
            }),
            Some(url) => {
                let (bytes, _) = self.fetch(&url).await?;
                Ok(Stat {
                    kind: EntryKind::File,
                    size: bytes.len() as u64,
                    version: None,
                })
            }
        }
    }
}

fn host_allowed(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") || host == "metadata.google.internal" {
        return false;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) => {
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_unspecified()
                || address.is_multicast())
        }
        Ok(IpAddr::V6(address)) => {
            !(address.is_loopback()
                || address.is_unspecified()
                || address.is_unique_local()
                || address.is_unicast_link_local())
        }
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_private_targets() {
        assert!(!host_allowed("localhost"));
        assert!(!host_allowed("127.0.0.1"));
        assert!(!host_allowed("10.0.0.1"));
        assert!(!host_allowed("192.168.1.1"));
        assert!(!host_allowed("169.254.169.254"));
        assert!(host_allowed("example.com"));
    }

    #[test]
    fn maps_paths_to_urls() {
        assert_eq!(
            WebProvider::target("web/https/example.com/a/b")
                .unwrap()
                .as_deref(),
            Some("https://example.com/a/b")
        );
        assert!(
            WebProvider::target("web/https/example.com")
                .unwrap()
                .is_none()
        );
        assert!(WebProvider::target("web/https/127.0.0.1/x").is_err());
    }
}
