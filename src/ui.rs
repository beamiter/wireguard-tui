use crate::app::{App, CidrListEditor, ConnectionState, EndpointEditor, Message, Screen};
use crate::config::{ConfigDetails, ProxyMode};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Wrap,
    },
    Frame,
};

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const MIN_TERMINAL_WIDTH: u16 = 80;
const MIN_TERMINAL_HEIGHT: u16 = 24;

pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if terminal_too_small(area) {
        draw_too_small(frame, area);
        return;
    }

    let shell = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(frame, shell[0], app);
    match app.current_screen {
        Screen::Main => draw_main(frame, shell[1], app),
        Screen::Download => draw_download(frame, shell[1], app),
        Screen::Import => draw_import(frame, shell[1], app),
        Screen::Status => draw_status(frame, shell[1], app),
        Screen::Proxy => draw_proxy(frame, shell[1], app),
        Screen::Help => draw_help(frame, shell[1]),
    }
    draw_notice(frame, shell[2], app);
    draw_shortcuts(frame, shell[3], app);

    if let Some(server) = app.pending_delete.as_deref() {
        draw_delete_confirmation(frame, area, server);
    }
    if let Some(editor) = app.endpoint_editor.as_ref() {
        draw_endpoint_editor(frame, area, editor, app.is_busy());
    }
    if let Some(editor) = app.cidr_editor.as_ref() {
        draw_cidr_editor(frame, area, editor);
    }
}

fn terminal_too_small(area: Rect) -> bool {
    !supports_layout(area.width, area.height)
}

pub fn supports_layout(width: u16, height: u16) -> bool {
    width >= MIN_TERMINAL_WIDTH && height >= MIN_TERMINAL_HEIGHT
}

fn draw_too_small(frame: &mut Frame, area: Rect) {
    let message = Paragraph::new(vec![
        Line::from(Span::styled(
            "WireGuard TUI",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("Terminal is too small."),
        Line::from(format!(
            "Resize to at least {MIN_TERMINAL_WIDTH} x {MIN_TERMINAL_HEIGHT}."
        )),
    ])
    .alignment(Alignment::Center)
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(message, area);
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let (connection, color) = match &app.connection {
        ConnectionState::Unknown => ("State unknown".to_string(), Color::Yellow),
        ConnectionState::Disconnected => ("Disconnected".to_string(), Color::Red),
        ConnectionState::Connecting(server) => (
            format!("Connecting: {}", sanitize_for_terminal(server)),
            Color::Yellow,
        ),
        ConnectionState::Connected(server) => (
            format!("Connected: {}", sanitize_for_terminal(server)),
            Color::Green,
        ),
        ConnectionState::Disconnecting(server) => (
            format!("Disconnecting: {}", sanitize_for_terminal(server)),
            Color::Yellow,
        ),
        ConnectionState::Degraded(server) => (
            format!("Degraded: {}", sanitize_for_terminal(server)),
            Color::Yellow,
        ),
        ConnectionState::Ambiguous(servers) => (
            format!(
                "Multiple/unmanaged: {}",
                sanitize_for_terminal(&servers.join(", "))
            ),
            Color::Yellow,
        ),
    };

    let (proxy_badge, proxy_color) = if app.proxy_needs_apply() {
        (
            format!("[{} !]", app.proxy_config.mode.short_label()),
            Color::Yellow,
        )
    } else if app.connection.is_up() && app.routing_runtime.is_split_active() {
        (
            format!("[{} ●]", app.proxy_config.mode.short_label()),
            Color::Green,
        )
    } else {
        (format!("[{}]", app.proxy_config.mode.short_label()), ACCENT)
    };

    let mut spans = vec![
        Span::styled(
            " WireGuard TUI ",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(connection, Style::default().fg(color)),
        Span::raw("  "),
        Span::styled(proxy_badge, Style::default().fg(proxy_color)),
    ];
    if let Some(label) = app.operation_label() {
        const SPINNER: [&str; 4] = ["|", "/", "-", "\\"];
        spans.extend([
            Span::raw("  "),
            Span::styled(
                format!(
                    "{} {}",
                    SPINNER[app.spinner_frame % SPINNER.len()],
                    sanitize_for_terminal(label)
                ),
                Style::default().fg(Color::Yellow),
            ),
        ]);
    }

    let header = Paragraph::new(Line::from(spans))
        .block(Block::default().borders(Borders::ALL))
        .alignment(Alignment::Left);
    frame.render_widget(header, area);
}

fn draw_main(frame: &mut Frame, area: Rect, app: &App) {
    let panels = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(area);

    draw_server_list(frame, panels[0], app);
    draw_details(frame, panels[1], app);
}

fn draw_server_list(frame: &mut Frame, area: Rect, app: &App) {
    let visible = app.visible_server_indices();
    let title = if app.search_query.is_empty() {
        format!(" Servers ({}) ", app.servers.len())
    } else {
        format!(
            " Servers ({}/{}) | /{}{} ",
            visible.len(),
            app.servers.len(),
            sanitize_for_terminal(&app.search_query),
            if app.search_active { "_" } else { "" }
        )
    };

    if visible.is_empty() {
        let text = if app.search_query.is_empty() {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No WireGuard configs found",
                    Style::default().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from("Press i to scan your Downloads folder."),
            ]
        } else {
            vec![
                Line::from(""),
                Line::from("No servers match this search."),
                Line::from("Press Esc to clear the filter."),
            ]
        };
        frame.render_widget(
            Paragraph::new(text)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true })
                .block(Block::default().title(title).borders(Borders::ALL)),
            area,
        );
        return;
    }

    let items: Vec<ListItem> = visible
        .iter()
        .filter_map(|index| app.servers.get(*index))
        .map(|server| {
            let is_active = app.connection.contains(server) && app.connection.is_up();
            let marker = if is_active { "●" } else { "○" };
            let style = if is_active {
                Style::default().fg(Color::Green)
            } else {
                Style::default().fg(Color::White)
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {marker} "), style),
                Span::styled(sanitize_for_terminal(server), style),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(Block::default().title(title).borders(Borders::ALL))
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_selected(Some(app.selected_index));
    frame.render_stateful_widget(list, area, &mut state);

    if visible.len() > area.height.saturating_sub(2) as usize {
        let mut scrollbar_state = ScrollbarState::new(visible.len()).position(app.selected_index);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(
            scrollbar,
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut scrollbar_state,
        );
    }
}

fn draw_details(frame: &mut Frame, area: Rect, app: &App) {
    let Some(server) = app.selected_server() else {
        frame.render_widget(
            Paragraph::new("Select a server to inspect its configuration.")
                .alignment(Alignment::Center)
                .block(Block::default().title(" Details ").borders(Borders::ALL)),
            area,
        );
        return;
    };

    let live = (app.connection.server() == Some(server) && app.connection.is_up()).then_some(
        LiveDetails {
            stale: app.status_stale,
            handshake: non_empty(&app.status.latest_handshake),
            received: non_empty(&app.status.transfer_received),
            sent: non_empty(&app.status.transfer_sent),
            public_ip: app.current_ip.as_deref(),
        },
    );
    let proxy_label = proxy_inline_summary(app);
    let lines = build_details_lines(
        server,
        app.selected_details.as_ref(),
        app.selected_details_error.as_deref(),
        live,
        Some(proxy_label.as_str()),
    );

    render_details(frame, area, lines);
}

fn proxy_inline_summary(app: &App) -> String {
    let mode = app.proxy_config.mode.short_label();
    if app.proxy_needs_apply() {
        format!("{mode} (pending apply, press p)")
    } else if app.connection.is_up() {
        if app.routing_runtime.is_split_active() {
            format!("{mode} (active)")
        } else {
            format!("{mode} (all via VPN)")
        }
    } else {
        match app.proxy_config.mode {
            ProxyMode::BypassCn => "Bypass CN (CN direct)".to_string(),
            ProxyMode::Global => "Global (all via VPN)".to_string(),
            ProxyMode::Custom => format!(
                "Custom ({} direct, {} proxy)",
                app.proxy_config.direct_cidrs.len(),
                app.proxy_config.proxy_cidrs.len()
            ),
        }
    }
}

#[derive(Clone, Copy)]
struct LiveDetails<'a> {
    stale: bool,
    handshake: Option<&'a str>,
    received: Option<&'a str>,
    sent: Option<&'a str>,
    public_ip: Option<&'a str>,
}

fn build_details_lines(
    server: &str,
    details: Option<&ConfigDetails>,
    details_error: Option<&str>,
    live: Option<LiveDetails<'_>>,
    proxy_summary: Option<&str>,
) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(Span::styled(
        sanitize_for_terminal(server),
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    ))];

    if let Some(details) = details {
        push_detail(&mut lines, "Address", details.interface_address.as_deref());
        push_detail(&mut lines, "DNS", details.dns.as_deref());
        push_detail(&mut lines, "Endpoint", details.endpoint.as_deref());
        push_detail(&mut lines, "Allowed IPs", details.allowed_ips.as_deref());
        let public_key = details.peer_public_key.as_deref().map(shorten_key);
        push_detail(&mut lines, "Peer key", public_key.as_deref());
        push_detail(
            &mut lines,
            "Private key",
            Some(if details.private_key_configured {
                "Configured (hidden)"
            } else {
                "Missing"
            }),
        );
        push_detail(
            &mut lines,
            "Keepalive",
            details.persistent_keepalive.as_deref(),
        );
    } else if let Some(error) = details_error {
        lines.push(Line::from(Span::styled(
            format!("Config unavailable: {}", sanitize_for_terminal(error)),
            Style::default().fg(Color::Red),
        )));
    }
    if let Some(proxy) = proxy_summary {
        push_detail(&mut lines, "Proxy", Some(proxy));
    }

    if let Some(live) = live {
        lines.push(Line::from(Span::styled(
            if live.stale {
                "Live status (stale)"
            } else {
                "Live status"
            },
            Style::default()
                .fg(if live.stale {
                    Color::Yellow
                } else {
                    Color::Green
                })
                .add_modifier(Modifier::BOLD),
        )));
        push_detail(&mut lines, "Handshake", live.handshake);
        push_detail(&mut lines, "Received", live.received);
        push_detail(&mut lines, "Sent", live.sent);
        push_detail(&mut lines, "Public IP", live.public_ip);
    }

    lines
}

fn render_details(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::default().title(" Details ").borders(Borders::ALL)),
        area,
    );
}

fn draw_download(frame: &mut Frame, area: Rect, app: &App) {
    let lines = vec![
        Line::from(Span::styled(
            "Download WireGuard configurations",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("1. Open: ", Style::default().fg(Color::Yellow)),
            Span::styled(
                sanitize_for_terminal(app.downloader.get_download_url()),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ]),
        Line::from("   Press b to launch the system browser."),
        Line::from(""),
        Line::from(vec![
            Span::styled("2. Sign in: ", Style::default().fg(Color::Yellow)),
            Span::raw("enter provider credentials only in the browser page."),
        ]),
        Line::from("   wireguard-tui never stores or sends provider credentials."),
        Line::from(""),
        Line::from(vec![
            Span::styled("3. Download: ", Style::default().fg(Color::Yellow)),
            Span::raw("choose the servers you need and save their .conf files to:"),
        ]),
        Line::from(format!(
            "   {}",
            sanitize_for_terminal(&app.downloader.downloads_dir().display().to_string())
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("4. Import: ", Style::default().fg(Color::Yellow)),
            Span::raw("return here and press i."),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Security: imported files are validated; shell hooks and unsafe names are rejected.",
            Style::default().fg(Color::Yellow),
        )),
    ];

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(" Download & Import ")
            .borders(Borders::ALL),
    );
    let max_scroll = paragraph
        .line_count(area.width)
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    let paragraph = paragraph.scroll((app.download_scroll.min(max_scroll), 0));
    frame.render_widget(paragraph, area);
}

fn draw_import(frame: &mut Frame, area: Rect, app: &App) {
    if app.import_configs.is_empty() {
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "No safe WireGuard configs found",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(format!(
                "Scanned: {}",
                sanitize_for_terminal(&app.downloader.downloads_dir().display().to_string())
            )),
            Line::from("Press o for download instructions or r to scan again."),
        ])
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
        .block(Block::default().title(" Import ").borders(Borders::ALL));
        frame.render_widget(empty, area);
        return;
    }

    let items: Vec<ListItem> = app
        .import_configs
        .iter()
        .enumerate()
        .map(|(index, path)| {
            let checked = app.import_checked.get(index).copied().unwrap_or(false);
            let checkbox = if checked { "[x]" } else { "[ ]" };
            let style = Style::default().fg(if checked { Color::Green } else { Color::White });
            let display = app.import_display.get(index).cloned().unwrap_or_else(|| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "unknown".to_string())
            });
            ListItem::new(format!(" {checkbox} {}", sanitize_for_terminal(&display))).style(style)
        })
        .collect();
    let selected_count = app
        .import_checked
        .iter()
        .filter(|checked| **checked)
        .count();
    let title = format!(
        " Import | {} found, {selected_count} selected ",
        app.import_configs.len()
    );
    let list = List::new(items)
        .block(Block::default().title(title).borders(Borders::ALL))
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_selected(Some(app.import_selected));
    frame.render_stateful_widget(list, area, &mut state);
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines = Vec::new();
    push_detail(
        &mut lines,
        "Interface",
        non_empty(&app.status.interface).or_else(|| app.connection.server()),
    );
    push_detail(
        &mut lines,
        "State",
        Some(match &app.connection {
            ConnectionState::Unknown => "Unknown / unavailable",
            ConnectionState::Disconnected => "Disconnected",
            ConnectionState::Connecting(_) => "Connecting",
            ConnectionState::Connected(_) => "Connected",
            ConnectionState::Disconnecting(_) => "Disconnecting",
            ConnectionState::Degraded(_) => "Degraded / stale",
            ConnectionState::Ambiguous(_) => "Multiple or unmanaged interfaces",
        }),
    );
    push_detail(&mut lines, "Public IP", app.current_ip.as_deref());
    push_detail(
        &mut lines,
        "Proxy mode",
        Some(app.proxy_config.mode.description()),
    );
    let split_state = if let Some(report) = &app.last_routing_report {
        if app.proxy_needs_apply() {
            format!("{} (pending apply)", report.summary_text())
        } else {
            report.summary_text()
        }
    } else if app.routing_runtime.is_split_active() {
        format!(
            "Active (IPv4 direct: {}, IPv6 direct: {})",
            if app.routing_runtime.direct_v4_active {
                "on"
            } else {
                "off"
            },
            if app.routing_runtime.direct_v6_active {
                "on"
            } else {
                "off"
            }
        )
    } else if app.proxy_needs_apply() {
        "Not applied to active tunnel (press p -> a)".to_string()
    } else {
        "Inactive".to_string()
    };
    push_detail(&mut lines, "Split routing", Some(split_state.as_str()));
    lines.push(Line::from(""));
    push_detail(&mut lines, "Endpoint", non_empty(&app.status.endpoint));
    push_detail(
        &mut lines,
        "Allowed IPs",
        non_empty(&app.status.allowed_ips),
    );
    push_detail(
        &mut lines,
        "Listening port",
        non_empty(&app.status.listening_port),
    );
    push_detail(
        &mut lines,
        "Latest handshake",
        non_empty(&app.status.latest_handshake),
    );
    lines.push(Line::from(""));
    push_detail(
        &mut lines,
        "Received",
        non_empty(&app.status.transfer_received),
    );
    push_detail(&mut lines, "Sent", non_empty(&app.status.transfer_sent));
    let public_key = non_empty(&app.status.public_key).map(shorten_key);
    push_detail(&mut lines, "Public key", public_key.as_deref());

    if let Some(error) = &app.status_error {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("Diagnostic: ", Style::default().fg(Color::Yellow)),
            Span::styled(
                sanitize_for_terminal(error),
                Style::default().fg(Color::Red),
            ),
        ]));
    }

    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
        Block::default()
            .title(if app.status_stale {
                " Status (stale) "
            } else {
                " Status "
            })
            .borders(Borders::ALL),
    );
    let max_scroll = paragraph
        .line_count(area.width)
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(
        paragraph.scroll((app.status_scroll.min(max_scroll), 0)),
        area,
    );
}

fn draw_proxy(frame: &mut Frame, area: Rect, app: &App) {
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(5)])
        .split(area);

    let direct_preview = format_cidr_preview(&app.proxy_config.direct_cidrs);
    let proxy_preview = format_cidr_preview(&app.proxy_config.proxy_cidrs);
    let cn_db_label = format!(
        "{} ({} IPv4, {} IPv6)",
        app.china_ip_summary.source.label(),
        app.china_ip_summary.ipv4_count,
        app.china_ip_summary.ipv6_count
    );

    let rows = [
        (
            "Routing mode",
            app.proxy_config.mode.description().to_string(),
        ),
        (
            "Bypass China IPv6",
            if app.proxy_config.bypass_ipv6 {
                "[x] Enabled (when IPv6 gateway exists)".to_string()
            } else {
                "[ ] Disabled".to_string()
            },
        ),
        ("Custom direct CIDRs", direct_preview),
        ("Custom proxy CIDRs", proxy_preview),
        ("China IP database", cn_db_label),
    ];

    let items: Vec<ListItem> = rows
        .iter()
        .map(|(label, value)| {
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {label:<20} "), Style::default().fg(Color::Yellow)),
                Span::styled(
                    sanitize_for_terminal(value),
                    Style::default().fg(Color::White),
                ),
            ]))
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .title(" Proxy & Split Routing ")
                .borders(Borders::ALL),
        )
        .highlight_symbol("› ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_selected(Some(app.proxy_selected));
    frame.render_stateful_widget(list, sections[0], &mut state);

    let policy_note = match app.proxy_config.mode {
        ProxyMode::BypassCn => {
            "Non-China networks -> WireGuard VPN; China networks & LAN -> Direct."
        }
        ProxyMode::Global => {
            "All traffic routed through WireGuard VPN; no China bypass routes installed."
        }
        ProxyMode::Custom => {
            "Only custom direct CIDRs & LAN go direct; all other traffic -> WireGuard VPN."
        }
    };

    let mut info_lines = vec![Line::from(vec![
        Span::styled("Policy: ", Style::default().fg(Color::Yellow)),
        Span::styled(policy_note, Style::default().fg(Color::White)),
    ])];

    let runtime_line = if let Some(server) = app.connection.server() {
        if app.proxy_needs_apply() {
            Line::from(Span::styled(
                format!(
                    "Pending changes for active tunnel '{}': press a to apply immediately.",
                    sanitize_for_terminal(server)
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
        } else if let Some(report) = &app.last_routing_report {
            Line::from(vec![
                Span::styled("Applied: ", Style::default().fg(Color::Green)),
                Span::styled(
                    sanitize_for_terminal(&report.summary_text()),
                    Style::default().fg(Color::Green),
                ),
            ])
        } else if app.routing_runtime.is_split_active() {
            Line::from(Span::styled(
                "Kernel split-routing rules are active.",
                Style::default().fg(Color::Green),
            ))
        } else {
            Line::from(Span::styled(
                format!(
                    "Active tunnel '{}' has no split-routing rules installed.",
                    sanitize_for_terminal(server)
                ),
                Style::default().fg(ACCENT),
            ))
        }
    } else {
        Line::from(Span::styled(
            "Disconnected: saved settings will apply automatically when you connect.",
            Style::default().fg(MUTED),
        ))
    };
    info_lines.push(runtime_line);
    info_lines.push(Line::from(Span::styled(
        "Tip: Enter/Space changes option; u updates China IPs from APNIC; x restores built-in.",
        Style::default().fg(MUTED),
    )));

    frame.render_widget(
        Paragraph::new(info_lines).wrap(Wrap { trim: false }).block(
            Block::default()
                .title(" Routing Status ")
                .borders(Borders::ALL),
        ),
        sections[1],
    );
}

fn format_cidr_preview(cidrs: &[String]) -> String {
    if cidrs.is_empty() {
        return "(none) - Enter to edit".to_string();
    }
    let joined = cidrs.join(", ");
    if joined.chars().count() <= 38 {
        format!("({}) {joined}", cidrs.len())
    } else {
        let prefix: String = joined.chars().take(37).collect();
        format!("({}) {prefix}…", cidrs.len())
    }
}

fn draw_cidr_editor(frame: &mut Frame, area: Rect, editor: &CidrListEditor) {
    let popup = centered_rect(94, 13, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default()
            .title(format!(" {} ", editor.field.title()))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
        popup,
    );
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    let sections = Layout::default()
        .constraints([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                editor.field.description(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from("Format: 203.0.113.0/24, 223.5.5.5, 2001:db8::/32 (leave empty to clear)"),
            Line::from("Host bits are normalized; /0 and loopback ranges are rejected."),
        ])
        .wrap(Wrap { trim: false }),
        sections[0],
    );
    let input = sections[1];
    let visible_width = input.width.saturating_sub(2) as usize;
    let offset = editor
        .cursor
        .saturating_sub(visible_width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(editor.value.as_str())
            .scroll((0, offset as u16))
            .block(Block::default().title(" CIDRs ").borders(Borders::ALL)),
        input,
    );
    frame.render_widget(
        Paragraph::new(
            "Enter: save    Esc: cancel\nLeft/Right, Home/End: move    Backspace/Delete: erase",
        )
        .wrap(Wrap { trim: false }),
        sections[2],
    );
    if visible_width > 0 {
        frame.set_cursor_position((input.x + 1 + (editor.cursor - offset) as u16, input.y + 1));
    }
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let help = vec![
        Line::from(Span::styled(
            "Keyboard reference",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        help_line("↑/↓, j/k", "Move selection or scroll"),
        help_line("Home/End, PgUp/PgDn", "Jump through the server list"),
        help_line("Enter", "Connect or disconnect the selected server"),
        help_line("/", "Filter servers by name"),
        help_line("p", "Proxy & split-routing config (default: Bypass CN)"),
        help_line("r", "Refresh configuration and status"),
        help_line("o / i", "Download instructions / import configs"),
        help_line("s", "Connection details and public IP"),
        help_line("e", "Edit the selected config's first peer endpoint"),
        help_line("d", "Delete after explicit confirmation"),
        help_line("Esc", "Go back, clear search, or dismiss an error"),
        help_line("q / Ctrl+C", "Quit"),
    ];
    frame.render_widget(
        Paragraph::new(help)
            .wrap(Wrap { trim: false })
            .block(Block::default().title(" Help ").borders(Borders::ALL)),
        area,
    );
}

fn help_line<'a>(key: &'a str, description: &'a str) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("{key:<22}"), Style::default().fg(Color::Yellow)),
        Span::raw(description),
    ])
}

fn draw_notice(frame: &mut Frame, area: Rect, app: &App) {
    let (color, prefix) = match app.message {
        Message::None => (MUTED, ""),
        Message::Info(_) => (Color::Blue, "Info: "),
        Message::Error(_) => (Color::Red, "Error: "),
        Message::Success(_) => (Color::Green, "Success: "),
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                prefix,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                sanitize_for_terminal(app.message.text()),
                Style::default().fg(color),
            ),
        ]))
        .wrap(Wrap { trim: true })
        .block(Block::default().borders(Borders::TOP)),
        area,
    );
}

fn draw_shortcuts(frame: &mut Frame, area: Rect, app: &App) {
    let text = if app.endpoint_editor.is_some() {
        if app.is_busy() {
            "Saving endpoint | please wait"
        } else {
            "Enter save | Esc cancel | ←→ Home/End move cursor | Backspace/Delete erase"
        }
    } else if app.cidr_editor.is_some() {
        "Enter save | Esc cancel | ←→ Home/End move cursor | Backspace/Delete erase"
    } else if app.pending_delete.is_some() {
        "y/Enter confirm delete | n/Esc cancel"
    } else if app.is_busy() {
        "Background operation active | navigation and Esc remain available"
    } else {
        match app.current_screen {
            Screen::Main => {
                "↑↓/jk nav | Enter connect | / search | p proxy | e endpoint | r refresh | o dl | i import | d del | s status | ? help | q quit"
            }
            Screen::Download => "↑↓ scroll | b open browser | i import | Esc back | q quit",
            Screen::Import if app.import_configs.is_empty() => {
                "r rescan | o download info | Esc back | q quit"
            }
            Screen::Import => {
                "↑↓/jk navigate | Space toggle | a/n all/none | Enter import | r rescan | o download | Esc back | q quit"
            }
            Screen::Status => "↑↓/jk scroll | r refresh | Esc back | q quit",
            Screen::Proxy => {
                "↑↓/jk select | Enter/Space change | ←→ mode | a apply live | u update CN | x built-in | Esc back | q quit"
            }
            Screen::Help => "Esc or ? back | q quit",
        }
    };
    frame.render_widget(
        Paragraph::new(text)
            .style(Style::default().fg(MUTED))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_endpoint_editor(frame: &mut Frame, area: Rect, editor: &EndpointEditor, busy: bool) {
    let popup = centered_rect(94, 13, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Block::default()
            .title(" Edit Endpoint ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ACCENT)),
        popup,
    );
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    let sections = Layout::default()
        .constraints([
            Constraint::Length(4),
            Constraint::Length(3),
            Constraint::Min(1),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                sanitize_for_terminal(&editor.server),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from("Edits the first [Peer]; takes effect on the next connection."),
            Line::from("Format: host:port or [IPv6]:port (1-65535)"),
        ])
        .wrap(Wrap { trim: false }),
        sections[0],
    );
    let input = sections[1];
    let visible_width = input.width.saturating_sub(2) as usize;
    let offset = editor
        .cursor
        .saturating_sub(visible_width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(editor.value.as_str())
            .scroll((0, offset as u16))
            .block(Block::default().title(" Endpoint ").borders(Borders::ALL)),
        input,
    );
    frame.render_widget(
        Paragraph::new(if busy {
            "Saving endpoint..."
        } else {
            "Enter: save    Esc: cancel\nLeft/Right, Home/End: move    Backspace/Delete: erase"
        })
        .wrap(Wrap { trim: false }),
        sections[2],
    );
    if !busy && visible_width > 0 {
        frame.set_cursor_position((input.x + 1 + (editor.cursor - offset) as u16, input.y + 1));
    }
}

fn draw_delete_confirmation(frame: &mut Frame, area: Rect, server: &str) {
    let popup = centered_rect(84, 11, area);
    frame.render_widget(Clear, popup);
    let dialog = Paragraph::new(vec![
        Line::from(Span::styled(
            format!("Delete configuration '{}'?", sanitize_for_terminal(server)),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("An active interface will be disconnected first."),
        Line::from("Press y or Enter to delete; n or Esc to cancel."),
    ])
    .alignment(Alignment::Center)
    .wrap(Wrap { trim: true })
    .block(
        Block::default()
            .title(" Confirm delete ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Red)),
    );
    frame.render_widget(dialog, popup);
}

fn centered_rect(width_percent: u16, height: u16, area: Rect) -> Rect {
    let vertical_margin = area.height.saturating_sub(height) / 2;
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(vertical_margin),
            Constraint::Length(height.min(area.height)),
            Constraint::Min(0),
        ])
        .split(area);
    let horizontal_margin = (100_u16.saturating_sub(width_percent)) / 2;
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(horizontal_margin),
            Constraint::Percentage(width_percent),
            Constraint::Percentage(horizontal_margin),
        ])
        .split(vertical[1])[1]
}

fn push_detail(lines: &mut Vec<Line<'static>>, label: &str, value: Option<&str>) {
    let value = value
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("-")
        .to_owned();
    let value = sanitize_for_terminal(&value);
    lines.push(Line::from(vec![
        Span::styled(format!("{label}: "), Style::default().fg(Color::Yellow)),
        Span::styled(value, Style::default().fg(Color::White)),
    ]));
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.trim().is_empty()).then_some(value)
}

fn shorten_key(key: &str) -> String {
    let mut characters = key.chars();
    let prefix: String = characters.by_ref().take(20).collect();
    if characters.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn sanitize_for_terminal(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    for character in value.chars() {
        sanitized.push(if is_unsafe_terminal_character(character) {
            '�'
        } else {
            character
        });
    }
    sanitized
}

fn is_unsafe_terminal_character(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, buffer::Buffer, Terminal};

    fn buffer_text(buffer: &Buffer) -> String {
        let mut rendered = String::new();
        for y in buffer.area.y..buffer.area.bottom() {
            for x in buffer.area.x..buffer.area.right() {
                rendered.push_str(buffer[(x, y)].symbol());
            }
            rendered.push('\n');
        }
        rendered
    }

    fn render_details_at_80_by_24(
        details: &ConfigDetails,
        server: &str,
        live: LiveDetails<'_>,
    ) -> Buffer {
        let backend = TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                let shell = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3),
                        Constraint::Min(5),
                        Constraint::Length(3),
                        Constraint::Length(2),
                    ])
                    .split(frame.area());
                let panels = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
                    .split(shell[1]);
                render_details(
                    frame,
                    panels[1],
                    build_details_lines(
                        server,
                        Some(details),
                        None,
                        Some(live),
                        Some("Bypass CN (active)"),
                    ),
                );
            })
            .expect("render details");
        terminal.backend().buffer().clone()
    }

    #[test]
    fn tiny_terminals_render_without_panicking_and_threshold_is_exact() {
        assert!(terminal_too_small(Rect::new(0, 0, 79, 24)));
        assert!(terminal_too_small(Rect::new(0, 0, 80, 23)));
        assert!(!terminal_too_small(Rect::new(0, 0, 80, 24)));

        for (width, height) in [(1, 1), (10, 3), (79, 23)] {
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|frame| draw_too_small(frame, frame.area()))
                .expect("render small-terminal message");
        }

        let backend = TestBackend::new(79, 23);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw_too_small(frame, frame.area()))
            .expect("render minimum-size guidance");
        assert!(buffer_text(terminal.backend().buffer()).contains("80 x 24"));
    }

    #[test]
    fn main_details_fit_completely_at_80_by_24() {
        let details = ConfigDetails {
            interface_address: Some("10.0.0.2/32".to_string()),
            dns: Some("1.1.1.1".to_string()),
            peer_public_key: Some("abcdefghijklmnopqrstuvwxyz0123456789=".to_string()),
            endpoint: Some("vpn.example:51820".to_string()),
            allowed_ips: Some("0.0.0.0/0, ::/0".to_string()),
            persistent_keepalive: Some("25".to_string()),
            private_key_configured: true,
        };
        let buffer = render_details_at_80_by_24(
            &details,
            "example",
            LiveDetails {
                stale: false,
                handshake: Some("12 seconds ago"),
                received: Some("1.2 MiB"),
                sent: Some("345 KiB"),
                public_ip: Some("203.0.113.7"),
            },
        );
        let rendered = buffer_text(&buffer);

        assert!(rendered.contains("Address: 10.0.0.2/32"));
        assert!(rendered.contains("Proxy: Bypass CN (active)"));
        assert!(rendered.contains("Live status"));
        assert!(rendered.contains("Public IP: 203.0.113.7"));
    }

    #[test]
    fn unicode_is_preserved_and_terminal_controls_never_reach_cells() {
        let details = ConfigDetails {
            interface_address: Some("香港🚀\u{1b}[31m\nspoof".to_string()),
            dns: Some("1.1.1.1\u{202e}hidden".to_string()),
            peer_public_key: Some("密钥\tvalue".to_string()),
            endpoint: Some("東京.example:51820".to_string()),
            allowed_ips: Some("0.0.0.0/0".to_string()),
            persistent_keepalive: Some("25".to_string()),
            private_key_configured: true,
        };
        let buffer = render_details_at_80_by_24(
            &details,
            "香港🚀\u{1b}[2J",
            LiveDetails {
                stale: true,
                handshake: Some("刚刚\rnow"),
                received: Some("1 MiB"),
                sent: Some("2 MiB"),
                public_ip: Some("203.0.113.9\u{7}"),
            },
        );
        let rendered = buffer_text(&buffer);

        // Wide glyphs occupy a continuation cell in Ratatui's buffer, so
        // inspect them individually instead of requiring adjacent cell text.
        for character in ['香', '港', '🚀', '東', '京'] {
            assert!(rendered.contains(character));
        }
        assert!(rendered.contains(".example"));
        assert!(rendered.contains('�'));
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(buffer.content.iter().all(|cell| cell
            .symbol()
            .chars()
            .all(|character| !is_unsafe_terminal_character(character))));
    }

    #[test]
    fn endpoint_editor_fits_at_minimum_size_and_scrolls_long_values() {
        let mut editor = EndpointEditor::new("server-1234567".into(), String::new());
        let backend = TestBackend::new(MIN_TERMINAL_WIDTH, MIN_TERMINAL_HEIGHT);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        for (value, cursor) in [
            ("vpn.example:51820".to_string(), 4),
            (format!("{}:51820", "x".repeat(253)), 259),
        ] {
            editor.value = value;
            editor.cursor = cursor;
            terminal
                .draw(|frame| draw_endpoint_editor(frame, frame.area(), &editor, false))
                .unwrap();
            let rendered = buffer_text(terminal.backend().buffer());
            for text in [
                "Edit Endpoint",
                "server-1234567",
                "first [Peer]",
                "Format: host:port",
                "Enter: save",
                "Esc: cancel",
                "Home/End",
                "Backspace/Delete",
            ] {
                assert!(rendered.contains(text), "missing {text}");
            }
            if cursor == 259 {
                assert!(rendered.contains(":51820"));
            } else {
                assert!(rendered.contains("vpn.example:51820"));
            }
            let position = terminal.get_cursor_position().unwrap();
            assert!(position.x < MIN_TERMINAL_WIDTH && position.y < MIN_TERMINAL_HEIGHT);
        }
    }

    #[test]
    fn delete_confirmation_fits_at_the_minimum_supported_size() {
        let backend = TestBackend::new(MIN_TERMINAL_WIDTH, MIN_TERMINAL_HEIGHT);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw_delete_confirmation(frame, frame.area(), "server-1234567\u{1b}[31m"))
            .expect("render delete confirmation");
        let rendered = buffer_text(terminal.backend().buffer());

        assert!(rendered.contains("Delete configuration"));
        assert!(rendered.contains("An active interface will be"));
        assert!(rendered.contains("Press y or Enter to delete"));
        assert!(rendered.contains("n or Esc"));
        assert!(rendered.contains("cancel."));
        assert!(!rendered.contains('\u{1b}'));
    }

    #[test]
    fn cidr_editor_fits_at_minimum_size_and_scrolls_long_values() {
        let mut editor = CidrListEditor::new(
            crate::app::CidrListField::DirectCidrs,
            &["198.51.100.0/24".to_string()],
        );
        let backend = TestBackend::new(MIN_TERMINAL_WIDTH, MIN_TERMINAL_HEIGHT);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        editor.value = format!("{}, 223.5.5.5/32", "198.51.100.0/24, ".repeat(12));
        editor.cursor = editor.value.len();
        terminal
            .draw(|frame| draw_cidr_editor(frame, frame.area(), &editor))
            .unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Edit Custom Direct CIDRs"));
        assert!(rendered.contains("223.5.5.5/32"));
        assert!(rendered.contains("Enter: save"));
        let position = terminal.get_cursor_position().unwrap();
        assert!(position.x < MIN_TERMINAL_WIDTH && position.y < MIN_TERMINAL_HEIGHT);
    }

    #[test]
    fn help_screen_fits_completely_at_minimum_size() {
        let backend = TestBackend::new(MIN_TERMINAL_WIDTH, MIN_TERMINAL_HEIGHT);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                let shell = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length(3),
                        Constraint::Min(5),
                        Constraint::Length(3),
                        Constraint::Length(2),
                    ])
                    .split(frame.area());
                draw_help(frame, shell[1]);
            })
            .unwrap();
        let rendered = buffer_text(terminal.backend().buffer());
        assert!(rendered.contains("Proxy & split-routing config"));
        assert!(rendered.contains("q / Ctrl+C"));
    }
}
