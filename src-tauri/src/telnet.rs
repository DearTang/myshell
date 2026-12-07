use crate::{EventSink, EventSinkExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;
const WILL_BYTES: [u8; 2] = [IAC, WILL];
const WONT_BYTES: [u8; 2] = [IAC, WONT];
const DO_BYTES: [u8; 2] = [IAC, DO];
const DONT_BYTES: [u8; 2] = [IAC, DONT];
const NEGOTIATION_BYTES: [u8; 2] = [IAC, SB];

const OPT_SGA: u8 = 3;
const OPT_ECHO: u8 = 1;
const OPT_BINARY: u8 = 0;
const OPT_NAWS: u8 = 31;
const MAX_OPTION: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OptionState {
    Unknown,
    No,
    Yes,
}

#[derive(Clone, Copy, Debug)]
enum ParserState {
    Data,
    Iac,
    Negotiation(u8),
    Subnegotiation,
    SubnegotiationIac,
}

#[derive(Debug)]
pub struct TelnetParser {
    state: ParserState,
    option: u8,
    local: [OptionState; MAX_OPTION + 1],
    remote: [OptionState; MAX_OPTION + 1],
    subnegotiation: Vec<u8>,
}

impl Default for TelnetParser {
    fn default() -> Self {
        Self::new()
    }
}

impl TelnetParser {
    pub fn new() -> Self {
        let mut local = [OptionState::Unknown; MAX_OPTION + 1];
        let mut remote = [OptionState::Unknown; MAX_OPTION + 1];
        local[OPT_SGA as usize] = OptionState::Yes;
        remote[OPT_SGA as usize] = OptionState::Yes;
        local[OPT_ECHO as usize] = OptionState::No;
        Self {
            state: ParserState::Data,
            option: 0,
            local,
            remote,
            subnegotiation: Vec::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8], output: &mut Vec<u8>, response: &mut Vec<u8>) {
        for &byte in bytes {
            match self.state {
                ParserState::Data => match byte {
                    IAC => self.state = ParserState::Iac,
                    _ => output.push(byte),
                },
                ParserState::Iac => match byte {
                    IAC => {
                        output.push(IAC);
                        self.state = ParserState::Data;
                    }
                    DO => {
                        self.state = ParserState::Negotiation(DO);
                    }
                    DONT => {
                        self.state = ParserState::Negotiation(DONT);
                    }
                    WILL => {
                        self.state = ParserState::Negotiation(WILL);
                    }
                    WONT => {
                        self.state = ParserState::Negotiation(WONT);
                    }
                    SB => {
                        self.subnegotiation.clear();
                        self.state = ParserState::Subnegotiation;
                    }
                    _ => self.state = ParserState::Data,
                }
                ParserState::Negotiation(command) => {
                    self.option = byte;
                    self.negotiate(command, response);
                    self.state = ParserState::Data;
                }
                ParserState::Subnegotiation => {
                    if byte == IAC {
                        self.state = ParserState::SubnegotiationIac;
                    } else if self.subnegotiation.len() < MAX_SUBNEGOTIATION_BYTES {
                        self.subnegotiation.push(byte);
                    }
                }
                ParserState::SubnegotiationIac => match byte {
                    SE => {
                        self.handle_subnegotiation(response);
                        self.subnegotiation.clear();
                        self.state = ParserState::Data;
                    }
                    IAC => {
                        self.subnegotiation.push(IAC);
                        self.state = ParserState::Subnegotiation;
                    }
                    _ => {
                        self.subnegotiation.push(IAC);
                        self.subnegotiation.push(byte);
                        self.state = ParserState::Subnegotiation;
                    }
                },
            }
        }
    }

    fn negotiate(&mut self, command: u8, response: &mut Vec<u8>) {
        let option = self.option as usize;
        let supported = self.accepts_local(self.option);
        match command {
            DO => {
                if supported {
                    if self.local[option] != OptionState::Yes {
                        self.local[option] = OptionState::Yes;
                        response.extend_from_slice(&WILL_BYTES);
                        response.push(self.option);
                    }
                } else if self.local[option] != OptionState::No {
                    self.local[option] = OptionState::No;
                    response.extend_from_slice(&WONT_BYTES);
                    response.push(self.option);
                }
            }
            DONT => {
                if self.local[option] == OptionState::Yes {
                    self.local[option] = OptionState::No;
                    response.extend_from_slice(&WONT_BYTES);
                    response.push(self.option);
                }
            }
            WILL => {
                if supported {
                    if self.remote[option] != OptionState::Yes {
                        self.remote[option] = OptionState::Yes;
                        response.extend_from_slice(&DO_BYTES);
                        response.push(self.option);
                    }
                } else if self.remote[option] != OptionState::No {
                    self.remote[option] = OptionState::No;
                    response.extend_from_slice(&DONT_BYTES);
                    response.push(self.option);
                }
            }
            WONT => {
                if self.remote[option] == OptionState::Yes {
                    self.remote[option] = OptionState::No;
                    response.extend_from_slice(&DONT_BYTES);
                    response.push(self.option);
                }
            }
            _ => {}
        }
    }

    fn supports_local_option(option: u8) -> bool {
        matches!(option, OPT_SGA | OPT_ECHO | OPT_BINARY | OPT_NAWS)
    }

    fn handle_subnegotiation(&mut self, response: &mut Vec<u8>) {
        if self.subnegotiation.first() == Some(&OPT_NAWS) {
            if self.subnegotiation.len() == 5 {
                let cols = u16::from_be_bytes([
                    self.subnegotiation[1],
                    self.subnegotiation[2],
                ]);
                let rows = u16::from_be_bytes([
                    self.subnegotiation[3],
                    self.subnegotiation[4],
                ]);
                if cols > 0 && rows > 0 {
                    response.extend_from_slice(&NEGOTIATION_BYTES);
                    response.extend_from_slice(&self.subnegotiation);
                    response.push(SE);
                }
            }
        }
    }

    pub fn resize_bytes(&mut self, cols: u16, rows: u16) -> Option<Vec<u8>> {
        if !self.local_enabled(OPT_NAWS) {
            return None;
        }
        if cols == 0 || rows == 0 {
            return None;
        }
        Some(vec![
            IAC, SB, OPT_NAWS,
            (cols >> 8) as u8, cols as u8,
            (rows >> 8) as u8, rows as u8,
            IAC, SE,
        ])
    }

    pub fn local_enabled(&self, option: u8) -> bool {
        self.local[option as usize] == OptionState::Yes
    }

    pub fn accepts_local(&self, option: u8) -> bool {
        Self::supports_local_option(option)
    }

    pub fn remote_enabled(&self, option: u8) -> bool {
        self.remote[option as usize] == OptionState::Yes
    }

    pub fn input_bytes(&self, data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(data.len() + data.len() / 255 + 1);
        for &byte in data {
            bytes.push(byte);
            if byte == IAC {
                bytes.push(IAC);
            }
        }
        bytes
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputPayload {
    pub session_id: String,
    pub data_b64: String,
}

pub fn emit_output(sink: &dyn EventSink, session_id: &str, data: Vec<u8>) {
    use base64::Engine as _;
    if data.is_empty() {
        return;
    }
    let payload = OutputPayload {
        session_id: session_id.to_string(),
        data_b64: base64::engine::general_purpose::STANDARD.encode(data),
    };
    sink.emit("ssh_output", &payload);
}

pub fn emit_closed(sink: &dyn EventSink, session_id: &str) {
    sink.emit("ssh_closed", &session_id);
}

const READ_CHUNK: usize = 8192;
const MAX_INPUT_BYTES: usize = 256 * 1024;
const MAX_SUBNEGOTIATION_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub enum TelnetCommand {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
    Ready,
    Disconnect,
}

#[derive(Debug)]
pub struct TelnetSession {
    pub command_tx: tokio::sync::mpsc::UnboundedSender<TelnetCommand>,
}

/// Caller owns the session map so this module stays independent of AppState
/// wiring. The GUI supplies `Arc<Mutex<HashMap<String, TelnetSession>>>`.
pub async fn connect(
    sessions: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, TelnetSession>>,
    >,
    sink: std::sync::Arc<dyn EventSink>,
    host: String,
    port: u16,
    timeout_secs: u64,
    cols: u16,
    rows: u16,
) -> Result<String, String> {
    if host.trim().is_empty() {
        return Err("Telnet 主机不能为空".to_string());
    }
    if port == 0 {
        return Err("Telnet 端口必须在 1-65535 之间".to_string());
    }
    if !validate_size(cols, rows) {
        return Err("终端尺寸无效".to_string());
    }
    let timeout = std::time::Duration::from_secs(timeout_secs.clamp(1, 300));
    let stream = tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host.as_str(), port)))
        .await
        .map_err(|_| format!("连接 Telnet {}:{} 超时", host, port))?
        .map_err(|e| format!("连接 Telnet {}:{} 失败: {}", host, port, e))?;
    let _ = stream.set_nodelay(true);
    let (mut reader, mut writer) = stream.into_split();
    let session_id = uuid::Uuid::new_v4().to_string();
    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    sessions
        .lock()
        .map_err(|e| e.to_string())?
        .insert(
            session_id.clone(),
            TelnetSession {
                command_tx: command_tx.clone(),
            },
        );

    let task_sessions = sessions.clone();
    let task_sid = session_id.clone();
    tokio::spawn(async move {
        let result = run_session(
            &mut reader,
            &mut writer,
            command_rx,
            sink.clone(),
            task_sid.clone(),
            cols,
            rows,
        )
        .await;
        if let Err(e) = result {
            log::warn!("[telnet:{}] {}", task_sid, e);
        }
        emit_closed(sink.as_ref(), &task_sid);
        if let Ok(mut map) = task_sessions.lock() {
            map.remove(&task_sid);
        }
    });
    log::info!("[telnet:{}] connected to {}:{}", session_id, host, port);
    Ok(session_id)
}

fn validate_size(cols: u16, rows: u16) -> bool {
    cols > 0 && rows > 0
}

async fn run_session(
    reader: &mut tokio::net::tcp::OwnedReadHalf,
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<TelnetCommand>,
    sink: std::sync::Arc<dyn EventSink>,
    session_id: String,
    mut cols: u16,
    mut rows: u16,
) -> Result<(), String> {
    // Do not consume server output until the renderer has subscribed. TCP
    // backpressure preserves a login banner arriving immediately after accept.
    let ready = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(command) = commands.recv().await {
            match command {
                TelnetCommand::Ready => break,
                TelnetCommand::Resize { cols: c, rows: r } => {
                    if validate_size(c, r) {
                        cols = c;
                        rows = r;
                    }
                }
                TelnetCommand::Input(_) => {}
                TelnetCommand::Disconnect => return Err("连接已取消".to_string()),
            }
        }
        Ok::<(), String>(())
    })
    .await;
    match ready {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err("等待终端监听器超时".to_string()),
    }

    let mut parser = TelnetParser::new();
    let mut negotiation = Vec::new();
    parser.feed(
        &[IAC, WILL, OPT_SGA, IAC, DO, OPT_SGA, IAC, WILL, OPT_ECHO, IAC, WILL, OPT_NAWS],
        &mut Vec::new(),
        &mut negotiation,
    );
    let mut initial = negotiation;
    if let Some(resize) = parser.resize_bytes(cols, rows) {
        initial.extend_from_slice(&resize);
    }
    tokio::select! {
        biased;
        _ = commands.recv() => return Err("连接在初始化完成前已取消".to_string()),
        result = writer.write_all(&initial) => {
            result.map_err(|e| format!("发送 Telnet 协商失败: {}", e))?;
        }
    }
    tokio::select! {
        biased;
        _ = commands.recv() => return Err("连接在初始化完成前已取消".to_string()),
        result = writer.flush() => result.map_err(|e| format!("刷新 Telnet 输出失败: {}", e))?,
    }

    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    TelnetCommand::Input(data) => {
                        let escaped = parser.input_bytes(&data);
                        tokio::select! {
                            biased;
                            command = commands.recv() => match command {
                                Some(TelnetCommand::Disconnect) | None => break,
                                _ => return Err("连接已取消".to_string()),
                            },
                            result = writer.write_all(&escaped) => {
                                result.map_err(|e| format!("发送 Telnet 输入失败: {}", e))?;
                            }
                        }
                        tokio::select! {
                            biased;
                            command = commands.recv() => match command {
                                Some(TelnetCommand::Disconnect) | None => break,
                                _ => return Err("连接已取消".to_string()),
                            },
                            result = writer.flush() => result.map_err(|e| format!("刷新 Telnet 输入失败: {}", e))?,
                        }
                    }
                    TelnetCommand::Resize { cols: c, rows: r } => {
                        if !validate_size(c, r) {
                            return Err("终端尺寸无效".to_string());
                        }
                        cols = c;
                        rows = r;
                        if let Some(resize) = parser.resize_bytes(cols, rows) {
                            tokio::select! {
                                biased;
                                command = commands.recv() => match command {
                                    Some(TelnetCommand::Disconnect) | None => break,
                                    _ => return Err("连接已取消".to_string()),
                                },
                                result = writer.write_all(&resize) => {
                                    result.map_err(|e| format!("发送终端尺寸失败: {}", e))?;
                                }
                            }
                            tokio::select! {
                                biased;
                                command = commands.recv() => match command {
                                    Some(TelnetCommand::Disconnect) | None => break,
                                    _ => return Err("连接已取消".to_string()),
                                },
                                result = writer.flush() => result.map_err(|e| format!("刷新 Telnet 尺寸失败: {}", e))?,
                            }
                        }
                    }
                    TelnetCommand::Ready => {}
                    TelnetCommand::Disconnect => break,
                }
            }
            read = reader.read(&mut buf) => {
                let n = read.map_err(|e| format!("读取 Telnet 数据失败: {}", e))?;
                if n == 0 {
                    break;
                }
                let mut output = Vec::with_capacity(n);
                let mut response = Vec::new();
                parser.feed(&buf[..n], &mut output, &mut response);
                emit_output(sink.as_ref(), &session_id, output);
                if !response.is_empty() {
                    tokio::select! {
                        biased;
                        command = commands.recv() => match command {
                            Some(TelnetCommand::Disconnect) | None => break,
                            _ => return Err("连接已取消".to_string()),
                        },
                        result = writer.write_all(&response) => {
                            result.map_err(|e| format!("发送 Telnet 协商响应失败: {}", e))?;
                        }
                    }
                    tokio::select! {
                        biased;
                        command = commands.recv() => match command {
                            Some(TelnetCommand::Disconnect) | None => break,
                            _ => return Err("连接已取消".to_string()),
                        },
                        result = writer.flush() => result.map_err(|e| format!("刷新 Telnet 协商响应失败: {}", e))?,
                    }
                }
            }
        }
    }
    Ok(())
}

pub async fn send_input(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, TelnetSession>>,
    >,
    session_id: &str,
    data: &[u8],
) -> Result<(), String> {
    if data.len() > MAX_INPUT_BYTES {
        return Err("输入数据过大".to_string());
    }
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    let session = sessions
        .get(session_id)
        .ok_or_else(|| "Session not found".to_string())?;
    session
        .command_tx
        .send(TelnetCommand::Input(data.to_vec()))
        .map_err(|_| "Session command channel closed".to_string())
}

pub async fn resize_terminal(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, TelnetSession>>,
    >,
    session_id: &str,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    if !validate_size(cols, rows) {
        return Err("终端尺寸无效".to_string());
    }
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    let session = sessions
        .get(session_id)
        .ok_or_else(|| "Session not found".to_string())?;
    session
        .command_tx
        .send(TelnetCommand::Resize { cols, rows })
        .map_err(|_| "Session command channel closed".to_string())
}

pub async fn frontend_ready(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, TelnetSession>>,
    >,
    session_id: &str,
) -> Result<(), String> {
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    let session = sessions
        .get(session_id)
        .ok_or_else(|| "Session not found".to_string())?;
    session
        .command_tx
        .send(TelnetCommand::Ready)
        .map_err(|_| "Session command channel closed".to_string())
}

pub async fn disconnect(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, TelnetSession>>,
    >,
    session_id: &str,
) -> Result<(), String> {
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    if let Some(session) = sessions.get(session_id) {
        let _ = session.command_tx.send(TelnetCommand::Disconnect);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_supported_options() {
        let mut parser = TelnetParser::new();
        let mut output = Vec::new();
        let mut response = Vec::new();
        parser.feed(&[IAC, DO, OPT_SGA], &mut output, &mut response);
        assert_eq!(response, Vec::<u8>::new());
        parser.feed(&[IAC, WILL, OPT_SGA], &mut output, &mut response);
        assert_eq!(response, Vec::<u8>::new());
        parser.feed(&[IAC, DO, OPT_NAWS], &mut output, &mut response);
        assert_eq!(response, vec![IAC, WILL, OPT_NAWS]);
        parser.feed(&[IAC, WILL, OPT_NAWS], &mut output, &mut response);
        assert_eq!(response, vec![IAC, WILL, OPT_NAWS, IAC, DO, OPT_NAWS]);
    }

    #[test]
    fn negotiation_commands_survive_chunk_boundaries() {
        let mut parser = TelnetParser::new();
        let mut output = Vec::new();
        let mut response = Vec::new();
        for byte in [IAC, DO, OPT_NAWS] {
            parser.feed(&[byte], &mut output, &mut response);
        }
        assert_eq!(response, vec![IAC, WILL, OPT_NAWS]);
    }

    #[test]
    fn negotiates_echo() {
        let mut parser = TelnetParser::new();
        let mut output = Vec::new();
        let mut response = Vec::new();
        parser.feed(&[IAC, DO, OPT_ECHO], &mut output, &mut response);
        assert_eq!(response, vec![IAC, WILL, OPT_ECHO]);
        parser.feed(&[IAC, DONT, OPT_ECHO], &mut output, &mut response);
        assert_eq!(response, vec![IAC, WILL, OPT_ECHO, IAC, WONT, OPT_ECHO]);
        parser.feed(&[IAC, WILL, OPT_ECHO], &mut output, &mut response);
        assert_eq!(response, vec![IAC, WILL, OPT_ECHO, IAC, WONT, OPT_ECHO, IAC, DO, OPT_ECHO]);
    }

    #[test]
    fn rejects_unsupported_options() {
        let mut parser = TelnetParser::new();
        let mut output = Vec::new();
        let mut response = Vec::new();
        parser.feed(&[IAC, WILL, 99], &mut output, &mut response);
        assert_eq!(response, vec![IAC, DONT, 99]);
        parser.feed(&[IAC, DO, 99], &mut output, &mut response);
        assert_eq!(response, vec![IAC, DONT, 99, IAC, WONT, 99]);
        assert!(!parser.remote_enabled(99));
        assert!(!parser.local_enabled(99));
    }

    #[test]
    fn unescapes_iac_and_discards_commands() {
        let mut parser = TelnetParser::new();
        let mut output = Vec::new();
        let mut response = Vec::new();
        parser.feed(b"a\xff\xffb\xff\xf1c", &mut output, &mut response);
        assert_eq!(output, b"a\xffbc");
        assert!(response.is_empty());
    }

    #[test]
    fn escapes_outgoing_iac() {
        let parser = TelnetParser::new();
        assert_eq!(parser.input_bytes(b"a\xffb"), b"a\xff\xffb");
    }

    #[test]
    fn negotiates_window_size_only_when_enabled() {
        let mut parser = TelnetParser::new();
        assert!(parser.resize_bytes(120, 40).is_none());
        parser.feed(&[IAC, DO, OPT_NAWS], &mut Vec::new(), &mut Vec::new());
        assert_eq!(parser.resize_bytes(120, 40), Some(vec![IAC, SB, OPT_NAWS, 0, 120, 0, 40, IAC, SE]));
        assert!(parser.resize_bytes(0, 40).is_none());
    }
}
