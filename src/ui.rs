use crate::app::{
    format_duration, format_rate, App, CidrListEditor, ConnectionState, EndpointEditor, Message,
    Screen,
};
use crate::config::{parse_cidr_list_input, validate_endpoint, ConfigDetails, ProxyMode};
use crate::import::ImportState;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
        ScrollbarOrientation, ScrollbarState, Sparkline, Wrap,
    },
    Frame,
};

const ACCENT: Color = Color::Cyan;
const SUCCESS: Color = Color::Green;
const WARNING: Color = Color::Yellow;
const DANGER: Color = Color::Red;
const TEXT: Color = Color::White;
const LABEL: Color = Color::Gray;
const MUTED: Color = Color::DarkGray;

const MIN_TERMINAL_WIDTH: u16 = 80;
const MIN_TERMINAL_HEIGHT: u16 = 24;
const BRAILLE_SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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

fn spinner_glyph(frame_count: usize) -> &'static str {
    BRAILLE_SPINNER[frame_count % BRAILLE_SPINNER.len()]
}

fn panel_block(title: impl Into<String>, focused: bool) -> Block<'static> {
    let border_color = if focused { ACCENT } else { MUTED };
    let title_style = if focused {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(LABEL).add_modifier(Modifier::BOLD)
    };
    Block::default()
        .title(Span::styled(title.into(), title_style))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
}

fn modal_block(title: impl Into<String>, border_color: Color) -> Block<'static> {
    Block::default()
        .title(Span::styled(
            title.into(),
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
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
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(WARNING)),
    );
    frame.render_widget(message, area);
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(MUTED));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let (conn_icon, conn_text, conn_color) = match &app.connection {
        ConnectionState::Unknown => ("?", "Unknown".to_string(), WARNING),
        ConnectionState::Disconnected => ("○", "Disconnected".to_string(), MUTED),
        ConnectionState::Connecting(server) => (
            spinner_glyph(app.spinner_frame),
            format!("Connecting {}", sanitize_for_terminal(server)),
            WARNING,
        ),
        ConnectionState::Connected(server) => ("●", sanitize_for_terminal(server), SUCCESS),
        ConnectionState::Disconnecting(server) => (
            spinner_glyph(app.spinner_frame),
            format!("Stopping {}", sanitize_for_terminal(server)),
            WARNING,
        ),
        ConnectionState::Degraded(server) => (
            "◐",
            format!("{} (stale)", sanitize_for_terminal(server)),
            WARNING,
        ),
        ConnectionState::Ambiguous(servers) => (
            "!",
            format!("Multi: {}", sanitize_for_terminal(&servers.join(","))),
            WARNING,
        ),
    };

    let (proxy_badge, proxy_style) = if app.proxy_needs_apply() {
        (
            format!(" ⇄ {} ! ", app.proxy_config.mode.short_label()),
            Style::default()
                .fg(Color::Black)
                .bg(WARNING)
                .add_modifier(Modifier::BOLD),
        )
    } else if app.connection.is_up() && app.routing_runtime.is_split_active() {
        (
            format!(" ⇄ {} ● ", app.proxy_config.mode.short_label()),
            Style::default().fg(SUCCESS).add_modifier(Modifier::BOLD),
        )
    } else {
        (
            format!(" ⇄ {} ", app.proxy_config.mode.short_label()),
            Style::default().fg(ACCENT),
        )
    };

    let wide = inner.width >= 96;
    let mut left_spans = vec![
        Span::styled(
            if wide { " WG-TUI " } else { " WG " },
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{conn_icon} {conn_text}"),
            Style::default().fg(conn_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(proxy_badge, proxy_style),
    ];
    if wide {
        if let Some(ip) = app.current_ip.as_deref() {
            left_spans.push(Span::raw(" "));
            left_spans.push(Span::styled(
                format!("IP:{}", sanitize_for_terminal(ip)),
                Style::default().fg(LABEL),
            ));
        }
    }

    let tabs = if wide {
        [
            ("1", "Servers", Screen::Main),
            ("2", "Proxy", Screen::Proxy),
            ("3", "Status", Screen::Status),
            ("4", "Import", Screen::Import),
        ]
    } else {
        [
            ("1", "Srv", Screen::Main),
            ("2", "Prx", Screen::Proxy),
            ("3", "Sta", Screen::Status),
            ("4", "Imp", Screen::Import),
        ]
    };
    let mut right_spans = Vec::with_capacity(tabs.len() * 3);
    for (index, (key, name, screen)) in tabs.iter().enumerate() {
        if index > 0 {
            right_spans.push(Span::raw(" "));
        }
        let active = app.current_screen == *screen;
        if active {
            right_spans.push(Span::styled(
                format!(" {key}:{name} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(ACCENT)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            right_spans.push(Span::styled(format!("{key}:"), Style::default().fg(MUTED)));
            right_spans.push(Span::styled(*name, Style::default().fg(LABEL)));
        }
    }

    let tabs_width = if wide { 36_u16 } else { 26_u16 };
    let header_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(20), Constraint::Length(tabs_width)])
        .split(inner);

    frame.render_widget(Paragraph::new(Line::from(left_spans)), header_cols[0]);
    frame.render_widget(
        Paragraph::new(Line::from(right_spans)).alignment(Alignment::Right),
        header_cols[1],
    );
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
    let show_search_bar = app.search_active || !app.search_query.is_empty();
    let fav_count = app.favorites_count();
    let title = if app.favorites_only {
        format!(" ★ Favorites ({}/{}) ", visible.len(), fav_count)
    } else if !app.search_query.is_empty() {
        format!(" Servers ({}/{}) ", visible.len(), app.servers.len())
    } else if fav_count > 0 {
        format!(" Servers ({} · ★{fav_count}) ", app.servers.len())
    } else {
        format!(" Servers ({}) ", app.servers.len())
    };

    let list_block = panel_block(title, !app.search_active);

    let list_area = if show_search_bar && area.height >= 6 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(3), Constraint::Min(3)])
            .split(area);
        let search_border = if app.search_active { ACCENT } else { WARNING };
        let cursor = if app.search_active { "▌" } else { "" };
        let search_line = Line::from(vec![
            Span::styled(
                " / ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                sanitize_for_terminal(&app.search_query),
                Style::default().fg(TEXT),
            ),
            Span::styled(cursor, Style::default().fg(ACCENT)),
        ]);
        frame.render_widget(
            Paragraph::new(search_line).block(
                Block::default()
                    .title(Span::styled(
                        if app.search_active {
                            " Search (Enter done, Esc clear) "
                        } else {
                            " Filter active (Esc clear) "
                        },
                        Style::default().fg(search_border),
                    ))
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(search_border)),
            ),
            chunks[0],
        );
        chunks[1]
    } else {
        area
    };

    if visible.is_empty() {
        let text = if app.favorites_only && app.search_query.is_empty() {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No starred servers yet",
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Press "),
                    keycap("F"),
                    Span::raw(" or "),
                    keycap("Esc"),
                    Span::raw(" to show all servers,"),
                ]),
                Line::from(vec![
                    Span::raw("then press "),
                    keycap("f"),
                    Span::raw(" to star favorites."),
                ]),
            ]
        } else if app.search_query.is_empty() {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No WireGuard configs found",
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Press "),
                    keycap("i"),
                    Span::raw(" to import from Downloads"),
                ]),
                Line::from(vec![
                    Span::raw("or "),
                    keycap("o"),
                    Span::raw(" for download instructions."),
                ]),
            ]
        } else {
            vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No servers match this filter",
                    Style::default().fg(WARNING),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Press "),
                    keycap("Esc"),
                    Span::raw(" to clear search."),
                ]),
            ]
        };
        frame.render_widget(
            Paragraph::new(text)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true })
                .block(list_block),
            list_area,
        );
        return;
    }

    let search_filter = app.search_query.trim();
    draw_windowed_list(
        frame,
        list_area,
        list_block,
        visible.len(),
        app.selected_index,
        |index| {
            let server = &app.servers[visible[index]];
            let is_connecting = matches!(
                &app.connection,
                ConnectionState::Connecting(active) | ConnectionState::Disconnecting(active)
                    if active == server
            );
            let is_active = app.connection.contains(server) && app.connection.is_up();
            let is_fav = app.is_favorite(server);
            let (marker, marker_color, name_style, suffix) = if is_connecting {
                (
                    spinner_glyph(app.spinner_frame),
                    WARNING,
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                    Some((" …", Style::default().fg(WARNING))),
                )
            } else if is_active {
                (
                    "●",
                    SUCCESS,
                    Style::default().fg(SUCCESS).add_modifier(Modifier::BOLD),
                    Some((" ON", Style::default().fg(SUCCESS))),
                )
            } else {
                ("○", MUTED, Style::default().fg(TEXT), None)
            };
            let mut spans = vec![Span::styled(
                format!(" {marker} "),
                Style::default().fg(marker_color),
            )];
            if is_fav {
                spans.push(Span::styled("★ ", Style::default().fg(WARNING)));
            }
            let sanitized = sanitize_for_terminal(server);
            spans.extend(highlight_match_spans(&sanitized, search_filter, name_style));
            if let Some((badge, style)) = suffix {
                spans.push(Span::styled(badge, style));
            }
            ListItem::new(Line::from(spans))
        },
    );
}

// Build just the visible rows, even when a spinner updates every frame.
fn draw_windowed_list(
    frame: &mut Frame,
    list_area: Rect,
    list_block: Block<'static>,
    count: usize,
    selected: usize,
    row: impl FnMut(usize) -> ListItem<'static>,
) {
    let viewport_rows = list_area.height.saturating_sub(2) as usize;
    let start = selected
        .saturating_sub(viewport_rows / 2)
        .min(count.saturating_sub(viewport_rows));
    let end = (start + viewport_rows).min(count);
    let list = List::new((start..end).map(row))
        .block(list_block)
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_selected(Some(selected - start));
    frame.render_stateful_widget(list, list_area, &mut state);

    if count > viewport_rows {
        let mut scrollbar_state = ScrollbarState::new(count).position(selected);
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .thumb_symbol("┃")
            .track_symbol(Some("│"))
            .begin_symbol(None)
            .end_symbol(None)
            .style(Style::default().fg(MUTED))
            .thumb_style(Style::default().fg(ACCENT));
        frame.render_stateful_widget(
            scrollbar,
            list_area.inner(Margin {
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
            Paragraph::new(vec![
                Line::from(""),
                Line::from(Span::styled(
                    "Select a server to inspect its configuration.",
                    Style::default().fg(MUTED),
                )),
            ])
            .alignment(Alignment::Center)
            .block(panel_block(" Details ", false)),
            area,
        );
        return;
    };

    let rx_with_rate = format_transfer_with_rate(
        non_empty(&app.status.transfer_received),
        app.traffic.rx_rate_bps,
    );
    let tx_with_rate = format_transfer_with_rate(
        non_empty(&app.status.transfer_sent),
        app.traffic.tx_rate_bps,
    );
    let live = (app.connection.server() == Some(server) && app.connection.is_up()).then_some(
        LiveDetails {
            stale: app.status_stale,
            handshake: non_empty(&app.status.latest_handshake),
            received: rx_with_rate.as_deref(),
            sent: tx_with_rate.as_deref(),
            public_ip: app.current_ip.as_deref(),
        },
    );
    let proxy_label = proxy_inline_summary(app);
    let lines = build_details_lines(
        server,
        app.is_favorite(server),
        app.details_loading,
        app.spinner_frame,
        app.selected_details.as_ref(),
        app.selected_details_error.as_deref(),
        live,
        Some(proxy_label.as_str()),
    );

    render_details(frame, area, lines);
}

fn format_transfer_with_rate(total: Option<&str>, rate_bps: u64) -> Option<String> {
    let total = total?;
    if rate_bps > 0 {
        Some(format!("{total} ({})", format_rate(rate_bps)))
    } else {
        Some(total.to_string())
    }
}

fn highlight_match_spans(text: &str, query: &str, base_style: Style) -> Vec<Span<'static>> {
    if query.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }
    let query_lower = query.to_ascii_lowercase();
    let text_lower = text.to_ascii_lowercase();
    if text_lower.len() != text.len() {
        return vec![Span::styled(text.to_string(), base_style)];
    }
    let Some(start) = text_lower.find(&query_lower) else {
        return vec![Span::styled(text.to_string(), base_style)];
    };
    let end = start + query_lower.len();
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return vec![Span::styled(text.to_string(), base_style)];
    }
    let mut spans = Vec::with_capacity(3);
    if start > 0 {
        spans.push(Span::styled(text[..start].to_string(), base_style));
    }
    spans.push(Span::styled(
        text[start..end].to_string(),
        base_style
            .fg(WARNING)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
    ));
    if end < text.len() {
        spans.push(Span::styled(text[end..].to_string(), base_style));
    }
    spans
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

#[allow(clippy::too_many_arguments)]
fn build_details_lines(
    server: &str,
    is_favorite: bool,
    loading: bool,
    spinner_frame: usize,
    details: Option<&ConfigDetails>,
    details_error: Option<&str>,
    live: Option<LiveDetails<'_>>,
    proxy_summary: Option<&str>,
) -> Vec<Line<'static>> {
    let mut header_spans = vec![Span::styled(
        if live.is_some() { "● " } else { "○ " },
        Style::default().fg(if live.is_some() { SUCCESS } else { MUTED }),
    )];
    if is_favorite {
        header_spans.push(Span::styled("★ ", Style::default().fg(WARNING)));
    }
    header_spans.push(Span::styled(
        sanitize_for_terminal(server),
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    ));
    if let Some(live) = live {
        header_spans.push(Span::raw("  "));
        header_spans.push(Span::styled(
            if live.stale { " STALE " } else { " ACTIVE " },
            Style::default()
                .fg(Color::Black)
                .bg(if live.stale { WARNING } else { SUCCESS })
                .add_modifier(Modifier::BOLD),
        ));
    }
    let mut lines = vec![Line::from(header_spans)];

    if let Some(details) = details {
        push_aligned_detail(
            &mut lines,
            "Address",
            details.interface_address.as_deref(),
            TEXT,
        );
        push_aligned_detail(&mut lines, "DNS", details.dns.as_deref(), TEXT);
        push_aligned_detail(&mut lines, "Endpoint", details.endpoint.as_deref(), TEXT);
        push_aligned_detail(
            &mut lines,
            "Allowed IPs",
            details.allowed_ips.as_deref(),
            TEXT,
        );
        let public_key = details.peer_public_key.as_deref().map(shorten_key);
        push_aligned_detail(&mut lines, "Peer key", public_key.as_deref(), LABEL);
        let (key_text, key_color) = if details.private_key_configured {
            ("Configured (hidden)", SUCCESS)
        } else {
            ("Missing", DANGER)
        };
        push_aligned_detail(&mut lines, "Private key", Some(key_text), key_color);
        push_aligned_detail(
            &mut lines,
            "Keepalive",
            details.persistent_keepalive.as_deref(),
            TEXT,
        );
    } else if let Some(error) = details_error {
        lines.push(Line::from(Span::styled(
            format!("Config unavailable: {}", sanitize_for_terminal(error)),
            Style::default().fg(DANGER),
        )));
    } else if loading {
        lines.push(Line::from(Span::styled(
            format!(" {} Loading configuration…", spinner_glyph(spinner_frame)),
            Style::default().fg(MUTED),
        )));
    }
    if let Some(proxy) = proxy_summary {
        let proxy_color = if proxy.contains("pending") {
            WARNING
        } else if proxy.contains("active") {
            SUCCESS
        } else {
            ACCENT
        };
        push_aligned_detail(&mut lines, "Proxy", Some(proxy), proxy_color);
    }

    if let Some(live) = live {
        let (label, color) = if live.stale {
            ("Live status (stale)", WARNING)
        } else {
            ("Live status", SUCCESS)
        };
        lines.push(Line::from(vec![
            Span::styled("── ", Style::default().fg(MUTED)),
            Span::styled(
                label,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ──────────────────────", Style::default().fg(MUTED)),
        ]));
        push_aligned_detail(&mut lines, "Handshake", live.handshake, TEXT);
        push_aligned_detail(&mut lines, "Received", live.received, SUCCESS);
        push_aligned_detail(&mut lines, "Sent", live.sent, ACCENT);
        push_aligned_detail(&mut lines, "Public IP", live.public_ip, SUCCESS);
    }

    lines
}

fn render_details(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(" Details ", false)),
        area,
    );
}

fn draw_download(frame: &mut Frame, area: Rect, app: &App) {
    let step_badge = |num: &'static str| {
        Span::styled(
            format!(" {num} "),
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        )
    };
    let lines = vec![
        Line::from(Span::styled(
            "Download WireGuard configurations",
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(vec![
            step_badge("1"),
            Span::styled(
                " Open provider page: ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                sanitize_for_terminal(app.downloader.get_download_url()),
                Style::default()
                    .fg(SUCCESS)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ]),
        Line::from(vec![
            Span::raw("    Press "),
            keycap("b"),
            Span::raw(" to launch the system browser."),
        ]),
        Line::from(""),
        Line::from(vec![
            step_badge("2"),
            Span::styled(
                " Sign in safely: ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::raw("enter credentials only in your browser."),
        ]),
        Line::from(Span::styled(
            "    wireguard-tui never stores or sends provider credentials.",
            Style::default().fg(LABEL),
        )),
        Line::from(""),
        Line::from(vec![
            step_badge("3"),
            Span::styled(
                " Save .conf files to: ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                sanitize_for_terminal(&app.downloader.downloads_dir().display().to_string()),
                Style::default().fg(ACCENT),
            ),
        ]),
        Line::from(""),
        Line::from(vec![
            step_badge("4"),
            Span::styled(
                " Import into WireGuard: ",
                Style::default().fg(TEXT).add_modifier(Modifier::BOLD),
            ),
            Span::raw("return here and press "),
            keycap("i"),
            Span::raw("."),
        ]),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                " ⚠ Security: ",
                Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "imported files are validated; shell hooks and unsafe names are rejected.",
                Style::default().fg(WARNING),
            ),
        ]),
    ];

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .block(panel_block(" Download & Import Guide ", true));
    let max_scroll = paragraph
        .line_count(area.width)
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    let paragraph = paragraph.scroll((app.download_scroll.min(max_scroll), 0));
    frame.render_widget(paragraph, area);
}

fn draw_import(frame: &mut Frame, area: Rect, app: &App) {
    let imports = &app.imports;
    if app.scanning_imports() || app.import_scan_error.is_some() || imports.rows.is_empty() {
        let (heading, color, detail) = if app.scanning_imports() {
            (
                format!(
                    "{} Checking files in Downloads…",
                    spinner_glyph(app.spinner_frame)
                ),
                ACCENT,
                "Checking names, file types and configuration contents.".to_string(),
            )
        } else if let Some(error) = &app.import_scan_error {
            (
                "Could not scan Downloads".to_string(),
                DANGER,
                sanitize_for_terminal(error),
            )
        } else {
            (
                "No .conf files found for import".to_string(),
                WARNING,
                "Use a regular file with a valid interface name, up to 64 KiB.".to_string(),
            )
        };
        let empty = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                heading,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(detail, Style::default().fg(TEXT))),
            Line::from(""),
            Line::from(Span::styled(
                sanitize_for_terminal(&app.downloader.downloads_dir().display().to_string()),
                Style::default().fg(LABEL),
            )),
        ])
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true })
        .block(panel_block(" Import Configurations ", true));
        frame.render_widget(empty, area);
        return;
    }

    let sections = Layout::vertical([Constraint::Min(5), Constraint::Length(6)]).split(area);
    let count = imports.rows.len();
    let checked = imports.rows.iter().filter(|row| row.checked()).count();
    let blocked = imports
        .rows
        .iter()
        .filter(|row| matches!(row.state(), ImportState::Blocked(_)))
        .count();
    let title = format!(" Import · {count} found · {checked} selected · {blocked} blocked ");
    draw_windowed_list(
        frame,
        sections[0],
        panel_block(title, true),
        count,
        imports.selected,
        |index| {
            let row = &imports.rows[index];
            let (mark, label, color) = match row.state() {
                ImportState::Blocked(_) => ("–", "Blocked", WARNING),
                ImportState::Imported => ("✓", "Imported", SUCCESS),
                ImportState::Failed(_) => (if row.checked() { "☑" } else { "☐" }, "Failed", DANGER),
                ImportState::Ready(_) if row.checked() => ("☑", "Ready", SUCCESS),
                ImportState::Ready(_) => ("☐", "Ready", LABEL),
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {mark} {label:<9}"), Style::default().fg(color)),
                Span::styled(
                    sanitize_for_terminal(&row.candidate.display),
                    Style::default().fg(TEXT),
                ),
            ]))
        },
    );

    let row = &imports.rows[imports.selected];
    let filename = row
        .candidate
        .path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let panel = match row.state() {
        ImportState::Blocked(reason) => {
            Paragraph::new(sanitize_for_terminal(reason)).style(Style::default().fg(WARNING))
        }
        ImportState::Failed(error) => {
            Paragraph::new(sanitize_for_terminal(error)).style(Style::default().fg(DANGER))
        }
        ImportState::Imported => {
            Paragraph::new("Installed successfully. This file will be skipped on retry.")
                .style(Style::default().fg(SUCCESS))
        }
        ImportState::Ready(preview) => {
            let mut lines = Vec::new();
            push_aligned_detail(&mut lines, "Address", preview.address.as_deref(), TEXT);
            push_aligned_detail(&mut lines, "Endpoint", preview.endpoint.as_deref(), ACCENT);
            push_aligned_detail(
                &mut lines,
                "Allowed IPs",
                preview.allowed_ips.as_deref(),
                TEXT,
            );
            Paragraph::new(lines)
        }
    }
    .wrap(Wrap { trim: false });
    let height = sections[1].height.saturating_sub(2);
    let width = sections[1].width.saturating_sub(2);
    let lines = panel.line_count(width);
    let pages = lines.div_ceil(height as usize).max(1);
    let page = imports.detail_page % pages;
    let suffix = if pages > 1 {
        format!(" · → more ({}/{pages})", page + 1)
    } else {
        String::new()
    };
    let scope = if matches!(row.state(), ImportState::Ready(_)) {
        " · Interface & first peer"
    } else {
        ""
    };
    let title = format!(" {}{scope}{suffix} ", sanitize_for_terminal(&filename));
    frame.render_widget(
        panel
            .block(panel_block(title, false))
            .scroll(((page as u16).saturating_mul(height), 0)),
        sections[1],
    );
}

fn draw_status(frame: &mut Frame, area: Rect, app: &App) {
    let has_diagnostic = app.status_error.is_some();
    let vertical = if has_diagnostic {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(9), Constraint::Length(4)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(9)])
            .split(area)
    };

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
        .split(vertical[0]);

    let (state_text, state_color) = match &app.connection {
        ConnectionState::Unknown => ("Unknown / unavailable", WARNING),
        ConnectionState::Disconnected => ("Disconnected", MUTED),
        ConnectionState::Connecting(_) => ("Connecting", WARNING),
        ConnectionState::Connected(_) => ("Connected", SUCCESS),
        ConnectionState::Disconnecting(_) => ("Disconnecting", WARNING),
        ConnectionState::Degraded(_) => ("Degraded / stale", WARNING),
        ConnectionState::Ambiguous(_) => ("Multiple or unmanaged", WARNING),
    };

    let split_state = if let Some(report) = &app.last_routing_report {
        if app.proxy_needs_apply() {
            format!("{} (pending apply)", report.summary_text())
        } else {
            report.summary_text()
        }
    } else if app.routing_runtime.is_split_active() {
        format!(
            "Active (IPv4 {}, IPv6 {})",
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
        "Not applied (press 2 -> a)".to_string()
    } else {
        "Inactive".to_string()
    };

    let mut tunnel_lines = Vec::new();
    push_aligned_detail(
        &mut tunnel_lines,
        "Interface",
        non_empty(&app.status.interface).or_else(|| app.connection.server()),
        ACCENT,
    );
    push_aligned_detail(&mut tunnel_lines, "State", Some(state_text), state_color);
    push_aligned_detail(
        &mut tunnel_lines,
        "Public IP",
        app.current_ip.as_deref(),
        SUCCESS,
    );
    push_aligned_detail(
        &mut tunnel_lines,
        "Proxy mode",
        Some(app.proxy_config.mode.description()),
        ACCENT,
    );
    push_aligned_detail(
        &mut tunnel_lines,
        "Split route",
        Some(split_state.as_str()),
        if app.proxy_needs_apply() {
            WARNING
        } else if app.routing_runtime.is_split_active() {
            SUCCESS
        } else {
            LABEL
        },
    );
    push_aligned_detail(
        &mut tunnel_lines,
        "Endpoint",
        non_empty(&app.status.endpoint),
        TEXT,
    );
    push_aligned_detail(
        &mut tunnel_lines,
        "Allowed IPs",
        non_empty(&app.status.allowed_ips),
        TEXT,
    );

    let tunnel_title = if app.status_stale {
        " Tunnel & Routing (stale) "
    } else {
        " Tunnel & Routing "
    };
    let tunnel_para = Paragraph::new(tunnel_lines)
        .wrap(Wrap { trim: false })
        .block(panel_block(tunnel_title, true));
    let tunnel_max_scroll = tunnel_para
        .line_count(columns[0].width)
        .saturating_sub(columns[0].height as usize)
        .min(u16::MAX as usize) as u16;
    frame.render_widget(
        tunnel_para.scroll((app.status_scroll.min(tunnel_max_scroll), 0)),
        columns[0],
    );

    let rx_display = format_transfer_with_rate(
        non_empty(&app.status.transfer_received),
        app.traffic.rx_rate_bps,
    );
    let tx_display = format_transfer_with_rate(
        non_empty(&app.status.transfer_sent),
        app.traffic.tx_rate_bps,
    );
    let session_display = app
        .traffic
        .connected_since
        .map(|since| format_duration(since.elapsed()));

    let mut peer_lines = Vec::new();
    push_aligned_detail(
        &mut peer_lines,
        "Listen port",
        non_empty(&app.status.listening_port),
        TEXT,
    );
    push_aligned_detail(
        &mut peer_lines,
        "Handshake",
        non_empty(&app.status.latest_handshake),
        TEXT,
    );
    push_aligned_detail(
        &mut peer_lines,
        "Session",
        session_display.as_deref(),
        ACCENT,
    );
    push_aligned_detail(&mut peer_lines, "Received", rx_display.as_deref(), SUCCESS);
    push_aligned_detail(&mut peer_lines, "Sent", tx_display.as_deref(), ACCENT);
    let public_key = non_empty(&app.status.public_key).map(shorten_key);
    push_aligned_detail(&mut peer_lines, "Public key", public_key.as_deref(), LABEL);

    if app.connection.is_up() && columns[1].height >= 12 {
        let right_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(8), Constraint::Min(4)])
            .split(columns[1]);
        frame.render_widget(
            Paragraph::new(peer_lines)
                .wrap(Wrap { trim: false })
                .block(panel_block(" Peer & Transfer ", false)),
            right_split[0],
        );
        let history = app.traffic.combined_history();
        let spark_data: Vec<u64> = if history.is_empty() { vec![0] } else { history };
        let spark_title = format!(
            " Activity (↓ {} · ↑ {}) ",
            format_rate(app.traffic.rx_rate_bps),
            format_rate(app.traffic.tx_rate_bps)
        );
        let sparkline = Sparkline::default()
            .block(panel_block(spark_title, false))
            .data(&spark_data)
            .style(Style::default().fg(SUCCESS));
        frame.render_widget(sparkline, right_split[1]);
    } else {
        if !app.connection.is_up() {
            peer_lines.push(Line::from(""));
            peer_lines.push(Line::from(vec![
                Span::raw(" Press "),
                keycap("1"),
                Span::raw(" to pick a server and "),
                keycap("Enter"),
                Span::raw(" to connect."),
            ]));
        }
        frame.render_widget(
            Paragraph::new(peer_lines)
                .wrap(Wrap { trim: false })
                .block(panel_block(" Peer & Transfer ", false)),
            columns[1],
        );
    }

    if let Some(error) = &app.status_error {
        let diag = Paragraph::new(Line::from(vec![
            Span::styled(
                " ⚠ ",
                Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
            ),
            Span::styled(sanitize_for_terminal(error), Style::default().fg(DANGER)),
        ]))
        .wrap(Wrap { trim: false })
        .block(modal_block(" Diagnostic ", WARNING));
        frame.render_widget(diag, vertical[1]);
    }
}

fn draw_proxy(frame: &mut Frame, area: Rect, app: &App) {
    let sections = if area.width >= 116 {
        Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(area)
    } else {
        Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(7), Constraint::Min(6)])
            .split(area)
    };

    let mode_spans = |selected: ProxyMode| -> Vec<Span<'static>> {
        let modes = [
            (ProxyMode::BypassCn, "Bypass CN"),
            (ProxyMode::Global, "Global"),
            (ProxyMode::Custom, "Custom"),
        ];
        let mut spans = Vec::with_capacity(modes.len() * 2);
        for (idx, (mode, label)) in modes.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(" "));
            }
            if *mode == selected {
                spans.push(Span::styled(
                    format!(" ● {label} "),
                    Style::default()
                        .fg(Color::Black)
                        .bg(SUCCESS)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    format!(" ○ {label} "),
                    Style::default().fg(MUTED),
                ));
            }
        }
        spans
    };

    let ipv6_spans = if app.proxy_config.bypass_ipv6 {
        vec![
            Span::styled(
                " ● ON ",
                Style::default()
                    .fg(Color::Black)
                    .bg(SUCCESS)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  Bypass China IPv6 when IPv6 gateway exists",
                Style::default().fg(LABEL),
            ),
        ]
    } else {
        vec![
            Span::styled(" ○ OFF ", Style::default().fg(LABEL).bg(MUTED)),
            Span::styled("  IPv4 bypass only", Style::default().fg(MUTED)),
        ]
    };

    let direct_preview = format_cidr_preview(&app.proxy_config.direct_cidrs);
    let proxy_preview = format_cidr_preview(&app.proxy_config.proxy_cidrs);
    let cn_db_label = format!(
        "{} ({} IPv4 · {} IPv6)",
        app.china_ip_summary.source.label(),
        format_count(app.china_ip_summary.ipv4_count),
        format_count(app.china_ip_summary.ipv6_count),
    );

    let make_row = |label: &'static str, mut value_spans: Vec<Span<'static>>| {
        let mut spans = vec![Span::styled(
            format!(" {label:<19} "),
            Style::default().fg(LABEL).add_modifier(Modifier::BOLD),
        )];
        spans.append(&mut value_spans);
        ListItem::new(Line::from(spans))
    };

    let items = vec![
        make_row("Routing mode", mode_spans(app.proxy_config.mode)),
        make_row("China IPv6 bypass", ipv6_spans),
        make_row(
            "Custom direct CIDRs",
            vec![Span::styled(
                sanitize_for_terminal(&direct_preview),
                Style::default().fg(if app.proxy_config.direct_cidrs.is_empty() {
                    MUTED
                } else {
                    SUCCESS
                }),
            )],
        ),
        make_row(
            "Custom proxy CIDRs",
            vec![Span::styled(
                sanitize_for_terminal(&proxy_preview),
                Style::default().fg(if app.proxy_config.proxy_cidrs.is_empty() {
                    MUTED
                } else {
                    ACCENT
                }),
            )],
        ),
        make_row(
            "China IP database",
            vec![Span::styled(
                sanitize_for_terminal(&cn_db_label),
                Style::default().fg(ACCENT),
            )],
        ),
    ];

    let list = List::new(items)
        .block(panel_block(" Proxy & Split Routing ", true))
        .highlight_symbol("▸ ")
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );
    let mut state = ListState::default().with_selected(Some(app.proxy_selected));
    frame.render_stateful_widget(list, sections[0], &mut state);

    let (flow_direct, flow_vpn) = match app.proxy_config.mode {
        ProxyMode::BypassCn => (
            "China IPs, LAN & direct CIDRs",
            "Non-China IPs & proxy CIDRs",
        ),
        ProxyMode::Global => ("Local LAN only", "All Internet traffic (global)"),
        ProxyMode::Custom => ("LAN & custom direct CIDRs", "All other Internet traffic"),
    };

    let mut info_lines = vec![
        Line::from(vec![
            Span::styled(
                "  Direct ──▶ ",
                Style::default().fg(SUCCESS).add_modifier(Modifier::BOLD),
            ),
            Span::styled(flow_direct, Style::default().fg(TEXT)),
        ]),
        Line::from(vec![
            Span::styled(
                "  Tunnel ──▶ ",
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            ),
            Span::styled(flow_vpn, Style::default().fg(TEXT)),
        ]),
    ];

    let runtime_line = if let Some(server) = app.connection.server() {
        if app.proxy_needs_apply() {
            Line::from(vec![
                Span::styled(
                    "  ⚠ ",
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "Pending changes for '{}': press ",
                        sanitize_for_terminal(server)
                    ),
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                ),
                keycap("a"),
                Span::styled(
                    " to apply live.",
                    Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
                ),
            ])
        } else if let Some(report) = &app.last_routing_report {
            Line::from(vec![
                Span::styled(
                    "  ✓ Applied: ",
                    Style::default().fg(SUCCESS).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    sanitize_for_terminal(&report.summary_text()),
                    Style::default().fg(SUCCESS),
                ),
            ])
        } else if app.routing_runtime.is_split_active() {
            Line::from(Span::styled(
                "  ✓ Kernel split-routing rules are active.",
                Style::default().fg(SUCCESS),
            ))
        } else {
            Line::from(Span::styled(
                format!(
                    "  ● Active tunnel '{}' has no split-routing rules installed.",
                    sanitize_for_terminal(server)
                ),
                Style::default().fg(ACCENT),
            ))
        }
    } else {
        Line::from(Span::styled(
            "  ○ Disconnected: saved settings apply automatically on next connect.",
            Style::default().fg(MUTED),
        ))
    };
    info_lines.push(runtime_line);

    frame.render_widget(
        Paragraph::new(info_lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(" Routing Flow & Status ", false)),
        sections[1],
    );
}

fn format_count(value: usize) -> String {
    let raw = value.to_string();
    let mut formatted = String::with_capacity(raw.len() + raw.len() / 3);
    for (index, ch) in raw.chars().rev().enumerate() {
        if index > 0 && index % 3 == 0 {
            formatted.push(',');
        }
        formatted.push(ch);
    }
    formatted.chars().rev().collect()
}

fn format_cidr_preview(cidrs: &[String]) -> String {
    if cidrs.is_empty() {
        return "None (press Enter to add)".to_string();
    }
    let joined = cidrs.join(", ");
    if joined.chars().count() <= 36 {
        format!("{} rule(s) · {joined}", cidrs.len())
    } else {
        let prefix: String = joined.chars().take(35).collect();
        format!("{} rule(s) · {prefix}…", cidrs.len())
    }
}

fn draw_cidr_editor(frame: &mut Frame, area: Rect, editor: &CidrListEditor) {
    let popup = centered_rect(94, 14, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        modal_block(format!(" {} ", editor.field.title()), ACCENT),
        popup,
    );
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    let sections = Layout::default()
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(2),
            Constraint::Min(1),
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(
                editor.field.description(),
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "Example: 203.0.113.0/24, 223.5.5.5, 2001:db8::/32 (empty clears list)",
                Style::default().fg(LABEL),
            )),
        ])
        .wrap(Wrap { trim: false }),
        sections[0],
    );

    let validation = parse_cidr_list_input(&editor.value);
    let (input_title, input_border, status_line) = match &validation {
        Ok(list) if list.is_empty() => (
            " CIDRs ✓ (empty) ".to_string(),
            SUCCESS,
            Line::from(Span::styled(
                "✓ Valid (list will be cleared)",
                Style::default().fg(SUCCESS),
            )),
        ),
        Ok(list) => (
            format!(" CIDRs ✓ ({} valid) ", list.len()),
            SUCCESS,
            Line::from(Span::styled(
                format!("✓ {} normalized CIDR rule(s) ready to save", list.len()),
                Style::default().fg(SUCCESS),
            )),
        ),
        Err(error) => (
            " CIDRs ✗ ".to_string(),
            DANGER,
            Line::from(Span::styled(
                format!("✗ {}", sanitize_for_terminal(&error.to_string())),
                Style::default().fg(DANGER),
            )),
        ),
    };

    let input = sections[1];
    let visible_width = input.width.saturating_sub(2) as usize;
    let offset = editor
        .cursor
        .saturating_sub(visible_width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(editor.value.as_str())
            .scroll((0, offset as u16))
            .block(modal_block(input_title, input_border)),
        input,
    );
    frame.render_widget(
        Paragraph::new(status_line).wrap(Wrap { trim: true }),
        sections[2],
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                keycap("Enter"),
                Span::raw(": save  "),
                keycap("Esc"),
                Span::raw(": cancel  "),
                keycap("Ctrl+U"),
                Span::raw(": clear  "),
                keycap("Ctrl+W"),
                Span::raw(": del word"),
            ]),
            Line::from(Span::styled(
                "Left/Right, Home/End, Ctrl+A/E: move    Backspace/Delete: erase",
                Style::default().fg(MUTED),
            )),
        ])
        .wrap(Wrap { trim: false }),
        sections[3],
    );
    if visible_width > 0 {
        frame.set_cursor_position((input.x + 1 + (editor.cursor - offset) as u16, input.y + 1));
    }
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let nav_lines = vec![
        help_line("↑/↓, j/k", "Move / scroll"),
        help_line("g/G, Home/End", "Jump top / bottom"),
        help_line("PgUp / PgDn", "Page servers / imports"),
        help_line("Tab / S-Tab", "Cycle main views"),
        help_line("1 / 2 / 3 / 4", "Jump to view"),
        help_line("/", "Live filter servers"),
        help_line("f / F", "Star / favorites only"),
        help_line("c", "Jump to active server"),
        help_line("Esc", "Back / clear / dismiss"),
        help_line("q / Ctrl+C", "Safe quit"),
    ];
    let action_lines = vec![
        help_line("Enter / Space", "Connect / disconnect"),
        help_line("D", "Disconnect active"),
        help_line("p", "Proxy & split routing"),
        help_line("e", "Edit peer endpoint"),
        help_line("s", "Tunnel status & IP"),
        help_line("o / i", "Download / import"),
        help_line("r", "Refresh & status"),
        help_line("d", "Delete (with confirm)"),
        help_line("Ctrl+A/E/U/W", "Readline editor keys"),
    ];

    frame.render_widget(
        Paragraph::new(nav_lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(" Navigation & Views ", true)),
        columns[0],
    );
    frame.render_widget(
        Paragraph::new(action_lines)
            .wrap(Wrap { trim: false })
            .block(panel_block(" Actions & Editing ", false)),
        columns[1],
    );
}

fn help_line<'a>(key: &'a str, description: &'a str) -> Line<'a> {
    Line::from(vec![
        Span::styled(
            format!(" {key:<14}"),
            Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
        ),
        Span::styled(description, Style::default().fg(TEXT)),
    ])
}

fn draw_notice(frame: &mut Frame, area: Rect, app: &App) {
    let line = if let Some(label) = app.operation_label() {
        Line::from(vec![
            Span::styled(
                format!(" {} ", spinner_glyph(app.spinner_frame)),
                Style::default().fg(WARNING).add_modifier(Modifier::BOLD),
            ),
            Span::styled(sanitize_for_terminal(label), Style::default().fg(WARNING)),
        ])
    } else {
        match &app.message {
            Message::None if app.current_screen == Screen::Import && !app.imports.rows.is_empty()
                && !app.scanning_imports() && app.import_scan_error.is_none() => Line::from(vec![
                Span::styled(" ⚠ ", Style::default().fg(WARNING)),
                Span::styled("Only import files from sources you trust. Existing files are never replaced.", Style::default().fg(LABEL)),
            ]),
            Message::None => Line::from(vec![
                Span::styled(" ● ", Style::default().fg(MUTED)),
                Span::styled(app.message.text(), Style::default().fg(LABEL)),
                Span::styled(
                    "  —  Tab or 1-4 switch views · ? for help",
                    Style::default().fg(MUTED),
                ),
            ]),
            Message::Info(msg) => Line::from(vec![
                Span::styled(
                    " ℹ ",
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(sanitize_for_terminal(msg), Style::default().fg(ACCENT)),
            ]),
            Message::Success(msg) => Line::from(vec![
                Span::styled(
                    " ✓ ",
                    Style::default().fg(SUCCESS).add_modifier(Modifier::BOLD),
                ),
                Span::styled(sanitize_for_terminal(msg), Style::default().fg(SUCCESS)),
            ]),
            Message::Error(msg) => Line::from(vec![
                Span::styled(
                    " ✗ ",
                    Style::default().fg(DANGER).add_modifier(Modifier::BOLD),
                ),
                Span::styled(sanitize_for_terminal(msg), Style::default().fg(DANGER)),
                Span::styled(
                    if app.current_screen == Screen::Main && !app.search_active && app.endpoint_editor.is_none() {
                        "  (Esc to dismiss)"
                    } else {
                        ""
                    },
                    Style::default().fg(MUTED),
                ),
            ]),
        }
    };

    let border_color = match app.message {
        Message::Error(_) if !app.is_busy() => DANGER,
        Message::Success(_) if !app.is_busy() => SUCCESS,
        _ if app.is_busy() => WARNING,
        _ => MUTED,
    };

    frame.render_widget(
        Paragraph::new(line).wrap(Wrap { trim: true }).block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(border_color)),
        ),
        area,
    );
}

fn keycap(key: &'static str) -> Span<'static> {
    Span::styled(
        key,
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
    )
}

fn push_shortcut(
    spans: &mut Vec<Span<'static>>,
    key: &'static str,
    label: &'static str,
    accent: Color,
) {
    if !spans.is_empty() {
        spans.push(Span::raw("  "));
    }
    spans.push(Span::styled(
        key,
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!(" {label}"),
        Style::default().fg(LABEL),
    ));
}

fn draw_shortcuts(frame: &mut Frame, area: Rect, app: &App) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    if app.endpoint_editor.is_some() {
        if app.is_busy() {
            push_shortcut(&mut spans, "…", "Saving endpoint", WARNING);
        } else {
            push_shortcut(&mut spans, "Enter", "save", SUCCESS);
            push_shortcut(&mut spans, "Esc", "cancel", DANGER);
            push_shortcut(&mut spans, "Ctrl+U", "clear", ACCENT);
            push_shortcut(&mut spans, "Ctrl+W", "del word", ACCENT);
        }
    } else if app.cidr_editor.is_some() {
        push_shortcut(&mut spans, "Enter", "save", SUCCESS);
        push_shortcut(&mut spans, "Esc", "cancel", DANGER);
        push_shortcut(&mut spans, "Ctrl+U", "clear", ACCENT);
        push_shortcut(&mut spans, "Ctrl+W", "del word", ACCENT);
    } else if app.pending_delete.is_some() {
        push_shortcut(&mut spans, "y/Enter", "confirm delete", DANGER);
        push_shortcut(&mut spans, "n/Esc", "cancel", ACCENT);
    } else if app.search_active {
        push_shortcut(&mut spans, "Type", "filter", ACCENT);
        push_shortcut(&mut spans, "Enter", "apply", SUCCESS);
        push_shortcut(&mut spans, "Ctrl+U", "clear", WARNING);
        push_shortcut(&mut spans, "Esc", "cancel", DANGER);
    } else if app.is_busy() {
        push_shortcut(&mut spans, "↑↓/jk", "navigate", ACCENT);
        push_shortcut(&mut spans, "Tab", "views", ACCENT);
        push_shortcut(&mut spans, "Esc", "back", ACCENT);
    } else {
        match app.current_screen {
            Screen::Main => {
                let selected_up = app
                    .selected_server()
                    .is_some_and(|s| app.connection.contains(s) && app.connection.is_up());
                if selected_up {
                    push_shortcut(&mut spans, "Enter", "disconnect", WARNING);
                } else {
                    push_shortcut(&mut spans, "Enter", "connect", SUCCESS);
                }
                push_shortcut(&mut spans, "/", "search", ACCENT);
                push_shortcut(&mut spans, "f", "star", WARNING);
                push_shortcut(&mut spans, "p", "proxy", ACCENT);
                push_shortcut(&mut spans, "e", "endpoint", ACCENT);
                push_shortcut(&mut spans, "i", "import", ACCENT);
                push_shortcut(&mut spans, "d", "delete", DANGER);
                push_shortcut(&mut spans, "?", "help", ACCENT);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
            Screen::Download => {
                push_shortcut(&mut spans, "↑↓/jk", "scroll", ACCENT);
                push_shortcut(&mut spans, "b", "browser", SUCCESS);
                push_shortcut(&mut spans, "i", "import", ACCENT);
                push_shortcut(&mut spans, "Esc", "back", LABEL);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
            Screen::Import if app.scanning_imports() => {
                push_shortcut(&mut spans, "Esc", "back", LABEL);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
            Screen::Import if app.imports.rows.is_empty() || app.import_scan_error.is_some() => {
                push_shortcut(&mut spans, "r", "rescan", ACCENT);
                push_shortcut(&mut spans, "o", "download guide", ACCENT);
                push_shortcut(&mut spans, "Esc", "back", LABEL);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
            Screen::Import => {
                push_shortcut(&mut spans, "Space", "toggle", ACCENT);
                push_shortcut(&mut spans, "a/n", "all/none", ACCENT);
                push_shortcut(&mut spans, "Enter", "import", SUCCESS);
                push_shortcut(&mut spans, "r", "rescan", ACCENT);
                push_shortcut(&mut spans, "o", "guide", ACCENT);
                push_shortcut(&mut spans, "Esc", "back", LABEL);
            }
            Screen::Status => {
                push_shortcut(&mut spans, "↑↓/jk", "scroll", ACCENT);
                push_shortcut(&mut spans, "r", "refresh", SUCCESS);
                push_shortcut(&mut spans, "p", "proxy", ACCENT);
                if app.connection.is_up() {
                    push_shortcut(&mut spans, "D", "disconnect", WARNING);
                }
                push_shortcut(&mut spans, "Esc", "back", LABEL);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
            Screen::Proxy => {
                push_shortcut(&mut spans, "Enter/Space", "change", ACCENT);
                push_shortcut(&mut spans, "←→", "mode", ACCENT);
                push_shortcut(
                    &mut spans,
                    "a",
                    "apply live",
                    if app.proxy_needs_apply() {
                        WARNING
                    } else {
                        SUCCESS
                    },
                );
                push_shortcut(&mut spans, "u", "update CN", ACCENT);
                push_shortcut(&mut spans, "x", "built-in", LABEL);
                push_shortcut(&mut spans, "Esc", "back", LABEL);
            }
            Screen::Help => {
                push_shortcut(&mut spans, "Esc/?", "back", ACCENT);
                push_shortcut(&mut spans, "q", "quit", MUTED);
            }
        }
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans))
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn draw_endpoint_editor(frame: &mut Frame, area: Rect, editor: &EndpointEditor, busy: bool) {
    let popup = centered_rect(94, 14, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(modal_block(" Edit Endpoint ", ACCENT), popup);
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    let sections = Layout::default()
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(2),
            Constraint::Min(1),
        ])
        .split(inner);
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::styled(
                    sanitize_for_terminal(&editor.server),
                    Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "  — edits the first [Peer] (next connection)",
                    Style::default().fg(LABEL),
                ),
            ]),
            Line::from(Span::styled(
                "Format: host:port or [IPv6]:port (1-65535)",
                Style::default().fg(LABEL),
            )),
        ])
        .wrap(Wrap { trim: false }),
        sections[0],
    );

    let trimmed = editor.value.trim();
    let (input_title, input_border, status_line) = if busy {
        (
            " Endpoint ".to_string(),
            WARNING,
            Line::from(Span::styled(
                "Saving endpoint...",
                Style::default().fg(WARNING),
            )),
        )
    } else if trimmed.is_empty() {
        (
            " Endpoint ".to_string(),
            WARNING,
            Line::from(Span::styled(
                "Enter a host:port address",
                Style::default().fg(MUTED),
            )),
        )
    } else {
        match validate_endpoint(trimmed, 1) {
            Ok(()) => (
                " Endpoint ✓ ".to_string(),
                SUCCESS,
                Line::from(Span::styled(
                    "✓ Valid endpoint",
                    Style::default().fg(SUCCESS),
                )),
            ),
            Err(error) => (
                " Endpoint ✗ ".to_string(),
                DANGER,
                Line::from(Span::styled(
                    format!("✗ {}", sanitize_for_terminal(&error.to_string())),
                    Style::default().fg(DANGER),
                )),
            ),
        }
    };

    let input = sections[1];
    let visible_width = input.width.saturating_sub(2) as usize;
    let offset = editor
        .cursor
        .saturating_sub(visible_width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(editor.value.as_str())
            .scroll((0, offset as u16))
            .block(modal_block(input_title, input_border)),
        input,
    );
    frame.render_widget(
        Paragraph::new(status_line).wrap(Wrap { trim: true }),
        sections[2],
    );
    frame.render_widget(
        Paragraph::new(if busy {
            vec![Line::from("Saving endpoint...")]
        } else {
            vec![
                Line::from(vec![
                    keycap("Enter"),
                    Span::raw(": save    "),
                    keycap("Esc"),
                    Span::raw(": cancel    "),
                    keycap("Ctrl+U"),
                    Span::raw(": clear"),
                ]),
                Line::from(Span::styled(
                    "Left/Right, Home/End: move    Backspace/Delete: erase",
                    Style::default().fg(MUTED),
                )),
            ]
        })
        .wrap(Wrap { trim: false }),
        sections[3],
    );
    if !busy && visible_width > 0 {
        frame.set_cursor_position((input.x + 1 + (editor.cursor - offset) as u16, input.y + 1));
    }
}

fn draw_delete_confirmation(frame: &mut Frame, area: Rect, server: &str) {
    let popup = centered_rect(84, 11, area);
    frame.render_widget(Clear, popup);
    let dialog = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("Delete configuration '{}'?", sanitize_for_terminal(server)),
            Style::default().fg(DANGER).add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "An active interface will be disconnected first.",
            Style::default().fg(LABEL),
        )),
        Line::from(vec![
            Span::raw("Press "),
            Span::styled(
                "y",
                Style::default().fg(DANGER).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" or "),
            Span::styled(
                "Enter",
                Style::default().fg(DANGER).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" to delete; "),
            keycap("n"),
            Span::raw(" or "),
            keycap("Esc"),
            Span::raw(" to cancel."),
        ]),
    ])
    .alignment(Alignment::Center)
    .wrap(Wrap { trim: true })
    .block(modal_block(" Confirm delete ", DANGER));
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

fn push_aligned_detail(
    lines: &mut Vec<Line<'static>>,
    label: &str,
    value: Option<&str>,
    value_color: Color,
) {
    let raw = value
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("-")
        .to_owned();
    let color = if raw == "-" { MUTED } else { value_color };
    let sanitized = sanitize_for_terminal(&raw);
    lines.push(Line::from(vec![
        Span::styled(format!("{label:>11}: "), Style::default().fg(LABEL)),
        Span::styled(sanitized, Style::default().fg(color)),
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
            '\u{fffd}'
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
                        false,
                        false,
                        0,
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
    fn import_page_previews_files_and_explains_blocked_rows_at_minimum_size() {
        use crate::download::ImportCandidate;
        let mut app = App::for_test();
        app.current_screen = Screen::Import;
        let mut blocked = ImportCandidate::sample("bad");
        blocked.preview = Err("Unsupported key\u{1b} on line 3".into());
        app.imports
            .replace(vec![ImportCandidate::sample("good"), blocked]);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let mut render = |app: &App| {
            terminal.draw(|frame| draw(frame, app)).unwrap();
            buffer_text(terminal.backend().buffer())
        };
        let text = render(&app);
        assert!(text.contains("2 found · 1 selected · 1 blocked"));
        assert!(text.contains("vpn.example.test:51820"));
        assert!(text.contains("10.0.0.2/32"));
        assert!(text.contains("0.0.0.0/0, ::/0"));
        assert!(text.contains("Space toggle"));
        app.imports.move_by(1);
        let text = render(&app);
        assert!(text.contains("Unsupported key� on line 3"));
        assert!(!text.contains("vpn.example"));
        app.import_scan_error = Some("Permission denied".into());
        let text = render(&app);
        assert!(text.contains("Permission denied"));
        assert!(!text.contains("good.conf"));
        assert!(!text.contains("Space toggle"));
    }

    #[test]
    fn last_import_and_long_diagnostics_are_reachable_in_a_full_list() {
        use crate::download::{ImportCandidate, ImportFailure, ImportReport};
        let mut app = App::for_test();
        app.current_screen = Screen::Import;
        app.imports.replace(
            (0..256)
                .map(|i| ImportCandidate::sample(&format!("wg{i}")))
                .collect(),
        );
        app.imports.apply_report(&ImportReport {
            imported: vec![],
            failures: vec![ImportFailure {
                path: app.imports.rows[255].candidate.path.clone(),
                error: format!("{}specific cause", "detail ".repeat(48)),
            }],
        });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("wg255.conf"));
        assert!(!text.contains("wg0.conf"));
        assert!(text.contains("→ more (1/2)"));
        app.imports.detail_page = 1;
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("specific cause"));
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

        for character in ['香', '港', '🚀', '東', '京'] {
            assert!(rendered.contains(character));
        }
        assert!(rendered.contains(".example"));
        assert!(rendered.contains('\u{fffd}'));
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
                assert!(rendered.contains("Valid endpoint"));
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
        assert!(rendered.contains("normalized CIDR rule(s)"));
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
        assert!(rendered.contains("Navigation & Views"));
        assert!(rendered.contains("Actions & Editing"));
        assert!(rendered.contains("Proxy & split routing"));
        assert!(rendered.contains("q / Ctrl+C"));
    }

    #[test]
    fn formats_large_counts_with_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(7683), "7,683");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn highlights_case_insensitive_search_matches_cleanly() {
        let base = Style::default().fg(TEXT);
        let spans = highlight_match_spans("str-jp301", "JP", base);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "str-");
        assert_eq!(spans[1].content, "jp");
        assert_eq!(spans[2].content, "301");
        assert_eq!(spans[1].style.fg, Some(WARNING));

        let no_match = highlight_match_spans("str-us01", "jp", base);
        assert_eq!(no_match.len(), 1);
        assert_eq!(no_match[0].content, "str-us01");
    }
}
