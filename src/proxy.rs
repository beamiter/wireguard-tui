use crate::commands::{CommandExecutor, IpFamily};
use crate::config::{normalize_routing_cidr, validate_interface_name, ProxyConfig, ProxyMode};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

pub const DIRECT_ROUTING_TABLE: u32 = 51821;
pub const DIRECT_RULE_PRIORITY: u32 = 5200;
pub const PROXY_ROUTING_TABLE: u32 = 51822;
pub const PROXY_RULE_PRIORITY: u32 = 5190;

const EMBEDDED_CN_IPV4: &str = include_str!("data/cn_ipv4.txt");
const EMBEDDED_CN_IPV6: &str = include_str!("data/cn_ipv6.txt");

const APNIC_DELEGATED_URL: &str = "https://ftp.apnic.net/apnic/stats/apnic/delegated-apnic-latest";
const CN_IPV4_CACHE_FILE: &str = "cn_ipv4.txt";
const CN_IPV6_CACHE_FILE: &str = "cn_ipv6.txt";
const MAX_CACHE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_APNIC_DOWNLOAD_BYTES: usize = 16 * 1024 * 1024;
const MIN_APNIC_CN_IPV4_ENTRIES: usize = 1000;
const MAX_CLEANUP_RULES_PER_TABLE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChinaIpSource {
    BuiltIn,
    Cached,
}

impl ChinaIpSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltIn => "Built-in",
            Self::Cached => "APNIC cache",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChinaIpSummary {
    pub source: ChinaIpSource,
    pub ipv4_count: usize,
    pub ipv6_count: usize,
}

#[derive(Debug, Clone)]
pub struct ChinaIpDatabase {
    pub source: ChinaIpSource,
    pub ipv4: Vec<Ipv4Cidr>,
    pub ipv6: Vec<Ipv6Cidr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv4Cidr {
    pub network: u32,
    pub prefix: u8,
}

impl Ipv4Cidr {
    pub fn new(addr: u32, prefix: u8) -> Result<Self> {
        if prefix == 0 || prefix > 32 {
            bail!("IPv4 CIDR prefix must be between 1 and 32");
        }
        let mask = !0_u32 << (32 - prefix);
        Ok(Self {
            network: addr & mask,
            prefix,
        })
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let (addr, prefix) = raw
            .trim()
            .split_once('/')
            .ok_or_else(|| anyhow!("missing IPv4 CIDR prefix"))?;
        let ip: Ipv4Addr = addr
            .parse()
            .map_err(|_| anyhow!("invalid IPv4 address in CIDR"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| anyhow!("invalid IPv4 prefix length"))?;
        Self::new(u32::from(ip), prefix)
    }

    #[cfg(test)]
    pub fn contains_ip(self, ip: Ipv4Addr) -> bool {
        let mask = !0_u32 << (32 - self.prefix);
        (u32::from(ip) & mask) == self.network
    }

    pub fn is_global_routable(self) -> bool {
        let ip = Ipv4Addr::from(self.network);
        let [a, b, c, _] = ip.octets();
        !(a == 0
            || a == 10
            || (a == 100 && (64..=127).contains(&b))
            || a == 127
            || (a == 169 && b == 254)
            || (a == 172 && (16..=31).contains(&b))
            || (a == 192 && b == 0 && (c == 0 || c == 2))
            || (a == 192 && b == 168)
            || (a == 198 && (b == 18 || b == 19))
            || (a == 198 && b == 51 && c == 100)
            || (a == 203 && b == 0 && c == 113)
            || a >= 224)
    }

    fn contains_cidr(self, other: Self) -> bool {
        if self.prefix > other.prefix {
            return false;
        }
        let mask = !0_u32 << (32 - self.prefix);
        (other.network & mask) == self.network
    }

    fn merge_sibling(self, other: Self) -> Option<Self> {
        if self.prefix != other.prefix || self.prefix <= 1 {
            return None;
        }
        let bit = 1_u32 << (32 - self.prefix);
        if (self.network ^ other.network) == bit {
            Some(Self {
                network: self.network & !bit,
                prefix: self.prefix - 1,
            })
        } else {
            None
        }
    }

    pub fn format_cidr(self) -> String {
        format!("{}/{}", Ipv4Addr::from(self.network), self.prefix)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ipv6Cidr {
    pub network: u128,
    pub prefix: u8,
}

impl Ipv6Cidr {
    pub fn new(addr: u128, prefix: u8) -> Result<Self> {
        if prefix == 0 || prefix > 128 {
            bail!("IPv6 CIDR prefix must be between 1 and 128");
        }
        let mask = !0_u128 << (128 - prefix);
        Ok(Self {
            network: addr & mask,
            prefix,
        })
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let (addr, prefix) = raw
            .trim()
            .split_once('/')
            .ok_or_else(|| anyhow!("missing IPv6 CIDR prefix"))?;
        let ip: Ipv6Addr = addr
            .parse()
            .map_err(|_| anyhow!("invalid IPv6 address in CIDR"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| anyhow!("invalid IPv6 prefix length"))?;
        Self::new(u128::from(ip), prefix)
    }

    pub fn is_global_routable(self) -> bool {
        // Global Unicast IPv6 space is 2000::/3 (first 3 bits == 001).
        (self.network >> 125) == 0b001 && self.prefix >= 3
    }

    fn contains_cidr(self, other: Self) -> bool {
        if self.prefix > other.prefix {
            return false;
        }
        let mask = !0_u128 << (128 - self.prefix);
        (other.network & mask) == self.network
    }

    fn merge_sibling(self, other: Self) -> Option<Self> {
        if self.prefix != other.prefix || self.prefix <= 1 {
            return None;
        }
        let bit = 1_u128 << (128 - self.prefix);
        if (self.network ^ other.network) == bit {
            Some(Self {
                network: self.network & !bit,
                prefix: self.prefix - 1,
            })
        } else {
            None
        }
    }

    pub fn format_cidr(self) -> String {
        format!("{}/{}", Ipv6Addr::from(self.network), self.prefix)
    }
}

pub fn collapse_ipv4_cidrs(mut cidrs: Vec<Ipv4Cidr>) -> Vec<Ipv4Cidr> {
    cidrs.sort_unstable();
    let mut stack: Vec<Ipv4Cidr> = Vec::with_capacity(cidrs.len());
    for cidr in cidrs {
        if stack.last().is_some_and(|prev| prev.contains_cidr(cidr)) {
            continue;
        }
        stack.push(cidr);
        while stack.len() >= 2 {
            let right = stack[stack.len() - 1];
            let left = stack[stack.len() - 2];
            if let Some(merged) = left.merge_sibling(right) {
                stack.pop();
                stack.pop();
                stack.push(merged);
            } else {
                break;
            }
        }
    }
    stack
}

pub fn collapse_ipv6_cidrs(mut cidrs: Vec<Ipv6Cidr>) -> Vec<Ipv6Cidr> {
    cidrs.sort_unstable();
    let mut stack: Vec<Ipv6Cidr> = Vec::with_capacity(cidrs.len());
    for cidr in cidrs {
        if stack.last().is_some_and(|prev| prev.contains_cidr(cidr)) {
            continue;
        }
        stack.push(cidr);
        while stack.len() >= 2 {
            let right = stack[stack.len() - 1];
            let left = stack[stack.len() - 2];
            if let Some(merged) = left.merge_sibling(right) {
                stack.pop();
                stack.pop();
                stack.push(merged);
            } else {
                break;
            }
        }
    }
    stack
}

impl ChinaIpDatabase {
    pub fn embedded() -> Self {
        let ipv4 = parse_ipv4_cidr_lines(EMBEDDED_CN_IPV4)
            .expect("embedded CN IPv4 CIDR dataset must be valid");
        let ipv6 = parse_ipv6_cidr_lines(EMBEDDED_CN_IPV6)
            .expect("embedded CN IPv6 CIDR dataset must be valid");
        Self {
            source: ChinaIpSource::BuiltIn,
            ipv4,
            ipv6,
        }
    }

    pub fn load(config_dir: &Path) -> Self {
        let v4_path = config_dir.join(CN_IPV4_CACHE_FILE);
        let v6_path = config_dir.join(CN_IPV6_CACHE_FILE);
        if let Ok(v4_text) = read_private_cache_file(&v4_path) {
            if let Ok(ipv4) = parse_ipv4_cidr_lines(&v4_text) {
                if ipv4.len() >= MIN_APNIC_CN_IPV4_ENTRIES {
                    let ipv6 = read_private_cache_file(&v6_path)
                        .ok()
                        .and_then(|text| parse_ipv6_cidr_lines(&text).ok())
                        .unwrap_or_default();
                    return Self {
                        source: ChinaIpSource::Cached,
                        ipv4,
                        ipv6,
                    };
                }
            }
        }
        Self::embedded()
    }

    pub fn summary(&self) -> ChinaIpSummary {
        ChinaIpSummary {
            source: self.source,
            ipv4_count: self.ipv4.len(),
            ipv6_count: self.ipv6.len(),
        }
    }

    pub fn load_summary(config_dir: &Path) -> ChinaIpSummary {
        Self::load(config_dir).summary()
    }

    pub async fn update_from_apnic(config_dir: PathBuf) -> Result<ChinaIpSummary> {
        const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
        const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);

        let client = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("failed to build HTTP client for APNIC update")?;
        let mut response = client
            .get(APNIC_DELEGATED_URL)
            .send()
            .await
            .context("failed to download APNIC delegated statistics")?
            .error_for_status()
            .context("APNIC server returned an error status")?;

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .context("failed to read APNIC delegated statistics")?
        {
            if body.len().saturating_add(chunk.len()) > MAX_APNIC_DOWNLOAD_BYTES {
                bail!("APNIC response exceeded the 16 MiB safety limit");
            }
            body.extend_from_slice(&chunk);
        }
        let text = std::str::from_utf8(&body)
            .context("APNIC delegated statistics response was not valid UTF-8")?;
        let (ipv4, ipv6) = parse_apnic_cn_cidrs(text)?;
        if ipv4.len() < MIN_APNIC_CN_IPV4_ENTRIES {
            bail!(
                "APNIC response contained only {} CN IPv4 entries (expected at least {MIN_APNIC_CN_IPV4_ENTRIES})",
                ipv4.len()
            );
        }

        let summary = ChinaIpSummary {
            source: ChinaIpSource::Cached,
            ipv4_count: ipv4.len(),
            ipv6_count: ipv6.len(),
        };

        let v4_text = format_ipv4_lines(&ipv4);
        let v6_text = format_ipv6_lines(&ipv6);
        tokio::task::spawn_blocking(move || -> Result<()> {
            atomic_write_private_file(&config_dir.join(CN_IPV4_CACHE_FILE), v4_text.as_bytes())
                .context("failed to save cached China IPv4 CIDR list")?;
            atomic_write_private_file(&config_dir.join(CN_IPV6_CACHE_FILE), v6_text.as_bytes())
                .context("failed to save cached China IPv6 CIDR list")?;
            Ok(())
        })
        .await
        .context("CN CIDR save worker stopped unexpectedly")??;

        Ok(summary)
    }

    pub fn reset_to_builtin(config_dir: &Path) -> Result<ChinaIpSummary> {
        for filename in [CN_IPV4_CACHE_FILE, CN_IPV6_CACHE_FILE] {
            let path = config_dir.join(filename);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to remove {}", path.display()));
                }
            }
        }
        Ok(Self::embedded().summary())
    }
}

pub fn parse_apnic_cn_cidrs(delegated: &str) -> Result<(Vec<Ipv4Cidr>, Vec<Ipv6Cidr>)> {
    let mut ipv4 = Vec::new();
    let mut ipv6 = Vec::new();

    for line in delegated.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split('|');
        let Some(_registry) = parts.next() else {
            continue;
        };
        let Some(country) = parts.next() else {
            continue;
        };
        if country != "CN" {
            continue;
        }
        let Some(kind) = parts.next() else {
            continue;
        };
        let Some(start) = parts.next() else {
            continue;
        };
        let Some(value) = parts.next() else {
            continue;
        };
        let _date = parts.next();
        let Some(status) = parts.next() else {
            continue;
        };
        if !matches!(status, "allocated" | "assigned") {
            continue;
        }

        match kind {
            "ipv4" => {
                let start_ip: Ipv4Addr = start
                    .parse()
                    .with_context(|| format!("invalid APNIC IPv4 start address: {start}"))?;
                let count: u32 = value
                    .parse()
                    .with_context(|| format!("invalid APNIC IPv4 host count: {value}"))?;
                if count == 0 {
                    continue;
                }
                decompose_ipv4_range(u32::from(start_ip), count, &mut ipv4);
            }
            "ipv6" => {
                let start_ip: Ipv6Addr = start
                    .parse()
                    .with_context(|| format!("invalid APNIC IPv6 prefix: {start}"))?;
                let prefix: u8 = value
                    .parse()
                    .with_context(|| format!("invalid APNIC IPv6 prefix length: {value}"))?;
                if let Ok(cidr) = Ipv6Cidr::new(u128::from(start_ip), prefix) {
                    if cidr.is_global_routable() {
                        ipv6.push(cidr);
                    }
                }
            }
            _ => {}
        }
    }

    Ok((collapse_ipv4_cidrs(ipv4), collapse_ipv6_cidrs(ipv6)))
}

fn decompose_ipv4_range(start: u32, count: u32, output: &mut Vec<Ipv4Cidr>) {
    let mut current = u64::from(start);
    let end = current.saturating_add(u64::from(count)).min(1_u64 << 32);
    while current < end {
        let remaining = end - current;
        let align_bits = if current == 0 {
            32
        } else {
            current.trailing_zeros().min(32)
        };
        let max_size_bits = 63 - remaining.leading_zeros();
        let block_bits = align_bits.min(max_size_bits);
        let prefix = (32 - block_bits) as u8;
        if let Ok(cidr) = Ipv4Cidr::new(current as u32, prefix) {
            if cidr.is_global_routable() {
                output.push(cidr);
            }
        }
        current += 1_u64 << block_bits;
    }
}

fn parse_ipv4_cidr_lines(content: &str) -> Result<Vec<Ipv4Cidr>> {
    let mut cidrs = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cidr = Ipv4Cidr::parse(trimmed)?;
        if cidr.is_global_routable() {
            cidrs.push(cidr);
        }
    }
    Ok(collapse_ipv4_cidrs(cidrs))
}

fn parse_ipv6_cidr_lines(content: &str) -> Result<Vec<Ipv6Cidr>> {
    let mut cidrs = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cidr = Ipv6Cidr::parse(trimmed)?;
        if cidr.is_global_routable() {
            cidrs.push(cidr);
        }
    }
    Ok(collapse_ipv6_cidrs(cidrs))
}

fn format_ipv4_lines(cidrs: &[Ipv4Cidr]) -> String {
    let mut output = String::with_capacity(cidrs.len() * 18);
    for cidr in cidrs {
        let _ = writeln!(output, "{}", cidr.format_cidr());
    }
    output
}

fn format_ipv6_lines(cidrs: &[Ipv6Cidr]) -> String {
    let mut output = String::with_capacity(cidrs.len() * 24);
    for cidr in cidrs {
        let _ = writeln!(output, "{}", cidr.format_cidr());
    }
    output
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultGateway {
    pub via: Option<IpAddr>,
    pub dev: String,
    pub onlink: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoutingRuntimeState {
    pub inspected: bool,
    pub direct_v4_active: bool,
    pub direct_v6_active: bool,
    pub proxy_v4_active: bool,
    pub proxy_v6_active: bool,
}

impl RoutingRuntimeState {
    pub fn is_split_active(&self) -> bool {
        self.direct_v4_active
            || self.direct_v6_active
            || self.proxy_v4_active
            || self.proxy_v6_active
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyRoutingReport {
    pub mode: ProxyMode,
    pub direct_v4_routes: usize,
    pub direct_v6_routes: usize,
    pub proxy_v4_routes: usize,
    pub proxy_v6_routes: usize,
    pub ipv6_skipped_no_gateway: bool,
}

impl ApplyRoutingReport {
    pub fn summary_text(&self) -> String {
        match self.mode {
            ProxyMode::Global => "Global mode (all traffic via VPN)".to_string(),
            ProxyMode::BypassCn | ProxyMode::Custom => {
                let mut parts = Vec::new();
                if self.direct_v4_routes > 0 {
                    parts.push(format!("{} IPv4 direct", self.direct_v4_routes));
                }
                if self.direct_v6_routes > 0 {
                    parts.push(format!("{} IPv6 direct", self.direct_v6_routes));
                }
                let proxy_total = self.proxy_v4_routes + self.proxy_v6_routes;
                if proxy_total > 0 {
                    parts.push(format!("{proxy_total} forced VPN"));
                }
                if parts.is_empty() {
                    format!("{} (no split routes)", self.mode.short_label())
                } else {
                    format!("{}: {}", self.mode.short_label(), parts.join(", "))
                }
            }
        }
    }
}

pub struct ProxyRouter;

impl ProxyRouter {
    pub async fn apply(
        interface: &str,
        config: &ProxyConfig,
        config_dir: &Path,
    ) -> Result<ApplyRoutingReport> {
        validate_interface_name(interface)?;
        let interface = interface.to_string();
        let config = config.clone();
        let config_dir = config_dir.to_path_buf();
        tokio::task::spawn_blocking(move || Self::apply_blocking(&interface, &config, &config_dir))
            .await
            .context("proxy routing worker stopped unexpectedly")?
    }

    pub async fn teardown() -> Result<()> {
        tokio::task::spawn_blocking(Self::teardown_blocking)
            .await
            .context("proxy routing teardown worker stopped unexpectedly")?
    }

    pub async fn inspect_runtime_state() -> RoutingRuntimeState {
        tokio::task::spawn_blocking(Self::inspect_runtime_state_blocking)
            .await
            .unwrap_or_default()
    }

    fn inspect_runtime_state_blocking() -> RoutingRuntimeState {
        let v4_direct = CommandExecutor::query_ip(
            IpFamily::V4,
            &["rule", "show", "table", &DIRECT_ROUTING_TABLE.to_string()],
        );
        let v4_proxy = CommandExecutor::query_ip(
            IpFamily::V4,
            &["rule", "show", "table", &PROXY_ROUTING_TABLE.to_string()],
        );
        let v6_direct = CommandExecutor::query_ip(
            IpFamily::V6,
            &["rule", "show", "table", &DIRECT_ROUTING_TABLE.to_string()],
        );
        let v6_proxy = CommandExecutor::query_ip(
            IpFamily::V6,
            &["rule", "show", "table", &PROXY_ROUTING_TABLE.to_string()],
        );

        let inspected = v4_direct.is_ok() || v4_proxy.is_ok();
        RoutingRuntimeState {
            inspected,
            direct_v4_active: v4_direct
                .ok()
                .is_some_and(|output| !parse_rule_priorities(&output).is_empty()),
            direct_v6_active: v6_direct
                .ok()
                .is_some_and(|output| !parse_rule_priorities(&output).is_empty()),
            proxy_v4_active: v4_proxy
                .ok()
                .is_some_and(|output| !parse_rule_priorities(&output).is_empty()),
            proxy_v6_active: v6_proxy
                .ok()
                .is_some_and(|output| !parse_rule_priorities(&output).is_empty()),
        }
    }

    fn apply_blocking(
        interface: &str,
        config: &ProxyConfig,
        config_dir: &Path,
    ) -> Result<ApplyRoutingReport> {
        // Always start from a clean slate so mode switches and crash recovery are atomic.
        Self::teardown_blocking()?;

        if config.mode == ProxyMode::Global {
            return Ok(ApplyRoutingReport {
                mode: ProxyMode::Global,
                direct_v4_routes: 0,
                direct_v6_routes: 0,
                proxy_v4_routes: 0,
                proxy_v6_routes: 0,
                ipv6_skipped_no_gateway: false,
            });
        }

        let (mut direct_v4, mut direct_v6) = if config.mode == ProxyMode::BypassCn {
            let db = ChinaIpDatabase::load(config_dir);
            let ipv6 = if config.bypass_ipv6 {
                db.ipv6
            } else {
                Vec::new()
            };
            (db.ipv4, ipv6)
        } else {
            (Vec::new(), Vec::new())
        };

        let (custom_direct_v4, custom_direct_v6) = split_custom_cidrs(&config.direct_cidrs)?;
        direct_v4.extend(custom_direct_v4);
        direct_v6.extend(custom_direct_v6);
        let direct_v4 = collapse_ipv4_cidrs(direct_v4);
        let direct_v6 = collapse_ipv6_cidrs(direct_v6);

        let (proxy_v4, proxy_v6) = split_custom_cidrs(&config.proxy_cidrs)?;

        let result = (|| -> Result<ApplyRoutingReport> {
            let mut installed_direct_v4 = 0usize;
            let mut installed_direct_v6 = 0usize;
            let mut ipv6_skipped_no_gateway = false;

            if !direct_v4.is_empty() {
                let output = CommandExecutor::query_ip(
                    IpFamily::V4,
                    &["route", "show", "table", "main", "default"],
                )
                .context("failed to inspect physical IPv4 default gateway")?;
                let gateway =
                    parse_default_gateway(&output, interface, false).ok_or_else(|| {
                        anyhow!("no physical IPv4 default gateway found in the main routing table")
                    })?;
                let batch = build_direct_v4_batch(&direct_v4, &gateway);
                CommandExecutor::apply_ip_batch(
                    IpFamily::V4,
                    batch.as_bytes(),
                    "install IPv4 direct bypass routes",
                )?;
                installed_direct_v4 = direct_v4.len();
            }

            if !direct_v6.is_empty() {
                let v6_gateway = CommandExecutor::query_ip(
                    IpFamily::V6,
                    &["route", "show", "table", "main", "default"],
                )
                .ok()
                .and_then(|output| parse_default_gateway(&output, interface, true));
                if let Some(gateway) = v6_gateway {
                    let batch = build_direct_v6_batch(&direct_v6, &gateway);
                    CommandExecutor::apply_ip_batch(
                        IpFamily::V6,
                        batch.as_bytes(),
                        "install IPv6 direct bypass routes",
                    )?;
                    installed_direct_v6 = direct_v6.len();
                } else {
                    ipv6_skipped_no_gateway = true;
                }
            }

            let mut installed_proxy_v4 = 0usize;
            let mut installed_proxy_v6 = 0usize;
            if !proxy_v4.is_empty() || !proxy_v6.is_empty() {
                let fwmark = CommandExecutor::get_vpn_fwmark(interface).ok().flatten();
                if !proxy_v4.is_empty() {
                    let batch = build_proxy_v4_batch(&proxy_v4, interface, fwmark);
                    CommandExecutor::apply_ip_batch(
                        IpFamily::V4,
                        batch.as_bytes(),
                        "install IPv4 forced-proxy routes",
                    )?;
                    installed_proxy_v4 = proxy_v4.len();
                }
                if !proxy_v6.is_empty() {
                    let batch = build_proxy_v6_batch(&proxy_v6, interface, fwmark);
                    CommandExecutor::apply_ip_batch(
                        IpFamily::V6,
                        batch.as_bytes(),
                        "install IPv6 forced-proxy routes",
                    )?;
                    installed_proxy_v6 = proxy_v6.len();
                }
            }

            Ok(ApplyRoutingReport {
                mode: config.mode,
                direct_v4_routes: installed_direct_v4,
                direct_v6_routes: installed_direct_v6,
                proxy_v4_routes: installed_proxy_v4,
                proxy_v6_routes: installed_proxy_v6,
                ipv6_skipped_no_gateway,
            })
        })();

        if result.is_err() {
            let _ = Self::teardown_blocking();
        }
        result
    }

    fn teardown_blocking() -> Result<()> {
        for family in [IpFamily::V4, IpFamily::V6] {
            let direct_prefs = CommandExecutor::query_ip(
                family,
                &["rule", "show", "table", &DIRECT_ROUTING_TABLE.to_string()],
            )
            .ok()
            .map(|output| parse_rule_priorities(&output))
            .unwrap_or_default();
            let proxy_prefs = CommandExecutor::query_ip(
                family,
                &["rule", "show", "table", &PROXY_ROUTING_TABLE.to_string()],
            )
            .ok()
            .map(|output| parse_rule_priorities(&output))
            .unwrap_or_default();

            let has_direct_routes = CommandExecutor::query_ip(
                family,
                &["route", "show", "table", &DIRECT_ROUTING_TABLE.to_string()],
            )
            .ok()
            .is_some_and(|output| !output.trim().is_empty());
            let has_proxy_routes = CommandExecutor::query_ip(
                family,
                &["route", "show", "table", &PROXY_ROUTING_TABLE.to_string()],
            )
            .ok()
            .is_some_and(|output| !output.trim().is_empty());

            if direct_prefs.is_empty()
                && proxy_prefs.is_empty()
                && !has_direct_routes
                && !has_proxy_routes
            {
                continue;
            }

            let batch = build_cleanup_batch(
                &direct_prefs,
                &proxy_prefs,
                has_direct_routes,
                has_proxy_routes,
            );
            if !batch.is_empty() {
                CommandExecutor::apply_ip_batch(
                    family,
                    batch.as_bytes(),
                    "clean managed proxy routing tables",
                )?;
            }
        }
        Ok(())
    }
}

fn split_custom_cidrs(entries: &[String]) -> Result<(Vec<Ipv4Cidr>, Vec<Ipv6Cidr>)> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for entry in entries {
        let canonical = normalize_routing_cidr(entry)?;
        if canonical.contains(':') {
            v6.push(Ipv6Cidr::parse(&canonical)?);
        } else {
            v4.push(Ipv4Cidr::parse(&canonical)?);
        }
    }
    Ok((collapse_ipv4_cidrs(v4), collapse_ipv6_cidrs(v6)))
}

pub fn parse_default_gateway(
    output: &str,
    exclude_iface: &str,
    expect_ipv6: bool,
) -> Option<DefaultGateway> {
    let mut in_default_block = false;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        let is_default_line = tokens.first() == Some(&"default");
        let is_nexthop_line = in_default_block && tokens.first() == Some(&"nexthop");
        if is_default_line {
            in_default_block = true;
        } else if !is_nexthop_line {
            in_default_block = false;
            continue;
        }

        if let Some(gateway) = parse_gateway_tokens(&tokens, exclude_iface, expect_ipv6) {
            return Some(gateway);
        }
    }
    None
}

fn parse_gateway_tokens(
    tokens: &[&str],
    exclude_iface: &str,
    expect_ipv6: bool,
) -> Option<DefaultGateway> {
    let mut via: Option<IpAddr> = None;
    let mut dev: Option<String> = None;
    let mut onlink = false;

    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index] {
            "via" => {
                if let Some(next) = tokens.get(index + 1) {
                    if let Ok(ip) = next.parse::<IpAddr>() {
                        if ip.is_ipv6() == expect_ipv6 {
                            via = Some(ip);
                        }
                    }
                    index += 1;
                }
            }
            "dev" => {
                if let Some(next) = tokens.get(index + 1) {
                    if is_safe_linux_device_name(next) {
                        dev = Some((*next).to_string());
                    }
                    index += 1;
                }
            }
            "onlink" => {
                onlink = true;
            }
            _ => {}
        }
        index += 1;
    }

    let dev = dev?;
    if dev == exclude_iface {
        return None;
    }
    Some(DefaultGateway { via, dev, onlink })
}

fn is_safe_linux_device_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 15
        && !name.starts_with('-')
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'@' | b':')
        })
}

pub fn parse_rule_priorities(output: &str) -> Vec<u32> {
    let mut priorities = Vec::new();
    let mut seen = HashSet::new();
    for line in output.lines() {
        let Some((pref_str, _)) = line.trim().split_once(':') else {
            continue;
        };
        if let Ok(pref) = pref_str.trim().parse::<u32>() {
            if seen.insert(pref) {
                priorities.push(pref);
                if priorities.len() >= MAX_CLEANUP_RULES_PER_TABLE {
                    break;
                }
            }
        }
    }
    priorities
}

fn format_gateway_suffix(gateway: &DefaultGateway) -> String {
    let mut suffix = String::new();
    if let Some(via) = gateway.via {
        let _ = write!(suffix, "via {via} ");
    }
    let _ = write!(suffix, "dev {}", gateway.dev);
    if gateway.onlink {
        suffix.push_str(" onlink");
    }
    suffix
}

pub fn build_direct_v4_batch(cidrs: &[Ipv4Cidr], gateway: &DefaultGateway) -> String {
    let suffix = format_gateway_suffix(gateway);
    let mut batch = String::with_capacity(cidrs.len() * (suffix.len() + 42) + 96);
    let _ = writeln!(batch, "route flush table {DIRECT_ROUTING_TABLE}");
    for cidr in cidrs {
        let _ = writeln!(
            batch,
            "route replace {} {suffix} table {DIRECT_ROUTING_TABLE}",
            cidr.format_cidr()
        );
    }
    let _ = writeln!(
        batch,
        "rule add pref {DIRECT_RULE_PRIORITY} lookup {DIRECT_ROUTING_TABLE}"
    );
    batch
}

pub fn build_direct_v6_batch(cidrs: &[Ipv6Cidr], gateway: &DefaultGateway) -> String {
    let suffix = format_gateway_suffix(gateway);
    let mut batch = String::with_capacity(cidrs.len() * (suffix.len() + 56) + 96);
    let _ = writeln!(batch, "route flush table {DIRECT_ROUTING_TABLE}");
    for cidr in cidrs {
        let _ = writeln!(
            batch,
            "route replace {} {suffix} table {DIRECT_ROUTING_TABLE}",
            cidr.format_cidr()
        );
    }
    let _ = writeln!(
        batch,
        "rule add pref {DIRECT_RULE_PRIORITY} lookup {DIRECT_ROUTING_TABLE}"
    );
    batch
}

pub fn build_proxy_v4_batch(cidrs: &[Ipv4Cidr], interface: &str, fwmark: Option<u32>) -> String {
    let mut batch = String::with_capacity(cidrs.len() * 64 + 96);
    let _ = writeln!(batch, "route flush table {PROXY_ROUTING_TABLE}");
    for cidr in cidrs {
        let _ = writeln!(
            batch,
            "route replace {} dev {interface} table {PROXY_ROUTING_TABLE}",
            cidr.format_cidr()
        );
    }
    write_proxy_rule_line(&mut batch, fwmark);
    batch
}

pub fn build_proxy_v6_batch(cidrs: &[Ipv6Cidr], interface: &str, fwmark: Option<u32>) -> String {
    let mut batch = String::with_capacity(cidrs.len() * 72 + 96);
    let _ = writeln!(batch, "route flush table {PROXY_ROUTING_TABLE}");
    for cidr in cidrs {
        let _ = writeln!(
            batch,
            "route replace {} dev {interface} table {PROXY_ROUTING_TABLE}",
            cidr.format_cidr()
        );
    }
    write_proxy_rule_line(&mut batch, fwmark);
    batch
}

fn write_proxy_rule_line(batch: &mut String, fwmark: Option<u32>) {
    if let Some(mark) = fwmark {
        let _ = writeln!(
            batch,
            "rule add pref {PROXY_RULE_PRIORITY} not fwmark {mark:#x} lookup {PROXY_ROUTING_TABLE}"
        );
    } else {
        let _ = writeln!(
            batch,
            "rule add pref {PROXY_RULE_PRIORITY} lookup {PROXY_ROUTING_TABLE}"
        );
    }
}

pub fn build_cleanup_batch(
    direct_prefs: &[u32],
    proxy_prefs: &[u32],
    flush_direct: bool,
    flush_proxy: bool,
) -> String {
    let mut batch = String::new();
    for pref in direct_prefs {
        let _ = writeln!(batch, "rule del pref {pref} table {DIRECT_ROUTING_TABLE}");
    }
    for pref in proxy_prefs {
        let _ = writeln!(batch, "rule del pref {pref} table {PROXY_ROUTING_TABLE}");
    }
    if flush_direct || !direct_prefs.is_empty() {
        let _ = writeln!(batch, "route flush table {DIRECT_ROUTING_TABLE}");
    }
    if flush_proxy || !proxy_prefs.is_empty() {
        let _ = writeln!(batch, "route flush table {PROXY_ROUTING_TABLE}");
    }
    batch
}

fn read_private_cache_file(path: &Path) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY);

    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        bail!("cache path is not a regular file");
    }
    if metadata.len() > MAX_CACHE_FILE_BYTES {
        bail!("cache file exceeds safety size limit");
    }
    #[cfg(unix)]
    {
        if metadata.uid() != unsafe { libc::geteuid() } {
            bail!("cache file is not owned by the current user");
        }
        if metadata.nlink() != 1 {
            bail!("cache file must have exactly one hard link");
        }
    }

    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    Read::by_ref(&mut file)
        .take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        bail!("cache file exceeds safety size limit");
    }
    String::from_utf8(bytes).context("cache file is not valid UTF-8")
}

fn atomic_write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "invalid file name"))?;

    let mut temporary = None;
    for attempt in 0..32_u32 {
        let candidate = parent.join(format!(
            ".{file_name}.wireguard-tui-{}-{attempt}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate) {
            Ok(file) => {
                temporary = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let (temp_path, mut file) = temporary.ok_or_else(|| {
        std::io::Error::new(
            ErrorKind::AlreadyExists,
            "unable to allocate unique temporary cache file",
        )
    })?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp_path, path)?;
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wireguard-tui-proxy-{label}-{}-{seq}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn embedded_china_database_covers_cn_and_excludes_non_cn_and_private() {
        let db = ChinaIpDatabase::embedded();
        assert!(db.ipv4.len() > 5000);
        assert!(db.ipv6.len() > 1000);
        assert_eq!(db.source, ChinaIpSource::BuiltIn);

        let is_cn = |ip: &str| {
            let addr: Ipv4Addr = ip.parse().unwrap();
            db.ipv4.iter().any(|cidr| cidr.contains_ip(addr))
        };

        for cn_ip in [
            "223.5.5.5",
            "114.114.114.114",
            "180.101.49.11",
            "119.29.0.1",
        ] {
            assert!(is_cn(cn_ip), "expected {cn_ip} to be in China IP list");
        }
        for non_cn_ip in [
            "8.8.8.8",
            "1.1.1.1",
            "140.82.121.4",
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "127.0.0.1",
        ] {
            assert!(
                !is_cn(non_cn_ip),
                "expected {non_cn_ip} NOT to be in China IP list"
            );
        }
    }

    #[test]
    fn apnic_parser_decomposes_non_power_of_two_ipv4_and_filters_correctly() {
        let sample = "\
# comment
apnic|CN|ipv4|1.0.1.0|256|20110414|allocated
apnic|CN|ipv4|1.0.2.0|768|20110414|allocated
apnic|US|ipv4|8.8.8.0|256|20110414|allocated
apnic|CN|ipv4|10.0.0.0|256|20110414|allocated
apnic|CN|ipv4|1.1.1.0|256|20110414|reserved
apnic|CN|ipv6|2001:250::|32|20000101|allocated
apnic|CN|ipv6|2001:251::|32|20000101|assigned
apnic|CN|ipv6|fc00::|7|20000101|allocated
";
        let (v4, v6) = parse_apnic_cn_cidrs(sample).unwrap();
        // 1.0.1.0/24 + 1.0.2.0/23 + 1.0.4.0/24 -> 1.0.1.0/24, 1.0.2.0/23, 1.0.4.0/24
        let v4_strings: Vec<String> = v4.iter().map(|c| c.format_cidr()).collect();
        assert_eq!(v4_strings, vec!["1.0.1.0/24", "1.0.2.0/23", "1.0.4.0/24"]);

        // 2001:250::/32 + 2001:251::/32 collapse into 2001:250::/31; fc00::/7 filtered out
        let v6_strings: Vec<String> = v6.iter().map(|c| c.format_cidr()).collect();
        assert_eq!(v6_strings, vec!["2001:250::/31"]);
    }

    #[test]
    fn parses_default_gateways_and_skips_active_wireguard_interface() {
        let dhcp = "default via 192.168.1.1 dev enp3s0 proto dhcp src 192.168.1.42 metric 100\n\
                    default via 192.168.2.1 dev wlan0 proto dhcp metric 600\n";
        assert_eq!(
            parse_default_gateway(dhcp, "wg0", false),
            Some(DefaultGateway {
                via: Some("192.168.1.1".parse().unwrap()),
                dev: "enp3s0".to_string(),
                onlink: false,
            })
        );

        let skip_wg = "default dev wg0 scope link\n\
                       default via 10.0.0.1 dev eth0 onlink\n";
        assert_eq!(
            parse_default_gateway(skip_wg, "wg0", false),
            Some(DefaultGateway {
                via: Some("10.0.0.1".parse().unwrap()),
                dev: "eth0".to_string(),
                onlink: true,
            })
        );

        let ppp = "default dev ppp0 scope link\n";
        assert_eq!(
            parse_default_gateway(ppp, "wg0", false),
            Some(DefaultGateway {
                via: None,
                dev: "ppp0".to_string(),
                onlink: false,
            })
        );

        let v6 = "default via fe80::1 dev eth0 proto ra metric 100 pref medium\n";
        assert_eq!(
            parse_default_gateway(v6, "wg0", true),
            Some(DefaultGateway {
                via: Some("fe80::1".parse().unwrap()),
                dev: "eth0".to_string(),
                onlink: false,
            })
        );

        let multipath = "default proto static\n\
                         \tnexthop via 192.168.10.1 dev eth1 weight 1\n";
        assert_eq!(
            parse_default_gateway(multipath, "wg0", false),
            Some(DefaultGateway {
                via: Some("192.168.10.1".parse().unwrap()),
                dev: "eth1".to_string(),
                onlink: false,
            })
        );
    }

    #[test]
    fn builds_safe_ip_batch_scripts_for_direct_proxy_and_cleanup() {
        let gw = DefaultGateway {
            via: Some("192.168.1.1".parse().unwrap()),
            dev: "eth0".to_string(),
            onlink: true,
        };
        let direct = build_direct_v4_batch(&[Ipv4Cidr::parse("223.5.5.0/24").unwrap()], &gw);
        assert!(direct.contains("route flush table 51821\n"));
        assert!(direct
            .contains("route replace 223.5.5.0/24 via 192.168.1.1 dev eth0 onlink table 51821\n"));
        assert!(direct.contains("rule add pref 5200 lookup 51821\n"));

        let proxy = build_proxy_v4_batch(
            &[Ipv4Cidr::parse("223.5.5.5/32").unwrap()],
            "wg0",
            Some(0xca6c),
        );
        assert!(proxy.contains("route replace 223.5.5.5/32 dev wg0 table 51822\n"));
        assert!(proxy.contains("rule add pref 5190 not fwmark 0xca6c lookup 51822\n"));

        let cleanup = build_cleanup_batch(&[5200], &[5190], true, true);
        assert!(cleanup.contains("rule del pref 5200 table 51821\n"));
        assert!(cleanup.contains("rule del pref 5190 table 51822\n"));
        assert!(cleanup.contains("route flush table 51821\n"));
        assert!(cleanup.contains("route flush table 51822\n"));
    }

    #[test]
    fn rule_priority_parser_extracts_unique_priorities() {
        let output = "5200:\tfrom all lookup 51821\n5200:\tfrom all lookup 51821\n";
        assert_eq!(parse_rule_priorities(output), vec![5200]);
        assert!(parse_rule_priorities("").is_empty());
    }

    #[test]
    fn cached_database_falls_back_to_builtin_when_missing_or_reset() {
        let dir = TempDir::new("cache-fallback");
        let summary = ChinaIpDatabase::load_summary(&dir.0);
        assert_eq!(summary.source, ChinaIpSource::BuiltIn);
        assert!(summary.ipv4_count > 5000);

        let reset = ChinaIpDatabase::reset_to_builtin(&dir.0).unwrap();
        assert_eq!(reset.source, ChinaIpSource::BuiltIn);
    }
}
