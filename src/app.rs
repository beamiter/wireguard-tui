use crate::commands::CommandExecutor;
use crate::config::{
    parse_cidr_list_input, validate_endpoint, AppConfig, ConfigDetails, ConfigManager, ProxyConfig,
    ProxyMode,
};
use crate::download::{ConfigDownloader, ImportCandidate, ImportReport};
use crate::import::ImportList;
use crate::proxy::{
    ApplyRoutingReport, ChinaIpDatabase, ChinaIpSummary, ProxyRouter, RoutingRuntimeState,
};
use crate::vpn::{VpnManager, VpnStatus};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;

const NOTICE_TTL: Duration = Duration::from_secs(5);
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
const STATUS_ERROR_RETRY_INTERVAL: Duration = Duration::from_secs(30);
const DETAILS_DEBOUNCE: Duration = Duration::from_millis(120);
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(10);
const MAX_ENDPOINT_INPUT_BYTES: usize = 512;
const MAX_CIDR_INPUT_BYTES: usize = 16 * 1024;
const MAX_SEARCH_INPUT_BYTES: usize = 256;
const TRAFFIC_HISTORY_LEN: usize = 32;
pub const PROXY_SETTINGS_ITEMS: usize = 5;

#[derive(Debug, Clone, Default)]
pub struct TrafficStats {
    pub rx_rate_bps: u64,
    pub tx_rate_bps: u64,
    pub rx_history: VecDeque<u64>,
    pub tx_history: VecDeque<u64>,
    pub connected_since: Option<Instant>,
    last_rx_bytes: Option<u64>,
    last_tx_bytes: Option<u64>,
    last_sample_at: Option<Instant>,
}

impl TrafficStats {
    pub fn reset(&mut self) {
        self.rx_rate_bps = 0;
        self.tx_rate_bps = 0;
        self.rx_history.clear();
        self.tx_history.clear();
        self.connected_since = None;
        self.last_rx_bytes = None;
        self.last_tx_bytes = None;
        self.last_sample_at = None;
    }

    pub fn mark_connected(&mut self) {
        if self.connected_since.is_none() {
            self.connected_since = Some(Instant::now());
        }
    }

    pub fn record_sample(&mut self, rx_str: &str, tx_str: &str) {
        self.mark_connected();
        let (Some(rx), Some(tx)) = (parse_transfer_bytes(rx_str), parse_transfer_bytes(tx_str))
        else {
            return;
        };
        let now = Instant::now();
        if let (Some(prev_rx), Some(prev_tx), Some(prev_at)) =
            (self.last_rx_bytes, self.last_tx_bytes, self.last_sample_at)
        {
            let elapsed_ms = now.duration_since(prev_at).as_millis() as u64;
            if elapsed_ms >= 250 {
                let rx_delta = rx.saturating_sub(prev_rx);
                let tx_delta = tx.saturating_sub(prev_tx);
                self.rx_rate_bps = rx_delta.saturating_mul(1000) / elapsed_ms;
                self.tx_rate_bps = tx_delta.saturating_mul(1000) / elapsed_ms;
                push_history(&mut self.rx_history, self.rx_rate_bps);
                push_history(&mut self.tx_history, self.tx_rate_bps);
                self.last_rx_bytes = Some(rx);
                self.last_tx_bytes = Some(tx);
                self.last_sample_at = Some(now);
            }
        } else {
            self.last_rx_bytes = Some(rx);
            self.last_tx_bytes = Some(tx);
            self.last_sample_at = Some(now);
        }
    }

    pub fn combined_history(&self) -> Vec<u64> {
        self.rx_history
            .iter()
            .zip(self.tx_history.iter())
            .map(|(rx, tx)| rx.saturating_add(*tx))
            .collect()
    }
}

fn push_history(history: &mut VecDeque<u64>, value: u64) {
    if history.len() >= TRAFFIC_HISTORY_LEN {
        history.pop_front();
    }
    history.push_back(value);
}

pub fn parse_transfer_bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number: f64 = parts.next()?.parse().ok()?;
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let unit = parts.next().unwrap_or("B");
    let multiplier: f64 = match unit {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "KB" | "kB" => 1_000.0,
        "MB" => 1_000_000.0,
        "GB" => 1_000_000_000.0,
        "TB" => 1_000_000_000_000.0,
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

pub fn format_rate(bps: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bps as f64;
    if value >= GIB {
        format!("{:.2} GiB/s", value / GIB)
    } else if value >= MIB {
        format!("{:.2} MiB/s", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB/s", value / KIB)
    } else {
        format!("{bps} B/s")
    }
}

pub fn format_duration(duration: Duration) -> String {
    let total = duration.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m {seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CidrListField {
    DirectCidrs,
    ProxyCidrs,
}

impl CidrListField {
    pub fn title(self) -> &'static str {
        match self {
            Self::DirectCidrs => "Edit Custom Direct CIDRs",
            Self::ProxyCidrs => "Edit Custom Proxy CIDRs",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::DirectCidrs => "Comma-separated IPs/CIDRs that always bypass WireGuard (direct).",
            Self::ProxyCidrs => {
                "Comma-separated IPs/CIDRs forced through WireGuard (overrides bypass)."
            }
        }
    }
}

// Editors use ASCII byte offsets. Validate the entire edit before changing
// either the value or cursor, so a bad paste never leaves a valid prefix.
fn paste_editor_text(
    value: &mut String,
    cursor: &mut usize,
    text: &str,
    limit: usize,
    valid: impl FnOnce(&str) -> bool,
) -> bool {
    if text.len() > limit.saturating_sub(value.len())
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_graphic() || byte == b' ')
    {
        return false;
    }

    let mut updated = value.clone();
    updated.insert_str(*cursor, text);
    if !valid(&updated) {
        return false;
    }
    *value = updated;
    *cursor += text.len();
    true
}

pub struct CidrListEditor {
    pub field: CidrListField,
    pub value: String,
    /// Byte offset: CIDR input is restricted to printable ASCII.
    pub cursor: usize,
}

impl CidrListEditor {
    pub fn new(field: CidrListField, existing: &[String]) -> Self {
        let value = existing.join(", ");
        Self {
            field,
            cursor: value.len(),
            value,
        }
    }

    pub fn insert(&mut self, character: char) {
        if (character.is_ascii_graphic() || character == ' ')
            && self.value.len() < MAX_CIDR_INPUT_BYTES
        {
            self.value.insert(self.cursor, character);
            self.cursor += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.value.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.value.len() {
            self.value.remove(self.cursor);
        }
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut start = self.cursor;
        let bytes = self.value.as_bytes();
        while start > 0 && bytes[start - 1].is_ascii_whitespace() {
            start -= 1;
        }
        while start > 0
            && !bytes[start - 1].is_ascii_whitespace()
            && !matches!(bytes[start - 1], b',' | b';' | b':' | b'/')
        {
            start -= 1;
        }
        if start == self.cursor && start > 0 {
            start -= 1;
        }
        self.value.drain(start..self.cursor);
        self.cursor = start;
    }
}

pub struct EndpointEditor {
    pub server: String,
    pub value: String,
    /// Byte offset: endpoint input is restricted to printable ASCII.
    pub cursor: usize,
    original_config: String,
}

impl EndpointEditor {
    pub fn new(server: String, original_config: String) -> Self {
        let value = ConfigDetails::from_wireguard_config(&original_config)
            .endpoint
            .unwrap_or_default();
        Self {
            server,
            cursor: value.len(),
            value,
            original_config,
        }
    }

    pub fn insert(&mut self, character: char) {
        if (character.is_ascii_graphic() || character == ' ')
            && self.value.len() < MAX_ENDPOINT_INPUT_BYTES
        {
            self.value.insert(self.cursor, character);
            self.cursor += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.value.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.value.len() {
            self.value.remove(self.cursor);
        }
    }

    pub fn clear(&mut self) {
        self.value.clear();
        self.cursor = 0;
    }

    pub fn delete_word_backward(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let mut start = self.cursor;
        let bytes = self.value.as_bytes();
        while start > 0 && bytes[start - 1].is_ascii_whitespace() {
            start -= 1;
        }
        while start > 0
            && !bytes[start - 1].is_ascii_whitespace()
            && !matches!(bytes[start - 1], b',' | b';' | b':' | b'/')
        {
            start -= 1;
        }
        if start == self.cursor && start > 0 {
            start -= 1;
        }
        self.value.drain(start..self.cursor);
        self.cursor = start;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Main,
    Download,
    Import,
    Status,
    Proxy,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    None,
    Info(String),
    Error(String),
    Success(String),
}

impl Message {
    pub fn text(&self) -> &str {
        match self {
            Self::None => "Ready",
            Self::Info(message) | Self::Error(message) | Self::Success(message) => message,
        }
    }
}

/// The single source of truth for connection state shown by the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Unknown,
    Disconnected,
    Connecting(String),
    Connected(String),
    Disconnecting(String),
    Degraded(String),
    /// The kernel reports multiple interfaces, or one that is not managed by
    /// the current configuration list. No single server may be implied.
    Ambiguous(Vec<String>),
}

impl ConnectionState {
    pub fn server(&self) -> Option<&str> {
        match self {
            Self::Unknown | Self::Disconnected => None,
            Self::Connecting(server)
            | Self::Connected(server)
            | Self::Disconnecting(server)
            | Self::Degraded(server) => Some(server),
            Self::Ambiguous(_) => None,
        }
    }

    pub fn is_up(&self) -> bool {
        matches!(
            self,
            Self::Connected(_) | Self::Disconnecting(_) | Self::Degraded(_) | Self::Ambiguous(_)
        )
    }

    pub fn contains(&self, server: &str) -> bool {
        self.server() == Some(server)
            || matches!(self, Self::Ambiguous(servers) if servers.iter().any(|active| active == server))
    }
}

enum OperationOutput {
    Connected {
        server: String,
        status: VpnStatus,
        status_error: Option<String>,
        active_interfaces: Vec<String>,
        routing_report: ApplyRoutingReport,
        routing_runtime: RoutingRuntimeState,
    },
    Disconnected {
        server: String,
        active_interfaces: Vec<String>,
        routing_runtime: RoutingRuntimeState,
    },
    Deleted {
        server: String,
        servers: std::result::Result<Vec<String>, String>,
        active_interfaces: Option<Vec<String>>,
        routing_runtime: Option<RoutingRuntimeState>,
    },
    Imported {
        report: ImportReport,
        servers: std::result::Result<Vec<String>, String>,
    },
    Refreshed(Vec<String>),
    EndpointLoaded {
        server: String,
        config: String,
    },
    EndpointSaved {
        server: String,
        details: ConfigDetails,
    },
    ProxyApplied {
        server: String,
        report: ApplyRoutingReport,
        routing_runtime: RoutingRuntimeState,
    },
    ChinaIpUpdated {
        summary: ChinaIpSummary,
        report: Option<ApplyRoutingReport>,
        routing_runtime: RoutingRuntimeState,
    },
    Status {
        server: String,
        status: VpnStatus,
        ip: Option<String>,
        routing_runtime: RoutingRuntimeState,
    },
}

struct PendingOperation {
    label: String,
    connection_may_change: bool,
    fallback: ConnectionState,
    task: JoinHandle<Result<OperationOutput>>,
}

struct StatusSnapshot {
    active_interfaces: Vec<String>,
    managed_server: Option<String>,
    status: Option<VpnStatus>,
    status_error: Option<String>,
    routing_runtime: RoutingRuntimeState,
}

struct DetailsTask {
    server: String,
    task: JoinHandle<Result<ConfigDetails>>,
}

pub struct App {
    pub current_screen: Screen,
    /// Index within the filtered server list, not directly within `servers`.
    pub selected_index: usize,
    pub servers: Vec<String>,
    pub connection: ConnectionState,
    pub status: VpnStatus,
    pub status_stale: bool,
    pub status_error: Option<String>,
    pub current_ip: Option<String>,
    pub message: Message,
    pub imports: ImportList,
    pub import_scan_error: Option<String>,
    import_scan: Option<JoinHandle<Result<Vec<ImportCandidate>>>>,
    pub selected_details: Option<ConfigDetails>,
    pub selected_details_error: Option<String>,
    pub details_loading: bool,
    pub search_query: String,
    pub search_active: bool,
    pub favorites: HashSet<String>,
    pub favorites_only: bool,
    pub traffic: TrafficStats,
    pub download_scroll: u16,
    pub status_scroll: u16,
    pub pending_delete: Option<String>,
    pub endpoint_editor: Option<EndpointEditor>,
    pub cidr_editor: Option<CidrListEditor>,
    pub proxy_config: ProxyConfig,
    pub routing_runtime: RoutingRuntimeState,
    pub last_routing_report: Option<ApplyRoutingReport>,
    pub china_ip_summary: ChinaIpSummary,
    pub proxy_selected: usize,
    pub proxy_dirty: bool,
    pub spinner_frame: usize,
    pub config_manager: ConfigManager,
    pub downloader: ConfigDownloader,
    details_cache: HashMap<String, ConfigDetails>,
    pending_operation: Option<PendingOperation>,
    status_task: Option<JoinHandle<Result<StatusSnapshot>>>,
    details_task: Option<DetailsTask>,
    details_request: Option<(String, Instant)>,
    last_status_poll: Option<Instant>,
    status_poll_failed: bool,
    message_time: Option<Instant>,
}

impl App {
    pub async fn new() -> Result<Self> {
        let config_manager = ConfigManager::new()?;
        let app_config = config_manager.load_config()?;
        let china_ip_summary = ChinaIpDatabase::load_summary(config_manager.get_config_dir());

        let (mut servers, list_error) = match config_manager.list_configs() {
            Ok(servers) => (servers, None),
            Err(error) => (Vec::new(), Some(error.to_string())),
        };
        servers.sort_by_key(|name| name.to_ascii_lowercase());

        let ((connection, status, status_error), routing_runtime) = tokio::join!(
            Self::initial_connection(&servers),
            ProxyRouter::inspect_runtime_state()
        );
        let initial_message = if !CommandExecutor::check_wireguard_installed().unwrap_or(false) {
            Message::Error(
                "WireGuard tools are not installed; install wg and wg-quick before connecting"
                    .to_string(),
            )
        } else if let Some(error) = list_error {
            Message::Error(format!("Unable to read WireGuard configs: {error}"))
        } else {
            Message::None
        };

        let mut app = Self::with_config(
            config_manager,
            app_config,
            china_ip_summary,
            ConfigDownloader::new(),
        );
        app.servers = servers;
        app.connection = connection;
        app.status_stale = status_error.is_some();
        app.status_error = status_error;
        if app.connection.is_up() {
            app.traffic
                .record_sample(&status.transfer_received, &status.transfer_sent);
        }
        app.status = status;
        app.routing_runtime = routing_runtime;
        app.message = initial_message;
        app.select_connected_server();
        app.refresh_selected_details();
        Ok(app)
    }

    #[cfg(test)]
    pub fn for_test() -> Self {
        Self::with_config(
            ConfigManager::for_test(),
            AppConfig::default(),
            ChinaIpSummary {
                source: crate::proxy::ChinaIpSource::BuiltIn,
                ipv4_count: 0,
                ipv6_count: 0,
            },
            ConfigDownloader::with_downloads_dir("/dev/null/downloads"),
        )
    }

    fn with_config(
        config_manager: ConfigManager,
        app_config: AppConfig,
        china_ip_summary: ChinaIpSummary,
        downloader: ConfigDownloader,
    ) -> Self {
        Self {
            current_screen: Screen::Main,
            selected_index: 0,
            servers: Vec::new(),
            connection: ConnectionState::Unknown,
            status: VpnStatus::default(),
            status_stale: false,
            status_error: None,
            current_ip: None,
            message: Message::None,
            imports: ImportList::default(),
            import_scan_error: None,
            import_scan: None,
            selected_details: None,
            selected_details_error: None,
            details_loading: false,
            search_query: String::new(),
            search_active: false,
            favorites: app_config.favorites.into_iter().collect(),
            favorites_only: false,
            traffic: TrafficStats::default(),
            download_scroll: 0,
            status_scroll: 0,
            pending_delete: None,
            endpoint_editor: None,
            cidr_editor: None,
            proxy_config: app_config.proxy,
            routing_runtime: RoutingRuntimeState::default(),
            last_routing_report: None,
            china_ip_summary,
            proxy_selected: 0,
            proxy_dirty: false,
            spinner_frame: 0,
            config_manager,
            downloader,
            details_cache: HashMap::new(),
            pending_operation: None,
            status_task: None,
            details_task: None,
            details_request: None,
            last_status_poll: None,
            status_poll_failed: false,
            message_time: Some(Instant::now()),
        }
    }

    async fn initial_connection(
        servers: &[String],
    ) -> (ConnectionState, VpnStatus, Option<String>) {
        match VpnManager::get_active_connections().await {
            Ok(active) => {
                if active.is_empty() {
                    return (ConnectionState::Disconnected, VpnStatus::default(), None);
                }
                let Some(server) = Self::single_managed_active(&active, servers) else {
                    let diagnostic = Self::ambiguous_active_diagnostic(&active);
                    return (
                        ConnectionState::Ambiguous(active),
                        VpnStatus::default(),
                        Some(diagnostic),
                    );
                };

                match VpnManager::get_status(&server).await {
                    Ok(status) => (ConnectionState::Connected(server), status, None),
                    Err(error) => (
                        ConnectionState::Degraded(server),
                        VpnStatus::default(),
                        Some(error.to_string()),
                    ),
                }
            }
            Err(error) => (
                ConnectionState::Unknown,
                VpnStatus::default(),
                Some(error.to_string()),
            ),
        }
    }

    pub fn set_startup_warning(&mut self, warning: impl Into<String>) {
        self.set_error(warning);
    }

    pub fn is_busy(&self) -> bool {
        self.pending_operation.is_some()
    }

    pub fn operation_label(&self) -> Option<&str> {
        self.pending_operation
            .as_ref()
            .map(|operation| operation.label.as_str())
    }

    pub fn is_favorite(&self, server: &str) -> bool {
        self.favorites.contains(server)
    }

    pub fn favorites_count(&self) -> usize {
        self.servers
            .iter()
            .filter(|server| self.favorites.contains(server.as_str()))
            .count()
    }

    pub fn visible_server_indices(&self) -> Vec<usize> {
        let query = self.search_query.trim().to_ascii_lowercase();
        let mut pinned = Vec::new();
        let mut regular = Vec::new();
        for (index, server) in self.servers.iter().enumerate() {
            let is_fav = self.favorites.contains(server.as_str());
            if self.favorites_only && !is_fav {
                continue;
            }
            if !query.is_empty() && !server.to_ascii_lowercase().contains(&query) {
                continue;
            }
            if is_fav {
                pinned.push(index);
            } else {
                regular.push(index);
            }
        }
        pinned.extend(regular);
        pinned
    }

    pub fn toggle_favorite(&mut self) {
        let Some(server) = self.selected_server().map(str::to_owned) else {
            self.set_error("No server is selected");
            return;
        };
        let added = if self.favorites.contains(&server) {
            self.favorites.remove(&server);
            false
        } else {
            self.favorites.insert(server.clone());
            true
        };
        if let Err(error) = self.save_app_config() {
            // Roll back in-memory state if persistence failed.
            if added {
                self.favorites.remove(&server);
            } else {
                self.favorites.insert(server);
            }
            self.set_error(format!("Failed to save favorites: {error:#}"));
            return;
        }
        // Keep selection anchored on the toggled server when it remains visible.
        let visible = self.visible_server_indices();
        if let Some(pos) = visible
            .iter()
            .position(|idx| self.servers.get(*idx).is_some_and(|s| s == &server))
        {
            self.selected_index = pos;
        } else {
            self.selected_index = self.selected_index.min(visible.len().saturating_sub(1));
        }
        self.refresh_selected_details();
        if added {
            self.set_success(format!("Pinned {server} to favorites"));
        } else {
            self.set_info(format!("Removed {server} from favorites"));
        }
    }

    pub fn toggle_favorites_filter(&mut self) {
        self.favorites_only = !self.favorites_only;
        self.selected_index = 0;
        self.refresh_selected_details();
        if self.favorites_only {
            self.set_info(format!(
                "Showing favorites only ({} starred)",
                self.favorites_count()
            ));
        } else {
            self.set_info("Showing all servers");
        }
    }

    pub fn jump_to_connected(&mut self) {
        let Some(active) = self.connection.server().map(str::to_owned) else {
            self.set_info("No active WireGuard connection to locate");
            return;
        };
        if !self
            .visible_server_indices()
            .iter()
            .any(|idx| self.servers.get(*idx).is_some_and(|name| name == &active))
        {
            self.search_active = false;
            self.search_query.clear();
            self.favorites_only = false;
        }
        self.select_connected_server();
        self.refresh_selected_details();
        self.set_info(format!("Jumped to active server {active}"));
    }

    pub fn disconnect_active(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        let Some(server) = self.connection.server().map(str::to_owned) else {
            self.set_info("No active WireGuard connection to disconnect");
            return;
        };
        if !self.connection.is_up() {
            self.set_info("Connection is not active");
            return;
        }
        self.start_disconnect(server);
    }

    pub fn selected_server(&self) -> Option<&str> {
        let indices = self.visible_server_indices();
        indices
            .get(self.selected_index)
            .and_then(|index| self.servers.get(*index))
            .map(String::as_str)
    }

    pub fn handle_up(&mut self) {
        if self.selected_index > 0 {
            self.selected_index -= 1;
            self.refresh_selected_details();
        }
    }

    pub fn handle_down(&mut self) {
        let last = self.visible_server_indices().len().saturating_sub(1);
        if self.selected_index < last {
            self.selected_index += 1;
            self.refresh_selected_details();
        }
    }

    pub fn handle_home(&mut self) {
        self.selected_index = 0;
        self.refresh_selected_details();
    }

    pub fn handle_end(&mut self) {
        self.selected_index = self.visible_server_indices().len().saturating_sub(1);
        self.refresh_selected_details();
    }

    pub fn handle_page_up(&mut self) {
        self.selected_index = self.selected_index.saturating_sub(10);
        self.refresh_selected_details();
    }

    pub fn handle_page_down(&mut self) {
        let last = self.visible_server_indices().len().saturating_sub(1);
        self.selected_index = self.selected_index.saturating_add(10).min(last);
        self.refresh_selected_details();
    }

    pub fn begin_search(&mut self) {
        self.search_active = true;
    }

    pub fn handle_paste(&mut self, text: &str) {
        if self.is_busy() || self.pending_delete.is_some() {
            return;
        }
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            return;
        }

        if let Some(editor) = &mut self.endpoint_editor {
            if paste_editor_text(
                &mut editor.value,
                &mut editor.cursor,
                text,
                MAX_ENDPOINT_INPUT_BYTES,
                |value| validate_endpoint(value.trim(), 1).is_ok(),
            ) {
                self.set_info("Endpoint pasted. Press Enter to save");
            } else {
                self.set_info("Paste rejected. Use a valid host:port or [IPv6]:port");
            }
        } else if let Some(editor) = &mut self.cidr_editor {
            if text.len() <= MAX_CIDR_INPUT_BYTES
                && paste_editor_text(
                    &mut editor.value,
                    &mut editor.cursor,
                    &text.replace("\r\n", "\n").replace(['\r', '\n'], ", "),
                    MAX_CIDR_INPUT_BYTES,
                    |value| parse_cidr_list_input(value).is_ok(),
                )
            {
                self.set_info("CIDRs pasted. Press Enter to save");
            } else {
                self.set_info("Paste rejected. Check CIDR list syntax and size");
            }
        } else if self.current_screen == Screen::Main && self.search_active {
            self.append_search(text);
        }
    }

    pub fn push_search(&mut self, character: char) {
        self.append_search(character.encode_utf8(&mut [0; 4]));
    }

    fn append_search(&mut self, text: &str) {
        if text.len() > MAX_SEARCH_INPUT_BYTES.saturating_sub(self.search_query.len())
            || text.chars().any(char::is_control)
        {
            self.set_info(format!(
                "Use a single line of up to {MAX_SEARCH_INPUT_BYTES} bytes for search"
            ));
            return;
        }
        self.search_query.push_str(text);
        self.selected_index = 0;
        self.refresh_selected_details();
    }

    pub fn pop_search(&mut self) {
        self.search_query.pop();
        self.selected_index = 0;
        self.refresh_selected_details();
    }

    pub fn finish_search(&mut self) {
        self.search_active = false;
    }

    pub fn clear_search(&mut self) {
        self.search_active = false;
        self.search_query.clear();
        self.selected_index = 0;
        self.refresh_selected_details();
    }

    pub fn clear_search_text(&mut self) {
        self.search_query.clear();
        self.selected_index = 0;
        self.refresh_selected_details();
    }

    pub fn switch_screen_tab(&mut self, forward: bool) {
        let next = match (self.current_screen, forward) {
            (Screen::Main, true) => Screen::Proxy,
            (Screen::Proxy, true) => Screen::Status,
            (Screen::Status, true) => Screen::Import,
            (Screen::Import, true) => Screen::Main,
            (Screen::Main, false) => Screen::Import,
            (Screen::Import, false) => Screen::Status,
            (Screen::Status, false) => Screen::Proxy,
            (Screen::Proxy, false) => Screen::Main,
            (Screen::Download | Screen::Help, true) => Screen::Main,
            (Screen::Download | Screen::Help, false) => Screen::Main,
        };
        self.open_screen(next);
    }

    pub fn jump_to_screen(&mut self, slot: u8) {
        match slot {
            1 => self.open_screen(Screen::Main),
            2 => self.open_screen(Screen::Proxy),
            3 => self.open_screen(Screen::Status),
            4 => self.open_screen(Screen::Import),
            _ => {}
        }
    }

    fn open_screen(&mut self, screen: Screen) {
        match screen {
            Screen::Main => self.current_screen = Screen::Main,
            Screen::Proxy => self.show_proxy(),
            Screen::Status => self.show_status(),
            Screen::Import => self.handle_import(),
            Screen::Download => self.show_download(),
            Screen::Help => self.current_screen = Screen::Help,
        }
    }

    pub fn handle_enter(&mut self) {
        if self.is_busy() {
            self.set_info("Another operation is already in progress");
            return;
        }

        let Some(server) = self.selected_server().map(str::to_owned) else {
            self.set_error("No matching server configuration is available");
            return;
        };

        if matches!(self.connection, ConnectionState::Unknown) {
            self.set_error("Connection state is unknown; refresh before changing interfaces");
            self.last_status_poll = None;
            return;
        }

        if let ConnectionState::Ambiguous(active) = &self.connection {
            if active.iter().any(|name| name == &server) {
                self.start_disconnect(server);
            } else {
                self.set_error(format!(
                    "Active interfaces must be resolved first: {}",
                    active.join(", ")
                ));
            }
            return;
        }

        if self.connection.contains(&server) && self.connection.is_up() {
            self.start_disconnect(server);
        } else {
            self.start_connect(server);
        }
    }

    fn start_connect(&mut self, server: String) {
        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        let previous = self
            .connection
            .server()
            .filter(|_| self.connection.is_up())
            .map(str::to_owned);
        let expected_active: Vec<String> = previous.iter().cloned().collect();
        self.connection = ConnectionState::Connecting(server.clone());
        self.current_ip = None;
        self.status = VpnStatus::default();
        self.status_stale = true;
        self.status_error = None;

        let task_server = server.clone();
        let config_manager = self.config_manager.clone();
        let config_dir = self.config_manager.get_config_dir().to_path_buf();
        let proxy_config = self.proxy_config.clone();
        let validation_server = task_server.clone();
        let validation_previous = previous.clone();
        let task = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || -> Result<()> {
                config_manager
                    .validate_config(&validation_server)
                    .with_context(|| {
                        format!("refusing unsafe configuration {validation_server}")
                    })?;
                if let Some(previous_server) = validation_previous.as_deref() {
                    if previous_server != validation_server {
                        config_manager
                            .validate_config(previous_server)
                            .with_context(|| {
                                format!(
                                    "refusing to switch because active config {previous_server} is unsafe"
                                )
                            })?;
                    }
                }
                Ok(())
            })
            .await
            .context("configuration validator stopped unexpectedly")??;

            let observed = VpnManager::get_active_connections()
                .await
                .context("unable to verify active interfaces before connecting")?;
            if !Self::same_active_set(&observed, &expected_active) {
                anyhow::bail!(
                    "active interfaces changed before connecting (expected: {}; observed: {})",
                    Self::format_active_set(&expected_active),
                    Self::format_active_set(&observed)
                );
            }

            if let Some(previous_server) = previous.as_deref() {
                if previous_server != task_server {
                    ProxyRouter::teardown()
                        .await
                        .context("failed to clear split-routing rules before switching")?;
                    VpnManager::disconnect(previous_server)
                        .await
                        .with_context(|| format!("failed to disconnect {previous_server}"))?;
                }
            }

            let connect_and_route = async {
                VpnManager::connect(&task_server).await?;
                ProxyRouter::apply(&task_server, &proxy_config, &config_dir)
                    .await
                    .with_context(|| {
                        format!(
                            "failed to apply {} routing rules",
                            proxy_config.mode.short_label()
                        )
                    })
            }
            .await;

            let routing_report = match connect_and_route {
                Ok(report) => report,
                Err(connect_error) => {
                    // A killed or failed `wg-quick up` or route setup can leave partial state.
                    // Never restore the previous tunnel until the target is confirmed absent.
                    let cleanup_result = async {
                        let _ = ProxyRouter::teardown().await;
                        let active = VpnManager::get_active_connections().await.context(
                            "unable to determine whether the failed target is still active",
                        )?;
                        if active.iter().any(|name| name == &task_server) {
                            VpnManager::disconnect(&task_server)
                                .await
                                .context("failed to clean the partially connected target")?;
                            let remaining = VpnManager::get_active_connections()
                                .await
                                .context("unable to verify target cleanup")?;
                            if remaining.iter().any(|name| name == &task_server) {
                                anyhow::bail!("target remained active after cleanup");
                            }
                        }
                        Ok::<(), anyhow::Error>(())
                    }
                    .await;

                    if let Err(cleanup_error) = cleanup_result {
                        return Err(connect_error).context(format!(
                            "failed to connect {task_server}; target state is uncertain and the previous interface was not restored: {cleanup_error:#}"
                        ));
                    }

                    if let Some(previous_server) = previous.as_deref() {
                        if previous_server != task_server {
                            let rollback = VpnManager::connect(previous_server).await;
                            return match rollback {
                                Ok(_) => {
                                    let _ = ProxyRouter::apply(
                                        previous_server,
                                        &proxy_config,
                                        &config_dir,
                                    )
                                    .await;
                                    let active = VpnManager::get_active_connections().await;
                                    match active {
                                        Ok(active)
                                            if active.iter().any(|name| name == previous_server)
                                                && !active.iter().any(|name| name == &task_server) =>
                                        {
                                            Err(connect_error).context(format!(
                                                "failed to connect {task_server}; restored {previous_server}"
                                            ))
                                        }
                                        Ok(active) => Err(connect_error).context(format!(
                                            "failed to connect {task_server}; rollback returned success but active interfaces are: {}",
                                            active.join(", ")
                                        )),
                                        Err(error) => Err(connect_error).context(format!(
                                            "failed to connect {task_server}; rollback returned success but verification failed: {error}"
                                        )),
                                    }
                                }
                                Err(rollback_error) => Err(connect_error).context(format!(
                                    "failed to connect {task_server}; rollback to {previous_server} also failed: {rollback_error}"
                                )),
                            };
                        }
                    }
                    return Err(connect_error);
                }
            };

            let (active_result, status_result, routing_runtime) = tokio::join!(
                VpnManager::get_active_connections(),
                VpnManager::get_status(&task_server),
                ProxyRouter::inspect_runtime_state()
            );
            let active_interfaces =
                active_result.context("unable to verify active interfaces after connecting")?;

            let (status, status_error) = match status_result {
                Ok(status) => (status, None),
                Err(error) => (
                    VpnStatus {
                        interface: task_server.clone(),
                        ..VpnStatus::default()
                    },
                    Some(error.to_string()),
                ),
            };
            Ok(OperationOutput::Connected {
                server: task_server,
                status,
                status_error,
                active_interfaces,
                routing_report,
                routing_runtime,
            })
        });

        self.pending_operation = Some(PendingOperation {
            label: format!(
                "Connecting to {server} ({})",
                self.proxy_config.mode.short_label()
            ),
            connection_may_change: true,
            fallback,
            task,
        });
    }

    fn start_disconnect(&mut self, server: String) {
        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        self.connection = ConnectionState::Disconnecting(server.clone());
        let task_server = server.clone();
        let config_manager = self.config_manager.clone();
        let validation_server = task_server.clone();
        let task = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || config_manager.validate_config(&validation_server))
                .await
                .context("configuration validator stopped unexpectedly")?
                .with_context(|| format!("refusing unsafe configuration {task_server}"))?;
            ProxyRouter::teardown()
                .await
                .context("failed to clear split-routing rules before disconnecting")?;
            VpnManager::disconnect(&task_server).await?;
            let (active_result, routing_runtime) = tokio::join!(
                VpnManager::get_active_connections(),
                ProxyRouter::inspect_runtime_state()
            );
            let active_interfaces =
                active_result.context("unable to verify active interfaces after disconnecting")?;
            Ok(OperationOutput::Disconnected {
                server: task_server,
                active_interfaces,
                routing_runtime,
            })
        });

        self.pending_operation = Some(PendingOperation {
            label: format!("Disconnecting {server}"),
            connection_may_change: true,
            fallback,
            task,
        });
    }

    pub fn show_download(&mut self) {
        self.current_screen = Screen::Download;
        self.download_scroll = 0;
    }

    pub fn open_download_page(&mut self) {
        match self.downloader.open_in_browser() {
            Ok(()) => self.set_success("Opened the download page in your browser"),
            Err(error) => self.set_error(format!("Unable to open browser: {error}")),
        }
    }

    pub fn handle_import(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        if self.current_screen == Screen::Import {
            return;
        }
        self.current_screen = Screen::Import;
        // A tab switch must not discard the diagnostics from the last batch.
        if !self.imports.has_failures() {
            self.rescan_imports();
        }
    }

    pub fn scanning_imports(&self) -> bool {
        self.import_scan.is_some()
    }

    pub fn rescan_imports(&mut self) {
        if self.is_busy() || self.scanning_imports() {
            return;
        }
        self.dismiss_message();
        self.import_scan_error = None;
        let downloader = self.downloader.clone();
        let installed = self.servers.clone();
        self.import_scan = Some(tokio::task::spawn_blocking(move || {
            downloader.scan_for_import(&installed)
        }));
    }

    async fn finish_import_scan(&mut self) {
        if !self
            .import_scan
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            return;
        }
        let task = self.import_scan.take().expect("scan exists");
        let result = task
            .await
            .context("scan worker stopped unexpectedly")
            .and_then(|result| result);
        // Store the result even if the user left the tab. A completion must
        // never change focus or replace a notification on another screen.
        match result {
            Ok(candidates) => self.imports.replace(candidates),
            Err(error) => {
                // Keep the user's choices for the next successful rescan, but
                // hide and disable the stale list until that scan completes.
                self.import_scan_error = Some(format!("{error:#}"));
            }
        }
    }

    pub fn handle_import_selected(&mut self) {
        if self.is_busy() || self.scanning_imports() || self.import_scan_error.is_some() {
            return;
        }

        let selected = self.imports.selection();
        if selected.is_empty() {
            self.set_error("Select at least one configuration to import");
            return;
        }

        self.cancel_status_refresh();

        let downloader = self.downloader.clone();
        let config_manager = self.config_manager.clone();
        let target_dir = self.config_manager.get_wg_config_dir().to_path_buf();
        let fallback = self.connection.clone();
        let count = selected.len();
        let task = tokio::spawn(async move {
            tokio::task::spawn_blocking(move || {
                let report = downloader.import_candidates(&selected, &target_dir)?;
                let servers = config_manager
                    .list_configs()
                    .map_err(|error| format!("{error:#}"));
                Ok(OperationOutput::Imported { report, servers })
            })
            .await
            .context("import worker stopped unexpectedly")?
        });

        self.pending_operation = Some(PendingOperation {
            label: format!("Importing {count} configuration(s)"),
            connection_may_change: false,
            fallback,
            task,
        });
    }

    pub fn request_endpoint_edit(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        let Some(server) = self.selected_server().map(str::to_owned) else {
            self.set_error("No server is selected");
            return;
        };
        if self.connection.contains(&server) && self.connection.is_up() {
            self.set_error(format!("Disconnect {server} before editing its endpoint"));
            return;
        }
        let manager = self.config_manager.clone();
        let task_server = server.clone();
        let task = tokio::task::spawn_blocking(move || {
            let config = manager.load_endpoint_config(&task_server)?;
            Ok(OperationOutput::EndpointLoaded {
                server: task_server,
                config,
            })
        });
        self.pending_operation = Some(PendingOperation {
            label: format!("Loading endpoint for {server}"),
            connection_may_change: false,
            fallback: self.connection.clone(),
            task,
        });
    }

    pub fn cancel_endpoint_edit(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the endpoint save to finish");
            return;
        }
        self.endpoint_editor = None;
        self.set_info("Endpoint edit cancelled");
    }

    pub fn save_endpoint(&mut self) {
        if self.is_busy() {
            return;
        }
        let Some(editor) = self.endpoint_editor.as_ref() else {
            return;
        };
        let endpoint = editor.value.trim().to_string();
        if let Err(error) = validate_endpoint(&endpoint, 1) {
            self.set_error(format!("Invalid endpoint: {error}"));
            return;
        }
        let server = editor.server.clone();
        let original_config = editor.original_config.clone();
        let manager = self.config_manager.clone();
        let task_server = server.clone();
        self.cancel_status_refresh();
        let task = tokio::task::spawn_blocking(move || {
            let details = manager.save_endpoint(&task_server, &original_config, &endpoint)?;
            Ok(OperationOutput::EndpointSaved {
                server: task_server,
                details,
            })
        });
        self.pending_operation = Some(PendingOperation {
            label: format!("Saving endpoint for {server}"),
            connection_may_change: false,
            fallback: self.connection.clone(),
            task,
        });
    }

    pub fn request_delete(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }

        let Some(server) = self.selected_server().map(str::to_owned) else {
            self.set_error("No server is selected");
            return;
        };
        self.pending_delete = Some(server);
    }

    pub fn cancel_delete(&mut self) {
        self.pending_delete = None;
        self.set_info("Delete cancelled");
    }

    pub fn confirm_delete(&mut self) {
        let Some(server) = self.pending_delete.take() else {
            return;
        };
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }

        self.cancel_status_refresh();

        let target = match self.config_manager.checked_config_path(&server) {
            Ok(target) => target,
            Err(error) => {
                self.set_error(format!("Invalid configuration name: {error}"));
                return;
            }
        };
        let was_active = self.connection.contains(&server) && self.connection.is_up();
        let fallback = self.connection.clone();
        if was_active {
            self.connection = ConnectionState::Disconnecting(server.clone());
        }

        let task_server = server.clone();
        let config_manager = self.config_manager.clone();
        let validation_manager = config_manager.clone();
        let validation_server = task_server.clone();
        let task = tokio::spawn(async move {
            let (active_interfaces, routing_runtime) = if was_active {
                tokio::task::spawn_blocking(move || {
                    validation_manager.validate_config(&validation_server)
                })
                .await
                .context("configuration validator stopped unexpectedly")?
                .with_context(|| {
                    format!("refusing to run hooks while disconnecting unsafe config {task_server}")
                })?;
                ProxyRouter::teardown()
                    .await
                    .context("failed to clear split-routing rules before disconnecting")?;
                VpnManager::disconnect(&task_server).await.context(
                    "refusing to delete an active config that could not be disconnected",
                )?;
                let (active_result, runtime) = tokio::join!(
                    VpnManager::get_active_connections(),
                    ProxyRouter::inspect_runtime_state()
                );
                (
                    Some(
                        active_result
                            .context("unable to verify active interfaces after disconnecting")?,
                    ),
                    Some(runtime),
                )
            } else {
                (None, None)
            };
            tokio::task::spawn_blocking(move || {
                CommandExecutor::remove_config(&target)?;
                let servers = config_manager
                    .list_configs()
                    .map_err(|error| format!("{error:#}"));
                Ok(OperationOutput::Deleted {
                    server: task_server,
                    servers,
                    active_interfaces,
                    routing_runtime,
                })
            })
            .await
            .context("delete worker stopped unexpectedly")?
        });

        self.pending_operation = Some(PendingOperation {
            label: format!("Deleting {server}"),
            connection_may_change: was_active,
            fallback,
            task,
        });
    }

    pub fn show_status(&mut self) {
        self.current_screen = Screen::Status;
        self.status_scroll = 0;
        if self.connection.server().is_some() && !self.is_busy() {
            self.refresh_status_now();
        }
    }

    pub fn refresh_status_now(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        let Some(server) = self.connection.server().map(str::to_owned) else {
            self.set_error("No managed WireGuard connection is active");
            return;
        };

        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        let task = tokio::spawn(async move {
            let (status_result, ip_result, routing_runtime) = tokio::join!(
                VpnManager::get_status(&server),
                VpnManager::get_current_ip(),
                ProxyRouter::inspect_runtime_state()
            );
            let status = status_result?;
            Ok(OperationOutput::Status {
                server,
                status,
                ip: ip_result.ok(),
                routing_runtime,
            })
        });
        self.pending_operation = Some(PendingOperation {
            label: "Refreshing connection status".to_string(),
            connection_may_change: false,
            fallback,
            task,
        });
    }

    pub fn refresh_all(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the active operation before refreshing");
            return;
        }
        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        let config_manager = self.config_manager.clone();
        let task = tokio::spawn(async move {
            let servers = tokio::task::spawn_blocking(move || config_manager.list_configs())
                .await
                .context("configuration refresh worker stopped unexpectedly")??;
            Ok(OperationOutput::Refreshed(servers))
        });
        self.pending_operation = Some(PendingOperation {
            label: "Refreshing configuration list".to_string(),
            connection_may_change: false,
            fallback,
            task,
        });
        self.last_status_poll = None;
    }

    pub fn show_proxy(&mut self) {
        self.current_screen = Screen::Proxy;
        self.proxy_selected = self.proxy_selected.min(PROXY_SETTINGS_ITEMS - 1);
        self.china_ip_summary = ChinaIpDatabase::load_summary(self.config_manager.get_config_dir());
    }

    pub fn handle_proxy_up(&mut self) {
        self.proxy_selected = self.proxy_selected.saturating_sub(1);
    }

    pub fn handle_proxy_down(&mut self) {
        self.proxy_selected = self
            .proxy_selected
            .saturating_add(1)
            .min(PROXY_SETTINGS_ITEMS - 1);
    }

    pub fn handle_proxy_step(&mut self, forward: bool) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        match self.proxy_selected {
            0 => {
                self.proxy_config.mode = if forward {
                    self.proxy_config.mode.next()
                } else {
                    self.proxy_config.mode.prev()
                };
                self.persist_proxy_config("Proxy mode updated");
            }
            1 => {
                self.proxy_config.bypass_ipv6 = !self.proxy_config.bypass_ipv6;
                self.persist_proxy_config("China IPv6 bypass updated");
            }
            _ => {}
        }
    }

    pub fn handle_proxy_activate(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        match self.proxy_selected {
            0 => self.handle_proxy_step(true),
            1 => self.handle_proxy_step(true),
            2 => {
                self.cidr_editor = Some(CidrListEditor::new(
                    CidrListField::DirectCidrs,
                    &self.proxy_config.direct_cidrs,
                ));
                self.dismiss_message();
            }
            3 => {
                self.cidr_editor = Some(CidrListEditor::new(
                    CidrListField::ProxyCidrs,
                    &self.proxy_config.proxy_cidrs,
                ));
                self.dismiss_message();
            }
            4 => self.update_china_ip_list(),
            _ => {}
        }
    }

    pub fn cancel_cidr_editor(&mut self) {
        self.cidr_editor = None;
        self.set_info("CIDR edit cancelled");
    }

    pub fn save_cidr_editor(&mut self) {
        let Some(editor) = self.cidr_editor.as_ref() else {
            return;
        };
        let parsed = match parse_cidr_list_input(&editor.value) {
            Ok(cidrs) => cidrs,
            Err(error) => {
                self.set_error(format!("Invalid CIDR list: {error:#}"));
                return;
            }
        };
        let field = editor.field;
        match field {
            CidrListField::DirectCidrs => self.proxy_config.direct_cidrs = parsed,
            CidrListField::ProxyCidrs => self.proxy_config.proxy_cidrs = parsed,
        }
        self.cidr_editor = None;
        self.persist_proxy_config(match field {
            CidrListField::DirectCidrs => "Custom direct CIDRs saved",
            CidrListField::ProxyCidrs => "Custom proxy CIDRs saved",
        });
    }

    pub fn apply_proxy_live(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        let Some(server) = self.connection.server().map(str::to_owned) else {
            self.set_info("Settings are saved and will apply automatically on the next connection");
            return;
        };
        if !self.connection.is_up() {
            self.set_info("Wait for the connection to settle before applying routing rules");
            return;
        }

        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        let proxy_config = self.proxy_config.clone();
        let config_dir = self.config_manager.get_config_dir().to_path_buf();
        let task_server = server.clone();
        let task = tokio::spawn(async move {
            let report = ProxyRouter::apply(&task_server, &proxy_config, &config_dir).await?;
            let routing_runtime = ProxyRouter::inspect_runtime_state().await;
            Ok(OperationOutput::ProxyApplied {
                server: task_server,
                report,
                routing_runtime,
            })
        });

        self.pending_operation = Some(PendingOperation {
            label: format!(
                "Applying {} routing to {server}",
                self.proxy_config.mode.short_label()
            ),
            connection_may_change: false,
            fallback,
            task,
        });
    }

    pub fn update_china_ip_list(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }

        self.cancel_status_refresh();
        let fallback = self.connection.clone();
        let config_dir = self.config_manager.get_config_dir().to_path_buf();
        let active_server = self
            .connection
            .server()
            .filter(|_| self.connection.is_up() && self.proxy_config.mode == ProxyMode::BypassCn)
            .map(str::to_owned);
        let proxy_config = self.proxy_config.clone();
        let task = tokio::spawn(async move {
            let summary = ChinaIpDatabase::update_from_apnic(config_dir.clone()).await?;
            let report = match active_server.as_deref() {
                Some(server) => Some(ProxyRouter::apply(server, &proxy_config, &config_dir).await?),
                None => None,
            };
            let routing_runtime = ProxyRouter::inspect_runtime_state().await;
            Ok(OperationOutput::ChinaIpUpdated {
                summary,
                report,
                routing_runtime,
            })
        });

        self.pending_operation = Some(PendingOperation {
            label: "Updating China IP list from APNIC".to_string(),
            connection_may_change: false,
            fallback,
            task,
        });
    }

    pub fn reset_china_ip_list(&mut self) {
        if self.is_busy() {
            self.set_info("Wait for the current operation to finish");
            return;
        }
        match ChinaIpDatabase::reset_to_builtin(self.config_manager.get_config_dir()) {
            Ok(summary) => {
                self.china_ip_summary = summary;
                if self.connection.is_up() && self.proxy_config.mode == ProxyMode::BypassCn {
                    self.proxy_dirty = true;
                    self.set_success(
                        "Restored built-in China IP list; press a to apply to the active tunnel",
                    );
                } else {
                    self.set_success("Restored built-in China IP list");
                }
            }
            Err(error) => self.set_error(format!("Failed to restore built-in list: {error:#}")),
        }
    }

    pub fn proxy_needs_apply(&self) -> bool {
        if !self.connection.is_up() || self.connection.server().is_none() {
            return false;
        }
        if self.proxy_dirty {
            return true;
        }
        if !self.routing_runtime.inspected {
            return false;
        }
        self.proxy_config.uses_split_routing() != self.routing_runtime.is_split_active()
    }

    fn save_app_config(&self) -> Result<()> {
        let mut favorites: Vec<String> = self.favorites.iter().cloned().collect();
        favorites.sort_by_key(|name| name.to_ascii_lowercase());
        let app_config = AppConfig {
            favorites,
            proxy: self.proxy_config.clone(),
        };
        self.config_manager.save_config(&app_config)
    }

    fn persist_proxy_config(&mut self, action: &str) {
        if let Err(error) = self.save_app_config() {
            self.set_error(format!("Failed to save proxy settings: {error:#}"));
            return;
        }
        if self.connection.is_up() && self.connection.server().is_some() {
            self.proxy_dirty = true;
            self.set_success(format!("{action}; press a to apply to active tunnel"));
        } else {
            self.proxy_dirty = false;
            self.set_success(format!("{action}; takes effect on next connection"));
        }
    }

    pub fn scroll_download_up(&mut self) {
        self.download_scroll = self.download_scroll.saturating_sub(1);
    }

    pub fn scroll_download_down(&mut self) {
        self.download_scroll = self.download_scroll.saturating_add(1);
    }

    pub fn scroll_download_home(&mut self) {
        self.download_scroll = 0;
    }

    pub fn scroll_download_end(&mut self) {
        self.download_scroll = u16::MAX;
    }

    pub fn scroll_status_up(&mut self) {
        self.status_scroll = self.status_scroll.saturating_sub(1);
    }

    pub fn scroll_status_down(&mut self) {
        self.status_scroll = self.status_scroll.saturating_add(1);
    }

    pub fn scroll_status_home(&mut self) {
        self.status_scroll = 0;
    }

    pub fn scroll_status_end(&mut self) {
        self.status_scroll = u16::MAX;
    }

    pub fn dismiss_message(&mut self) {
        self.message = Message::None;
        self.message_time = None;
    }

    pub fn request_quit(&mut self) -> bool {
        if self.is_busy() {
            self.set_info("Wait for the active operation to finish before quitting");
            false
        } else {
            true
        }
    }

    /// Poll workers on every tick, but only redraw for visible changes.
    pub async fn tick(&mut self) -> bool {
        // Check before consuming results so the final frame clears the spinner.
        let animating = self.is_busy()
            || (self.current_screen == Screen::Main && self.details_loading)
            || (self.current_screen == Screen::Import && self.scanning_imports());
        if animating {
            self.spinner_frame = self.spinner_frame.wrapping_add(1);
        }
        let notice_expired = self.expire_notice();
        self.finish_operation().await;
        self.finish_import_scan().await;
        let status_updated = self.finish_status_refresh().await;
        self.finish_details_refresh().await;
        self.start_details_refresh();

        let refresh_interval = if self.status_poll_failed {
            STATUS_ERROR_RETRY_INTERVAL
        } else {
            STATUS_REFRESH_INTERVAL
        };
        let refresh_due = match self.last_status_poll {
            Some(last) => last.elapsed() >= refresh_interval,
            None => true,
        };
        if refresh_due && self.status_task.is_none() && !self.is_busy() {
            self.start_status_refresh();
        }
        animating || notice_expired || status_updated
    }

    fn expire_notice(&mut self) -> bool {
        if matches!(self.message, Message::Success(_) | Message::Info(_))
            && self
                .message_time
                .is_some_and(|time| time.elapsed() >= NOTICE_TTL)
        {
            self.dismiss_message();
            return true;
        }
        false
    }

    async fn finish_operation(&mut self) {
        let finished = self
            .pending_operation
            .as_ref()
            .is_some_and(|operation| operation.task.is_finished());
        if !finished {
            return;
        }

        let operation = self.pending_operation.take().expect("operation exists");
        let connection_may_change = operation.connection_may_change;
        let fallback = operation.fallback;
        match operation.task.await {
            Ok(Ok(output)) => self.apply_operation_output(output),
            Ok(Err(error)) => {
                self.connection = Self::uncertain_fallback(connection_may_change, fallback);
                self.status_stale = true;
                self.status_error = Some(error.to_string());
                self.last_status_poll = None;
                self.status_poll_failed = false;
                self.set_error(format!("{} failed: {error:#}", operation.label));
            }
            Err(error) => {
                self.connection = Self::uncertain_fallback(connection_may_change, fallback);
                self.status_stale = true;
                self.status_error = Some(error.to_string());
                self.last_status_poll = None;
                self.status_poll_failed = false;
                self.set_error(format!("{} stopped unexpectedly: {error}", operation.label));
            }
        }

        if connection_may_change {
            self.last_status_poll = None;
        }
    }

    fn uncertain_fallback(
        connection_may_change: bool,
        fallback: ConnectionState,
    ) -> ConnectionState {
        if connection_may_change {
            ConnectionState::Unknown
        } else {
            fallback
        }
    }

    fn apply_operation_output(&mut self, output: OperationOutput) {
        match output {
            OperationOutput::Connected {
                server,
                status,
                status_error,
                active_interfaces,
                routing_report,
                routing_runtime,
            } => {
                self.routing_runtime = routing_runtime;
                if !Self::same_active_set(&active_interfaces, std::slice::from_ref(&server)) {
                    let observed = Self::format_active_set(&active_interfaces);
                    self.reconcile_active_interfaces(active_interfaces);
                    self.set_error(format!(
                        "Connection command completed, but active interfaces are: {observed}"
                    ));
                    return;
                }
                self.connection = if status_error.is_some() {
                    ConnectionState::Degraded(server.clone())
                } else {
                    ConnectionState::Connected(server.clone())
                };
                self.status = status;
                self.traffic.reset();
                self.traffic
                    .record_sample(&self.status.transfer_received, &self.status.transfer_sent);
                self.status_stale = status_error.is_some();
                self.status_error = status_error;
                self.status_poll_failed = false;
                self.proxy_dirty = false;
                let routing_summary = routing_report.summary_text();
                self.last_routing_report = Some(routing_report);
                if self.status_stale {
                    self.set_info(format!(
                        "Connected to {server} ({routing_summary}); live status is temporarily unavailable"
                    ));
                } else {
                    self.set_success(format!("Connected to {server} ({routing_summary})"));
                }
            }
            OperationOutput::Disconnected {
                server,
                active_interfaces,
                routing_runtime,
            } => {
                self.routing_runtime = routing_runtime;
                self.last_routing_report = None;
                self.proxy_dirty = false;
                self.traffic.reset();
                let remaining = Self::format_active_set(&active_interfaces);
                let all_disconnected = active_interfaces.is_empty();
                self.reconcile_active_interfaces(active_interfaces);
                if all_disconnected {
                    self.set_success(format!("Disconnected from {server}"));
                } else {
                    self.set_info(format!(
                        "Disconnected from {server}; active interfaces remain: {remaining}"
                    ));
                }
            }
            OperationOutput::Deleted {
                server,
                servers,
                active_interfaces,
                routing_runtime,
            } => {
                self.details_cache.remove(&server);
                if let Some(runtime) = routing_runtime {
                    self.routing_runtime = runtime;
                    self.last_routing_report = None;
                    self.proxy_dirty = false;
                    self.traffic.reset();
                }
                let refresh_error = match servers {
                    Ok(servers) => {
                        self.replace_servers(servers);
                        None
                    }
                    Err(error) => Some(error),
                };
                let remaining = active_interfaces
                    .as_ref()
                    .filter(|active| !active.is_empty())
                    .map(|active| Self::format_active_set(active));
                if let Some(active) = active_interfaces {
                    self.reconcile_active_interfaces(active);
                }
                if let Some(error) = refresh_error {
                    self.set_error(format!(
                        "Deleted {server}, but failed to refresh the list: {error}"
                    ));
                } else if let Some(remaining) = remaining {
                    self.set_info(format!(
                        "Deleted {server}; active interfaces remain: {remaining}"
                    ));
                } else {
                    self.set_success(format!("Deleted {server}"));
                }
            }
            OperationOutput::Imported { report, servers } => {
                let imported_count = report.imported.len();
                let failure_count = report.failures.len();
                self.imports.apply_report(&report);
                let summary = format!("Imported {imported_count} · {failure_count} failed");
                match servers {
                    Ok(servers) => {
                        self.details_cache.clear();
                        self.replace_servers(servers);
                    }
                    Err(error) => {
                        self.set_error(format!("{summary} · Server list refresh failed: {error}"));
                        return;
                    }
                }
                if failure_count > 0 {
                    self.set_error(format!("{summary} · Review failed files in Import"));
                } else {
                    if self.current_screen == Screen::Import && !self.imports.has_failures() {
                        self.current_screen = Screen::Main;
                    }
                    self.set_success(format!("Imported {imported_count} configuration(s)"));
                }
            }
            OperationOutput::Refreshed(servers) => {
                self.details_cache.clear();
                self.replace_servers(servers);
                self.set_success("Configuration list refreshed");
            }
            OperationOutput::EndpointLoaded { server, config } => {
                self.endpoint_editor = Some(EndpointEditor::new(server, config));
                self.dismiss_message();
            }
            OperationOutput::EndpointSaved { server, details } => {
                self.endpoint_editor = None;
                self.details_cache.insert(server.clone(), details.clone());
                if self.selected_server() == Some(server.as_str()) {
                    if let Some(task) = self.details_task.take() {
                        task.task.abort();
                    }
                    self.details_request = None;
                    self.details_loading = false;
                    self.selected_details = Some(details);
                    self.selected_details_error = None;
                }
                self.set_success(format!("Endpoint saved for {server}; connect to use it"));
            }
            OperationOutput::ProxyApplied {
                server,
                report,
                routing_runtime,
            } => {
                self.routing_runtime = routing_runtime;
                self.proxy_dirty = false;
                let summary = report.summary_text();
                self.last_routing_report = Some(report);
                self.set_success(format!("Applied routing to {server} ({summary})"));
            }
            OperationOutput::ChinaIpUpdated {
                summary,
                report,
                routing_runtime,
            } => {
                self.china_ip_summary = summary;
                self.routing_runtime = routing_runtime;
                if let Some(report) = report {
                    self.proxy_dirty = false;
                    let text = report.summary_text();
                    self.last_routing_report = Some(report);
                    self.set_success(format!(
                        "Updated China IP list ({} IPv4, {} IPv6) and applied ({text})",
                        summary.ipv4_count, summary.ipv6_count
                    ));
                } else {
                    self.set_success(format!(
                        "Updated China IP list from APNIC ({} IPv4, {} IPv6)",
                        summary.ipv4_count, summary.ipv6_count
                    ));
                }
            }
            OperationOutput::Status {
                server,
                status,
                ip,
                routing_runtime,
            } => {
                if self.connection.server() != Some(server.as_str()) {
                    self.traffic.reset();
                }
                self.connection = ConnectionState::Connected(server);
                self.traffic
                    .record_sample(&status.transfer_received, &status.transfer_sent);
                self.status = status;
                self.current_ip = ip;
                self.routing_runtime = routing_runtime;
                self.status_stale = false;
                self.status_error = None;
                self.status_poll_failed = false;
                self.set_success("Connection status refreshed");
            }
        }
    }

    fn start_status_refresh(&mut self) {
        let servers = self.servers.clone();
        self.last_status_poll = Some(Instant::now());
        self.status_task = Some(tokio::spawn(async move {
            let (active_result, routing_runtime) = tokio::join!(
                VpnManager::get_active_connections(),
                ProxyRouter::inspect_runtime_state()
            );
            let active = active_result?;
            let managed_server = Self::single_managed_active(&active, &servers);

            let (status, status_error) = match managed_server.as_deref() {
                Some(server) => match VpnManager::get_status(server).await {
                    Ok(status) => (Some(status), None),
                    Err(error) => (None, Some(error.to_string())),
                },
                None => (None, None),
            };
            Ok(StatusSnapshot {
                active_interfaces: active,
                managed_server,
                status,
                status_error,
                routing_runtime,
            })
        }));
    }

    fn cancel_status_refresh(&mut self) {
        if let Some(task) = self.status_task.take() {
            task.abort();
        }
    }

    async fn finish_status_refresh(&mut self) -> bool {
        let finished = self
            .status_task
            .as_ref()
            .is_some_and(JoinHandle::is_finished);
        if !finished {
            return false;
        }

        let task = self.status_task.take().expect("status task exists");
        match task.await {
            Ok(Ok(snapshot)) => {
                self.routing_runtime = snapshot.routing_runtime;
                if let Some(server) = snapshot.managed_server {
                    if self.connection.server() != Some(server.as_str()) {
                        self.current_ip = None;
                        self.traffic.reset();
                    }
                    self.connection = if snapshot.status_error.is_some() {
                        ConnectionState::Degraded(server)
                    } else {
                        ConnectionState::Connected(server)
                    };
                    if let Some(status) = snapshot.status {
                        self.traffic
                            .record_sample(&status.transfer_received, &status.transfer_sent);
                        self.status = status;
                    }
                    self.status_stale = snapshot.status_error.is_some();
                    self.status_error = snapshot.status_error;
                } else if snapshot.active_interfaces.is_empty() {
                    self.connection = ConnectionState::Disconnected;
                    self.status = VpnStatus::default();
                    self.current_ip = None;
                    self.last_routing_report = None;
                    self.proxy_dirty = false;
                    self.traffic.reset();
                    self.status_stale = false;
                    self.status_error = None;
                } else {
                    self.status_error = Some(Self::ambiguous_active_diagnostic(
                        &snapshot.active_interfaces,
                    ));
                    self.connection = ConnectionState::Ambiguous(snapshot.active_interfaces);
                    self.status = VpnStatus::default();
                    self.current_ip = None;
                    self.traffic.reset();
                    self.status_stale = true;
                }
                self.status_poll_failed = false;
            }
            Ok(Err(error)) => {
                self.status_stale = true;
                self.status_error = Some(error.to_string());
                self.status_poll_failed = true;
                if let Some(server) = self.connection.server().map(str::to_owned) {
                    self.connection = ConnectionState::Degraded(server);
                } else {
                    self.connection = ConnectionState::Unknown;
                }
            }
            Err(error) => {
                self.status_stale = true;
                self.status_error = Some(error.to_string());
                self.status_poll_failed = true;
                if self.connection.server().is_none() {
                    self.connection = ConnectionState::Unknown;
                }
            }
        }
        true
    }

    pub async fn shutdown(&mut self) {
        self.cancel_status_refresh();
        if let Some(scan) = self.import_scan.take() {
            scan.abort();
        }
        if let Some(details) = self.details_task.take() {
            details.task.abort();
        }
        if let Some(operation) = self.pending_operation.take() {
            // Preserve a normal switch/rollback when possible, but never make terminal
            // shutdown wait through every command in a failed multi-step transaction.
            let mut task = operation.task;
            if tokio::time::timeout(SHUTDOWN_GRACE_PERIOD, &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
    }

    fn replace_servers(&mut self, mut servers: Vec<String>) {
        let selected = self.selected_server().map(str::to_owned);
        servers.sort_by_key(|name| name.to_ascii_lowercase());
        servers.dedup();
        self.servers = servers;

        let indices = self.visible_server_indices();
        self.selected_index = selected
            .as_ref()
            .and_then(|selected| {
                indices.iter().position(|index| {
                    self.servers
                        .get(*index)
                        .is_some_and(|name| name == selected)
                })
            })
            .unwrap_or(0)
            .min(indices.len().saturating_sub(1));
        self.refresh_selected_details();
    }

    fn select_connected_server(&mut self) {
        let active = self.connection.server().or_else(|| match &self.connection {
            ConnectionState::Ambiguous(active) => active
                .iter()
                .find(|name| self.servers.iter().any(|server| server == *name))
                .map(String::as_str),
            _ => None,
        });
        let Some(active) = active else {
            return;
        };
        let indices = self.visible_server_indices();
        if let Some(position) = indices.iter().position(|index| {
            self.servers
                .get(*index)
                .is_some_and(|server| server == active)
        }) {
            self.selected_index = position;
        }
    }

    fn ambiguous_active_diagnostic(active: &[String]) -> String {
        if active.len() == 1 {
            format!(
                "Active WireGuard interface '{}' is not managed by this configuration list",
                active[0]
            )
        } else {
            format!(
                "Multiple WireGuard interfaces are active: {}",
                active.join(", ")
            )
        }
    }

    fn single_managed_active(active: &[String], servers: &[String]) -> Option<String> {
        (active.len() == 1 && servers.contains(&active[0])).then(|| active[0].clone())
    }

    fn same_active_set(left: &[String], right: &[String]) -> bool {
        left.len() == right.len()
            && left.iter().all(|name| right.contains(name))
            && right.iter().all(|name| left.contains(name))
    }

    fn format_active_set(active: &[String]) -> String {
        if active.is_empty() {
            "none".to_string()
        } else {
            active.join(", ")
        }
    }

    fn reconcile_active_interfaces(&mut self, active: Vec<String>) {
        self.status = VpnStatus::default();
        self.current_ip = None;
        self.status_poll_failed = false;
        self.last_status_poll = None;

        if active.is_empty() {
            self.connection = ConnectionState::Disconnected;
            self.status_stale = false;
            self.status_error = None;
        } else if let Some(server) = Self::single_managed_active(&active, &self.servers) {
            self.connection = ConnectionState::Degraded(server);
            self.status_stale = true;
            self.status_error = Some("Waiting for a fresh connection status".to_string());
        } else {
            let diagnostic = Self::ambiguous_active_diagnostic(&active);
            self.connection = ConnectionState::Ambiguous(active);
            self.status_stale = true;
            self.status_error = Some(diagnostic);
        }
    }

    fn set_error(&mut self, message: impl Into<String>) {
        self.message = Message::Error(message.into());
        self.message_time = Some(Instant::now());
    }

    fn set_success(&mut self, message: impl Into<String>) {
        self.message = Message::Success(message.into());
        self.message_time = Some(Instant::now());
    }

    fn set_info(&mut self, message: impl Into<String>) {
        self.message = Message::Info(message.into());
        self.message_time = Some(Instant::now());
    }

    fn refresh_selected_details(&mut self) {
        let Some(server) = self.selected_server().map(str::to_owned) else {
            self.selected_details = None;
            self.selected_details_error = None;
            self.details_request = None;
            self.details_loading = false;
            return;
        };

        if let Some(cached) = self.details_cache.get(&server) {
            self.selected_details = Some(cached.clone());
            self.selected_details_error = None;
            self.details_request = None;
            self.details_loading = false;
            return;
        }

        self.selected_details = None;
        self.selected_details_error = None;
        self.details_loading = true;
        self.details_request = Some((server, Instant::now()));
    }

    fn start_details_refresh(&mut self) {
        if self.details_task.is_some()
            || self
                .details_request
                .as_ref()
                .is_none_or(|(_, requested)| requested.elapsed() < DETAILS_DEBOUNCE)
        {
            return;
        }

        let (server, _) = self.details_request.take().expect("details request exists");
        let manager = self.config_manager.clone();
        let task_server = server.clone();
        let task = tokio::task::spawn_blocking(move || manager.load_config_details(&task_server));
        self.details_task = Some(DetailsTask { server, task });
    }

    async fn finish_details_refresh(&mut self) {
        let finished = self
            .details_task
            .as_ref()
            .is_some_and(|details| details.task.is_finished());
        if !finished {
            return;
        }

        let details = self.details_task.take().expect("details task exists");
        let outcome = details.task.await;
        if let Ok(Ok(ref config)) = outcome {
            self.details_cache
                .insert(details.server.clone(), config.clone());
        }
        if self.selected_server() != Some(details.server.as_str()) {
            return;
        }

        if self
            .details_request
            .as_ref()
            .is_some_and(|(server, _)| server == &details.server)
        {
            self.details_request = None;
        }
        self.details_loading = false;

        match outcome {
            Ok(Ok(config)) => {
                self.selected_details = Some(config);
                self.selected_details_error = None;
            }
            Ok(Err(error)) => {
                self.selected_details = None;
                self.selected_details_error = Some(error.to_string());
            }
            Err(error) => {
                self.selected_details = None;
                self.selected_details_error = Some(format!("Config reader stopped: {error}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        App, CidrListEditor, CidrListField, ConnectionState, EndpointEditor, MAX_CIDR_INPUT_BYTES,
        MAX_ENDPOINT_INPUT_BYTES,
    };

    #[tokio::test]
    async fn idle_ticks_skip_render_but_refresh_on_completion_and_notice_expiry() {
        let mut app = App::for_test();
        app.last_status_poll = Some(std::time::Instant::now());
        assert!(!app.tick().await);
        app.set_info("one-shot");
        app.message_time = Some(std::time::Instant::now() - super::NOTICE_TTL);
        assert!(app.tick().await);
        assert_eq!(app.message, super::Message::None);
        assert!(!app.tick().await);
        app.status_task = Some(tokio::spawn(async { anyhow::bail!("probe failed") }));
        while !app.status_task.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(app.tick().await);
        assert!(app.status_stale);
        assert!(!app.tick().await);
    }

    #[tokio::test]
    async fn scan_errors_disable_stale_imports_and_do_not_change_tunnel_state() {
        let mut app = App::for_test();
        app.current_screen = super::Screen::Import;
        app.connection = ConnectionState::Connected("wg0".into());
        app.imports
            .replace(vec![super::ImportCandidate::sample("old")]);
        app.import_scan = Some(tokio::spawn(async { anyhow::bail!("scan denied") }));
        app.handle_import_selected();
        assert!(!app.is_busy());
        assert!(app.request_quit());
        while !app.import_scan.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        app.finish_import_scan().await;
        assert_eq!(app.import_scan_error.as_deref(), Some("scan denied"));
        app.handle_import_selected();
        assert!(!app.is_busy());
        assert!(!app.status_stale);
        assert_eq!(app.connection.server(), Some("wg0"));
        assert!(app.status_error.is_none());
    }

    #[tokio::test]
    async fn offscreen_scan_updates_only_the_import_view() {
        let mut app = App::for_test();
        app.import_scan = Some(tokio::spawn(async {
            Ok(vec![super::ImportCandidate::sample("checked")])
        }));
        app.current_screen = super::Screen::Proxy;
        app.set_info("proxy page");
        while !app.import_scan.as_ref().unwrap().is_finished() {
            tokio::task::yield_now().await;
        }
        app.finish_import_scan().await;
        assert_eq!(app.imports.rows.len(), 1);
        assert_eq!(app.message.text(), "proxy page");
        assert_eq!(app.current_screen, super::Screen::Proxy);
    }

    #[test]
    fn import_results_survive_list_errors_and_do_not_steal_focus() {
        use super::{ImportCandidate, ImportReport, OperationOutput, Screen};
        use crate::download::ImportFailure;
        let mut app = App::for_test();
        let failed = ImportCandidate::sample("failed");
        app.imports
            .replace(vec![ImportCandidate::sample("done"), failed.clone()]);
        app.current_screen = Screen::Proxy;
        app.apply_operation_output(OperationOutput::Imported {
            report: ImportReport {
                imported: vec!["done.conf".into()],
                failures: vec![ImportFailure {
                    path: failed.path.clone(),
                    error: "denied".into(),
                }],
            },
            servers: Err("unavailable".into()),
        });
        assert_eq!(app.current_screen, Screen::Proxy);
        assert!(app.message.text().contains("unavailable"));
        app.handle_import();
        assert!(!app.scanning_imports());
        assert_eq!(app.imports.selection(), vec![failed]);
        app.current_screen = Screen::Help;
        app.apply_operation_output(OperationOutput::Imported {
            report: ImportReport {
                imported: vec!["failed.conf".into()],
                failures: vec![],
            },
            servers: Ok(vec!["done".into(), "failed".into()]),
        });
        assert_eq!(app.current_screen, Screen::Help);
        assert!(!app.imports.has_failures());
        assert!(app.imports.selection().is_empty());
    }

    #[test]
    fn paste_is_text_only_and_requires_a_visible_input() {
        let mut app = App::for_test();
        app.servers = vec!["wg0".into(), "wg1".into()];
        app.handle_paste("d");
        assert!(app.pending_delete.is_none());
        app.request_delete();
        app.handle_paste("y\r\n");
        assert_eq!(app.pending_delete.as_deref(), Some("wg0"));
        assert!(!app.is_busy());
        app.cancel_delete();

        app.begin_search();
        app.push_search('W');
        app.handle_paste("G1\r\n");
        assert_eq!(app.selected_server(), Some("wg1"));
        assert!(app.search_active);
        for bad in [
            "wg\nq",
            "\x1b[A",
            &"x".repeat(super::MAX_SEARCH_INPUT_BYTES),
        ] {
            app.handle_paste(bad);
            assert_eq!(app.search_query, "WG1");
        }
        app.finish_search();
        app.handle_paste("q");
        assert_eq!(app.search_query, "WG1");
    }

    #[test]
    fn endpoint_paste_validates_the_whole_edit_at_the_cursor() {
        let mut app = App::for_test();
        let mut editor =
            EndpointEditor::new("wg0".into(), "[Peer]\nEndpoint = vpn.test:51820".into());
        editor.cursor = 3;
        app.endpoint_editor = Some(editor);
        app.handle_paste("-east");
        for bad in [
            "\nq",
            "é",
            "!",
            "\x1b",
            &"x".repeat(MAX_ENDPOINT_INPUT_BYTES),
        ] {
            app.handle_paste(bad);
            let editor = app.endpoint_editor.as_ref().unwrap();
            assert_eq!(editor.value, "vpn-east.test:51820");
            assert_eq!(editor.cursor, 8);
        }
        app.endpoint_editor.as_mut().unwrap().clear();
        app.handle_paste("[2001:db8::1]:51820\n");
        assert_eq!(app.endpoint_editor.unwrap().value, "[2001:db8::1]:51820");
    }

    #[test]
    fn cidr_paste_accepts_multiline_lists_and_rejects_bad_batches() {
        let mut app = App::for_test();
        app.cidr_editor = Some(CidrListEditor::new(CidrListField::DirectCidrs, &[]));
        app.handle_paste("192.0.2.0/24\r\n198.51.100.1\n2001:db8::/32\r");
        for bad in [
            ", 192.0.2.1\nbad",
            ",\t203.0.113.1",
            &",".repeat(MAX_CIDR_INPUT_BYTES),
        ] {
            app.handle_paste(bad);
            let editor = app.cidr_editor.as_ref().unwrap();
            assert_eq!(editor.value, "192.0.2.0/24, 198.51.100.1, 2001:db8::/32");
            assert_eq!(editor.cursor, editor.value.len());
        }
    }

    #[test]
    fn endpoint_editor_prefills_first_peer_and_edits_at_the_cursor() {
        let mut editor = EndpointEditor::new(
            "wg0".into(),
            "[Peer]\nEndpoint = old.test:1234\n[Peer]\nEndpoint = second.test:5678\n".into(),
        );
        assert_eq!(editor.value, "old.test:1234");
        assert_eq!(editor.cursor, editor.value.len());
        editor.cursor = 0;
        editor.backspace();
        editor.delete();
        editor.insert('g');
        assert_eq!(editor.value, "gld.test:1234");
        editor.cursor = editor.value.len();
        editor.delete();
        editor.backspace();
        editor.insert('5');
        assert_eq!(editor.value, "gld.test:1235");
        let value = editor.value.clone();
        for character in ['\n', '\r', '\u{1b}', '中'] {
            editor.insert(character);
        }
        assert_eq!(editor.value, value);
        editor.value = "x".repeat(MAX_ENDPOINT_INPUT_BYTES);
        editor.cursor = editor.value.len();
        editor.insert('y');
        assert_eq!(editor.value.len(), MAX_ENDPOINT_INPUT_BYTES);
    }

    #[test]
    fn cidr_editor_prefills_and_rejects_control_characters() {
        let mut editor = CidrListEditor::new(
            CidrListField::DirectCidrs,
            &["198.51.100.0/24".into(), "223.5.5.5/32".into()],
        );
        assert_eq!(editor.value, "198.51.100.0/24, 223.5.5.5/32");
        assert_eq!(editor.cursor, editor.value.len());
        editor.backspace();
        editor.insert('8');
        assert_eq!(editor.value, "198.51.100.0/24, 223.5.5.5/38");
        let snapshot = editor.value.clone();
        for ch in ['\n', '\r', '\u{1b}', '中'] {
            editor.insert(ch);
        }
        assert_eq!(editor.value, snapshot);
        editor.value = "1".repeat(MAX_CIDR_INPUT_BYTES);
        editor.cursor = editor.value.len();
        editor.insert('2');
        assert_eq!(editor.value.len(), MAX_CIDR_INPUT_BYTES);

        editor.value = "198.51.100.0/24, 223.5.5.5/32".into();
        editor.cursor = editor.value.len();
        editor.delete_word_backward();
        assert_eq!(editor.value, "198.51.100.0/24, 223.5.5.5/");
        editor.clear();
        assert!(editor.value.is_empty());
        assert_eq!(editor.cursor, 0);
    }

    #[test]
    fn connection_state_exposes_one_consistent_server() {
        assert_eq!(ConnectionState::Unknown.server(), None);
        assert_eq!(ConnectionState::Disconnected.server(), None);
        assert_eq!(
            ConnectionState::Connected("wg0".to_string()).server(),
            Some("wg0")
        );
        assert!(ConnectionState::Degraded("wg0".to_string()).is_up());
        assert!(!ConnectionState::Connecting("wg0".to_string()).is_up());
        let ambiguous = ConnectionState::Ambiguous(vec!["wg0".into(), "wg1".into()]);
        assert_eq!(ambiguous.server(), None);
        assert!(ambiguous.is_up());
        assert!(ambiguous.contains("wg1"));
        assert!(!ambiguous.contains("wg2"));
    }

    #[test]
    fn only_one_managed_active_interface_is_unambiguous() {
        let servers = vec!["wg0".to_string(), "wg1".to_string()];
        assert_eq!(
            App::single_managed_active(&["wg1".to_string()], &servers),
            Some("wg1".to_string())
        );
        assert_eq!(
            App::single_managed_active(&["external".to_string()], &servers),
            None
        );
        assert_eq!(
            App::single_managed_active(&["wg0".to_string(), "wg1".to_string()], &servers),
            None
        );
    }

    #[test]
    fn mutable_failure_never_claims_the_tunnel_is_down() {
        assert_eq!(
            App::uncertain_fallback(true, ConnectionState::Disconnected),
            ConnectionState::Unknown
        );
        assert_eq!(
            App::uncertain_fallback(false, ConnectionState::Disconnected),
            ConnectionState::Disconnected
        );
    }

    #[test]
    fn active_interface_sets_are_compared_without_order() {
        let first = vec!["wg0".to_string(), "wg1".to_string()];
        let reversed = vec!["wg1".to_string(), "wg0".to_string()];
        assert!(App::same_active_set(&first, &reversed));
        assert!(!App::same_active_set(&first, &["wg0".to_string()]));
    }

    #[test]
    fn parses_wireguard_transfer_units_and_formats_rates_and_durations() {
        assert_eq!(super::parse_transfer_bytes("512 B"), Some(512));
        assert_eq!(super::parse_transfer_bytes("1.50 KiB"), Some(1536));
        assert_eq!(
            super::parse_transfer_bytes("2.00 MiB"),
            Some(2 * 1024 * 1024)
        );
        assert_eq!(
            super::parse_transfer_bytes("1.00 GiB"),
            Some(1024 * 1024 * 1024)
        );
        assert_eq!(super::parse_transfer_bytes("invalid"), None);
        assert_eq!(super::parse_transfer_bytes("-5 MiB"), None);

        assert_eq!(super::format_rate(512), "512 B/s");
        assert_eq!(super::format_rate(2048), "2.0 KiB/s");
        assert_eq!(super::format_rate(2 * 1024 * 1024), "2.00 MiB/s");

        assert_eq!(
            super::format_duration(std::time::Duration::from_secs(9)),
            "9s"
        );
        assert_eq!(
            super::format_duration(std::time::Duration::from_secs(125)),
            "2m 05s"
        );
        assert_eq!(
            super::format_duration(std::time::Duration::from_secs(3661)),
            "1h 01m 01s"
        );
    }
}
