use axum::{
    body::{Body, Bytes},
    extract::Query,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, RwLock, Semaphore};

static PROXY_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static IMAGE_CACHE: OnceLock<RwLock<ImageCache>> = OnceLock::new();
static IN_FLIGHT: OnceLock<tokio::sync::Mutex<HashMap<String, Arc<Notify>>>> = OnceLock::new();
static PREWARM_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024; // 64 MB cap (safe for 512MB Render free tier)
const TARGET_PRUNE_BYTES: usize = 48 * 1024 * 1024;
const MAX_SINGLE_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const IMAGE_CACHE_TTL: Duration = Duration::from_secs(900); // 15 minutes

#[derive(Clone)]
struct CachedImage {
    bytes: Bytes,
    content_type: String,
    inserted_at: Instant,
}

struct ImageCache {
    entries: HashMap<String, CachedImage>,
    total_bytes: usize,
}

impl ImageCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn get(&self, key: &str) -> Option<(String, Bytes)> {
        if let Some(entry) = self.entries.get(key) {
            if entry.inserted_at.elapsed() < IMAGE_CACHE_TTL {
                return Some((entry.content_type.clone(), entry.bytes.clone()));
            }
        }
        None
    }

    fn insert(&mut self, key: String, content_type: String, bytes: Bytes) {
        let len = bytes.len();
        if len > MAX_SINGLE_IMAGE_BYTES || len == 0 {
            return;
        }

        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }

        // Prune expired entries first if approaching limit
        if self.total_bytes + len > MAX_CACHE_BYTES {
            let mut removed_bytes = 0usize;
            self.entries.retain(|_, v| {
                let keep = v.inserted_at.elapsed() < IMAGE_CACHE_TTL;
                if !keep {
                    removed_bytes += v.bytes.len();
                }
                keep
            });
            self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
        }

        // Evict oldest entries until below target threshold
        if self.total_bytes + len > MAX_CACHE_BYTES {
            let mut by_age: Vec<(String, Instant)> = self
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.inserted_at))
                .collect();
            by_age.sort_by_key(|(_, t)| *t);

            for (k, _) in by_age {
                if self.total_bytes + len <= TARGET_PRUNE_BYTES {
                    break;
                }
                if let Some(old) = self.entries.remove(&k) {
                    self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
                }
            }
        }

        self.total_bytes += len;
        self.entries.insert(
            key,
            CachedImage {
                bytes,
                content_type,
                inserted_at: Instant::now(),
            },
        );
    }
}

fn get_cache() -> &'static RwLock<ImageCache> {
    IMAGE_CACHE.get_or_init(|| RwLock::new(ImageCache::new()))
}

fn get_in_flight() -> &'static tokio::sync::Mutex<HashMap<String, Arc<Notify>>> {
    IN_FLIGHT.get_or_init(|| tokio::sync::Mutex::new(HashMap::new()))
}

fn get_prewarm_sem() -> &'static Semaphore {
    PREWARM_SEMAPHORE.get_or_init(|| Semaphore::new(4))
}

fn get_client() -> &'static reqwest::Client {
    PROXY_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(32)
            .tcp_keepalive(Some(Duration::from_secs(60)))
            .build()
            .expect("Failed to initialize proxy reqwest client")
    })
}

#[derive(Deserialize)]
pub struct ProxyQuery {
    pub url: String,
    pub source: Option<String>,
}

fn build_image_headers(url: &str, source: Option<&str>) -> HeaderMap {
    let referer = if source
        .map(|s| s.eq_ignore_ascii_case("miku"))
        .unwrap_or(false)
        || url.contains("miku-doujin.com")
    {
        "https://miku-doujin.com/"
    } else {
        "https://doujin-th.com/"
    };

    let mut req_headers = HeaderMap::new();
    req_headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/132.0.0.0 Safari/537.36"),
    );
    req_headers.insert(header::REFERER, HeaderValue::from_str(referer).unwrap());
    req_headers.insert(
        header::ACCEPT,
        HeaderValue::from_static(
            "image/avif,image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8",
        ),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-ch-ua"),
        HeaderValue::from_static(
            "\"Not A(Brand\";v=\"8\", \"Chromium\";v=\"132\", \"Google Chrome\";v=\"132\"",
        ),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-ch-ua-mobile"),
        HeaderValue::from_static("?0"),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-ch-ua-platform"),
        HeaderValue::from_static("\"Windows\""),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-fetch-dest"),
        HeaderValue::from_static("image"),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-fetch-mode"),
        HeaderValue::from_static("no-cors"),
    );
    req_headers.insert(
        header::HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("cross-site"),
    );
    req_headers
}

async fn fetch_and_cache_image(
    url: &str,
    source: Option<&str>,
) -> Result<(String, Bytes, bool), StatusCode> {
    // 1. Fast path: check RAM cache
    {
        let cache = get_cache().read().await;
        if let Some((ct, bytes)) = cache.get(url) {
            return Ok((ct, bytes, true));
        }
    }

    // 2. Coalesce identical concurrent upstream fetches (e.g. prewarm + browser request)
    let notify_opt = {
        let mut inflight = get_in_flight().lock().await;
        if let Some(existing_notify) = inflight.get(url) {
            Some(existing_notify.clone())
        } else {
            inflight.insert(url.to_string(), Arc::new(Notify::new()));
            None
        }
    };

    if let Some(notify) = notify_opt {
        notify.notified().await;
        let cache = get_cache().read().await;
        if let Some((ct, bytes)) = cache.get(url) {
            return Ok((ct, bytes, true));
        }
        // If leader failed, fall through and try directly once
    }

    let client = get_client();
    let req_headers = build_image_headers(url, source);

    let fetch_res = match client.get(url).headers(req_headers.clone()).send().await {
        Ok(r) if r.status().is_success() => Ok(r),
        _ => {
            tokio::time::sleep(Duration::from_millis(120)).await;
            match client.get(url).headers(req_headers).send().await {
                Ok(r) if r.status().is_success() => Ok(r),
                Ok(r) => {
                    Err(StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::NOT_FOUND))
                }
                Err(_) => Err(StatusCode::BAD_GATEWAY),
            }
        }
    };

    let result = match fetch_res {
        Ok(res) => {
            let content_type = res
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("image/webp")
                .to_string();

            match res.bytes().await {
                Ok(bytes) => {
                    let mut cache = get_cache().write().await;
                    cache.insert(url.to_string(), content_type.clone(), bytes.clone());
                    Ok((content_type, bytes, false))
                }
                Err(_) => Err(StatusCode::BAD_GATEWAY),
            }
        }
        Err(status) => Err(status),
    };

    // Wake any waiters
    {
        let mut inflight = get_in_flight().lock().await;
        if let Some(notify) = inflight.remove(url) {
            notify.notify_waiters();
        }
    }

    result
}

pub async fn proxy_image_handler(Query(params): Query<ProxyQuery>) -> Result<Response, StatusCode> {
    if params.url.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }

    let (content_type, bytes, hit) =
        fetch_and_cache_image(&params.url, params.source.as_deref()).await?;

    let body = Body::from(bytes);
    let mut response = body.into_response();
    let headers = response.headers_mut();

    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type).unwrap_or(HeaderValue::from_static("image/webp")),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=2592000, immutable"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::HeaderName::from_static("x-image-cache"),
        HeaderValue::from_static(if hit { "HIT" } else { "MISS" }),
    );

    Ok(response)
}

/// Spawn background pre-warming tasks for upcoming Doujin-TH pages
pub fn spawn_prewarm_images(urls: Vec<String>, source: &'static str) {
    if urls.is_empty() {
        return;
    }
    let mut unique = HashSet::new();
    for url in urls.into_iter().take(8) {
        if url.is_empty() || !unique.insert(url.clone()) {
            continue;
        }
        tokio::spawn(async move {
            if let Ok(_permit) = get_prewarm_sem().acquire().await {
                let _ = fetch_and_cache_image(&url, Some(source)).await;
            }
        });
    }
}
