use std::collections::{BTreeMap, HashMap, HashSet};
use colored::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use chrono_tz::Asia::Tehran;
use futures::StreamExt;
use native_tls::TlsConnector as NativeTlsConnector;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_native_tls::TlsConnector as TokioTlsConnector;

static API_INDEX_COUNTER: AtomicUsize = AtomicUsize::new(0);
static RISK_DIRECT_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_CORSPROXY_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_CODETABS_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_ALLORIGINS_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_THINGPROXY_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_JSONP_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static RISK_UNKNOWN_SOURCE_SUCCESS: AtomicUsize = AtomicUsize::new(0);
static LAST_GOOD_RISK_HOST: AtomicUsize = AtomicUsize::new(usize::MAX);
static RISK_FAILURES: AtomicUsize = AtomicUsize::new(0);
static RISK_CACHE_HITS: AtomicUsize = AtomicUsize::new(0);

const PRIMARY_WORKER_HOST: &str = "cf-connecting.pages.dev";
const CF_TRACE_HOST: &str = "1.1.1.1";
const RISK_API_HOSTS: &[&str] = &[
    "api.cf-connect.workers.dev",
    "apii.cf-connect.workers.dev",
    "api.serpents.workers.dev",
    "harmonica.serpents.workers.dev",
];

const DEFAULT_OUTPUT_FILE: &str = "sub/ProxyIP-Daily.md";
const ZIZIFN_JSON_FILE: &str = "sub/ProxyIP-for-zizifn.json";
const DEFAULT_PROXY_FILE: &str = "edge/assets/REvil-proxies.csv";
const NORTHERN_TERRITORY_ENV: &str = "NORTHERN_TERRITORY";

const MAX_CONCURRENT_SCANS: usize = 300;
const MAX_CONCURRENT_RISK: usize = 16;
const TIMEOUT_SECONDS: u64 = 5;
const RISK_ATTEMPT_TIMEOUT_SECONDS: u64 = 5;
const RISK_BUDGET_SECONDS: u64 = 12;
const TARGET_PROXY_PORT: u16 = 443;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const RISK_CACHE_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;
// Must match the workflow cron ('55 5 * * *' in RScanner.yml). The minute
// is deliberately off the hour to avoid GitHub's top-of-hour runner rush.
const SCHEDULE_UTC_HOUR: u32 = 5;
const SCHEDULE_UTC_MINUTE: u32 = 55;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone)]
struct ProxyInfo {
    ip: String,
    isp: String,
    country_code: String,
    city: String,
    region: String,
    fraud_score: i64,
    risk: String,
    score_checked_at: i64,
}

#[derive(Debug, Clone)]
struct ValidatedCandidate {
    ip: String,
    isp: String,
    country_code: String,
    city: String,
    region: String,
    source: &'static str,
}

#[derive(Debug, Serialize, Deserialize)]
struct ZizifnProxy {
    ip: String,
    port: u16,
    isp: String,
    country: String,
    city: String,
    region: String,
    score: i64,
    risk: String,
    #[serde(default)]
    score_checked_at: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ZizifnDataset {
    updated_at: String,
    proxies: Vec<ZizifnProxy>,
    #[serde(default)]
    providers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    countries: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone)]
struct CachedRisk {
    score: i64,
    risk: String,
    checked_at: i64,
}

/// The previous run's zizifn JSON doubles as the risk cache: it is already
/// committed every run, so no extra cache file or workflow change is needed.
fn load_risk_cache() -> HashMap<String, CachedRisk> {
    let mut cache = HashMap::new();
    let Ok(text) = fs::read_to_string(ZIZIFN_JSON_FILE) else {
        return cache;
    };
    let Ok(dataset) = serde_json::from_str::<ZizifnDataset>(&text) else {
        return cache;
    };
    let dataset_ts = chrono::DateTime::parse_from_rfc3339(&dataset.updated_at)
        .map(|dt| dt.timestamp())
        .unwrap_or(0);
    for proxy in dataset.proxies {
        if proxy.score >= 0 {
            let checked_at = if proxy.score_checked_at > 0 {
                proxy.score_checked_at
            } else {
                dataset_ts
            };
            cache.insert(
                proxy.ip,
                CachedRisk {
                    score: proxy.score,
                    risk: proxy.risk,
                    checked_at,
                },
            );
        }
    }
    cache
}

fn cache_lookup<'a>(
    cache: &'a HashMap<String, CachedRisk>,
    ip: &str,
    now: i64,
) -> Option<&'a CachedRisk> {
    let entry = cache.get(ip)?;
    if entry.checked_at > 0 && now - entry.checked_at < RISK_CACHE_TTL_SECONDS {
        Some(entry)
    } else {
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    if let Some(parent) = Path::new(DEFAULT_OUTPUT_FILE).parent() {
        fs::create_dir_all(parent)?;
    }
    let mut seen_ips: HashSet<String> = HashSet::new();
    let mut proxy_candidates: Vec<(String, u16, String)> = Vec::new();

    match read_proxy_file(DEFAULT_PROXY_FILE) {
        Ok(list) => {
            for (ip, port, isp) in list {
                if port == TARGET_PROXY_PORT && seen_ips.insert(ip.clone()) {
                    proxy_candidates.push((ip, port, isp));
                }
            }
            println!("Picked up {} candidates from the proxy list", proxy_candidates.len());
        }
        Err(e) => println!("⚠️ Heads up, Couldn't read the proxy file: {}", e),
    }

    if let Ok(raw_domains) = std::env::var(NORTHERN_TERRITORY_ENV) {
        let domains: Vec<String> = raw_domains
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();

        println!("🔭 Receiving {} 🤷🏻‍♀️ from the Northern Territory", domains.len());
        for domain in domains {
            if let Ok(ips) = resolve_domain(&domain).await {
                for ip in ips {
                    if seen_ips.insert(ip.clone()) {
                        proxy_candidates.push((ip, TARGET_PROXY_PORT, "Private".to_string()));
                    }
                }
            }
        }
    }

    println!("📥 A total of {} unique candidates queued for scanning", proxy_candidates.len());

    let scanner_ip = match get_scanner_ip().await {
        Ok(ip) => ip,
        Err(_) => "0.0.0.0".to_string(),
    };
    println!("☁️ Own exit IP: {}\n", scanner_ip.yellow());

    let total_candidates = proxy_candidates.len();

    println!("::group::🌀 Live Scan Started");

    let scan_results: Vec<Option<ValidatedCandidate>> =
        futures::stream::iter(proxy_candidates.into_iter().map(|(ip, port, isp_source)| {
            let scanner_ip = scanner_ip.clone();
            async move { scan_candidate(ip, port, isp_source, &scanner_ip).await }
        }))
        .buffer_unordered(MAX_CONCURRENT_SCANS)
        .collect()
        .await;

    println!("::endgroup::");

    let validated: Vec<ValidatedCandidate> = scan_results.into_iter().flatten().collect();
    let total_live = validated.len();
    let total_failed = total_candidates - total_live;

    println!(
        "\n🌀 Scan phase done: {} alive, {} dead. Scoring risk now...\n",
        total_live, total_failed
    );
    let risk_cache = load_risk_cache();
    println!(
        "💾 Risk cache loaded: {} entries (TTL {} days)",
        risk_cache.len(),
        RISK_CACHE_TTL_SECONDS / 86400
    );
    println!("::group::🎯 Risk Scoring Started");

    let scored: Vec<ProxyInfo> =
        futures::stream::iter(validated.into_iter().map(|candidate| {
            let risk_cache = &risk_cache;
            async move { score_candidate(candidate, risk_cache).await }
        }))
        .buffer_unordered(MAX_CONCURRENT_RISK)
        .collect()
        .await;

    println!("::endgroup::");

    let mut locked_proxies: BTreeMap<String, Vec<ProxyInfo>> = BTreeMap::new();
    for info in scored {
        locked_proxies
            .entry(info.country_code.clone())
            .or_default()
            .push(info);
    }

    write_markdown_report(&locked_proxies, DEFAULT_OUTPUT_FILE)?;
    write_zizifn_json(&locked_proxies, ZIZIFN_JSON_FILE)?;

    println!("\n{}", "============================================".cyan().bold());
    println!("{}", "     🌌  SCAN WRAPPED - HERE'S THE LOWDOWN       ".cyan().bold());
    println!("{}\n", "============================================".cyan().bold());
    println!("  🌠 Candidates tested  : {}", total_candidates.to_string().bold());
    println!("  🟢 Alive & kicking    : {}", total_live.to_string().green().bold());
    println!("  🔴 Dead / timed out   : {}", total_failed.to_string().red());
    println!("  🌏 Countries covered  : {}", locked_proxies.len().to_string().yellow().bold());
    println!(
        "  💾 Risk cache hits    : {}",
        RISK_CACHE_HITS.load(Ordering::Relaxed).to_string().cyan()
    );
    println!("\n{}", "--------------------------------------------".dimmed());
    println!("{}", "  🪩 Active proxies per country:".bold());
    
    for (country_code, proxies) in locked_proxies.iter() {
        let flag = generate_country_flag_emoji(country_code);
        let country_name = get_country_name(country_code);
        println!(
            "   {} {:<20} ({}) : {} working",
            flag,
            country_name.cyan(),
            country_code.bold(),
            proxies.len().to_string().green().bold()
        );
    }
    println!("{}\n", "============================================".cyan().bold());
    
    let risk_failures = RISK_FAILURES.load(Ordering::Relaxed);

    if risk_failures > 0 {
      println!("  ⚠️ Risk unavailable     : {}", risk_failures);
      println!();
      println!("🔬 Risk acquisition diagnostics");
      println!("--------------------------------------------");
  
      println!(
          "Direct       : SUCCESS={}",
          RISK_DIRECT_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "CorsProxyIO  : SUCCESS={}",
          RISK_CORSPROXY_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "Codetabs     : SUCCESS={}",
          RISK_CODETABS_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "AllOrigins   : SUCCESS={}",
          RISK_ALLORIGINS_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "ThingProxy   : SUCCESS={}",
          RISK_THINGPROXY_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "JSONP        : SUCCESS={}",
          RISK_JSONP_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!(
          "Unknown      : SUCCESS={}",
          RISK_UNKNOWN_SOURCE_SUCCESS.load(Ordering::Relaxed)
      );
  
      println!("============================================");
  }
      Ok(())
}

fn sanitize_country(code: &str) -> String {
    let cleaned: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if cleaned.len() == 2 {
        cleaned
    } else {
        "XX".to_string()
    }
}

fn is_public_ip(text: &str) -> bool {
    match text.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => {
            let octets = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_documentation()
                && !(octets[0] == 100 && (64..128).contains(&octets[1]))
        }
        Ok(IpAddr::V6(ip)) => {
            let segments = ip.segments();
            !ip.is_loopback()
                && !ip.is_unspecified()
                && (segments[0] & 0xfe00) != 0xfc00
                && (segments[0] & 0xffc0) != 0xfe80
        }
        Err(_) => false,
    }
}

fn valid_out_ip(out_ip: &str, scanner_ip: &str) -> bool {
    is_public_ip(out_ip) && out_ip != scanner_ip
}

async fn scan_candidate(
    ip: String,
    port: u16,
    isp_source: String,
    scanner_ip: &str,
) -> Option<ValidatedCandidate> {
    match raw_socket_request(PRIMARY_WORKER_HOST, "/", &ip, port).await {
        Ok((status, body)) if status == 200 => {
            if let Ok(json) = serde_json::from_str::<Value>(&body) {
                let resolved_ip = json
                    .get("ip")
                    .or_else(|| json.get("clientIp"))
                    .and_then(|v| v.as_str());

                if let Some(out_ip) = resolved_ip {
                    if valid_out_ip(out_ip, scanner_ip) {
                        let isp = json
                            .get("as_organization")
                            .or_else(|| json.get("asOrganization"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(&isp_source)
                            .to_string();

                        let country = json
                            .get("country")
                            .and_then(|v| v.as_str())
                            .unwrap_or("XX")
                            .to_string();

                        let city = json
                            .get("city")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown")
                            .to_string();

                        let region = json
                            .get("region")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Unknown")
                            .to_string();

                        return Some(ValidatedCandidate {
                            ip,
                            isp,
                            country_code: country,
                            city,
                            region,
                            source: "Worker",
                        });
                    }
                }
            }
        }
        // The endpoint itself never answered (connect failure or silence),
        // so retrying the same ip:port against the trace target cannot help.
        Err(RequestError::EndpointDead) => {
            println!(
                "  ❌ {:<7} | {:<15} | {}",
                "DEAD".red().bold(),
                ip,
                "Endpoint unreachable".dimmed()
            );
            return None;
        }
        _ => {}
    }

    if let Ok((status, body)) = raw_socket_request(CF_TRACE_HOST, "/cdn-cgi/trace", &ip, port).await {
        if status == 200 {
            let (trace_ip, loc) = parse_trace_details(&body);
            if valid_out_ip(&trace_ip, scanner_ip) {
                return Some(ValidatedCandidate {
                    ip,
                    isp: isp_source,
                    country_code: loc,
                    city: "Unknown".to_string(),
                    region: "Unknown".to_string(),
                    source: "CF-Trace",
                });
            }
        }
    }

    println!(
        "  ❌ {:<7} | {:<15} | {}",
        "DEAD".red().bold(),
        ip,
        "Failed verification".dimmed()
    );
    None
}

async fn score_candidate(
    candidate: ValidatedCandidate,
    risk_cache: &HashMap<String, CachedRisk>,
) -> ProxyInfo {
    let now = Utc::now().timestamp();
    let (fraud_score, risk, score_checked_at) =
        if let Some(cached) = cache_lookup(risk_cache, &candidate.ip, now) {
            RISK_CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            (cached.score, cached.risk.clone(), cached.checked_at)
        } else {
            match fetch_risk_assessment_balanced(&candidate.ip).await {
                Some((score, risk)) => (score, risk, now),
                None => (-1, "unknown".to_string(), 0),
            }
        };

    let country_final = sanitize_country(&candidate.country_code);

    let info = ProxyInfo {
        ip: candidate.ip,
        isp: candidate.isp,
        country_code: country_final,
        city: candidate.city,
        region: candidate.region,
        fraud_score,
        risk,
        score_checked_at,
    };

    let flag = generate_country_flag_emoji(&info.country_code);
    let score_display = if info.fraud_score >= 0 {
        info.fraud_score.to_string()
    } else {
        "N/A".to_string()
    };

    println!(
        "  ✅ {:<7} | {:<15} | Score: {:<3} | Via: {:<8} | {} {}",
        "ALIVE".green().bold(),
        info.ip.bold(),
        score_display,
        candidate.source.magenta(),
        flag,
        info.country_code.cyan()
    );

    info
}

fn risk_client() -> Option<reqwest::Client> {
    static CLIENT: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(RISK_ATTEMPT_TIMEOUT_SECONDS))
                .danger_accept_invalid_certs(true)
                .build()
                .ok()
        })
        .clone()
}

fn risk_api_hosts() -> &'static Vec<String> {
    static HOSTS: OnceLock<Vec<String>> = OnceLock::new();
    HOSTS.get_or_init(|| {
        let mut hosts: Vec<String> = RISK_API_HOSTS.iter().map(|h| h.to_string()).collect();
        if let Ok(raw) = std::env::var("RISK_API_HOST") {
            let host = raw
                .trim()
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .to_string();
            if !host.is_empty()
                && !host.contains(char::is_whitespace)
                && !hosts.contains(&host)
            {
                hosts.insert(0, host);
            }
        }
        hosts
    })
}

async fn fetch_risk_assessment_balanced(ip: &str) -> Option<(i64, String)> {
    let client = match risk_client() {
        Some(client) => client,
        None => {
            RISK_FAILURES.fetch_add(1, Ordering::Relaxed);
            return None;
        }
    };

    let hosts = risk_api_hosts();
    let total_apis = hosts.len();
    let last_good = LAST_GOOD_RISK_HOST.load(Ordering::Relaxed);
    let start_idx = if last_good < total_apis {
        last_good
    } else {
        API_INDEX_COUNTER.fetch_add(1, Ordering::Relaxed) % total_apis
    };
    let deadline = Instant::now() + Duration::from_secs(RISK_BUDGET_SECONDS);

    for i in 0..total_apis {
        let host_index = (start_idx + i) % total_apis;
        let current_host = &hosts[host_index];
        let url = format!("https://{}/api/{}", current_host, ip);

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }

        let attempt = async {
            let response = client
                .get(&url)
                .header(
                    "User-Agent",
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
                )
                .header("Accept", "application/json")
                .send()
                .await
                .ok()?;
            if !response.status().is_success() {
                return None;
            }
            response.json::<Value>().await.ok()
        };

        let value = match tokio::time::timeout(remaining, attempt).await {
            Ok(Some(value)) => value,
            _ => continue,
        };

        if value
            .get("error")
            .and_then(|e| e.as_bool())
            .unwrap_or(false)
        {
            continue;
        }

        let info = match value.get("info") {
            Some(info) => info,
            None => continue,
        };

        let score = match info.get("fraud_score").and_then(|v| v.as_i64()) {
            Some(score) if (0..=100).contains(&score) => score,
            _ => continue,
        };

        let risk = match info.get("risk").and_then(|v| v.as_str()) {
            Some(risk) if !risk.is_empty() => risk.to_string(),
            _ => continue,
        };

        match info
            .get("risk_source")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
        {
            "Direct" => {
                RISK_DIRECT_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            "CorsProxyIO" => {
                RISK_CORSPROXY_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            "Codetabs" => {
                RISK_CODETABS_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            "AllOrigins" | "AllOrigins Raw" => {
                RISK_ALLORIGINS_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            "ThingProxy" => {
                RISK_THINGPROXY_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            "JSONPlaceholder Proxy" | "JSONP" => {
                RISK_JSONP_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
            _ => {
                RISK_UNKNOWN_SOURCE_SUCCESS.fetch_add(1, Ordering::Relaxed);
            }
        }

        LAST_GOOD_RISK_HOST.store(host_index, Ordering::Relaxed);
        return Some((score, risk));
    }

    RISK_FAILURES.fetch_add(1, Ordering::Relaxed);
    None
}

#[derive(Debug, PartialEq, Eq)]
enum RequestError {
    /// The proxy endpoint itself never answered: connect failure or a
    /// silent server. Retrying the same ip:port cannot help.
    EndpointDead,
    /// The endpoint answered but the target request failed, so a
    /// fallback target is still worth trying.
    TargetFailed,
}

fn tls_connector() -> std::result::Result<TokioTlsConnector, RequestError> {
    static CONNECTOR: OnceLock<Option<TokioTlsConnector>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            NativeTlsConnector::builder()
                .danger_accept_invalid_certs(true)
                .build()
                .ok()
                .map(TokioTlsConnector::from)
        })
        .clone()
        .ok_or(RequestError::TargetFailed)
}

async fn raw_socket_request(
    host: &str,
    path: &str,
    proxy_ip: &str,
    proxy_port: u16,
) -> std::result::Result<(u16, String), RequestError> {
    let budget = Duration::from_secs(TIMEOUT_SECONDS);
    let started = Instant::now();

    let connect_addr = proxy_ip
        .parse::<IpAddr>()
        .map(|ip| SocketAddr::new(ip, proxy_port).to_string())
        .unwrap_or_else(|_| format!("{}:{}", proxy_ip, proxy_port));
    let stream = match tokio::time::timeout(budget, TcpStream::connect(connect_addr))
    .await
    {
        Ok(Ok(stream)) => stream,
        _ => return Err(RequestError::EndpointDead),
    };

    let remaining = budget.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(RequestError::EndpointDead);
    }

    let connector = tls_connector()?;
    let exchange = async {
        let mut tls_stream = connector
            .connect(host, stream)
            .await
            .map_err(|_| RequestError::TargetFailed)?;

        let request = format!(
            "GET {} HTTP/1.1\r\n\
             Host: {}\r\n\
             User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36\r\n\
             Accept: */*\r\n\
             Connection: close\r\n\r\n",
            path, host
        );

        tls_stream
            .write_all(request.as_bytes())
            .await
            .map_err(|_| RequestError::TargetFailed)?;

        let mut response_bytes = Vec::new();
        let mut buffer = [0u8; 4096];

        loop {
            if response_bytes.len() >= MAX_RESPONSE_BYTES {
                break;
            }
            match tls_stream.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => {
                    let room = MAX_RESPONSE_BYTES - response_bytes.len();
                    response_bytes.extend_from_slice(&buffer[..n.min(room)]);
                }
                Err(_) => break,
            }
        }

        let response = String::from_utf8_lossy(&response_bytes);
        if let Some(pos) = response.find("\r\n\r\n") {
            let header_part = &response[..pos];
            let body_part = &response[pos + 4..];

            if let Some(first_line) = header_part.lines().next() {
                let parts: Vec<&str> = first_line.split_whitespace().collect();
                if parts.len() >= 2 {
                    if let Ok(code) = parts[1].parse::<u16>() {
                        let body = if header_part
                            .to_lowercase()
                            .contains("transfer-encoding: chunked")
                        {
                            decode_chunked(body_part)
                        } else {
                            body_part.to_string()
                        };
                        return Ok((code, body));
                    }
                }
            }
        }

        Err(RequestError::TargetFailed)
    };

    match tokio::time::timeout(remaining, exchange).await {
        Ok(result) => result,
        Err(_) => Err(RequestError::EndpointDead),
    }
}

fn decode_chunked(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some(line_end) = find_subslice(&bytes[pos..], b"\r\n") else {
            break;
        };
        let size_text = String::from_utf8_lossy(&bytes[pos..pos + line_end]);
        let size_hex = size_text.split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += line_end + 2;
        if size == 0 {
            break;
        }
        let end = (pos + size).min(bytes.len());
        out.extend_from_slice(&bytes[pos..end]);
        pos = end + 2; // skip trailing CRLF after the chunk
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_trace_details(text: &str) -> (String, String) {
    let mut ip = String::new();
    let mut loc = String::new();
    for line in text.lines() {
        if line.starts_with("ip=") {
            ip = line.trim_start_matches("ip=").trim().to_string();
        } else if line.starts_with("loc=") {
            loc = line.trim_start_matches("loc=").trim().to_string();
        }
    }
    (ip, loc)
}

async fn get_scanner_ip() -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECONDS))
        .build()?;
    
    if let Ok(resp) = client.get(format!("https://{}", PRIMARY_WORKER_HOST)).send().await {
        if let Ok(json) = resp.json::<Value>().await {
            if let Some(ip) = json.get("ip").or_else(|| json.get("clientIp")).and_then(|v| v.as_str()) {
                if is_public_ip(ip) {
                    return Ok(ip.to_string());
                }
            }
        }
    }

    let resp = client.get("https://checkip.amazonaws.com").send().await?.text().await?;
    let ip = resp.trim().to_string();
    if is_public_ip(&ip) {
        Ok(ip)
    } else {
        Err("scanner ip lookup returned a non-public address".into())
    }
}

fn read_proxy_file(file_path: &str) -> io::Result<Vec<(String, u16, String)>> {
    let file = File::open(file_path)?;
    let reader = BufReader::new(file);
    let mut result = Vec::new();

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split(',').collect();
        let ip = parts[0].trim().to_string();
        if ip.parse::<IpAddr>().is_err() {
            continue;
        }
        let port: u16 = if parts.len() > 1 {
            parts[1].trim().parse().unwrap_or(443)
        } else {
            443
        };
        let isp = if parts.len() > 3 {
            parts[3].trim().to_string()
        } else {
            "Unknown ISP".to_string()
        };
        result.push((ip, port, isp));
    }

    Ok(result)
}

async fn resolve_domain(domain: &str) -> Result<Vec<String>> {
    use tokio::net::lookup_host;
    let addrs = lookup_host(format!("{}:443", domain)).await?;
    Ok(addrs.map(|addr| addr.ip().to_string()).collect())
}

fn risk_color_hex(score: i64) -> String {
    let clamped = score.clamp(0, 100) as f32 / 100.0;
    let low = (0xC9, 0xA2, 0x27);
    let high = (0x8B, 0x1E, 0x1E);
    let r = (low.0 as f32 + (high.0 as f32 - low.0 as f32) * clamped) as u8;
    let g = (low.1 as f32 + (high.1 as f32 - low.1 as f32) * clamped) as u8;
    let b = (low.2 as f32 + (high.2 as f32 - low.2 as f32) * clamped) as u8;
    format!("{:02X}{:02X}{:02X}", r, g, b)
}

fn risk_badge_html(score: i64) -> String {
    if score < 0 {
        return "<img src=\"https://img.shields.io/badge/-N%2FA-808080\" />".to_string();
    }
    let color = risk_color_hex(score);
    format!("<img src=\"https://img.shields.io/badge/-{}-{}\" />", score, color)
}

fn escape_md_cell(text: &str) -> String {
    text.replace('\r', " ")
        .replace('\n', " ")
        .replace('|', "\\|")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn atomic_write(path: &str, contents: &[u8]) -> io::Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = format!("{}.tmp", path);
    fs::write(&tmp_path, contents)?;
    fs::rename(&tmp_path, path)
}

fn write_zizifn_json(
    proxies_by_country: &BTreeMap<String, Vec<ProxyInfo>>,
    output_file: &str,
) -> io::Result<()> {
    let mut proxies = Vec::new();
    let mut providers: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut countries: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen = HashSet::new();

    for (country, country_proxies) in proxies_by_country {
        for info in country_proxies {
            if !seen.insert(info.ip.clone()) {
                continue;
            }

            proxies.push(ZizifnProxy {
                ip: info.ip.clone(),
                port: 443,
                isp: info.isp.clone(),
                country: country.clone(),
                city: info.city.clone(),
                region: info.region.clone(),
                score: info.fraud_score,
                risk: info.risk.clone(),
                score_checked_at: info.score_checked_at,
            });

            countries
                .entry(country.clone())
                .or_default()
                .push(info.ip.clone());

            for provider in ["Google", "Amazon", "Cloudflare", "OVH", "Hetzner"] {
                if info
                    .isp
                    .to_lowercase()
                    .contains(&provider.to_lowercase())
                {
                    providers
                        .entry(provider.to_string())
                        .or_default()
                        .push(info.ip.clone());
                }
            }
        }
    }

    for ips in providers.values_mut() {
        ips.sort();
        ips.dedup();
    }

    for ips in countries.values_mut() {
        ips.sort();
        ips.dedup();
    }

    let dataset = ZizifnDataset {
        updated_at: Utc::now().to_rfc3339(),
        proxies,
        providers,
        countries,
    };

    let json = serde_json::to_string_pretty(&dataset)?;

    atomic_write(output_file, json.as_bytes())?;

    println!("💠 Zizifn JSON refreshed at {}", output_file);

    Ok(())
}

fn write_markdown_report(proxies_by_country: &BTreeMap<String, Vec<ProxyInfo>>, output_file: &str) -> io::Result<()> {
    let mut file: Vec<u8> = Vec::new();

    let total_active = proxies_by_country.values().map(|v| v.len()).sum::<usize>();
    let total_countries = proxies_by_country.len();

    let now = Utc::now();
    let tehran_now = now.with_timezone(&Tehran);
    let today_run = chrono::DateTime::<Utc>::from_naive_utc_and_offset(
        now.date_naive()
            .and_hms_opt(SCHEDULE_UTC_HOUR, SCHEDULE_UTC_MINUTE, 0)
            .unwrap(),
        Utc,
    );
    let next_run = if today_run > now {
        today_run
    } else {
        today_run + ChronoDuration::days(1)
    };
    let tehran_next = next_run.with_timezone(&Tehran);
    let last_updated_str = tehran_now.format("%a, %d %b %Y %H:%M").to_string();
    let next_update_str = tehran_next.format("%a, %d %b %Y %H:%M").to_string();

    fn encode_badge_label(s: &str) -> String {
        s.replace(' ', "%20")
            .replace(':', "%3A")
            .replace(',', "%2C")
            .replace('+', "%2B")
            .replace('(', "%28")
            .replace(')', "%29")
    }

    let last_badge_label = encode_badge_label(&format!("{} (UTC+3:30)", last_updated_str));
    let next_badge_label = encode_badge_label(&format!("{} (UTC+3:30)", next_update_str));

    let last_badge = format!("<img src=\"https://img.shields.io/badge/Last_Update-{}-966600\" />", last_badge_label);
    let next_badge = format!("<img src=\"https://img.shields.io/badge/Next_Update-{}-966600\" />", next_badge_label);
    let active_badge = format!("<img src=\"https://img.shields.io/badge/validated_proxies-{}-966600\" />", total_active);
    let countries_badge = format!("<img src=\"https://img.shields.io/badge/Countries-{}-966600\" />", total_countries);

    writeln!(
        file,
        r##"<p align="left">
  <img src="https://latex.codecogs.com/svg.image?\huge&space;{{\color{{&hash;C39026}}\mathrm{{PR}}{{\color{{&hash;966600}}\O}}\mathrm{{XY}}\;\mathrm{{IP}}}}" width="280px" </p><br/>

> [!WARNING]
>
> <p><b>Daily Fresh Proxies</b></p>
>
> A curated list of <b>high-quality</b>, fully-tested proxies sourced from reputable ISPs and major global data centers (e.g., Google, Amazon, Cloudflare, OVH, Hetzner, and others)
>
> <br/>
>
> <p><b>Auto-Updated Daily</b></p>
>
> {last}  
> {next}
>
> <br/>
>
> <p><b>Overview</b></p>  
>
> {active}  
> {countries}  
>
> <br><br/>  
"##,
        last = last_badge,
        next = next_badge,
        active = active_badge,
        countries = countries_badge,
    )?;

    let top_providers = ["Google", "Amazon", "Cloudflare", "OVH", "Hetzner"];

    let mut provider_buckets: HashMap<&str, Vec<ProxyInfo>> = HashMap::new();
    for prov in top_providers.iter() {
        provider_buckets.insert(prov, Vec::new());
    }

    for proxies in proxies_by_country.values() {
        for info in proxies.iter() {
            for prov in top_providers.iter() {
                if info.isp.to_lowercase().contains(&prov.to_lowercase()) {
                    if let Some(vec) = provider_buckets.get_mut(prov) {
                        vec.push(info.clone());
                    }
                }
            }
        }
    }

    for prov in top_providers.iter() {
        if let Some(list) = provider_buckets.get(prov) {
            if !list.is_empty() {
                let provider_logo = generate_provider_logo_html(prov);
                let provider_title = match provider_logo {
                    Some(ref html) => format!("{} {}", html, prov),
                    None => prov.to_string(),
                };
                writeln!(file, "## {} ({})", provider_title, list.len())?;
                writeln!(file, "<details>")?;
                writeln!(file, "<summary>Click to expand</summary>\n")?;
                writeln!(file, "|   IP   |   ISP    |   Location   |  Risk Score  |")?;
                writeln!(file, "|:-------|:---------|:------------:|:------------:|")?;
                let mut sorted = list.clone();
                sorted.sort_by_key(|info| (info.fraud_score < 0, info.fraud_score));
                for info in sorted.iter() {
                    let location = format!("{}, {}", escape_md_cell(&info.region), escape_md_cell(&info.city));
                    let badge = risk_badge_html(info.fraud_score);
                    writeln!(file, "| <pre><code>{}</code></pre> | {} | {} | {} |", info.ip, escape_md_cell(&info.isp), location, badge)?;
                }
                writeln!(file, "\n</details>\n\n---\n")?;
            }
        }
    }

    for (country_code, proxies) in proxies_by_country.iter() {
        let mut sorted_proxies = proxies.clone();
        sorted_proxies.sort_by_key(|info| (info.fraud_score < 0, info.fraud_score));
        let flag = generate_country_flag_emoji(country_code);
        let name = get_country_name(country_code);

        writeln!(file, "## {} {} ({} proxies)", flag, name, sorted_proxies.len())?;
        writeln!(file, "<details>")?;
        writeln!(file, "<summary>Click to expand</summary>\n")?;
        writeln!(file, "|   IP   |   ISP   |   Location   |  Risk Score  |")?;
        writeln!(file, "|:-------|:--------|:------------:|:------------:|")?;

        for info in sorted_proxies.iter() {
            let location = format!("{}, {}", escape_md_cell(&info.region), escape_md_cell(&info.city));
            let badge = risk_badge_html(info.fraud_score);
            writeln!(file, "| <pre><code>{}</code></pre> | {} | {} | {} |", info.ip, escape_md_cell(&info.isp), location, badge)?;
        }
        writeln!(file, "\n</details>\n\n---\n")?;
    }

if !proxies_by_country.is_empty() {
    writeln!(
        file,
        r##"> <br/>
>
> <p><b>🪶 Credits</b></p>
>
> [<img src="https://img.shields.io/badge/Founder_%26_Owner-NiREvil-966600" />](https://github.com/NiREvil)  
> [<img src="https://img.shields.io/badge/Development_%26_Maintenance-Diana--Cl-966600" />](https://github.com/Diana-Cl)     
> [<img src="https://img.shields.io/badge/IP_Risk_API_%26_Contributions-Mehdi_Hexing-966600" />](https://github.com/mehdi-hexing/Cloudflare-Scamalytics)    
>
> <br/>
"##
    )?;
}
    atomic_write(output_file, &file)?;
    println!("💠 Markdown report refreshed at {}", output_file);
    Ok(())
}

fn generate_provider_logo_html(isp: &str) -> Option<String> {
    let mapping = [
        ("Google", "google.com"),
        ("Amazon", "amazon.com"),
        ("Cloudflare", "cloudflare.com"),
        ("Hetzner", "hetzner.com"),
        ("Hostinger", "hostinger.com"),
        ("OVH", "ovhcloud.com"),
        ("DigitalOcean", "digitalocean.com"),
        ("Vultr", "vultr.com"),
    ];

    for (kw, domain) in mapping.iter() {
        if isp.to_lowercase().contains(&kw.to_lowercase()) {
            return Some(format!(
                "<img alt=\"{}\" src=\"https://www.google.com/s2/favicons?sz=24&domain_url={}\" />",
                isp, domain
            ));
        }
    }
    None
}

fn generate_country_flag_emoji(code: &str) -> String {
    code.chars()
        .filter_map(|c| {
            if c.is_ascii_alphabetic() {
                Some(char::from_u32(0x1F1E6 + (c.to_ascii_uppercase() as u32 - 'A' as u32)).unwrap())
            } else {
                None
            }
        })
        .collect()
}

fn get_country_name(code: &str) -> String {
    match code.to_uppercase().as_str() {
        "AE" => "United Arab Emirates".to_string(),
        "AL" => "Albania".to_string(),
        "AM" => "Armenia".to_string(),
        "AR" => "Argentina".to_string(),
        "AT" => "Austria".to_string(),
        "AU" => "Australia".to_string(),
        "AZ" => "Azerbaijan".to_string(),
        "BE" => "Belgium".to_string(),
        "BG" => "Bulgaria".to_string(),
        "BR" => "Brazil".to_string(),
        "CA" => "Canada".to_string(),
        "CH" => "Switzerland".to_string(),
        "CL" => "Chile".to_string(),
        "CN" => "China".to_string(),
        "CO" => "Colombia".to_string(),
        "CY" => "Cyprus".to_string(),
        "CZ" => "Czech Republic".to_string(),
        "DE" => "Germany".to_string(),
        "DK" => "Denmark".to_string(),
        "EE" => "Estonia".to_string(),
        "EG" => "Egypt".to_string(),
        "ES" => "Spain".to_string(),
        "FI" => "Finland".to_string(),
        "FR" => "France".to_string(),
        "GB" => "United Kingdom".to_string(),
        "GE" => "Georgia".to_string(),
        "GR" => "Greece".to_string(),
        "HK" => "Hong Kong".to_string(),
        "HU" => "Hungary".to_string(),
        "ID" => "Indonesia".to_string(),
        "IE" => "Ireland".to_string(),
        "IL" => "Israel".to_string(),
        "IN" => "India".to_string(),
        "IR" => "Iran".to_string(),
        "IT" => "Italy".to_string(),
        "JP" => "Japan".to_string(),
        "KR" => "South Korea".to_string(),
        "KZ" => "Kazakhstan".to_string(),
        "LT" => "Lithuania".to_string(),
        "LU" => "Luxembourg".to_string(),
        "LV" => "Latvia".to_string(),
        "MD" => "Moldova".to_string(),
        "MU" => "Mauritius".to_string(),
        "MX" => "Mexico".to_string(),
        "MY" => "Malaysia".to_string(),
        "NL" => "Netherlands".to_string(),
        "NO" => "Norway".to_string(),
        "NZ" => "New Zealand".to_string(),
        "PH" => "Philippines".to_string(),
        "PL" => "Poland".to_string(),
        "PR" => "Puerto Rico".to_string(),
        "PT" => "Portugal".to_string(),
        "QA" => "Qatar".to_string(),
        "RO" => "Romania".to_string(),
        "RS" => "Serbia".to_string(),
        "RU" => "Russia".to_string(),
        "SA" => "Saudi Arabia".to_string(),
        "SE" => "Sweden".to_string(),
        "SG" => "Singapore".to_string(),
        "SK" => "Slovakia".to_string(),
        "TH" => "Thailand".to_string(),
        "TR" => "Turkey".to_string(),
        "TW" => "Taiwan".to_string(),
        "UA" => "Ukraine".to_string(),
        "US" => "United States".to_string(),
        "UZ" => "Uzbekistan".to_string(),
        "VN" => "Vietnam".to_string(),
        "ZA" => "South Africa".to_string(),
        "AD" => "Andorra".to_string(),
        "AF" => "Afghanistan".to_string(),
        "BA" => "Bosnia and Herzegovina".to_string(),
        "BD" => "Bangladesh".to_string(),
        "BH" => "Bahrain".to_string(),
        "BO" => "Bolivia".to_string(),
        "BY" => "Belarus".to_string(),
        "CR" => "Costa Rica".to_string(),
        "DO" => "Dominican Republic".to_string(),
        "DZ" => "Algeria".to_string(),
        "EC" => "Ecuador".to_string(),
        "GH" => "Ghana".to_string(),
        "GT" => "Guatemala".to_string(),
        "HR" => "Croatia".to_string(),
        "IQ" => "Iraq".to_string(),
        "IS" => "Iceland".to_string(),
        "JO" => "Jordan".to_string(),
        "KE" => "Kenya".to_string(),
        "KG" => "Kyrgyzstan".to_string(),
        "KH" => "Cambodia".to_string(),
        "KW" => "Kuwait".to_string(),
        "LB" => "Lebanon".to_string(),
        "LK" => "Sri Lanka".to_string(),
        "MA" => "Morocco".to_string(),
        "MM" => "Myanmar".to_string(),
        "MN" => "Mongolia".to_string(),
        "NG" => "Nigeria".to_string(),
        "NP" => "Nepal".to_string(),
        "OM" => "Oman".to_string(),
        "PA" => "Panama".to_string(),
        "PE" => "Peru".to_string(),
        "PK" => "Pakistan".to_string(),
        "PS" => "Palestine".to_string(),
        "PY" => "Paraguay".to_string(),
        "SY" => "Syria".to_string(),
        "TJ" => "Tajikistan".to_string(),
        "TN" => "Tunisia".to_string(),
        "UY" => "Uruguay".to_string(),
        "VE" => "Venezuela".to_string(),
        "XK" => "Kosovo".to_string(),
        _ => code.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn refused_connect_is_endpoint_dead() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let started = Instant::now();
        let result = raw_socket_request("example.com", "/", "127.0.0.1", port).await;
        assert_eq!(result.unwrap_err(), RequestError::EndpointDead);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn silent_server_times_out_as_endpoint_dead() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _held = listener.accept().await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let started = Instant::now();
        let result = raw_socket_request("example.com", "/", "127.0.0.1", port).await;
        assert_eq!(result.unwrap_err(), RequestError::EndpointDead);
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(TIMEOUT_SECONDS));
        assert!(elapsed < Duration::from_secs(TIMEOUT_SECONDS + 2));
    }

    #[test]
    fn sanitize_country_never_panics_on_multibyte() {
        assert_eq!(sanitize_country("de"), "DE");
        assert_eq!(sanitize_country("DEU"), "DE");
        assert_eq!(sanitize_country("ééé"), "XX");
        assert_eq!(sanitize_country(""), "XX");
        assert_eq!(sanitize_country("T1"), "T1");
    }

    #[test]
    fn public_ip_validation() {
        assert!(is_public_ip("1.1.1.1"));
        assert!(!is_public_ip("192.168.1.1"));
        assert!(!is_public_ip("100.64.0.1"));
        assert!(!is_public_ip("0.0.0.0"));
        assert!(!is_public_ip("not-an-ip"));
        assert!(valid_out_ip("8.8.8.8", "1.2.3.4"));
        assert!(!valid_out_ip("1.2.3.4", "1.2.3.4"));
    }

    #[test]
    fn chunked_body_decodes() {
        assert_eq!(decode_chunked("4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n"), "Wikipedia");
        assert_eq!(decode_chunked("garbage"), "");
    }

    #[test]
    fn markdown_cells_are_escaped() {
        assert_eq!(escape_md_cell("a|b\n<script>"), "a\\|b &lt;script&gt;");
    }

    #[test]
    fn unknown_score_badge_is_na() {
        assert!(risk_badge_html(-1).contains("N%2FA"));
        assert!(risk_badge_html(42).contains("-42-"));
    }

    #[test]
    fn risk_cache_respects_ttl() {
        let mut cache = HashMap::new();
        cache.insert(
            "1.1.1.1".to_string(),
            CachedRisk { score: 10, risk: "low".to_string(), checked_at: 1_000_000 },
        );
        assert!(cache_lookup(&cache, "1.1.1.1", 1_000_000 + 3600).is_some());
        assert!(cache_lookup(&cache, "1.1.1.1", 1_000_000 + RISK_CACHE_TTL_SECONDS).is_none());
        assert!(cache_lookup(&cache, "8.8.8.8", 1_000_000).is_none());
    }

    #[test]
    fn atomic_write_replaces_file() {
        let dir = std::env::temp_dir().join("rscanner-atomic-test");
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("out.txt");
        let path_str = path.to_str().unwrap();
        atomic_write(path_str, b"first").unwrap();
        atomic_write(path_str, b"second").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second");
        assert!(!dir.join("out.txt.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_clients_build() {
        assert!(risk_client().is_some());
        assert!(risk_client().is_some());
        assert!(tls_connector().is_ok());
        assert!(tls_connector().is_ok());
    }
}
