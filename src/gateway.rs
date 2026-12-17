use serde::{Deserialize, Serialize};
use std::ffi::{CStr, c_void};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, FreeMibTable, GAA_FLAG_INCLUDE_GATEWAYS, GetAdaptersAddresses,
    GetIpForwardTable2, GetIpInterfaceEntry, IP_ADAPTER_ADDRESSES_LH, InitializeIpInterfaceEntry,
    MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
    MIB_UNICASTIPADDRESS_ROW, NotifyIpInterfaceChange, NotifyRouteChange2,
    NotifyUnicastIpAddressChange, SetIpInterfaceEntry,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{
    AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
};

use crate::locale::Language;

/// Windows 回环网卡类型常量
const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
/// 以太网适配器类型常量
const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
/// 无线局域网适配器类型常量
const IF_TYPE_IEEE80211: u32 = 71;
/// PPP 适配器类型常量
const IF_TYPE_PPP: u32 = 23;
/// 隧道适配器类型常量
const IF_TYPE_TUNNEL: u32 = 131;

/// 指定为默认出口时使用的较低接口跃点数
pub const PREFERRED_INTERFACE_METRIC: u32 = 5;
/// 其他备用出口网卡使用的较高接口跃点数（保留热备，断网时仍可兜底）
pub const FALLBACK_INTERFACE_METRIC: u32 = 50;

/// 本机识别到的可用网关选项（按网卡聚合）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayOption {
    /// 网卡稳定唯一标识（Adapter GUID，如 `{XXXXXXXX-...}`）
    pub adapter_guid: String,
    /// 网卡友好名称（如 `WLAN`、`以太网`）
    pub friendly_name: String,
    /// 网卡类型（`IF_TYPE_*`）
    pub if_type: u32,
    /// IPv4 接口索引（用于 `route add ... IF <idx>`）
    pub ipv4_if_index: u32,
    /// IPv6 接口索引
    pub ipv6_if_index: u32,
    /// 网卡 LUID 数值（用于 `GetIpInterfaceEntry` / `SetIpInterfaceEntry`）
    pub luid: u64,
    /// 首选 IPv4 网关地址
    pub ipv4_gateway: Option<String>,
    /// 首选 IPv6 网关地址（仅在无 IPv4 网关时作为展示兜底）
    pub ipv6_gateway: Option<String>,
}

impl GatewayOption {
    /// 返回与 `ipconfig` 风格一致的适配器类型前缀
    pub fn adapter_type_label(&self, lang: Language) -> &'static str {
        match self.if_type {
            IF_TYPE_IEEE80211 => lang.t("无线局域网适配器", "Wireless LAN adapter"),
            IF_TYPE_ETHERNET_CSMACD => lang.t("以太网适配器", "Ethernet adapter"),
            IF_TYPE_PPP => lang.t("PPP 适配器", "PPP adapter"),
            IF_TYPE_TUNNEL => lang.t("隧道适配器", "Tunnel adapter"),
            _ => lang.t("网络适配器", "Network adapter"),
        }
    }

    /// 优先返回 IPv4 网关，仅在没有 IPv4 网关时返回 IPv6 网关
    pub fn preferred_display_gateway(&self) -> Option<&str> {
        self.ipv4_gateway
            .as_deref()
            .or(self.ipv6_gateway.as_deref())
    }

    /// 是否具备 IPv4 网关
    pub fn has_ipv4(&self) -> bool {
        self.ipv4_gateway.is_some()
    }

    /// 下拉菜单展示文本，例如：`无线局域网适配器 WLAN：10.33.144.70`
    pub fn display_label(&self, lang: Language) -> String {
        let gw = self.preferred_display_gateway().unwrap_or("-");
        let prefix = self.adapter_type_label(lang);
        match lang {
            Language::Zh => format!("{} {}：{}", prefix, self.friendly_name, gw),
            Language::En => format!("{} {}: {}", prefix, self.friendly_name, gw),
        }
    }

    /// 网卡简称（不含网关 IP），用于静态路由列表展示
    pub fn adapter_short_label(&self, lang: Language) -> String {
        format!("{} {}", self.adapter_type_label(lang), self.friendly_name)
    }
}

/// 两次网卡网关扫描之间的接口变化差异
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NetworkChangeDiff {
    /// 新连接/新上线的网络接口（如新连接 WiFi、插上网线）
    pub added: Vec<GatewayOption>,
    /// 已断开/下线的网络接口
    pub removed: Vec<GatewayOption>,
    /// 同一网卡网关 IP 发生变化的接口：(旧网关展示地址, 最新接口信息)
    pub gateway_changed: Vec<(Option<String>, GatewayOption)>,
}

impl NetworkChangeDiff {
    /// 是否没有任何网络接口变化
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.gateway_changed.is_empty()
    }

    /// 返回本次新上线或网关发生变化的可用 IPv4 接口列表（用于匹配并自动激活静态路由）
    pub fn active_changed_ipv4_gateways(&self) -> Vec<&GatewayOption> {
        self.added
            .iter()
            .chain(self.gateway_changed.iter().map(|(_, gw)| gw))
            .filter(|gw| gw.has_ipv4())
            .collect()
    }

    /// 生成面向右下角气泡通知的网络接口变化描述
    pub fn format_notification_body(&self, lang: Language) -> String {
        let mut lines = Vec::new();
        for gw in &self.added {
            let gw_ip = gw.preferred_display_gateway().unwrap_or("-");
            let line = match lang {
                Language::Zh => format!("已连接：{} ({})", gw.adapter_short_label(lang), gw_ip),
                Language::En => format!("Connected: {} ({})", gw.adapter_short_label(lang), gw_ip),
            };
            lines.push(line);
        }
        for (old_gw, gw) in &self.gateway_changed {
            let old_ip = old_gw.as_deref().unwrap_or("-");
            let new_ip = gw.preferred_display_gateway().unwrap_or("-");
            let line = match lang {
                Language::Zh => format!(
                    "网关变更：{} ({} -> {})",
                    gw.adapter_short_label(lang),
                    old_ip,
                    new_ip
                ),
                Language::En => format!(
                    "Gateway changed: {} ({} -> {})",
                    gw.adapter_short_label(lang),
                    old_ip,
                    new_ip
                ),
            };
            lines.push(line);
        }
        for gw in &self.removed {
            let gw_ip = gw.preferred_display_gateway().unwrap_or("-");
            let line = match lang {
                Language::Zh => format!("已断开：{} ({})", gw.adapter_short_label(lang), gw_ip),
                Language::En => {
                    format!("Disconnected: {} ({})", gw.adapter_short_label(lang), gw_ip)
                }
            };
            lines.push(line);
        }
        lines.join("\n")
    }
}

/// 对比前后两次扫描到的本机网关列表，识别新增、断开及网关变更的网络接口
pub fn diff_gateways(prev: &[GatewayOption], curr: &[GatewayOption]) -> NetworkChangeDiff {
    let mut diff = NetworkChangeDiff::default();

    for gw in curr {
        match prev.iter().find(|old| old.adapter_guid == gw.adapter_guid) {
            None => diff.added.push(gw.clone()),
            Some(old) => {
                if old.ipv4_gateway != gw.ipv4_gateway || old.ipv6_gateway != gw.ipv6_gateway {
                    diff.gateway_changed.push((
                        old.preferred_display_gateway().map(str::to_string),
                        gw.clone(),
                    ));
                }
            }
        }
    }

    for old in prev {
        if !curr.iter().any(|gw| gw.adapter_guid == old.adapter_guid) {
            diff.removed.push(old.clone());
        }
    }

    diff
}

/// 从以 `\0` 结尾的 UTF-16 指针读取字符串
unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

/// 从 `SOCKADDR` 指针提取 IPv4 或 IPv6 地址字符串
unsafe fn parse_gateway_sockaddr(
    sa_ptr: *const windows_sys::Win32::Networking::WinSock::SOCKADDR,
) -> (Option<String>, Option<String>) {
    if sa_ptr.is_null() {
        return (None, None);
    }
    let family = unsafe { (*sa_ptr).sa_family };
    if family == AF_INET {
        let sin = unsafe { &*(sa_ptr as *const SOCKADDR_IN) };
        let ip = Ipv4Addr::from(unsafe { sin.sin_addr.S_un.S_addr.to_ne_bytes() });
        if !ip.is_unspecified() {
            return (Some(ip.to_string()), None);
        }
    } else if family == AF_INET6 {
        let sin6 = unsafe { &*(sa_ptr as *const SOCKADDR_IN6) };
        let bytes = unsafe { sin6.sin6_addr.u.Byte };
        let ip = Ipv6Addr::from(bytes);
        if !ip.is_unspecified() {
            let scope_id = unsafe { sin6.Anonymous.sin6_scope_id };
            let formatted = if scope_id != 0 {
                format!("{}%{}", ip, scope_id)
            } else {
                ip.to_string()
            };
            return (None, Some(formatted));
        }
    }
    (None, None)
}

/// 内核网络变化回调共享信号（仅执行原子写入，避免在 Windows 回调中加锁或调用 IP Helper API）
struct WatcherSignal {
    network_dirty: AtomicBool,
    route_dirty: AtomicBool,
}

unsafe extern "system" fn on_interface_change(
    caller_context: *const c_void,
    _row: *const MIB_IPINTERFACE_ROW,
    _notification_type: MIB_NOTIFICATION_TYPE,
) {
    if !caller_context.is_null() {
        let signal = unsafe { &*(caller_context as *const WatcherSignal) };
        signal.network_dirty.store(true, Ordering::Release);
    }
}

unsafe extern "system" fn on_unicast_ip_change(
    caller_context: *const c_void,
    _row: *const MIB_UNICASTIPADDRESS_ROW,
    _notification_type: MIB_NOTIFICATION_TYPE,
) {
    if !caller_context.is_null() {
        let signal = unsafe { &*(caller_context as *const WatcherSignal) };
        signal.network_dirty.store(true, Ordering::Release);
    }
}

unsafe extern "system" fn on_route_change(
    caller_context: *const c_void,
    _row: *const MIB_IPFORWARD_ROW2,
    _notification_type: MIB_NOTIFICATION_TYPE,
) {
    if !caller_context.is_null() {
        let signal = unsafe { &*(caller_context as *const WatcherSignal) };
        signal.route_dirty.store(true, Ordering::Release);
    }
}

/// 基于 Windows IP Helper 内核事件的网络接口/地址/路由变化监听器
///
/// 通过事件驱动替代高频轮询；Drop 时会按顺序注销全部内核回调并安全释放上下文。
pub struct NetworkChangeWatcher {
    signal: *mut WatcherSignal,
    iface_handle: HANDLE,
    addr_handle: HANDLE,
    route_handle: HANDLE,
}

unsafe impl Send for NetworkChangeWatcher {}

impl NetworkChangeWatcher {
    /// 启动内核事件监听（接口状态、单播地址与 IPv4 路由变化）
    pub fn start() -> Self {
        let signal = Box::into_raw(Box::new(WatcherSignal {
            network_dirty: AtomicBool::new(false),
            route_dirty: AtomicBool::new(false),
        }));
        let ctx = signal as *const c_void;

        let mut iface_handle: HANDLE = 0;
        let mut addr_handle: HANDLE = 0;
        let mut route_handle: HANDLE = 0;

        unsafe {
            if NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(on_interface_change),
                ctx,
                0,
                &mut iface_handle,
            ) != NO_ERROR
            {
                iface_handle = 0;
            }
            if NotifyUnicastIpAddressChange(
                AF_UNSPEC,
                Some(on_unicast_ip_change),
                ctx,
                0,
                &mut addr_handle,
            ) != NO_ERROR
            {
                addr_handle = 0;
            }
            if NotifyRouteChange2(AF_INET, Some(on_route_change), ctx, 0, &mut route_handle)
                != NO_ERROR
            {
                route_handle = 0;
            }
        }

        Self {
            signal,
            iface_handle,
            addr_handle,
            route_handle,
        }
    }

    /// 是否至少成功注册了一个网络接口/地址事件回调
    pub fn has_network_watcher(&self) -> bool {
        self.iface_handle != 0 || self.addr_handle != 0
    }

    /// 消费并重置“网络接口或 IP 地址变化”标记
    pub fn take_network_dirty(&self) -> bool {
        unsafe { (*self.signal).network_dirty.swap(false, Ordering::AcqRel) }
    }

    /// 消费并重置“IPv4 路由表变化”标记
    pub fn take_route_dirty(&self) -> bool {
        unsafe { (*self.signal).route_dirty.swap(false, Ordering::AcqRel) }
    }
}

impl Drop for NetworkChangeWatcher {
    fn drop(&mut self) {
        unsafe {
            if self.iface_handle != 0 {
                let _ = CancelMibChangeNotify2(self.iface_handle);
            }
            if self.addr_handle != 0 {
                let _ = CancelMibChangeNotify2(self.addr_handle);
            }
            if self.route_handle != 0 {
                let _ = CancelMibChangeNotify2(self.route_handle);
            }
            if !self.signal.is_null() {
                drop(Box::from_raw(self.signal));
                self.signal = ptr::null_mut();
            }
        }
    }
}

/// 扫描本机所有已连接且配置了默认网关的网络适配器
pub fn discover_gateways() -> Vec<GatewayOption> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS;
    let mut buf_len: u32 = 32 * 1024;
    let mut buffer: Vec<u8> = vec![0u8; buf_len as usize];

    let mut ret = unsafe {
        GetAdaptersAddresses(
            AF_UNSPEC as u32,
            flags,
            ptr::null_mut(),
            buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
            &mut buf_len,
        )
    };

    // 缓冲区不足时按返回所需长度重试（最多 3 次）
    for _ in 0..3 {
        if ret != ERROR_BUFFER_OVERFLOW {
            break;
        }
        buffer.resize(buf_len as usize, 0);
        ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                ptr::null_mut(),
                buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut buf_len,
            )
        };
    }

    if ret != NO_ERROR {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut current = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;

    while !current.is_null() {
        let adapter = unsafe { &*current };
        current = adapter.Next;

        // 跳过回环网卡和未连接网卡
        if adapter.IfType == IF_TYPE_SOFTWARE_LOOPBACK || adapter.OperStatus != IfOperStatusUp {
            continue;
        }

        // 遍历该网卡的默认网关链表
        let mut ipv4_gateway: Option<String> = None;
        let mut ipv6_gateway: Option<String> = None;
        let mut gw_ptr = adapter.FirstGatewayAddress;
        while !gw_ptr.is_null() {
            let gw = unsafe { &*gw_ptr };
            let (v4, v6) = unsafe { parse_gateway_sockaddr(gw.Address.lpSockaddr) };
            if ipv4_gateway.is_none() && v4.is_some() {
                ipv4_gateway = v4;
            }
            if ipv6_gateway.is_none() && v6.is_some() {
                ipv6_gateway = v6;
            }
            gw_ptr = gw.Next;
        }

        // 仅保留存在网关的网卡
        if ipv4_gateway.is_none() && ipv6_gateway.is_none() {
            continue;
        }

        let adapter_guid = if adapter.AdapterName.is_null() {
            String::new()
        } else {
            unsafe {
                CStr::from_ptr(adapter.AdapterName as *const i8)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        if adapter_guid.is_empty() {
            continue;
        }

        let friendly_name = unsafe { pwstr_to_string(adapter.FriendlyName) };
        let ipv4_if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        let ipv6_if_index = adapter.Ipv6IfIndex;
        let luid = unsafe { adapter.Luid.Value };

        result.push(GatewayOption {
            adapter_guid,
            friendly_name,
            if_type: adapter.IfType,
            ipv4_if_index,
            ipv6_if_index,
            luid,
            ipv4_gateway,
            ipv6_gateway,
        });
    }

    // 有 IPv4 网关的排在前面，再按网卡友好名称排序，保持下拉顺序稳定
    result.sort_by(|a, b| {
        b.has_ipv4()
            .cmp(&a.has_ipv4())
            .then_with(|| a.friendly_name.cmp(&b.friendly_name))
            .then_with(|| a.adapter_guid.cmp(&b.adapter_guid))
    });

    result
}

/// 修改单个网卡的 IPv4 接口跃点数配置
fn set_ipv4_interface_metric(luid: u64, metric: Option<u32>) -> Result<(), String> {
    let mut row: MIB_IPINTERFACE_ROW = unsafe { std::mem::zeroed() };
    unsafe {
        InitializeIpInterfaceEntry(&mut row);
    }
    row.Family = AF_INET;
    row.InterfaceLuid.Value = luid;

    let get_ret = unsafe { GetIpInterfaceEntry(&mut row) };
    if get_ret != NO_ERROR {
        return Err(format!("读取接口跃点数失败 (错误码 {})", get_ret));
    }

    match metric {
        Some(m) => {
            row.UseAutomaticMetric = 0; // FALSE
            row.Metric = m;
        }
        None => {
            row.UseAutomaticMetric = 1; // TRUE，恢复系统自动跃点
        }
    }
    // Windows API 要求：调用 SetIpInterfaceEntry 修改 IPv4 接口时 SitePrefixLength 必须为 0
    row.SitePrefixLength = 0;

    let set_ret = unsafe { SetIpInterfaceEntry(&mut row) };
    if set_ret != NO_ERROR {
        return Err(format!("设置接口跃点数失败 (错误码 {})", set_ret));
    }
    Ok(())
}

/// 根据用户选择的默认出口网卡 GUID 应用接口跃点数策略
///
/// - `preferred_guid = None`：所有带 IPv4 网关的网卡恢复系统自动跃点。
/// - `preferred_guid = Some(guid)`：目标网卡设为低跃点（5），其余带 IPv4 网关的网卡设为高跃点（50），
///   保留热备兜底能力。
pub fn apply_default_gateway_metric(
    preferred_guid: Option<&str>,
    gateways: &[GatewayOption],
) -> Result<(), String> {
    let ipv4_gateways: Vec<&GatewayOption> = gateways.iter().filter(|g| g.has_ipv4()).collect();

    match preferred_guid {
        None => {
            let mut last_err = None;
            for gw in &ipv4_gateways {
                if let Err(e) = set_ipv4_interface_metric(gw.luid, None) {
                    last_err = Some(e);
                }
            }
            if let Some(e) = last_err {
                return Err(e);
            }
            Ok(())
        }
        Some(target_guid) => {
            let Some(target) = gateways.iter().find(|g| g.adapter_guid == target_guid) else {
                return Err("未找到目标默认出口网卡（可能已断开）".to_string());
            };
            if !target.has_ipv4() {
                return Err("该网卡当前仅有 IPv6 网关，无法设为 IPv4 默认出口".to_string());
            }

            set_ipv4_interface_metric(target.luid, Some(PREFERRED_INTERFACE_METRIC))?;
            for gw in &ipv4_gateways {
                if gw.adapter_guid != target_guid {
                    let _ = set_ipv4_interface_metric(gw.luid, Some(FALLBACK_INTERFACE_METRIC));
                }
            }
            Ok(())
        }
    }
}

/// 从 SOCKADDR_INET 取出 IPv4 地址
fn sockaddr_inet_to_v4(sa: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    unsafe {
        if sa.si_family != AF_INET {
            return None;
        }
        Some(Ipv4Addr::from(sa.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()))
    }
}

/// 查询当前系统实际生效的最优 IPv4 默认出口网卡 GUID（按总跃点数 = 接口 Metric + 路由 Metric 最小者）
pub fn detect_active_default_ipv4_adapter(gateways: &[GatewayOption]) -> Option<String> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = ptr::null_mut();
    if unsafe { GetIpForwardTable2(AF_INET, &mut table) } != NO_ERROR || table.is_null() {
        return None;
    }

    let mut best: Option<(u64, u64)> = None; // (total_metric, luid)
    unsafe {
        let num_entries = (*table).NumEntries as usize;
        let first_row_ptr = &(*table).Table[0] as *const MIB_IPFORWARD_ROW2;

        for i in 0..num_entries {
            let row = &*first_row_ptr.add(i);
            if row.DestinationPrefix.PrefixLength != 0 {
                continue;
            }
            if sockaddr_inet_to_v4(&row.DestinationPrefix.Prefix) != Some(Ipv4Addr::UNSPECIFIED) {
                continue;
            }
            let luid = row.InterfaceLuid.Value;
            let mut iface_metric = 0u64;
            let mut iface_row: MIB_IPINTERFACE_ROW = std::mem::zeroed();
            InitializeIpInterfaceEntry(&mut iface_row);
            iface_row.Family = AF_INET;
            iface_row.InterfaceLuid.Value = luid;
            if GetIpInterfaceEntry(&mut iface_row) == NO_ERROR {
                iface_metric = iface_row.Metric as u64;
            }
            let total_metric = iface_metric + row.Metric as u64;
            if best.is_none_or(|(m, _)| total_metric < m) {
                best = Some((total_metric, luid));
            }
        }

        FreeMibTable(table as *mut std::ffi::c_void);
    }

    let (_, best_luid) = best?;
    gateways
        .iter()
        .find(|g| g.luid == best_luid && g.has_ipv4())
        .map(|g| g.adapter_guid.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gateway_display_label_prefers_ipv4_and_falls_back_to_ipv6() {
        let dual_stack = GatewayOption {
            adapter_guid: "{GUID-WLAN}".to_string(),
            friendly_name: "WLAN".to_string(),
            if_type: IF_TYPE_IEEE80211,
            ipv4_if_index: 14,
            ipv6_if_index: 14,
            luid: 1,
            ipv4_gateway: Some("10.33.144.70".to_string()),
            ipv6_gateway: Some("fe80::38a5:6aff:fe8d:6d8d%14".to_string()),
        };
        assert_eq!(
            dual_stack.display_label(Language::Zh),
            "无线局域网适配器 WLAN：10.33.144.70"
        );

        let ipv6_only = GatewayOption {
            adapter_guid: "{GUID-ETH-V6}".to_string(),
            friendly_name: "以太网".to_string(),
            if_type: IF_TYPE_ETHERNET_CSMACD,
            ipv4_if_index: 0,
            ipv6_if_index: 2,
            luid: 2,
            ipv4_gateway: None,
            ipv6_gateway: Some("fe80::e871:585:ebc5:74ce%2".to_string()),
        };
        assert_eq!(
            ipv6_only.display_label(Language::Zh),
            "以太网适配器 以太网：fe80::e871:585:ebc5:74ce%2"
        );
    }

    #[test]
    fn test_discover_gateways_runs_cleanly_on_host() {
        let gws = discover_gateways();
        // 仅验证在当前主机上可正常执行且每个条目均含有效显示网关
        for gw in &gws {
            assert!(!gw.adapter_guid.is_empty());
            assert!(gw.preferred_display_gateway().is_some());
        }
    }

    #[test]
    fn test_diff_gateways_detects_added_removed_and_changed() {
        let eth = GatewayOption {
            adapter_guid: "{GUID-ETH}".to_string(),
            friendly_name: "以太网".to_string(),
            if_type: IF_TYPE_ETHERNET_CSMACD,
            ipv4_if_index: 5,
            ipv6_if_index: 5,
            luid: 100,
            ipv4_gateway: Some("192.168.100.1".to_string()),
            ipv6_gateway: None,
        };
        let wlan_v1 = GatewayOption {
            adapter_guid: "{GUID-WLAN}".to_string(),
            friendly_name: "WLAN".to_string(),
            if_type: IF_TYPE_IEEE80211,
            ipv4_if_index: 12,
            ipv6_if_index: 12,
            luid: 200,
            ipv4_gateway: Some("10.172.229.43".to_string()),
            ipv6_gateway: None,
        };
        let wlan_v2 = GatewayOption {
            ipv4_gateway: Some("10.172.229.99".to_string()),
            ..wlan_v1.clone()
        };

        // 1. 新连接 WiFi
        let added_diff = diff_gateways(std::slice::from_ref(&eth), &[eth.clone(), wlan_v1.clone()]);
        assert_eq!(added_diff.added, vec![wlan_v1.clone()]);
        assert!(added_diff.removed.is_empty());
        assert!(added_diff.gateway_changed.is_empty());
        assert_eq!(added_diff.active_changed_ipv4_gateways(), vec![&wlan_v1]);
        assert!(
            added_diff
                .format_notification_body(Language::Zh)
                .contains("已连接：无线局域网适配器 WLAN (10.172.229.43)")
        );

        // 2. 同网卡网关 IP 变化 + 另一网卡断开
        let mixed_diff = diff_gateways(&[eth.clone(), wlan_v1], std::slice::from_ref(&wlan_v2));
        assert!(mixed_diff.added.is_empty());
        assert_eq!(mixed_diff.removed, vec![eth]);
        assert_eq!(
            mixed_diff.gateway_changed,
            vec![(Some("10.172.229.43".to_string()), wlan_v2.clone())]
        );
        let msg_zh = mixed_diff.format_notification_body(Language::Zh);
        assert!(
            msg_zh.contains("网关变更：无线局域网适配器 WLAN (10.172.229.43 -> 10.172.229.99)")
        );
        assert!(msg_zh.contains("已断开：以太网适配器 以太网 (192.168.100.1)"));

        // 3. 无变化
        let empty_diff = diff_gateways(
            std::slice::from_ref(&wlan_v2),
            std::slice::from_ref(&wlan_v2),
        );
        assert!(empty_diff.is_empty());
    }
}
