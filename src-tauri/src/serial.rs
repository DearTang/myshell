use crate::{EventSink, EventSinkExt};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::{DataBits, FlowControl, Parity, SerialPort, SerialPortBuilderExt, StopBits};

const MAX_INPUT_BYTES: usize = 256 * 1024;
const READ_CHUNK: usize = 8192;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SerialParity {
    None,
    Odd,
    Even,
}

impl Default for SerialParity {
    fn default() -> Self {
        Self::None
    }
}

impl SerialParity {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" | "n" => Ok(Self::None),
            "odd" | "o" => Ok(Self::Odd),
            "even" | "e" => Ok(Self::Even),
            _ => Err("校验位必须是 none、odd 或 even".to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SerialFlowControl {
    None,
    Software,
    Hardware,
}

impl Default for SerialFlowControl {
    fn default() -> Self {
        Self::None
    }
}

impl SerialFlowControl {
    fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "none" => Ok(Self::None),
            "software" | "xonxoff" => Ok(Self::Software),
            "hardware" | "rtscts" => Ok(Self::Hardware),
            _ => Err("流控必须是 none、software 或 hardware".to_string()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SerialConfig {
    pub baud_rate: u32,
    pub data_bits: u8,
    pub parity: SerialParity,
    pub stop_bits: u8,
    pub flow_control: SerialFlowControl,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            baud_rate: 115_200,
            data_bits: 8,
            parity: SerialParity::None,
            stop_bits: 1,
            flow_control: SerialFlowControl::None,
        }
    }
}

impl SerialConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.baud_rate == 0 {
            return Err("波特率必须大于 0".to_string());
        }
        if !matches!(self.data_bits, 5..=8) {
            return Err("数据位必须是 5、6、7 或 8".to_string());
        }
        if !matches!(self.stop_bits, 1 | 2) {
            return Err("停止位必须是 1 或 2".to_string());
        }
        Ok(())
    }

    fn data_bits(&self) -> Result<DataBits, String> {
        match self.data_bits {
            5 => Ok(DataBits::Five),
            6 => Ok(DataBits::Six),
            7 => Ok(DataBits::Seven),
            8 => Ok(DataBits::Eight),
            _ => Err("数据位必须是 5、6、7 或 8".to_string()),
        }
    }

    fn stop_bits(&self) -> Result<StopBits, String> {
        match self.stop_bits {
            1 => Ok(StopBits::One),
            2 => Ok(StopBits::Two),
            _ => Err("停止位必须是 1 或 2".to_string()),
        }
    }

    fn parity(&self) -> Parity {
        match self.parity {
            SerialParity::None => Parity::None,
            SerialParity::Odd => Parity::Odd,
            SerialParity::Even => Parity::Even,
        }
    }

    fn flow_control(&self) -> FlowControl {
        match self.flow_control {
            SerialFlowControl::None => FlowControl::None,
            SerialFlowControl::Software => FlowControl::Software,
            SerialFlowControl::Hardware => FlowControl::Hardware,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SerialOptions {
    pub baud_rate: Option<u32>,
    pub data_bits: Option<u8>,
    pub parity: Option<String>,
    pub stop_bits: Option<u8>,
    pub flow_control: Option<String>,
}

impl SerialOptions {
    /// Old SSH/FTP/local rows omit these fields entirely. Keeping the parser
    /// on an optional wrapper means they remain valid unchanged.
    pub fn into_config(self) -> Result<SerialConfig, String> {
        let mut config = SerialConfig::default();
        if let Some(baud_rate) = self.baud_rate {
            config.baud_rate = baud_rate;
        }
        if let Some(data_bits) = self.data_bits {
            config.data_bits = data_bits;
        }
        if let Some(parity) = self.parity {
            config.parity = SerialParity::parse(&parity)?;
        }
        if let Some(stop_bits) = self.stop_bits {
            config.stop_bits = stop_bits;
        }
        if let Some(flow_control) = self.flow_control {
            config.flow_control = SerialFlowControl::parse(&flow_control)?;
        }
        config.validate()?;
        Ok(config)
    }
}

#[derive(Debug)]
pub enum SerialCommand {
    Input(Vec<u8>),
    Disconnect,
}

#[derive(Debug)]
pub struct SerialSession {
    pub command_tx: tokio::sync::mpsc::UnboundedSender<SerialCommand>,
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SerialOutputPayload {
    pub session_id: String,
    pub data_b64: String,
}

fn unavailable_message(path: &str, error: &str) -> String {
    format!(
        "串口 {} 不可用: {}。请检查设备是否存在、是否被其他程序占用，以及当前系统是否支持串口",
        path, error
    )
}

pub async fn connect(
    sessions: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, SerialSession>>,
    >,
    sink: std::sync::Arc<dyn EventSink>,
    path: String,
    config: SerialConfig,
) -> Result<String, String> {
    config.validate()?;
    let path = path.trim().to_string();
    if path.is_empty() {
        return Err("串口设备路径不能为空".to_string());
    }
    let open_path = path.clone();
    let open_config = config.clone();
    let mut port = tokio::time::timeout(CONNECT_TIMEOUT, tokio::task::spawn_blocking(move || {
        let builder = tokio_serial::new(&open_path, open_config.baud_rate)
            .data_bits(open_config.data_bits()?)
            .parity(open_config.parity())
            .stop_bits(open_config.stop_bits()?)
            .flow_control(open_config.flow_control());
        builder.open_native_async().map_err(|e| e.to_string())
    }))
    .await
    .map_err(|_| format!("打开串口 {} 超时", path))?
    .map_err(|e| format!("打开串口线程失败: {}", e))?
    .map_err(|e| unavailable_message(&path, &e))?;

    let session_id = uuid::Uuid::new_v4().to_string();
    let (command_tx, command_rx) = tokio::sync::mpsc::unbounded_channel();
    sessions
        .lock()
        .map_err(|e| e.to_string())?
        .insert(
            session_id.clone(),
            SerialSession {
                command_tx: command_tx.clone(),
            },
        );

    let task_sid = session_id.clone();
    let task_sessions = sessions.clone();
    tokio::spawn(async move {
        let result = run_session(port, command_rx, sink.clone(), task_sid.clone()).await;
        if let Err(error) = result {
            log::warn!("[serial:{}] {}", task_sid, error);
        }
        sink.emit("ssh_closed", &task_sid);
        if let Ok(mut map) = task_sessions.lock() {
            map.remove(&task_sid);
        }
    });
    log::info!("[serial:{}] opened {}", session_id, path);
    Ok(session_id)
}

async fn run_session(
    mut port: tokio_serial::SerialStream,
    mut commands: tokio::sync::mpsc::UnboundedReceiver<SerialCommand>,
    sink: std::sync::Arc<dyn EventSink>,
    session_id: String,
) -> Result<(), String> {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        tokio::select! {
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    SerialCommand::Input(data) => {
                        tokio::select! {
                            biased;
                            command = commands.recv() => match command {
                                Some(SerialCommand::Disconnect) | None => break,
                                _ => return Err("连接已取消".to_string()),
                            },
                            result = port.write_all(&data) => {
                                result.map_err(|e| format!("写入串口失败: {}", e))?;
                            }
                        }
                        tokio::select! {
                            biased;
                            command = commands.recv() => match command {
                                Some(SerialCommand::Disconnect) | None => break,
                                _ => return Err("连接已取消".to_string()),
                            },
                            result = port.flush() => result.map_err(|e| format!("刷新串口输出失败: {}", e))?,
                        }
                    }
                    SerialCommand::Disconnect => break,
                }
            }
            read = port.read(&mut buf) => {
                let n = read.map_err(|e| format!("读取串口失败: {}", e))?;
                if n == 0 {
                    break;
                }
                let payload = SerialOutputPayload {
                    session_id: session_id.clone(),
                    data_b64: {
                        use base64::Engine as _;
                        base64::engine::general_purpose::STANDARD.encode(&buf[..n])
                    },
                };
                sink.emit("ssh_output", &payload);
            }
        }
    }
    Ok(())
}

pub async fn send_input(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, SerialSession>>,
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
        .send(SerialCommand::Input(data.to_vec()))
        .map_err(|_| "Session command channel closed".to_string())
}

/// Serial ports have no remote window-size protocol. Resize is intentionally
/// accepted and ignored so TerminalPanel can use the same command contract.
pub async fn resize_terminal(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, SerialSession>>,
    >,
    session_id: &str,
    _cols: u16,
    _rows: u16,
) -> Result<(), String> {
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    if !sessions.contains_key(session_id) {
        return Err("Session not found".to_string());
    }
    Ok(())
}

pub async fn disconnect(
    sessions: &std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, SerialSession>>,
    >,
    session_id: &str,
) -> Result<(), String> {
    let sessions = sessions.lock().map_err(|e| e.to_string())?;
    if let Some(session) = sessions.get(session_id) {
        let _ = session.command_tx.send(SerialCommand::Disconnect);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_serial_parameters() {
        assert!(SerialConfig::default().validate().is_ok());
        assert!(SerialConfig { baud_rate: 0, ..SerialConfig::default() }.validate().is_err());
        assert!(SerialConfig { data_bits: 9, ..SerialConfig::default() }.validate().is_err());
        assert!(SerialConfig { stop_bits: 0, ..SerialConfig::default() }.validate().is_err());
    }

    #[test]
    fn parses_serial_parameters() {
        let options = SerialOptions {
            baud_rate: Some(9600),
            data_bits: Some(7),
            parity: Some("even".to_string()),
            stop_bits: Some(2),
            flow_control: Some("hardware".to_string()),
        };
        let config = options.into_config().unwrap();
        assert_eq!(config.baud_rate, 9600);
        assert_eq!(config.data_bits, 7);
        assert_eq!(config.parity, SerialParity::Even);
        assert_eq!(config.stop_bits, 2);
        assert_eq!(config.flow_control, SerialFlowControl::Hardware);
    }

    #[test]
    fn rejects_invalid_serial_parameters() {
        assert!(SerialOptions { baud_rate: Some(0), ..SerialOptions::default() }.into_config().is_err());
        assert!(SerialOptions { data_bits: Some(3), ..SerialOptions::default() }.into_config().is_err());
        assert!(SerialOptions { parity: Some("mark".to_string()), ..SerialOptions::default() }.into_config().is_err());
        assert!(SerialOptions { stop_bits: Some(3), ..SerialOptions::default() }.into_config().is_err());
        assert!(SerialOptions { flow_control: Some("other".to_string()), ..SerialOptions::default() }.into_config().is_err());
    }

    #[test]
    fn old_rows_use_defaults() {
        let options: SerialOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(options.into_config().unwrap(), SerialConfig::default());
    }
}
