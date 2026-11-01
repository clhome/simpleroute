use std::net::Ipv4Addr;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::ptr;
use std::str::FromStr;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIpForwardTable2, MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2,
};
use windows_sys::Win32::Networking::WinSock::SOCKADDR_INET;

use crate::config::{RouteItem, RouteStatus};

// 隐藏控制台窗口的标志
const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 验证 IP 地址、子网掩码、网关格式是否合法
pub fn validate_route_params(target: &str, mask: &str, gateway: &str) -> Result<(), String> {
    if Ipv4Addr::from_str(target.trim()).is_err() {
        return Err("目标 IP 地址格式不正确".to_string());
    }
    if Ipv4Addr::from_str(mask.trim()).is_err() {
        return Err("子网掩码格式不正确".to_string());
    }
    if Ipv4Addr::from_str(gateway.trim()).is_err() {
        return Err("网关 IP 地址格式不正确".to_string());
    }
    Ok(())
}

/// 执行带有隐藏窗口的系统命令
fn run_hidden_command(args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("route");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(args);

    match cmd.output() {
        Ok(output) => {
            // 虽然 Windows CMD 默认为 GBK 编码，但是我们只需捕获它的返回码，
            // 或者是解析纯 ASCII 字符（如 IP），所以 from_utf8_lossy 足够使用。
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

            if output.status.success() {
                Ok(stdout)
            } else {
                let err_msg = if !stderr.trim().is_empty() {
                    stderr
                } else if !stdout.trim().is_empty() {
                    stdout
                } else {
                    "未知命令执行错误".to_string()
                };
                Err(err_msg)
            }
        }
        Err(e) => Err(format!("无法执行 route 命令: {}", e)),
    }
}

/// 添加静态路由：route add <target> mask <mask> <gateway>
pub fn add_route(route: &RouteItem) -> Result<(), String> {
    let target = route.target.trim();
    let mask = route.mask.trim();
    let gateway = route.gateway.trim();

    validate_route_params(target, mask, gateway)?;

    // 运行 route add 命令
    match run_hidden_command(&["add", target, "mask", mask, gateway]) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("添加路由失败: {}", e)),
    }
}

/// 删除静态路由：route delete <target>
pub fn delete_route(target_ip: &str) -> Result<(), String> {
    let target = target_ip.trim();
    if Ipv4Addr::from_str(target).is_err() {
        return Err("无效的目标 IP 地址，删除终止".to_string());
    }

    match run_hidden_command(&["delete", target]) {
        Ok(_) => Ok(()),
        Err(e) => Err(format!("删除路由失败: {}", e)),
    }
}

/// 将点分十进制的连续掩码转换为前缀长度；非连续掩码（如 255.0.255.0）返回 None
fn mask_to_prefix_len(mask: &str) -> Option<u8> {
    let bits = u32::from(Ipv4Addr::from_str(mask.trim()).ok()?);
    let ones = bits.leading_ones() as u8;
    let expected = if ones == 0 { 0 } else { u32::MAX << (32 - ones) };
    (bits == expected).then_some(ones)
}

/// 从 SOCKADDR_INET 中取出 IPv4 地址；非 AF_INET 条目返回 None
fn sockaddr_inet_to_v4(sa: &SOCKADDR_INET) -> Option<Ipv4Addr> {
    unsafe {
        // AF_INET == 2
        if sa.si_family != 2 {
            return None;
        }
        // S_addr 为网络字节序，按本机内存序取字节即得到点分顺序
        Some(Ipv4Addr::from(sa.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()))
    }
}

/// 同步检查路由表中是否已存在对应路由
///
/// 直接读取内核 IPv4 路由表（GetIpForwardTable2），单次约 0.05ms；
/// 旧实现每次都启动一个 `route print -4` 子进程（实测 250~330ms 墙钟 / 65~95ms CPU），
/// 常驻运行时每秒每条路由重复一次，是 CPU 占用的主要来源之一。
pub fn check_route_active(target: &str, mask: &str, gateway: &str) -> bool {
    let (Ok(target_ip), Ok(gateway_ip), Some(prefix_len)) = (
        Ipv4Addr::from_str(target.trim()),
        Ipv4Addr::from_str(gateway.trim()),
        mask_to_prefix_len(mask),
    ) else {
        // 参数非法（如非连续掩码）时视为未生效，交由上层状态机处理
        return false;
    };

    let mut table: *mut MIB_IPFORWARD_TABLE2 = ptr::null_mut();
    if unsafe { GetIpForwardTable2(2 /* AF_INET */, &mut table) } != 0 || table.is_null() {
        return false;
    }

    let mut found = false;
    unsafe {
        let num_entries = (*table).NumEntries as usize;
        let first_row_ptr = &(*table).Table[0] as *const MIB_IPFORWARD_ROW2;

        for i in 0..num_entries {
            let row = &*first_row_ptr.add(i);
            if row.DestinationPrefix.PrefixLength != prefix_len {
                continue;
            }
            if sockaddr_inet_to_v4(&row.DestinationPrefix.Prefix) != Some(target_ip) {
                continue;
            }
            if sockaddr_inet_to_v4(&row.NextHop) != Some(gateway_ip) {
                continue;
            }
            found = true;
            break;
        }

        FreeMibTable(table as *mut std::ffi::c_void);
    }

    found
}

/// 异步验证路由是否生效：延时 2 秒后检查状态并更新
pub fn verify_route_async<F>(route: RouteItem, on_complete: F)
where
    F: FnOnce(RouteStatus) + Send + 'static,
{
    thread::spawn(move || {
        // 延时 2 秒
        thread::sleep(Duration::from_secs(2));

        if check_route_active(&route.target, &route.mask, &route.gateway) {
            on_complete(RouteStatus::Active);
        } else {
            on_complete(RouteStatus::Failed("验证失败: 活跃路由表中未找到匹配条目".to_string()));
        }
    });
}

/// 获取当前系统路由表中的所有手工添加静态路由，并过滤回环、广播、组播和直连网卡路由
pub fn scan_existing_routes() -> Vec<(String, String, String)> {
    let mut cmd = Command::new("route");
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(&["print", "-4"]);

    let output = match cmd.output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(_) => return Vec::new(),
    };

    let mut routes = Vec::new();

    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        // 匹配包含至少 4 列 IP 信息的行（支持活动路由和永久路由部分的解析）
        if parts.len() >= 4 {
            let target = parts[0];
            let mask = parts[1];
            let gateway = parts[2];

            // 转换并验证 IP
            if let (Ok(t_ip), Ok(_m_ip), Ok(g_ip)) = (
                Ipv4Addr::from_str(target),
                Ipv4Addr::from_str(mask),
                Ipv4Addr::from_str(gateway),
            ) {
                // 1. 过滤默认路由
                if t_ip.is_unspecified() {
                    continue;
                }
                // 2. 过滤本地回环
                if t_ip.is_loopback() {
                    continue;
                }
                // 3. 过滤组播和广播
                if t_ip.is_multicast() || target == "255.255.255.255" {
                    continue;
                }
                // 4. 过滤本地 localhost 网关路由
                if g_ip == Ipv4Addr::new(127, 0, 0, 1) {
                    continue;
                }
                
                // 5. 过滤本地直连路由（在活动路由中，当网关是物理网卡接口 IP 时为直连路由）
                if parts.len() >= 5 {
                    let interface = parts[3];
                    if let Ok(i_ip) = Ipv4Addr::from_str(interface) {
                        if g_ip == i_ip {
                            continue;
                        }
                    }
                }

                let t_str = target.to_string();
                let m_str = mask.to_string();
                let g_str = gateway.to_string();

                // 去重
                if !routes.iter().any(|(t, m, g)| t == &t_str && m == &m_str && g == &g_str) {
                    routes.push((t_str, m_str, g_str));
                }
            }
        }
    }

    routes
}
