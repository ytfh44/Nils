use std::io::IsTerminal;

use anyhow::{Context, Result};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::{SinkExt, StreamExt};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;

struct PendingPermission {
    request_id: Value,
    tool_name: String,
    prompt: Option<String>,
}

pub struct App {
    model: String,
    session: Option<String>,
    status: String,
    lines: Vec<String>,
    input: String,
    busy: bool,
    quit: bool,
    pending: Option<PendingPermission>,
    diff_request: Option<u64>,
    /// The session's namespace mode ("fuse"/"vfs"), from `nils/ns/list`.
    mode: Option<String>,
    /// The in-flight `nils/ns/list` request id.
    ns_request: Option<u64>,
    next_id: u64,
}

impl App {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            session: None,
            status: "connecting".to_string(),
            lines: Vec::new(),
            input: String::new(),
            busy: false,
            quit: false,
            pending: None,
            diff_request: None,
            mode: None,
            ns_request: None,
            next_id: 3,
        }
    }

    fn push(&mut self, text: impl Into<String>) {
        let text = text.into();
        for line in text.lines() {
            self.lines.push(line.to_string());
        }
        if text.ends_with('\n') {
            self.lines.push(String::new());
        }
    }

    fn send(&self, out: &mpsc::UnboundedSender<Value>, value: Value) {
        let _ = out.send(value);
    }

    /// Asks the daemon for the session's namespace mode (D18) so the
    /// status area can show whether the session runs Fuse or Vfs.
    fn request_mode(&mut self, out: &mpsc::UnboundedSender<Value>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let id = self.next_id;
        self.next_id += 1;
        self.ns_request = Some(id);
        self.send(
            out,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "nils/ns/list",
                "params": { "sessionId": session }
            }),
        );
    }

    fn handle_network(&mut self, message: Value, out: &mpsc::UnboundedSender<Value>) {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            match method {
                "session/update" => {
                    match message
                        .pointer("/params/update/sessionUpdate")
                        .and_then(Value::as_str)
                    {
                        Some("agent_message_chunk") => {
                            if let Some(text) = message.pointer("/params/update/content/text")
                                && let Some(text) = text.as_str()
                            {
                                self.push(text.to_string());
                            }
                        }
                        Some("tool_call") => {
                            let title = message
                                .pointer("/params/update/title")
                                .and_then(Value::as_str)
                                .unwrap_or("tool");
                            self.push(format!("[tool] {title}"));
                        }
                        Some("tool_call_update") => self.push("[tool completed]"),
                        _ => {}
                    }
                }
                "session/request_permission" => {
                    let request_id = message.get("id").cloned().unwrap_or(Value::Null);
                    let tool_name = message
                        .pointer("/params/toolCall/title")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let prompt = message
                        .pointer("/params/toolCall/prompt")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                    self.pending = Some(PendingPermission {
                        request_id,
                        tool_name,
                        prompt,
                    });
                    self.status = "approval required".to_string();
                }
                _ => {}
            }
            return;
        }
        let id = message.get("id").cloned();
        if let Some(error) = message.pointer("/error/message").and_then(Value::as_str) {
            self.push(format!("error: {error}"));
            self.busy = false;
            self.status = "error".to_string();
            return;
        }
        match id.and_then(|id| id.as_u64()) {
            Some(1) => {
                self.status = "initialized".to_string();
                let cwd = std::env::current_dir()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|_| ".".to_string());
                self.send(
                    out,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "session/new",
                        "params": { "cwd": cwd }
                    }),
                );
            }
            Some(2) => {
                self.session = message
                    .pointer("/result/sessionId")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                self.status = match &self.session {
                    Some(session) => format!("session {}", &session[..session.len().min(12)]),
                    None => "no session".to_string(),
                };
                self.request_mode(out);
            }
            Some(_) if message.pointer("/result/sessionId").is_some() => {
                self.session = message
                    .pointer("/result/sessionId")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                self.busy = false;
                self.status = match &self.session {
                    Some(session) => format!("session {}", &session[..session.len().min(12)]),
                    None => "no session".to_string(),
                };
                self.request_mode(out);
            }
            Some(id) if Some(id) == self.diff_request => {
                self.diff_request = None;
                if let Some(diff) = message.pointer("/result/diff").and_then(Value::as_str) {
                    for line in diff.lines() {
                        self.lines.push(line.to_string());
                    }
                }
                self.busy = false;
                self.status = "ready".to_string();
            }
            Some(id) if Some(id) == self.ns_request => {
                self.ns_request = None;
                self.mode = message
                    .pointer("/result/mode")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
            }
            Some(id) if id >= 3 => {
                self.busy = false;
                self.status = "ready".to_string();
            }
            _ => {}
        }
    }

    fn submit(&mut self, out: &mpsc::UnboundedSender<Value>) {
        let text = self.input.trim().to_string();
        if text.is_empty() || self.busy {
            return;
        }
        let Some(session) = self.session.clone() else {
            self.push("session is not ready");
            return;
        };
        if text == "/quit" || text == "/exit" {
            self.quit = true;
            return;
        }
        if let Some(id) = text.strip_prefix("/resume ") {
            let id = id.trim().to_string();
            let request_id = self.next_id;
            self.next_id += 1;
            self.busy = true;
            self.status = "loading session".to_string();
            self.send(
                out,
                json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "method": "session/load",
                    "params": { "sessionId": id }
                }),
            );
            self.input.clear();
            return;
        }
        if text == "/diff" {
            let id = self.next_id;
            self.next_id += 1;
            self.diff_request = Some(id);
            self.busy = true;
            self.status = "diff".to_string();
            self.send(
                out,
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "nils/diff",
                    "params": { "sessionId": session }
                }),
            );
            self.input.clear();
            return;
        }
        if text == "/new" {
            let cwd = std::env::current_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|_| ".".to_string());
            self.send(
                out,
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "session/new",
                    "params": { "cwd": cwd }
                }),
            );
            self.input.clear();
            return;
        }
        self.push(format!("> {text}"));
        self.input.clear();
        self.busy = true;
        self.status = "thinking".to_string();
        let id = self.next_id;
        self.next_id += 1;
        self.send(
            out,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": {
                    "sessionId": session,
                    "prompt": [{"type": "text", "text": text}]
                }
            }),
        );
    }

    fn answer(&mut self, option: &str, out: &mpsc::UnboundedSender<Value>) {
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.send(
            out,
            json!({
                "jsonrpc": "2.0",
                "id": pending.request_id,
                "result": {
                    "outcome": {"outcome": "selected", "optionId": option}
                }
            }),
        );
        self.busy = true;
        self.status = "thinking".to_string();
    }

    fn key(&mut self, key: KeyEvent, out: &mpsc::UnboundedSender<Value>) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.pending.is_some() {
            match key.code {
                KeyCode::Char('y') => self.answer("allow_once", out),
                KeyCode::Char('a') => self.answer("allow_always", out),
                KeyCode::Char('n') => self.answer("reject_once", out),
                KeyCode::Esc => self.answer("reject_once", out),
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Enter => self.submit(out),
            KeyCode::Esc => self.quit = true,
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(character) => self.input.push(character),
            _ => {}
        }
    }

    pub fn draw(&self, frame: &mut ratatui::Frame) {
        let area = frame.area();
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(3),
            ])
            .split(area);
        let mode = self
            .mode
            .as_deref()
            .map(|mode| format!(" · {mode}"))
            .unwrap_or_default();
        let status = format!(
            "nils · {} · {}{mode} · {}",
            self.model,
            self.status,
            if self.busy { "busy" } else { "idle" }
        );
        frame.render_widget(
            Paragraph::new(status).style(Style::default().fg(Color::DarkGray)),
            chunks[0],
        );
        let transcript = Paragraph::new(self.lines.join("\n"))
            .block(Block::default().borders(Borders::TOP).title("transcript"))
            .wrap(Wrap { trim: false });
        frame.render_widget(transcript, chunks[1]);
        let input = Paragraph::new(self.input.as_str())
            .block(Block::default().borders(Borders::ALL).title("prompt"));
        frame.render_widget(input, chunks[2]);
        if let Some(pending) = &self.pending {
            let popup = centered(area, 60, 8);
            frame.render_widget(Clear, popup);
            let text = format!(
                "{}\n\n{}\n\n[y] allow once   [a] always   [n] deny",
                pending
                    .prompt
                    .clone()
                    .unwrap_or_else(|| "Approval required".to_string()),
                pending.tool_name
            );
            let paragraph = Paragraph::new(text)
                .block(Block::default().borders(Borders::ALL).title("permission"))
                .alignment(Alignment::Center);
            frame.render_widget(paragraph, popup);
        }
    }
}

fn centered(area: Rect, percent_x: u16, height: u16) -> Rect {
    let width = area.width * percent_x / 100;
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    Rect::new(x, y, width.min(area.width), height.min(area.height))
}

pub async fn run() -> Result<()> {
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "nils TUI requires an interactive terminal"
    );
    let info = nils_acp::daemon::ensure()?;
    let url = info.url();
    let (socket, _) = tokio_tungstenite::connect_async(&url)
        .await
        .with_context(|| format!("connect {url}"))?;
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        while let Some(value) = out_rx.recv().await {
            let Ok(text) = serde_json::to_string(&value) else {
                break;
            };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let (net_tx, mut net_rx) = mpsc::unbounded_channel::<Value>();
    let reader = tokio::spawn(async move {
        while let Some(Ok(Message::Text(text))) = stream.next().await {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                let _ = net_tx.send(value);
            }
        }
    });
    let (event_tx, mut event_rx) = mpsc::unbounded_channel::<Event>();
    std::thread::spawn(move || {
        while let Ok(event) = event::read() {
            if event_tx.send(event).is_err() {
                break;
            }
        }
    });

    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, Hide)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    let cleanup = || {
        let _ = disable_raw_mode();
        let mut stdout = std::io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
    };

    let mut app = App::new("daemon");
    app.send(
        &out_tx,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    );

    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(200));
    let result = loop {
        terminal.draw(|frame| app.draw(frame))?;
        tokio::select! {
            Some(event) = event_rx.recv() => {
                if let Event::Key(key) = event {
                    app.key(key, &out_tx);
                }
            }
            Some(message) = net_rx.recv() => {
                app.handle_network(message, &out_tx);
            }
            _ = ticker.tick() => {}
        }
        if app.quit {
            break Ok::<(), anyhow::Error>(());
        }
    };
    cleanup();
    writer.abort();
    reader.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn renders_transcript_and_status() {
        let mut app = App::new("mock");
        app.push("hello from nils");
        app.status = "ready".to_string();
        let backend = TestBackend::new(60, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        assert!(buffer.content.iter().any(|cell| cell.symbol() == "h"));
        assert!(buffer.content.iter().any(|cell| cell.symbol() == "r"));
    }
}
