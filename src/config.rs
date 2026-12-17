use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

/// 掉线后的自动重试间隔（每 10 分钟一次）
pub const ROUTE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// 最多自动下发次数（含掉线后立即执行的第 1 次），用尽后放弃自动重试
pub const ROUTE_MAX_ATTEMPTS: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RouteStatus {
    Inactive,
    Verifying,
    Active,
    Failed(String),
}

impl Default for RouteStatus {
    fn default() -> Self {
        RouteStatus::Inactive
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteItem {
    pub id: String,
    pub name: String,
    pub target: String,
    pub mask: String,
    pub gateway: String,
    /// 绑定的出口网卡稳定标识（Adapter GUID）；动态 IP 场景下每次刷新自动跟随该网卡最新网关
    #[serde(default)]
    pub adapter_guid: Option<String>,
    /// 绑定网卡的友好名称快照（例如 "无线局域网适配器 WLAN"），网卡断开时仍可清晰展示
    #[serde(default)]
    pub adapter_name: Option<String>,
    pub enabled: bool,
    #[serde(skip)]
    pub status: RouteStatus,
    /// 本次掉线已经自动下发的次数（不持久化，重启后重置）
    #[serde(skip)]
    pub retry_attempts: u32,
    /// 下一次允许自动下发的时刻（不持久化，重启后重置）
    #[serde(skip)]
    pub next_retry_at: Option<Instant>,
    /// 抑制本次验证通过后的“意外丢失已重建”气泡（用于自动激活等主动触发场景）
    #[serde(skip)]
    pub suppress_rebuild_notice: bool,
}

impl RouteItem {
    /// 清空自动重试计数（刚启用 / 手动重新检测 / 恢复成功后调用）
    pub fn reset_retry_state(&mut self) {
        self.retry_attempts = 0;
        self.next_retry_at = None;
        self.suppress_rebuild_notice = false;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub routes: Vec<RouteItem>,
    pub alarm_limit_mb: f64, // 流量报警限值，界面单位为 Mbps
    pub enable_alarm: bool,  // 是否开启流量报警
    pub selected_interface_name: Option<String>, // 用户选中的网卡名称，None表示默认选择
    /// 默认网络出口绑定的网卡 GUID；None 表示跟随系统自动跃点
    #[serde(default)]
    pub default_gateway_adapter_guid: Option<String>,

    #[serde(default)]
    pub today_traffic_mb: f64, // 今日总流量，单位 MB
    #[serde(default)]
    pub yesterday_traffic_mb: f64, // 昨日总流量，单位 MB
    #[serde(default)]
    pub last_traffic_date: String, // 上次统计流量的日期
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            routes: Vec::new(),
            alarm_limit_mb: 100.0, // 默认 100 Mbps
            enable_alarm: false,   // 默认关闭报警
            selected_interface_name: None,
            default_gateway_adapter_guid: None,
            today_traffic_mb: 0.0,
            yesterday_traffic_mb: 0.0,
            last_traffic_date: String::new(),
        }
    }
}

pub fn get_config_path() -> PathBuf {
    let appdata = std::env::var("APPDATA").unwrap_or_else(|_| ".".to_string());
    let mut path = PathBuf::from(appdata);
    path.push("simpleroute");
    // 确保应用数据目录存在
    let _ = fs::create_dir_all(&path);
    path.push("config.json");
    path
}

pub fn load_config() -> AppConfig {
    let path = get_config_path();
    if !path.exists() {
        return AppConfig::default();
    }
    match fs::read_to_string(&path) {
        Ok(content) => match serde_json::from_str(&content) {
            Ok(config) => config,
            Err(_) => AppConfig::default(),
        },
        Err(_) => AppConfig::default(),
    }
}

pub fn save_config(config: &AppConfig) -> Result<(), String> {
    let path = get_config_path();
    let json_str =
        serde_json::to_string_pretty(config).map_err(|e| format!("序列化配置失败: {}", e))?;

    // 先写入同目录临时文件，再原子替换，防止异常断电/强制退出导致配置文件截断损坏
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, json_str.as_bytes())
        .map_err(|e| format!("写入临时配置文件失败: {}", e))?;

    if fs::rename(&tmp_path, &path).is_err() {
        // Windows 上目标文件已存在时 std::fs::rename 可能失败，先删除旧文件或回退直接覆盖
        if let Err(e) = fs::remove_file(&path).and_then(|_| fs::rename(&tmp_path, &path)) {
            let _ = fs::remove_file(&tmp_path);
            fs::write(&path, json_str.as_bytes())
                .map_err(|w| format!("写入配置文件失败: {} / {}", e, w))?;
        }
    }
    Ok(())
}
