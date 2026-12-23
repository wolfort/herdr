//! Direct terminal clients (`attach`, `control`, `observe`) are redrawn only
//! when the terminal they show changed, and never keep a stale image.

use super::*;
use crate::terminal::TerminalId;

/// A direct client that replays its frames, like the terminal it runs in.
struct DirectClient {
    client_id: u64,
    screen: crate::terminal::TerminalRuntime,
    frames: std::sync::mpsc::Receiver<Vec<u8>>,
    _control: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl DirectClient {
    fn observe(
        server: &mut HeadlessServer,
        client_id: u64,
        target: &str,
        (cols, rows): (u16, u16),
    ) -> Self {
        let (control, frames) = connect_sized_terminal_client(server, client_id, cols, rows);
        assert!(
            server.handle_server_event(ServerEvent::ClientObserveTerminal {
                client_id,
                target: target.to_owned(),
            })
        );
        Self {
            client_id,
            screen: blank_screen(cols, rows),
            frames,
            _control: control,
        }
    }

    /// The bytes of the next frame, or `None` when the client got nothing.
    fn next(&self) -> Option<String> {
        let bytes = self.frames.try_recv().ok()?;
        let ServerMessage::Terminal(frame) = read_server_message(bytes) else {
            panic!("client {} expected a terminal frame", self.client_id);
        };
        self.screen.test_process_pty_bytes(&frame.bytes);
        Some(String::from_utf8_lossy(&frame.bytes).into_owned())
    }

    fn screen_lines(&self) -> Vec<String> {
        lines(&self.screen)
    }
}

fn blank_screen(cols: u16, rows: u16) -> crate::terminal::TerminalRuntime {
    crate::terminal::TerminalRuntime::test_with_screen_bytes(cols, rows, b"")
}

fn lines(runtime: &crate::terminal::TerminalRuntime) -> Vec<String> {
    let text = runtime.visible_text();
    let mut lines: Vec<_> = text
        .lines()
        .map(|line| line.trim_end().to_owned())
        .collect();
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// One workspace per terminal, each with its own test runtime.
fn with_terminals(count: usize, test: impl FnOnce(&mut HeadlessServer, &[TerminalId])) {
    with_terminal_session_test_server(|server, _, _, _| {
        let workspaces: Vec<_> = (0..count)
            .map(|index| crate::workspace::Workspace::test_new(&format!("view-{index}")))
            .collect();
        let terminal_ids: Vec<_> = workspaces
            .iter()
            .map(|workspace| {
                workspace
                    .terminal_id(workspace.tabs[0].root_pane)
                    .expect("terminal id")
                    .clone()
            })
            .collect();
        server.app.state.workspaces = workspaces;
        server.app.state.ensure_test_terminals();
        for terminal_id in &terminal_ids {
            install_runtime(server, terminal_id, b"READY");
        }
        test(server, &terminal_ids);
    });
}

fn install_runtime(server: &mut HeadlessServer, terminal_id: &TerminalId, bytes: &[u8]) {
    server.app.terminal_runtimes.insert(
        terminal_id.clone(),
        crate::terminal::TerminalRuntime::test_with_scrollback_bytes(80, 24, 1024 * 1024, bytes),
    );
}

fn runtime<'a>(
    server: &'a HeadlessServer,
    terminal_id: &TerminalId,
) -> &'a crate::terminal::TerminalRuntime {
    server
        .app
        .terminal_runtimes
        .get(terminal_id)
        .expect("runtime")
}

fn draws(server: &HeadlessServer, terminal_id: &TerminalId) -> usize {
    runtime(server, terminal_id).test_view_renders()
}

#[test]
fn unchanged_observed_terminals_are_not_drawn_while_another_terminal_is_active() {
    with_terminals(40, |server, terminal_ids| {
        let clients: Vec<_> = terminal_ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                DirectClient::observe(server, index as u64 + 1, id.as_str(), (80, 24))
            })
            .collect();
        server.render_and_stream();
        for client in &clients {
            assert!(client.next().expect("first frame").contains("READY"));
        }
        let before: Vec<_> = terminal_ids.iter().map(|id| draws(server, id)).collect();

        for step in 0..10 {
            runtime(server, &terminal_ids[0])
                .test_process_pty_bytes(format!("\rSTEP-{step}").as_bytes());
            server.render_and_stream();
            assert!(clients[0]
                .next()
                .expect("active frame")
                .contains(&step.to_string()));
        }

        assert_eq!(draws(server, &terminal_ids[0]) - before[0], 10);
        for (index, client) in clients.iter().enumerate().skip(1) {
            assert_eq!(
                draws(server, &terminal_ids[index]),
                before[index],
                "unchanged terminal {index} was drawn again"
            );
            assert!(client.next().is_none());
        }
    });
}

/// Renders, then returns whether `client` was drawn for and what it received.
fn render_for(
    server: &mut HeadlessServer,
    terminal_id: &TerminalId,
    client: &DirectClient,
) -> (usize, Option<String>) {
    let before = draws(server, terminal_id);
    server.render_and_stream();
    let result = (draws(server, terminal_id) - before, client.next());
    let runtime = runtime(server, terminal_id);
    if runtime.current_size() == client.screen.current_size()
        && !runtime.synchronized_output_active()
    {
        assert_eq!(client.screen_lines(), lines(runtime), "stale client screen");
    }
    result
}

fn with_observed_terminal(
    bytes: &[u8],
    test: impl FnOnce(&mut HeadlessServer, &TerminalId, &DirectClient),
) {
    with_terminals(1, |server, terminal_ids| {
        let terminal_id = &terminal_ids[0];
        install_runtime(server, terminal_id, bytes);
        let client = DirectClient::observe(server, 1, terminal_id.as_str(), (80, 24));
        let (drawn, frame) = render_for(server, terminal_id, &client);
        assert_eq!(drawn, 1);
        assert!(frame.is_some());
        assert_eq!(render_for(server, terminal_id, &client), (0, None));
        test(server, terminal_id, &client);
        // Whatever changed was announced once and is not drawn forever.
        assert_eq!(render_for(server, terminal_id, &client), (0, None));
    });
}

fn scrollback() -> Vec<u8> {
    (0..200)
        .flat_map(|line| format!("line-{line}\r\n").into_bytes())
        .collect()
}

#[test]
fn output_without_a_visible_change_is_checked_once() {
    with_observed_terminal(b"READY", |server, id, client| {
        runtime(server, id).test_process_pty_bytes(b"\x1b[0m");
        assert_eq!(render_for(server, id, client), (1, None));
    });
}

#[test]
fn every_viewport_movement_reaches_an_observer() {
    with_observed_terminal(&scrollback(), |server, id, client| {
        runtime(server, id).scroll_up(50);
        let (drawn, frame) = render_for(server, id, client);
        assert_eq!(drawn, 1);
        assert!(frame.is_some());
        assert!(client.screen_lines().contains(&"line-130".to_owned()));
        runtime(server, id).scroll_down(10);
        assert!(render_for(server, id, client).1.is_some());
        runtime(server, id).set_scroll_offset_from_bottom(100);
        assert!(render_for(server, id, client).1.is_some());
        runtime(server, id).scroll_reset();
        assert!(render_for(server, id, client).1.is_some());
        assert!(client.screen_lines().contains(&"line-199".to_owned()));
        // Already at the bottom: nothing moved, nothing is drawn.
        runtime(server, id).scroll_reset();
        assert_eq!(render_for(server, id, client), (0, None));
    });
}

#[test]
fn resize_clear_and_theme_reach_an_observer() {
    with_observed_terminal(&scrollback(), |server, id, client| {
        runtime(server, id).resize(20, 60, 0, 0);
        assert_eq!(render_for(server, id, client).0, 1);
        runtime(server, id).clear_screen().unwrap();
        assert!(render_for(server, id, client).1.is_some());
    });
    with_observed_terminal(b"\x1b]10;#010203\x07READY", |server, id, client| {
        let theme = crate::terminal_theme::TerminalTheme::default().with_color(
            crate::terminal_theme::DefaultColorKind::Background,
            crate::terminal_theme::RgbColor { r: 9, g: 8, b: 7 },
        );
        runtime(server, id).apply_host_terminal_theme(theme);
        assert_eq!(render_for(server, id, client).0, 1);
    });
}

#[test]
fn colors_redefined_by_the_program_reach_an_observer() {
    with_observed_terminal(b"\x1b[31mRED", |server, id, client| {
        runtime(server, id).test_process_pty_bytes(b"\x1b]4;1;rgb:12/34/56\x07");
        let (drawn, frame) = render_for(server, id, client);
        assert_eq!(drawn, 1);
        assert!(frame.unwrap().contains("38;2;18;52;86"));
    });
}

#[test]
fn a_change_of_only_the_hyperlink_reaches_an_observer() {
    with_observed_terminal(
        b"\x1b]8;;https://one.test\x07LINK\x1b]8;;\x07",
        |server, id, client| {
            runtime(server, id)
                .test_process_pty_bytes(b"\r\x1b]8;;https://two.test\x07LINK\x1b]8;;\x07");
            let (drawn, frame) = render_for(server, id, client);
            assert_eq!(drawn, 1);
            assert!(frame.unwrap().contains("https://two.test"));
        },
    );
}

#[test]
fn cursor_position_visibility_and_shape_reach_an_observer() {
    with_observed_terminal(b"READY", |server, id, client| {
        for bytes in [
            b"\x1b[5;9H".as_slice(),
            b"\x1b[?25l",
            b"\x1b[?25h",
            b"\x1b[5 q",
        ] {
            runtime(server, id).test_process_pty_bytes(bytes);
            let (drawn, frame) = render_for(server, id, client);
            assert_eq!(drawn, 1);
            // Windows reports the old cursor for another 100 ms.
            let frame = frame.or_else(|| {
                std::thread::sleep(Duration::from_millis(110));
                render_for(server, id, client).1
            });
            assert!(frame.is_some(), "{bytes:?} must reach the client");
        }
    });
}

/// Windows holds a jumping cursor for up to 100 ms and then asks for a repaint
/// without any new output.
#[test]
fn a_cursor_that_settles_without_output_reaches_an_observer() {
    with_terminals(1, |server, terminal_ids| {
        let id = &terminal_ids[0];
        install_runtime(server, id, b"");
        runtime(server, id).test_enable_cursor_settle();
        runtime(server, id).test_process_pty_bytes(b"READY");
        let client = DirectClient::observe(server, 1, id.as_str(), (80, 24));
        assert!(render_for(server, id, &client).1.is_some());

        runtime(server, id).test_process_pty_bytes(b"\x1b[6;21H");
        // The held position is not reported early, however often we look.
        let started = Instant::now();
        let (_, frame) = render_for(server, id, &client);
        if started.elapsed() < Duration::from_millis(90) {
            assert!(frame.is_none(), "the old cursor is still reported");
        }
        std::thread::sleep(Duration::from_millis(110));
        let (_, settled) = render_for(server, id, &client);
        let settled = settled.or(frame).expect("settled cursor frame");
        assert!(settled.contains("\x1b[6;21H"), "{settled:?}");
        assert_eq!(render_for(server, id, &client), (0, None));
    });
}

#[test]
fn clients_of_two_sizes_each_get_every_change_once() {
    with_terminals(1, |server, terminal_ids| {
        let id = &terminal_ids[0];
        let clients = [
            DirectClient::observe(server, 1, id.as_str(), (80, 24)),
            DirectClient::observe(server, 2, id.as_str(), (40, 10)),
        ];
        server.render_and_stream();
        assert!(clients.iter().all(|client| client.next().is_some()));
        runtime(server, id).test_process_pty_bytes(b"\rNEXT!");
        let before = draws(server, id);
        server.render_and_stream();
        assert_eq!(draws(server, id) - before, 2);
        for client in &clients {
            assert!(client.next().is_some());
            assert_eq!(client.screen_lines(), ["NEXT!"]);
        }

        // One client's new size redraws that client alone.
        let before = draws(server, id);
        assert!(server.handle_server_event(ServerEvent::ClientResize {
            client_id: 2,
            cols: 50,
            rows: 12,
            cell_width_px: 0,
            cell_height_px: 0,
            pixel_mouse: false,
        }));
        server.render_and_stream();
        assert_eq!(draws(server, id) - before, 1);
        assert!(clients[0].next().is_none());
        assert!(clients[1].next().unwrap().contains("NEXT!"));
    });
}

#[test]
fn a_client_with_a_full_channel_recovers_without_new_output() {
    with_terminals(1, |server, terminal_ids| {
        let id = &terminal_ids[0];
        let client = DirectClient::observe(server, 1, id.as_str(), (80, 24));
        server.render_and_stream();
        // The first frame still fills the channel, so this one is not queued.
        runtime(server, id).test_process_pty_bytes(b"\rLATEST");
        server.render_and_stream();
        assert_eq!(server.clients[&1].deferred_render(), DeferredRender::Full);
        assert!(!client.next().unwrap().contains("LATEST"));

        assert!(server.handle_server_event(ServerEvent::ClientWriterDrained { client_id: 1 }));
        let (drawn, frame) = render_for(server, id, &client);
        assert_eq!(drawn, 1);
        assert!(frame.unwrap().contains("LATEST"));
        assert_eq!(render_for(server, id, &client), (0, None));
    });
}

#[test]
fn a_replaced_terminal_instance_is_drawn_even_at_the_same_revision() {
    with_observed_terminal(b"READY", |server, id, client| {
        install_runtime(server, id, b"OTHER");
        let (drawn, frame) = render_for(server, id, client);
        assert_eq!(drawn, 1);
        assert!(frame.unwrap().contains("OTHER"));
    });
}

#[test]
fn a_forced_repaint_is_sent_without_any_change() {
    with_observed_terminal(b"READY", |server, id, client| {
        server.clients.get_mut(&1).unwrap().request_repaint();
        let (drawn, frame) = render_for(server, id, client);
        assert_eq!(drawn, 1);
        assert!(frame.unwrap().contains("READY"));
    });
}

#[test]
fn synchronized_output_reaches_an_observer_when_it_ends() {
    with_observed_terminal(b"READY", |server, id, client| {
        runtime(server, id).test_process_pty_bytes(b"\x1b[?2026h\rPARTIAL");
        assert_eq!(render_for(server, id, client), (0, None));
        runtime(server, id).test_process_pty_bytes(b"\rFINISHED\x1b[?2026l");
        let (drawn, frame) = render_for(server, id, client);
        assert_eq!(drawn, 1);
        assert!(frame.unwrap().contains("FINISHED"));
    });
}

fn control(server: &mut HeadlessServer, client_id: u64, target: &str) -> DirectClient {
    let (control, frames) = connect_sized_terminal_client(server, client_id, 80, 24);
    assert!(control_terminal(server, client_id, target, false));
    DirectClient {
        client_id,
        screen: blank_screen(80, 24),
        frames,
        _control: control,
    }
}

fn type_key(server: &mut HeadlessServer) -> RenderImpact {
    server.handle_server_event_with_render_impact(ServerEvent::ClientInput {
        client_id: 1,
        data: b"k".to_vec(),
    })
}

#[test]
fn a_controller_key_renders_only_when_it_moves_the_viewport() {
    with_terminals(1, |server, terminal_ids| {
        let id = &terminal_ids[0];
        let (terminal, mut input) =
            crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                80,
                24,
                1024 * 1024,
                &scrollback(),
                4,
            );
        server.app.terminal_runtimes.insert(id.clone(), terminal);
        let _client = control(server, 1, id.as_str());

        assert_eq!(type_key(server), RenderImpact::None);
        assert_eq!(input.try_recv().unwrap(), Bytes::from_static(b"k"));
        runtime(server, id).scroll_up(20);
        assert_eq!(type_key(server), RenderImpact::Full);
        assert_eq!(input.try_recv().unwrap(), Bytes::from_static(b"k"));
    });
}

#[test]
fn a_controller_key_lets_its_echo_bypass_the_render_cadence() {
    with_terminals(1, |server, terminal_ids| {
        let id = &terminal_ids[0];
        let _client = control(server, 1, id.as_str());
        server.sync_immediate_pty_sources();
        server.app.render_dirty.take();
        type_key(server);
        let pane_id = server.app.state.workspaces[0].tabs[0].root_pane;
        let now = Instant::now();
        server.app.record_render_attempt(now, true);
        assert!(!server.can_render_interactive(now));
        server.app.render_dirty.request_pty(pane_id);
        assert!(server.can_render_interactive(now));
    });
}

/// The loop must notice a connection by itself: with an hour between accept
/// checks, a frame can only arrive because the connection woke it.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_wakes_an_idle_server_for_its_first_frame() {
    let mut server = test_headless_server();
    let workspace = crate::workspace::Workspace::test_new("idle");
    let terminal_id = workspace
        .terminal_id(workspace.tabs[0].root_pane)
        .unwrap()
        .clone();
    server.app.state.workspaces = vec![workspace];
    server.app.state.ensure_test_terminals();
    install_runtime(&mut server, &terminal_id, b"READY");
    server.client_accept_interval = Duration::from_secs(3600);
    let path = server.client_socket_path.clone();
    let events = server.server_event_tx.clone();
    let should_quit = server.should_quit.clone();

    let client = std::thread::spawn(move || {
        // Let the loop finish its first turns and block.
        std::thread::sleep(Duration::from_millis(300));
        let mut stream = crate::ipc::connect_local_stream(&path).unwrap();
        let send = |stream: &mut crate::ipc::LocalStream, message: &protocol::ClientMessage| {
            protocol::write_message(stream, message).unwrap();
        };
        send(
            &mut stream,
            &protocol::ClientMessage::TerminalHello {
                version: protocol::PROTOCOL_VERSION,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                pixel_mouse: false,
            },
        );
        send(
            &mut stream,
            &protocol::ClientMessage::ObserveTerminal {
                target: terminal_id.to_string(),
            },
        );
        loop {
            let message: ServerMessage =
                protocol::read_message(&mut stream, MAX_FRAME_SIZE).unwrap();
            if let ServerMessage::Terminal(frame) = message {
                return String::from_utf8_lossy(&frame.bytes).into_owned();
            }
        }
    });
    let stop = tokio::spawn(async move {
        let frame = tokio::time::timeout(
            Duration::from_secs(20),
            tokio::task::spawn_blocking(move || client.join().unwrap()),
        )
        .await;
        should_quit.store(true, Ordering::Release);
        let _ = events.send(ServerEvent::QuitSignal).await;
        frame
    });
    server.run().await.unwrap();
    let frame = stop
        .await
        .unwrap()
        .expect("the connection must wake the idle loop")
        .unwrap();
    assert!(frame.contains("READY"));
}
