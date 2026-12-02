use serde::{Deserialize, Serialize};
use std::ptr;
use std::time::Instant;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
};

use crate::gateway::GatewayOption;

// Windows 系统回环网卡类型常量值为 24
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

#[derive(Debug, Clone, Copy)]
pub struct TrafficStats {
    pub total_rx: u64, // 累积接收字节
    pub total_tx: u64, // 累积发送字节
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InterfaceInfo {
    /// 网卡硬件描述名（与 GetIfTable2 Description 对应，用于流量统计匹配）
    pub friendly_name: String,
    /// 界面展示名称（如 "WLAN" / "以太网"）
    pub display_name: String,
    pub is_wireless: bool, // 是否是无线网卡
    pub is_active: bool,   // 是否处于连接活跃状态 (OperStatus == 1)
}

/// 仅列出当前系统拥有默认网关的活跃网卡（按 LUID 精确匹配，自动过滤无网关网卡及 NDIS/WFP 过滤驱动）
pub fn list_network_interfaces(gateways: &[GatewayOption]) -> Vec<InterfaceInfo> {
    if gateways.is_empty() {
        return Vec::new();
    }

    let mut p_table: *mut MIB_IF_TABLE2 = ptr::null_mut();
    let ret = unsafe { GetIfTable2(&mut p_table) };
    if ret != 0 || p_table.is_null() {
        return Vec::new();
    }

    let mut list = Vec::new();

    unsafe {
        let num_entries = (*p_table).NumEntries;
        let first_row_ptr = &(*p_table).Table[0] as *const MIB_IF_ROW2;

        for i in 0..num_entries {
            let row_ptr = first_row_ptr.add(i as usize);
            let row = &*row_ptr;

            // 仅保留与有网关适配器 LUID 完全一致的真实网卡接口
            let Some(gw) = gateways.iter().find(|g| g.luid == row.InterfaceLuid.Value) else {
                continue;
            };

            let desc_len = row
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(row.Description.len());
            let friendly_name = String::from_utf16_lossy(&row.Description[..desc_len]);
            let display_name = if gw.friendly_name.is_empty() {
                friendly_name.clone()
            } else {
                gw.friendly_name.clone()
            };

            list.push(InterfaceInfo {
                friendly_name,
                display_name,
                is_wireless: row.Type == 71, // IF_TYPE_IEEE80211 代表无线网卡
                is_active: row.OperStatus == 1, // 1 表示 OperStatusUp
            });
        }

        FreeMibTable(p_table as *mut std::ffi::c_void);
    }

    // 无线网卡优先，再按展示名称稳定排序
    list.sort_by(|a, b| {
        b.is_wireless
            .cmp(&a.is_wireless)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    list
}

/// 获取指定网卡（或根据默认规则选取）的流量数据
/// 默认选择规则：
/// 1. 若用户显式选择某网卡，匹配对应友好描述名称；
/// 2. 否则优先从带网关的网卡中选择第一个活跃无线网卡 (Type == 71)；
/// 3. 其次从带网关的网卡中选择第一个活跃网卡；
/// 4. 若均未命中，回退到任意活跃无线/物理网卡作为保底。
pub fn get_interface_traffic(
    selected_name: Option<&str>,
    gateway_luids: &[u64],
) -> Result<TrafficStats, String> {
    let mut p_table: *mut MIB_IF_TABLE2 = ptr::null_mut();
    let ret = unsafe { GetIfTable2(&mut p_table) };
    if ret != 0 {
        return Err(format!("GetIfTable2 失败，Windows 错误码: {}", ret));
    }

    let mut total_rx = 0u64;
    let mut total_tx = 0u64;
    let mut found = false;

    unsafe {
        let num_entries = (*p_table).NumEntries;
        let first_row_ptr = &(*p_table).Table[0] as *const MIB_IF_ROW2;

        // 1. 如果用户显式选择了某网卡，尝试寻找匹配友好描述（且优先带网关 LUID）的网卡
        if let Some(target_name) = selected_name {
            for i in 0..num_entries {
                let row = &*first_row_ptr.add(i as usize);

                if !gateway_luids.is_empty() && !gateway_luids.contains(&row.InterfaceLuid.Value) {
                    continue;
                }

                let desc_len = row
                    .Description
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(row.Description.len());
                let friendly_name = String::from_utf16_lossy(&row.Description[..desc_len]);

                if friendly_name == target_name {
                    total_rx = row.InOctets;
                    total_tx = row.OutOctets;
                    found = true;
                    break;
                }
            }
        }

        // 2. 优先从带网关的活跃网卡中选择“第一个活跃无线网卡” (Type == 71)
        if !found && !gateway_luids.is_empty() {
            for i in 0..num_entries {
                let row = &*first_row_ptr.add(i as usize);
                if row.Type == 71
                    && row.OperStatus == 1
                    && gateway_luids.contains(&row.InterfaceLuid.Value)
                {
                    total_rx = row.InOctets;
                    total_tx = row.OutOctets;
                    found = true;
                    break;
                }
            }
        }

        // 3. 其次从带网关的活跃网卡中选择“第一个活跃网卡”
        if !found && !gateway_luids.is_empty() {
            for i in 0..num_entries {
                let row = &*first_row_ptr.add(i as usize);
                if row.OperStatus == 1 && gateway_luids.contains(&row.InterfaceLuid.Value) {
                    total_rx = row.InOctets;
                    total_tx = row.OutOctets;
                    found = true;
                    break;
                }
            }
        }

        // 4. 兜底：若当前无带网关网卡，退回任意活跃无线/物理网卡
        if !found {
            for i in 0..num_entries {
                let row = &*first_row_ptr.add(i as usize);
                if row.Type == 71 && row.OperStatus == 1 {
                    total_rx = row.InOctets;
                    total_tx = row.OutOctets;
                    found = true;
                    break;
                }
            }
        }

        if !found {
            for i in 0..num_entries {
                let row = &*first_row_ptr.add(i as usize);
                if row.Type != IF_TYPE_SOFTWARE_LOOPBACK && row.OperStatus == 1 {
                    total_rx = row.InOctets;
                    total_tx = row.OutOctets;
                    found = true;
                    break;
                }
            }
        }

        FreeMibTable(p_table as *mut std::ffi::c_void);
    }

    if found {
        Ok(TrafficStats { total_rx, total_tx })
    } else {
        Err("系统上未找到任何可用的网卡接口".to_string())
    }
}

/// 支持网卡自选的秒级网速计算器
pub struct SpeedCalculator {
    last_rx: u64,
    last_tx: u64,
    last_time: Instant,
    selected_name: Option<String>,
}

impl SpeedCalculator {
    pub fn new(selected_name: Option<String>, gateway_luids: &[u64]) -> Self {
        if let Ok(stats) = get_interface_traffic(selected_name.as_deref(), gateway_luids) {
            Self {
                last_rx: stats.total_rx,
                last_tx: stats.total_tx,
                last_time: Instant::now(),
                selected_name,
            }
        } else {
            Self {
                last_rx: 0,
                last_tx: 0,
                last_time: Instant::now(),
                selected_name,
            }
        }
    }

    /// 更新当前流量累积值并计算瞬时速率，返回：(下载速率 MB/s, 上传速率 MB/s)
    /// 传参中需要传入当前最新的用户选中网卡名称与带网关网卡的 LUID 列表
    pub fn update(
        &mut self,
        current_selected: Option<String>,
        gateway_luids: &[u64],
    ) -> (f64, f64) {
        let now = Instant::now();

        // 核心保护机制：如果中途切换了网卡，重置统计基准，防止因字节差分爆发出现网速飙升的 Bug
        if current_selected != self.selected_name {
            self.selected_name = current_selected.clone();
            if let Ok(stats) = get_interface_traffic(current_selected.as_deref(), gateway_luids) {
                self.last_rx = stats.total_rx;
                self.last_tx = stats.total_tx;
                self.last_time = now;
            }
            return (0.0, 0.0);
        }

        let current_stats =
            match get_interface_traffic(self.selected_name.as_deref(), gateway_luids) {
                Ok(s) => s,
                Err(_) => return (0.0, 0.0),
            };

        let elapsed = now.duration_since(self.last_time).as_secs_f64();
        if elapsed < 0.1 {
            return (0.0, 0.0);
        }

        // 计算当前周期与上个周期累积量的绝对差值
        let rx_diff = current_stats.total_rx.saturating_sub(self.last_rx);
        let tx_diff = current_stats.total_tx.saturating_sub(self.last_tx);

        // 字节数转换为 MB，并除以间隔时间获取速率 MB/s
        let rx_speed_mb = (rx_diff as f64) / (1024.0 * 1024.0) / elapsed;
        let tx_speed_mb = (tx_diff as f64) / (1024.0 * 1024.0) / elapsed;

        // 保存本次状态作为下次计算基准
        self.last_rx = current_stats.total_rx;
        self.last_tx = current_stats.total_tx;
        self.last_time = now;

        (rx_speed_mb, tx_speed_mb)
    }
}
