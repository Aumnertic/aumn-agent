use std::collections::VecDeque;
use std::io::{self, ErrorKind, Write};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvent {
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Enter,
    Esc,
    Backspace,
    Delete,
    Tab,
    Char(char),
    Ctrl(char),
    Eof,
}

pub trait TermBackend {
    fn size(&self) -> (usize, usize);
    fn read_key(&mut self) -> Result<KeyEvent>;
    fn render_frame(&mut self, ansi_frame: &str) -> Result<()>;
}

pub fn is_interactive_tty() -> bool {
    // SAFETY: isatty takes an integer file descriptor and has no memory side effects.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub fn is_stdin_tty() -> bool {
    // SAFETY: isatty takes an integer file descriptor and has no memory side effects.
    unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
}

/// Read a secret value from an interactive terminal with `ECHO` disabled, always restoring
/// the original `termios` via an RAII `Drop` guard even on error or Ctrl-C.
pub fn read_hidden_prompt(prompt: &str) -> Result<String> {
    if !is_stdin_tty() {
        bail!(
            "当前标准输入不是交互式终端，无法使用 --prompt；在管道或脚本中请改用 --stdin"
        );
    }

    struct NoEchoGuard {
        fd: libc::c_int,
        orig: libc::termios,
    }
    impl Drop for NoEchoGuard {
        fn drop(&mut self) {
            // SAFETY: restores saved termios struct on valid fd.
            unsafe {
                let _ = libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.orig);
            }
            let _ = io::stderr().write_all(b"\n");
            let _ = io::stderr().flush();
        }
    }

    let fd = libc::STDIN_FILENO;
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: orig is valid zeroed termios storage.
    if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
        return Err(io::Error::last_os_error()).context("读取终端属性失败");
    }
    let mut hidden = orig;
    hidden.c_iflag &= !(libc::IXON | libc::ICRNL);
    hidden.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
    hidden.c_cflag |= libc::CS8;
    hidden.c_cc[libc::VMIN] = 1;
    hidden.c_cc[libc::VTIME] = 0;
    if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &hidden) } != 0 {
        return Err(io::Error::last_os_error()).context("切换隐藏输入模式失败");
    }
    let _guard = NoEchoGuard { fd, orig };

    eprint!("{prompt}");
    io::stderr().flush()?;

    let read_one = || -> Result<Option<u8>> {
        let mut b = [0u8; 1];
        loop {
            let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), 1) };
            if n == 0 {
                return Ok(None);
            }
            if n > 0 {
                return Ok(Some(b[0]));
            }
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("读取隐藏终端输入失败");
        }
    };

    let mut out = String::new();
    while let Some(b0) = read_one()? {
        match b0 {
            b'\r' | b'\n' => break,
            0x03 => bail!("已取消输入（未修改磁盘文件）"),
            0x04 => {
                if out.is_empty() {
                    bail!("已取消输入（EOF）");
                }
                break;
            }
            0x7f | 0x08 => {
                out.pop();
            }
            0x15 => {
                out.clear();
            }
            0x1b => {
                // Drain any trailing ANSI CSI/SS3 sequence bytes so accidental arrow keys
                // do not inject `[D` / `[A` escape fragments into a hidden secret.
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                while unsafe { libc::poll(&mut pfd, 1, 20) } > 0
                    && (pfd.revents & libc::POLLIN) != 0
                {
                    let Some(nb) = read_one()? else { break };
                    if (0x40..=0x7e).contains(&nb) && nb != b'[' && nb != b'O' {
                        break;
                    }
                }
            }
            0x20..=0x7e => out.push(b0 as char),
            0xc0..=0xf7 => {
                let width = if b0 & 0b1110_0000 == 0b1100_0000 {
                    2
                } else if b0 & 0b1111_0000 == 0b1110_0000 {
                    3
                } else {
                    4
                };
                let mut buf = [0u8; 4];
                buf[0] = b0;
                let mut complete = true;
                for slot in buf.iter_mut().take(width).skip(1) {
                    if let Some(cont) = read_one()? {
                        *slot = cont;
                    } else {
                        complete = false;
                        break;
                    }
                }
                if complete
                    && let Ok(s) = std::str::from_utf8(&buf[..width])
                    && let Some(ch) = s.chars().next()
                {
                    out.push(ch);
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Panic-safe raw terminal controller backed by `libc::termios` + ANSI alternate screen.
pub struct RawTtyBackend {
    fd: libc::c_int,
    orig_termios: libc::termios,
    active: bool,
}

impl RawTtyBackend {
    pub fn enter() -> Result<Self> {
        if !is_interactive_tty() {
            bail!(
                "当前不是交互式终端（TTY）。\n\
                 - 查看当前配置: aumn-agent config show\n\
                 - 读取单项配置: aumn-agent config get <key>\n\
                 - 修改单项配置: aumn-agent config set <key> <value>\n\
                 - 在终端中启动配置面板或向导: aumn-agent config / aumn-agent config wizard"
            );
        }
        let fd = libc::STDIN_FILENO;
        let mut orig_termios: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: tcgetattr populates valid termios storage for STDIN_FILENO.
        if unsafe { libc::tcgetattr(fd, &mut orig_termios) } != 0 {
            return Err(io::Error::last_os_error()).context("读取终端 termios 状态失败");
        }
        let mut raw = orig_termios;
        raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;

        // SAFETY: applies raw terminal settings to STDIN_FILENO.
        if unsafe { libc::tcsetattr(fd, libc::TCSADRAIN, &raw) } != 0 {
            return Err(io::Error::last_os_error()).context("进入终端原始模式失败");
        }

        let mut backend = Self {
            fd,
            orig_termios,
            active: true,
        };
        let mut stdout = io::stdout().lock();
        if let Err(err) = stdout
            .write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")
            .and_then(|()| stdout.flush())
        {
            backend.restore();
            return Err(err).context("初始化终端备用屏幕失败");
        }
        Ok(backend)
    }

    fn restore(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut stdout = io::stdout();
        let _ = stdout.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = stdout.flush();
        // SAFETY: restores original saved termios on STDIN_FILENO.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSADRAIN, &self.orig_termios);
        }
    }

    fn read_byte(&mut self) -> Result<Option<u8>> {
        let mut byte = [0u8; 1];
        loop {
            // SAFETY: reads at most 1 byte into stack buffer.
            let n = unsafe { libc::read(self.fd, byte.as_mut_ptr().cast(), 1) };
            if n == 0 {
                return Ok(None);
            }
            if n > 0 {
                return Ok(Some(byte[0]));
            }
            let err = io::Error::last_os_error();
            if err.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("读取终端按键失败");
        }
    }

    fn poll_readable(&self, timeout_ms: libc::c_int) -> bool {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: polls single valid pollfd struct.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                return (pfd.revents & libc::POLLIN) != 0;
            }
            if rc == 0 {
                return false;
            }
            if io::Error::last_os_error().kind() != ErrorKind::Interrupted {
                return false;
            }
        }
    }

    fn parse_escape_sequence(&mut self) -> Result<Option<KeyEvent>> {
        if !self.poll_readable(25) {
            return Ok(Some(KeyEvent::Esc));
        }
        let Some(next) = self.read_byte()? else {
            return Ok(Some(KeyEvent::Esc));
        };
        match next {
            b'[' => {
                let mut params = Vec::new();
                loop {
                    if !self.poll_readable(25) {
                        return Ok(None);
                    }
                    let Some(b) = self.read_byte()? else {
                        return Ok(None);
                    };
                    if (0x40..=0x7E).contains(&b) {
                        let first_param = params.split(|&c| c == b';').next().unwrap_or(&[]);
                        return Ok(match b {
                            b'A' => Some(KeyEvent::Up),
                            b'B' => Some(KeyEvent::Down),
                            b'C' => Some(KeyEvent::Right),
                            b'D' => Some(KeyEvent::Left),
                            b'H' => Some(KeyEvent::Home),
                            b'F' => Some(KeyEvent::End),
                            b'~' => match first_param {
                                b"1" | b"7" => Some(KeyEvent::Home),
                                b"3" => Some(KeyEvent::Delete),
                                b"4" | b"8" => Some(KeyEvent::End),
                                b"5" => Some(KeyEvent::PageUp),
                                b"6" => Some(KeyEvent::PageDown),
                                _ => None,
                            },
                            _ => None,
                        });
                    }
                    params.push(b);
                    if params.len() > 24 {
                        return Ok(None);
                    }
                }
            }
            b'O' => {
                if !self.poll_readable(25) {
                    return Ok(None);
                }
                let Some(b) = self.read_byte()? else {
                    return Ok(None);
                };
                Ok(match b {
                    b'A' => Some(KeyEvent::Up),
                    b'B' => Some(KeyEvent::Down),
                    b'C' => Some(KeyEvent::Right),
                    b'D' => Some(KeyEvent::Left),
                    b'H' => Some(KeyEvent::Home),
                    b'F' => Some(KeyEvent::End),
                    _ => None,
                })
            }
            0x1b => Ok(Some(KeyEvent::Esc)),
            _ => Ok(None),
        }
    }
}

impl Drop for RawTtyBackend {
    fn drop(&mut self) {
        self.restore();
    }
}

impl TermBackend for RawTtyBackend {
    fn size(&self) -> (usize, usize) {
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ queries terminal dimensions into valid winsize struct.
        let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            ((ws.ws_col as usize).max(1), (ws.ws_row as usize).max(1))
        } else {
            (100, 30)
        }
    }

    fn read_key(&mut self) -> Result<KeyEvent> {
        loop {
            let Some(b0) = self.read_byte()? else {
                return Ok(KeyEvent::Eof);
            };
            match b0 {
                b'\r' | b'\n' => return Ok(KeyEvent::Enter),
                b'\t' => return Ok(KeyEvent::Tab),
                0x7f | 0x08 => return Ok(KeyEvent::Backspace),
                0x1b => {
                    if let Some(ev) = self.parse_escape_sequence()? {
                        return Ok(ev);
                    }
                }
                0x01..=0x1a => {
                    let ch = (b'a' + (b0 - 1)) as char;
                    return Ok(KeyEvent::Ctrl(ch));
                }
                0x20..=0x7e => return Ok(KeyEvent::Char(b0 as char)),
                0xc0..=0xf7 => {
                    let width = if b0 & 0b1110_0000 == 0b1100_0000 {
                        2
                    } else if b0 & 0b1111_0000 == 0b1110_0000 {
                        3
                    } else {
                        4
                    };
                    let mut buf = [0u8; 4];
                    buf[0] = b0;
                    for slot in buf.iter_mut().take(width).skip(1) {
                        let Some(cont) = self.read_byte()? else {
                            return Ok(KeyEvent::Eof);
                        };
                        *slot = cont;
                    }
                    return match std::str::from_utf8(&buf[..width]) {
                        Ok(s) => Ok(s
                            .chars()
                            .next()
                            .map_or(KeyEvent::Char('\u{fffd}'), KeyEvent::Char)),
                        Err(_) => Ok(KeyEvent::Char('\u{fffd}')),
                    };
                }
                _ => return Ok(KeyEvent::Char('\u{fffd}')),
            }
        }
    }

    fn render_frame(&mut self, ansi_frame: &str) -> Result<()> {
        let mut stdout = io::stdout().lock();
        stdout.write_all(b"\x1b[H")?;
        for (idx, line) in ansi_frame.split('\n').enumerate() {
            if idx > 0 {
                stdout.write_all(b"\r\n")?;
            }
            stdout.write_all(line.as_bytes())?;
            stdout.write_all(b"\x1b[K")?;
        }
        stdout.write_all(b"\x1b[J")?;
        stdout.flush()?;
        Ok(())
    }
}

/// Deterministic in-memory terminal backend for scripting complete TUI and Wizard sessions in tests.
#[derive(Debug, Default)]
pub struct ScriptedTermBackend {
    cols: usize,
    rows: usize,
    keys: VecDeque<KeyEvent>,
    raw_frames: Vec<String>,
    plain_frames: Vec<String>,
}

impl ScriptedTermBackend {
    pub fn new(cols: usize, rows: usize) -> Self {
        Self {
            cols: cols.max(1),
            rows: rows.max(1),
            keys: VecDeque::new(),
            raw_frames: Vec::new(),
            plain_frames: Vec::new(),
        }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.cols = cols.max(1);
        self.rows = rows.max(1);
    }

    pub fn push_key(&mut self, key: KeyEvent) -> &mut Self {
        self.keys.push_back(key);
        self
    }

    pub fn push_keys(&mut self, keys: impl IntoIterator<Item = KeyEvent>) -> &mut Self {
        self.keys.extend(keys);
        self
    }

    pub fn type_str(&mut self, text: &str) -> &mut Self {
        for ch in text.chars() {
            self.keys.push_back(KeyEvent::Char(ch));
        }
        self
    }

    pub fn raw_frames(&self) -> &[String] {
        &self.raw_frames
    }

    pub fn plain_frames(&self) -> &[String] {
        &self.plain_frames
    }

    pub fn last_plain_frame(&self) -> Option<&str> {
        self.plain_frames.last().map(String::as_str)
    }
}

impl TermBackend for ScriptedTermBackend {
    fn size(&self) -> (usize, usize) {
        (self.cols, self.rows)
    }

    fn read_key(&mut self) -> Result<KeyEvent> {
        Ok(self.keys.pop_front().unwrap_or(KeyEvent::Eof))
    }

    fn render_frame(&mut self, ansi_frame: &str) -> Result<()> {
        self.raw_frames.push(ansi_frame.to_string());
        self.plain_frames.push(strip_ansi(ansi_frame));
        Ok(())
    }
}

/// Strip ANSI CSI escape sequences so tests can assert against clean rendered text & column widths.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if chars.peek() == Some(&'[') {
                let _ = chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Replace line-breaking or cursor-jumping control characters (`\n`, `\r`, `\t`) with safe
/// single-column visual glyphs so multi-line TOML strings never scramble single-row terminal cells.
pub fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('↵');
            }
            '\n' => out.push('↵'),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Terminal column width of a single Unicode scalar value (East Asian Wide / CJK = 2 cols).
pub fn char_width(ch: char) -> usize {
    let u = ch as u32;
    if ch.is_control()
        || (0x0300..=0x036F).contains(&u)
        || (0xFE00..=0xFE0F).contains(&u)
        || (0x200B..=0x200D).contains(&u)
    {
        return 0;
    }
    if (0x1100..=0x115F).contains(&u)
        || (0x231A..=0x231B).contains(&u)
        || u == 0x2329
        || u == 0x232A
        || (0x23E9..=0x23F3).contains(&u)
        || (0x25FD..=0x25FE).contains(&u)
        || (0x2614..=0x2615).contains(&u)
        || (0x2648..=0x2653).contains(&u)
        || u == 0x267F
        || u == 0x2693
        || u == 0x26A1
        || (0x26AA..=0x26AB).contains(&u)
        || (0x26BD..=0x26BE).contains(&u)
        || (0x26C4..=0x26C5).contains(&u)
        || u == 0x26CE
        || u == 0x26D4
        || u == 0x26EA
        || (0x26F2..=0x26F3).contains(&u)
        || u == 0x26F5
        || u == 0x26FA
        || u == 0x26FD
        || u == 0x2705
        || (0x270A..=0x270B).contains(&u)
        || u == 0x2728
        || u == 0x274C
        || u == 0x274E
        || (0x2753..=0x2755).contains(&u)
        || u == 0x2757
        || (0x2795..=0x2797).contains(&u)
        || (0x2B1B..=0x2B1C).contains(&u)
        || u == 0x2B50
        || u == 0x2B55
        || (0x2E80..=0x303E).contains(&u)
        || (0x3040..=0x33BF).contains(&u)
        || (0x33FF..=0xA4CF).contains(&u)
        || (0xA960..=0xA97C).contains(&u)
        || (0xAC00..=0xD7A3).contains(&u)
        || (0xF900..=0xFAFF).contains(&u)
        || (0xFE10..=0xFE19).contains(&u)
        || (0xFE30..=0xFE6B).contains(&u)
        || (0xFF01..=0xFF60).contains(&u)
        || (0xFFE0..=0xFFE6).contains(&u)
        || u == 0x1F004
        || u == 0x1F0CF
        || u == 0x1F18E
        || (0x1F191..=0x1F19A).contains(&u)
        || (0x1F200..=0x1F251).contains(&u)
        || (0x1F300..=0x1FAFF).contains(&u)
        || (0x20000..=0x2FFFD).contains(&u)
        || (0x30000..=0x3FFFD).contains(&u)
    {
        2
    } else {
        1
    }
}

pub fn display_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Truncate `s` on Unicode `char` boundaries so its display width never exceeds `max_cols`.
pub fn truncate_to_width(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(s) <= max_cols {
        return s.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1; // Reserve 1 column for '…'
    let mut used = 0;
    let mut out = String::new();
    for ch in s.chars() {
        let w = char_width(ch);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

pub fn pad_to_width(s: &str, target_cols: usize) -> String {
    let truncated = truncate_to_width(s, target_cols);
    let w = display_width(&truncated);
    if w >= target_cols {
        truncated
    } else {
        format!("{truncated}{}", " ".repeat(target_cols - w))
    }
}

/// UTF-8 / CJK char-boundary-safe interactive single-line editor with secret masking support.
#[derive(Debug, Clone)]
pub struct LineBuffer {
    chars: Vec<char>,
    cursor: usize,
    secret: bool,
}

impl LineBuffer {
    pub fn new(initial: &str, secret: bool) -> Self {
        let chars: Vec<char> = initial.chars().collect();
        let cursor = chars.len();
        Self {
            chars,
            cursor,
            secret,
        }
    }

    pub fn is_secret(&self) -> bool {
        self.secret
    }

    pub fn as_string(&self) -> String {
        self.chars.iter().collect()
    }

    pub fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }

    /// Apply an editing key event. Returns `true` if the buffer/cursor changed.
    pub fn handle_key(&mut self, key: &KeyEvent) -> bool {
        match key {
            KeyEvent::Char(ch) if !ch.is_control() => {
                self.chars.insert(self.cursor, *ch);
                self.cursor += 1;
                true
            }
            KeyEvent::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                    true
                } else {
                    false
                }
            }
            KeyEvent::Delete | KeyEvent::Ctrl('d') => {
                if self.cursor < self.chars.len() {
                    self.chars.remove(self.cursor);
                    true
                } else {
                    false
                }
            }
            KeyEvent::Left => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    true
                } else {
                    false
                }
            }
            KeyEvent::Right => {
                if self.cursor < self.chars.len() {
                    self.cursor += 1;
                    true
                } else {
                    false
                }
            }
            KeyEvent::Home | KeyEvent::Ctrl('a') => {
                if self.cursor != 0 {
                    self.cursor = 0;
                    true
                } else {
                    false
                }
            }
            KeyEvent::End | KeyEvent::Ctrl('e') => {
                if self.cursor != self.chars.len() {
                    self.cursor = self.chars.len();
                    true
                } else {
                    false
                }
            }
            KeyEvent::Ctrl('u') => {
                if self.cursor > 0 {
                    self.chars.drain(..self.cursor);
                    self.cursor = 0;
                    true
                } else {
                    false
                }
            }
            KeyEvent::Ctrl('k') => {
                if self.cursor < self.chars.len() {
                    self.chars.truncate(self.cursor);
                    true
                } else {
                    false
                }
            }
            KeyEvent::Ctrl('w') => {
                if self.cursor == 0 {
                    return false;
                }
                let mut start = self.cursor;
                while start > 0 && self.chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !self.chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.chars.drain(start..self.cursor);
                self.cursor = start;
                true
            }
            _ => false,
        }
    }

    /// Render the line buffer with a visible block cursor within `max_cols` terminal columns.
    /// When `secret == true`, every scalar is rendered as `*` so plaintext secrets NEVER appear in frames.
    pub fn render_with_cursor(&self, max_cols: usize) -> String {
        if max_cols == 0 {
            return String::new();
        }
        let shown: Vec<char> = if self.secret {
            vec!['*'; self.chars.len()]
        } else {
            self.chars
                .iter()
                .map(|&ch| match ch {
                    '\n' | '\r' => '↵',
                    '\t' => ' ',
                    c if c.is_control() => '·',
                    c => c,
                })
                .collect()
        };

        // Compute display window centered/trailing around `self.cursor`
        let raw_cursor_char = shown.get(self.cursor).copied().unwrap_or(' ');
        let cursor_char = if char_width(raw_cursor_char) > max_cols {
            ' '
        } else {
            raw_cursor_char
        };
        let cursor_w = char_width(cursor_char).max(1);
        let avail_before = max_cols.saturating_sub(cursor_w);

        let mut start = self.cursor;
        let mut used_before = 0;
        while start > 0 {
            let w = char_width(shown[start - 1]);
            if used_before + w > avail_before {
                break;
            }
            used_before += w;
            start -= 1;
        }

        let mut out = String::new();
        for &ch in &shown[start..self.cursor] {
            out.push(ch);
        }
        out.push_str("\x1b[7m");
        out.push(cursor_char);
        out.push_str("\x1b[27m");

        let mut used_total = used_before + cursor_w;
        if self.cursor < shown.len() {
            for &ch in &shown[self.cursor + 1..] {
                let w = char_width(ch);
                if used_total + w > max_cols {
                    break;
                }
                out.push(ch);
                used_total += w;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_width_truncation_and_line_buffer_are_char_safe() {
        assert_eq!(display_width("abc"), 3);
        assert_eq!(display_width("中文"), 4);
        assert_eq!(display_width("⚡ 快速配置"), 11);

        let s = "身份：@小明, @全体成员, @紧急通知";
        for max_w in 1..=35 {
            let t = truncate_to_width(s, max_w);
            assert!(
                display_width(&t) <= max_w,
                "truncated `{t}` width {} exceeded {max_w}",
                display_width(&t)
            );
        }

        let mut buf = LineBuffer::new("@aumn, @所有人", false);
        buf.handle_key(&KeyEvent::Backspace);
        buf.handle_key(&KeyEvent::Backspace);
        buf.handle_key(&KeyEvent::Backspace);
        assert_eq!(buf.as_string(), "@aumn, @");
        for ch in "团队成员".chars() {
            buf.handle_key(&KeyEvent::Char(ch));
        }
        assert_eq!(buf.as_string(), "@aumn, @团队成员");
        let rendered = strip_ansi(&buf.render_with_cursor(12));
        assert!(display_width(&rendered) <= 12);

        let mut secret_buf = LineBuffer::new("", true);
        for ch in "sk-top-secret-value".chars() {
            secret_buf.handle_key(&KeyEvent::Char(ch));
            let frame = strip_ansi(&secret_buf.render_with_cursor(40));
            assert!(!frame.contains("sk-"));
            assert!(!frame.contains("secret"));
        }
        assert_eq!(secret_buf.as_string(), "sk-top-secret-value");
    }
}
