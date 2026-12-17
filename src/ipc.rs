use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::{AppConfig, RouteItem, RouteStatus};
use crate::gateway::GatewayOption;
use crate::locale::Language;
use crate::traffic::InterfaceInfo;

/// 一次网关刷新与路由同步的结果摘要（跨进程共享）
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct GatewayRefreshSummary {
    pub gateway_count: usize,
    pub updated_route_names: Vec<String>,
    /// 本次因关联网络上线/网关变更而自动激活的静态路由名称列表
    #[serde(default)]
    pub auto_activated_route_names: Vec<String>,
    pub default_metric_error: Option<String>,
}

/// 守护进程向 UI 子进程同步的状态快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub config: AppConfig,
    /// `RouteItem.status` 在磁盘配置中被 `#[serde(skip)]`，通过此列表按 route.id 还原运行态
    pub route_statuses: Vec<(String, RouteStatus)>,
    pub current_rx_speed: f64,
    pub current_tx_speed: f64,
    pub gateways: Vec<GatewayOption>,
    pub active_default_adapter_guid: Option<String>,
    pub interfaces: Vec<InterfaceInfo>,
    pub lang: Language,
}

impl StateSnapshot {
    /// 将 `route_statuses` 还原到 `config.routes` 的 `status` 字段中
    pub fn restore_route_statuses(&mut self) {
        for route in &mut self.config.routes {
            if let Some((_, status)) = self.route_statuses.iter().find(|(id, _)| id == &route.id) {
                route.status = status.clone();
            }
        }
    }
}

/// UI 子进程发往守护进程的指令
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    GetSnapshot,
    SetSelectedInterface {
        interface_name: Option<String>,
    },
    SetAlarmEnabled {
        enabled: bool,
    },
    SetAlarmLimit {
        limit_mb: f64,
    },
    RefreshGateways {
        force_apply_default_metric: bool,
    },
    SetDefaultGateway {
        adapter_guid: Option<String>,
    },
    AddRoute {
        route: RouteItem,
    },
    UpdateRoute {
        id: String,
        name: String,
        target: String,
        mask: String,
        gateway: String,
        adapter_guid: Option<String>,
        adapter_name: Option<String>,
    },
    ToggleRoute {
        id: String,
        enabled: bool,
    },
    DeleteRoute {
        id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub token: String,
    pub command: IpcCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub error: Option<String>,
    pub snapshot: Option<StateSnapshot>,
    pub refresh_summary: Option<GatewayRefreshSummary>,
}

impl IpcResponse {
    pub fn ok_snapshot(snapshot: StateSnapshot) -> Self {
        Self {
            ok: true,
            error: None,
            snapshot: Some(snapshot),
            refresh_summary: None,
        }
    }

    pub fn ok_refresh(snapshot: StateSnapshot, summary: GatewayRefreshSummary) -> Self {
        Self {
            ok: true,
            error: None,
            snapshot: Some(snapshot),
            refresh_summary: Some(summary),
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            snapshot: None,
            refresh_summary: None,
        }
    }
}

/// 生成一次性会话鉴权 Token（仅用于本机 loopback IPC 防误连）
pub fn generate_session_token() -> String {
    let mut h1 = RandomState::new().build_hasher();
    let mut h2 = RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h1.write_u128(nanos);
    h1.write_u32(std::process::id());
    h2.write_u64(h1.finish());
    h2.write_u128(nanos.rotate_left(17));
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

/// UI 子进程侧的轻量级 IPC 客户端
#[derive(Debug, Clone)]
pub struct IpcClient {
    addr: SocketAddr,
    token: String,
}

impl IpcClient {
    pub fn new(port: u16, token: String) -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            token,
        }
    }

    /// 向守护进程发送一条指令并等待响应
    pub fn call(&self, command: IpcCommand) -> Result<IpcResponse, String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_secs(2))
            .map_err(|e| format!("无法连接守护进程: {}", e))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

        let req = IpcRequest {
            token: self.token.clone(),
            command,
        };
        let mut line =
            serde_json::to_string(&req).map_err(|e| format!("序列化 IPC 请求失败: {}", e))?;
        line.push('\n');
        stream
            .write_all(line.as_bytes())
            .map_err(|e| format!("发送 IPC 请求失败: {}", e))?;
        let _ = stream.flush();

        let mut reader = BufReader::new(stream);
        let mut resp_line = String::new();
        reader
            .read_line(&mut resp_line)
            .map_err(|e| format!("读取 IPC 响应失败: {}", e))?;
        if resp_line.is_empty() {
            return Err("守护进程已断开连接".to_string());
        }

        let mut resp: IpcResponse =
            serde_json::from_str(&resp_line).map_err(|e| format!("解析 IPC 响应失败: {}", e))?;
        if let Some(ref mut snap) = resp.snapshot {
            snap.restore_route_statuses();
        }
        Ok(resp)
    }
}

/// 读取单条行分隔 IPC 请求
pub fn read_request(stream: &TcpStream) -> Result<IpcRequest, String> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("读取请求失败: {}", e))?;
    if line.is_empty() {
        return Err("空请求".to_string());
    }
    serde_json::from_str(&line).map_err(|e| format!("解析请求失败: {}", e))
}

/// 写入单条行分隔 IPC 响应
pub fn write_response(stream: &mut TcpStream, resp: &IpcResponse) {
    if let Ok(mut json) = serde_json::to_string(resp) {
        json.push('\n');
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_roundtrip_preserves_route_status() {
        let mut cfg = AppConfig::default();
        cfg.routes.push(RouteItem {
            id: "r1".to_string(),
            name: "test".to_string(),
            target: "10.0.0.1".to_string(),
            mask: "255.255.255.255".to_string(),
            gateway: "192.168.1.1".to_string(),
            adapter_guid: None,
            adapter_name: None,
            enabled: true,
            status: RouteStatus::Active,
            retry_attempts: 0,
            next_retry_at: None,
            suppress_rebuild_notice: false,
        });

        let snap = StateSnapshot {
            config: cfg,
            route_statuses: vec![("r1".to_string(), RouteStatus::Active)],
            current_rx_speed: 1.5,
            current_tx_speed: 0.5,
            gateways: vec![],
            active_default_adapter_guid: None,
            interfaces: vec![],
            lang: Language::Zh,
        };

        let encoded = serde_json::to_string(&snap).unwrap();
        let mut decoded: StateSnapshot = serde_json::from_str(&encoded).unwrap();
        // 反序列化后默认是 Inactive，调用 restore_route_statuses 后恢复为 Active
        decoded.restore_route_statuses();
        assert_eq!(decoded.config.routes[0].status, RouteStatus::Active);
    }
}
