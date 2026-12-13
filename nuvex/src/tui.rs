use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

#[derive(Clone, Copy)]
enum Language {
    En,
    Zh,
    ZhHant,
}

impl Language {
    fn next(self) -> Self {
        match self {
            Self::En => Self::Zh,
            Self::Zh => Self::ZhHant,
            Self::ZhHant => Self::En,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::En => "EN",
            Self::Zh => "简",
            Self::ZhHant => "繁",
        }
    }
}

fn tr(language: Language, en: &'static str, zh: &'static str, hant: &'static str) -> &'static str {
    match language {
        Language::En => en,
        Language::Zh => zh,
        Language::ZhHant => hant,
    }
}

#[derive(Clone, Copy)]
struct Action {
    title: (&'static str, &'static str, &'static str),
    kind: ActionKind,
}

#[derive(Clone, Copy)]
enum ActionKind {
    Install,
    Build,
    Enc,
    Edit,
    Uri,
    Check,
    Start,
    Stop,
    Restart,
    Status,
    Logs,
    Update,
    Uninstall,
    Language,
    Quit,
}

fn actions() -> &'static [Action] {
    &ACTIONS
}

const ACTIONS: [Action; 15] = [
    Action {
        title: (
            "Install from GitHub Release",
            "从 GitHub Release 安装",
            "從 GitHub Release 安裝",
        ),
        kind: ActionKind::Install,
    },
    Action {
        title: (
            "Build and install locally",
            "本地构建并安装",
            "本地建置並安裝",
        ),
        kind: ActionKind::Build,
    },
    Action {
        title: (
            "Generate ENC inbound + URI",
            "生成 ENC 入站与 URI",
            "產生 ENC 入站與 URI",
        ),
        kind: ActionKind::Enc,
    },
    Action {
        title: ("Edit configuration", "编辑配置", "編輯設定"),
        kind: ActionKind::Edit,
    },
    Action {
        title: (
            "Show VLESS share URIs (plain terminal text)",
            "显示 VLESS 分享 URI（纯文本）",
            "顯示 VLESS 分享 URI（純文字）",
        ),
        kind: ActionKind::Uri,
    },
    Action {
        title: ("Validate configuration", "校验配置", "校驗設定"),
        kind: ActionKind::Check,
    },
    Action {
        title: ("Start / enable service", "启动并启用服务", "啟動並啟用服務"),
        kind: ActionKind::Start,
    },
    Action {
        title: ("Stop service", "停止服务", "停止服務"),
        kind: ActionKind::Stop,
    },
    Action {
        title: ("Restart service", "重启服务", "重新啟動服務"),
        kind: ActionKind::Restart,
    },
    Action {
        title: ("Service status", "服务状态", "服務狀態"),
        kind: ActionKind::Status,
    },
    Action {
        title: (
            "Live logs (Esc to return)",
            "实时日志（Esc 返回）",
            "即時日誌（Esc 返回）",
        ),
        kind: ActionKind::Logs,
    },
    Action {
        title: (
            "Update from GitHub Release",
            "从 GitHub Release 更新",
            "從 GitHub Release 更新",
        ),
        kind: ActionKind::Update,
    },
    Action {
        title: (
            "Uninstall (keep configuration)",
            "卸载（保留配置）",
            "解除安裝（保留設定）",
        ),
        kind: ActionKind::Uninstall,
    },
    Action {
        title: (
            "Language / 语言 / 語言",
            "Language / 语言 / 語言",
            "Language / 语言 / 語言",
        ),
        kind: ActionKind::Language,
    },
    Action {
        title: ("Quit", "退出", "離開"),
        kind: ActionKind::Quit,
    },
];

struct Input {
    field: usize,
    value: String,
}

struct Wizard {
    index: usize,
    values: Vec<String>,
}

struct App {
    language: Language,
    selected: usize,
    config: PathBuf,
    script: PathBuf,
    details: String,
    output: String,
    input: Option<Input>,
    wizard: Option<Wizard>,
    confirm: Option<ActionKind>,
    last_refresh: Instant,
    dirty: bool,
}

pub fn run(config: Option<PathBuf>) -> io::Result<()> {
    let config = config.unwrap_or_else(|| PathBuf::from("/etc/nuvex/config.yaml"));
    let script = std::env::var_os("NUVEX_SCRIPT")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|p| p.join("deploy.sh")))
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("/etc/nuvex/deploy.sh"));
    let lang = std::env::var("LANG").unwrap_or_default();
    let language = if lang.contains("TW") || lang.contains("HK") {
        Language::ZhHant
    } else if lang.contains("zh") {
        Language::Zh
    } else {
        Language::En
    };
    let mut app = App {
        language,
        selected: 0,
        details: overview(&config),
        output: String::new(),
        config,
        script,
        input: None,
        wizard: None,
        confirm: None,
        last_refresh: Instant::now(),
        dirty: true,
    };
    let mut terminal = setup_terminal()?;
    terminal.draw(|frame| draw(frame, &app))?;
    let result = event_loop(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    loop {
        if app.last_refresh.elapsed() > Duration::from_secs(3) {
            app.details = overview(&app.config);
            app.last_refresh = Instant::now();
            app.dirty = true;
        }
        if app.dirty {
            terminal.draw(|frame| draw(frame, app))?;
            app.dirty = false;
        }
        let refresh_in = Duration::from_secs(3).saturating_sub(app.last_refresh.elapsed());
        if !event::poll(refresh_in)? {
            continue;
        }
        let event = event::read()?;
        let key = match event {
            Event::Resize(_, _) => {
                terminal.draw(|frame| draw(frame, app))?;
                app.dirty = false;
                continue;
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => key,
            _ => continue,
        };
        if app.confirm.is_some() {
            let was_confirming = app.confirm.is_some();
            match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    let action = app.confirm.take().unwrap();
                    app.run_command(if matches!(action, ActionKind::Uninstall) {
                        "uninstall"
                    } else {
                        "update"
                    });
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => app.confirm = None,
                _ => {}
            }
            app.dirty |= was_confirming && app.confirm.is_none();
            if app.dirty {
                terminal.draw(|frame| draw(frame, app))?;
                app.dirty = false;
            }
            continue;
        }
        if app.input.is_some() {
            let old_input = app.input.as_ref().map(|input| input.value.as_str());
            match key.code {
                KeyCode::Esc => {
                    app.input = None;
                    app.wizard = None;
                }
                KeyCode::Backspace => {
                    if let Some(input) = &mut app.input {
                        input.value.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(input) = &mut app.input {
                        input.value.push(c);
                    }
                }
                KeyCode::Enter => {
                    if let Some(input) = app.input.take() {
                        app.advance_wizard(input);
                    }
                }
                _ => {}
            }
            app.dirty |= app.input.as_ref().map(|input| input.value.as_str()) != old_input;
            if app.dirty {
                terminal.draw(|frame| draw(frame, app))?;
                app.dirty = false;
            }
            continue;
        }
        app.dirty = true;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
            KeyCode::Down | KeyCode::Char('j') => {
                app.selected = (app.selected + 1) % actions().len()
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.selected = (app.selected + actions().len() - 1) % actions().len()
            }
            KeyCode::Char('l') => app.language = app.language.next(),
            KeyCode::Char('r') => app.details = overview(&app.config),
            KeyCode::Enter => {
                let action = actions()[app.selected].kind;
                match action {
                    ActionKind::Language => app.language = app.language.next(),
                    ActionKind::Quit => return Ok(()),
                    ActionKind::Enc => app.begin_enc(),
                    ActionKind::Edit | ActionKind::Logs => {
                        restore_terminal(terminal)?;
                        if matches!(action, ActionKind::Edit) {
                            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
                            let _ = Command::new(editor).arg(&app.config).status();
                        } else {
                            let _ = Command::new("journalctl")
                                .arg("journalctl")
                                .args(["-u", "nuvex", "-f"])
                                .status();
                        }
                        app.details = overview(&app.config);
                        *terminal = setup_terminal()?;
                        app.dirty = true;
                    }
                    ActionKind::Uri => {
                        // URI is sensitive and must be directly selectable without TUI decorations.
                        restore_terminal(terminal)?;
                        let result =
                            std::env::current_exe()
                                .map_err(io::Error::other)
                                .and_then(|binary| {
                                    Command::new(binary)
                                        .arg("--config")
                                        .arg(&app.config)
                                        .arg("uri")
                                        .status()
                                });
                        match result {
                            Ok(status) if status.success() => {}
                            Ok(status) => eprintln!("URI command exited with {status}"),
                            Err(error) => eprintln!("failed to display share URIs: {error}"),
                        }
                        eprintln!("\nPress Enter to return to Nuvex TUI...");
                        let mut line = String::new();
                        let _ = std::io::stdin().read_line(&mut line);
                        app.details = overview(&app.config);
                        *terminal = setup_terminal()?;
                        app.dirty = true;
                    }
                    ActionKind::Update | ActionKind::Uninstall => app.confirm = Some(action),
                    _ => app.run_command(match action {
                        ActionKind::Install => "install",
                        ActionKind::Build => "build-install",
                        ActionKind::Check => "check",
                        ActionKind::Start => "start",
                        ActionKind::Stop => "stop",
                        ActionKind::Restart => "restart",
                        ActionKind::Status => "status",
                        ActionKind::Update => "update",
                        ActionKind::Uninstall => "uninstall",
                        ActionKind::Enc
                        | ActionKind::Edit
                        | ActionKind::Uri
                        | ActionKind::Logs
                        | ActionKind::Language
                        | ActionKind::Quit => unreachable!(),
                    }),
                }
            }
            _ => {}
        }
        if app.dirty {
            terminal.draw(|frame| draw(frame, app))?;
            app.dirty = false;
        }
    }
}

impl App {
    fn begin_enc(&mut self) {
        self.wizard = Some(Wizard {
            index: 0,
            values: Vec::new(),
        });
        self.next_field();
    }

    fn next_field(&mut self) {
        let Some(wizard) = &self.wizard else {
            return;
        };
        if wizard.index == ENC_FIELDS.len() {
            self.finish_enc();
            return;
        }
        let (_, default) = ENC_FIELDS[wizard.index];
        self.input = Some(Input {
            field: wizard.index,
            value: default.into(),
        });
    }

    fn advance_wizard(&mut self, input: Input) {
        if let Some(wizard) = &mut self.wizard {
            wizard.values.push(input.value);
            wizard.index += 1;
        }
        self.next_field();
    }

    fn finish_enc(&mut self) {
        let Some(wizard) = self.wizard.take() else {
            return;
        };
        let mut command = Command::new(&self.script);
        command.arg("generate").arg("--config").arg(&self.config);
        for ((flag, _), value) in ENC_FIELDS.iter().zip(wizard.values) {
            command.arg(flag).arg(value);
        }
        self.output = match command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        {
            Ok(result) => format!(
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            ),
            Err(error) => error.to_string(),
        };
        self.details = overview(&self.config);
        self.dirty = true;
    }

    fn run_command(&mut self, action: &str) {
        let result = Command::new(&self.script)
            .arg(action)
            .arg("--config")
            .arg(&self.config)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        self.output = match result {
            Ok(result) => format!(
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            ),
            Err(error) => error.to_string(),
        };
        self.details = overview(&self.config);
        self.dirty = true;
    }
}

const ENC_FIELDS: [(&str, &str); 12] = [
    ("--listen", "0.0.0.0"),
    ("--port", "443"),
    ("--tag", "enc-main"),
    ("--appearance", "xorpub"),
    ("--auth", "mlkem768"),
    ("--rtt", "0rtt"),
    ("--ticket", "600s"),
    ("--server-padding", ""),
    ("--client-padding", ""),
    ("--outbound", "direct"),
    ("--host", "server-address"),
    ("--remark", "Nuvex"),
];

fn overview(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) => format!("{}: {}", path.display(), error),
    }
}

fn draw(frame: &mut Frame, app: &App) {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(9),
            Constraint::Length(3),
        ])
        .split(frame.area());
    let title = Paragraph::new(Line::from(vec![
        Span::styled(
            "Nuvex",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  SOCKS5 / VLESS ENC · TCP + UDP  ["),
        Span::raw(app.language.label()),
        Span::raw("]"),
    ]))
    .block(Block::default().borders(Borders::ALL));
    frame.render_widget(title, outer[0]);
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(outer[1]);
    let menu = List::new(actions().iter().map(|action| {
        ListItem::new(tr(
            app.language,
            action.title.0,
            action.title.1,
            action.title.2,
        ))
    }))
    .block(
        Block::default()
            .title(tr(app.language, "Operations", "操作", "操作"))
            .borders(Borders::ALL),
    )
    .highlight_symbol("▶ ")
    .highlight_style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let mut state = ListState::default();
    state.select(Some(app.selected));
    frame.render_stateful_widget(menu, columns[0], &mut state);
    let right = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(columns[1]);
    frame.render_widget(
        Paragraph::new(app.details.as_str())
            .block(
                Block::default()
                    .title(tr(app.language, "Configuration", "配置", "設定"))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        right[0],
    );
    frame.render_widget(
        Paragraph::new(app.output.as_str())
            .block(
                Block::default()
                    .title(tr(app.language, "Output", "输出", "輸出"))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        right[1],
    );
    let footer = if let Some(action) = app.confirm {
        let (title, warning) = if matches!(action, ActionKind::Uninstall) {
            (
                tr(
                    app.language,
                    "Uninstall Nuvex?",
                    "卸载 Nuvex？",
                    "解除安裝 Nuvex？",
                ),
                tr(
                    app.language,
                    "Remove service and commands; keep config",
                    "删除服务和命令，保留配置",
                    "刪除服務和命令，保留設定",
                ),
            )
        } else {
            (
                tr(
                    app.language,
                    "Update Nuvex?",
                    "更新 Nuvex？",
                    "更新 Nuvex？",
                ),
                tr(
                    app.language,
                    "Download the latest Release and restart",
                    "下载最新 Release 并重启服务",
                    "下載最新 Release 並重新啟動服務",
                ),
            )
        };
        format!(
            "{title} {warning} · {}",
            tr(
                app.language,
                "y/Enter confirm, Esc/n cancel",
                "y/Enter 确认，Esc/n 取消",
                "y/Enter 確認，Esc/n 取消"
            )
        )
    } else if let Some(input) = &app.input {
        let (flag, _) = ENC_FIELDS[input.field];
        format!(
            "{} {} > {}  (Enter next / Esc cancel)",
            tr(app.language, "Input", "输入", "輸入"),
            flag,
            input.value
        )
    } else {
        format!(
            "{} · {}",
            tr(
                app.language,
                "↑/↓ navigate · Enter run · l language · r refresh · q quit",
                "↑/↓ 选择 · Enter 执行 · l 语言 · r 刷新 · q 退出",
                "↑/↓ 選擇 · Enter 執行 · l 語言 · r 重新整理 · q 離開"
            ),
            app.config.display()
        )
    };
    frame.render_widget(
        Paragraph::new(footer).block(Block::default().borders(Borders::ALL)),
        outer[2],
    );
}

fn setup_terminal() -> io::Result<Terminal<CrosstermBackend<io::Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    Terminal::new(CrosstermBackend::new(stdout))
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()
}
